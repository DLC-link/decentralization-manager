//! The dApp's party creation against real Canton.
//!
//! The dApp builds a multi-owner party's topology in Rust, collects the
//! owners' signatures on a `SigningRequest` contract from Digital Asset's
//! `canton-signature-request` package, and creates the party through the
//! JSON Ledger API. This phase runs the same Rust, the `decman-dapp` crate,
//! and sends its bodies the way the dApp's browser code and the owners'
//! wallets do. It proves what the unit tests cannot: Canton accepts our
//! bytes, our hashes, our contract commands, and one signature per owner
//! over the combined hash.
//!
//! Three owners hold one key each, and each key controls the owner's own
//! one-key party, as a wallet account's key does: two on P1 and one on P2. P3
//! is a covalidator. The three thresholds take three different values, so a
//! swap between them fails the checks.
//!
//! Only P1 and P2 get the package, so a covalidator needs none. The first
//! owner creates the request with its signature, and the other two add
//! theirs. Each owner submits by interactive submission with its own key.
//! Each signer reads the proposal with the dApp's request and parser first,
//! on its own participant, so the reads cross participants and rebuild the
//! payload from the contract's parameters. The read requires the answer that
//! the browser code requires: one JSON array. The allocation uses the
//! signatures on the ledger.
//!
//! This phase calls each participant's JSON Ledger API directly. It does not
//! cover a wallet's `ledgerApi` route, which the browser uses for the owner's
//! own reads and commands. That route passes through the wallet, and the
//! frontend tests cover it with a fake wallet only.
//!
//! The order is the dApp's: P1 and P2, the owners' participants, each receive
//! every transaction with the owners' signatures, at the same time, as the
//! browser sends them. Then P3 approves the hosting.
//! Each host must then host the party, with every host confirming and the
//! owners' keys as the party's signing keys. Two refusals the dApp relies on
//! are checked too: a resent bundle for the existing party, and a second party
//! that tries another threshold on the owners' shared namespace.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canton_proto_rs::com::digitalasset::canton::{
    crypto::v30::{SigningKeyUsage, SigningPublicKey},
    protocol::v30::enums::ParticipantPermission,
};
use chrono::{SecondsFormat, TimeDelta, Utc};
use decman_dapp::{
    AllocateRefusal, NewProposal, Onboarding, OwnerSignature, PartyProposal, ProposalChoice,
    ProposedOwner, active_proposals_request, allocate_refusal, allocation_requests,
    create_proposal_command, generate_topology_request, onboarding_transactions,
    parse_proposal_contract, party_hosted_locally, plan_party, proposal_choice_command,
    topology_format, topology_format_of_generated,
};
use decman_lib::topology::{TopologyFormat, party_signing_key};
use decman_wallet::{ExecuteRequest, Executed, ExternalKeyPair, PreparedSubmission};
use serde_json::{Value, json};
use tracing::info;
use uuid::Uuid;

use dec_party_manager::{
    utils,
    workflow::{external_party::add_hosts::read_party_to_participant, topology, topology_version},
};

use crate::common::{
    Fixture,
    chaos::fresh_prefix,
    ledger_api::{P1_JSON_API, P2_JSON_API, P3_JSON_API, browser_acs_body},
    phases::{deploy_gov_core::grant_rights, legacy_key_retirement::configs},
    scenario::Scenario,
};

/// Canton writes topology transactions in `v31` from this protocol version.
const FIRST_V31_PROTOCOL_VERSION: u32 = 37;

/// Three owners and three hosts, so each threshold can differ.
const SIGNING_THRESHOLD: u32 = 2;
const NAMESPACE_THRESHOLD: u32 = 3;
const CONFIRMATION_THRESHOLD: u32 = 1;

const ALLOCATE: &str = "/v2/parties/external/allocate";
pub(crate) const PREPARE: &str = "/v2/interactive-submission/prepare";
pub(crate) const EXECUTE: &str = "/v2/interactive-submission/executeAndWait";

/// The `SigningRequest` package. Only the owners' participants get it.
pub(crate) const PROPOSAL_DAR: &str = "canton-signature-request-0.1.0.dar";

/// The ledger user of the localnet token, which acts for each owner's party.
const LEDGER_USER: &str = "ledger-api-user";

/// The dApp closes a proposal 7 days after it is made.
const DEADLINE_DAYS: i64 = 7;

/// A participant cannot prepare a transaction until it knows every
/// stakeholder's participant and that participant's vetted package, which
/// other participants announce on the synchronizer.
pub(crate) const PREPARE_PATIENCE: Duration = Duration::from_secs(60);

/// An owner: its key, the one-key party that the key controls, and the
/// participant that hosts that party.
pub(crate) struct Owner {
    pub(crate) key: ExternalKeyPair,
    pub(crate) party: String,
    pub(crate) participant: String,
    /// The JSON Ledger API port of the owner's participant.
    pub(crate) port: u16,
}

/// The last proposal contract that an owner read: its id and its arguments.
type Found = Arc<Mutex<Option<(String, Value)>>>;

#[allow(
    clippy::too_many_lines,
    reason = "A scenario phase reads top to bottom as one sequence of steps."
)]
pub async fn run(f: &mut Fixture) -> anyhow::Result<()> {
    info!("Phase: dapp_party_onboarding");

    // The dApp reads each participant's id from its JSON Ledger API, and the
    // party-to-participant mapping names hosts by that id.
    let hosts = [
        (P1_JSON_API, f.p1.participant_id.clone()),
        (P2_JSON_API, f.p2.participant_id.clone()),
        (P3_JSON_API, f.p3.participant_id.clone()),
    ];
    for (port, expected) in &hosts {
        let answer: Value = f.get_json(*port, "/v2/parties/participant-id").await?;
        anyhow::ensure!(
            answer["participantId"] == expected.as_str(),
            "The JSON Ledger API on {port} reports participant {answer}, not {expected}"
        );
    }
    let synchronizer_id = connected_synchronizer(f, P1_JSON_API).await?;

    let keys = [
        ExternalKeyPair::generate(),
        ExternalKeyPair::generate(),
        ExternalKeyPair::generate(),
    ];
    let format = probe_format(f, &synchronizer_id, &keys[0]).await?;

    // The probe must name the format of the synchronizer's protocol version.
    let configs = configs(f)?;
    let physical_synchronizer = utils::get_synchronizer_id(&configs[0]).await?;
    let protocol_version = topology_version::protocol_version_of(&physical_synchronizer)?;
    let expected_format = if protocol_version >= FIRST_V31_PROTOCOL_VERSION {
        TopologyFormat::V31
    } else {
        TopologyFormat::V30
    };
    anyhow::ensure!(
        format == expected_format,
        "The generate-topology probe found {format:?}, but protocol version \
         {protocol_version} writes {expected_format:?}"
    );

    let dar_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../releases/external")
        .join(PROPOSAL_DAR);
    let dar = tokio::fs::read(&dar_path)
        .await
        .with_context(|| format!("reading {path}", path = dar_path.display()))?;
    for port in [P1_JSON_API, P2_JSON_API] {
        f.upload_dar(port, dar.clone())
            .await
            .with_context(|| format!("upload {PROPOSAL_DAR} to {port}"))?;
    }

    let homes = [
        (P1_JSON_API, f.p1.participant_id.clone()),
        (P2_JSON_API, f.p2.participant_id.clone()),
        (P1_JSON_API, f.p1.participant_id.clone()),
    ];
    let mut owners = Vec::new();
    for (n, (key, (port, participant))) in keys.into_iter().zip(homes).enumerate() {
        let hint = format!("dapp-owner-{}", n + 1);
        let party = allocate_owner_party(f, port, &synchronizer_id, &hint, &key).await?;
        owners.push(Owner {
            key,
            party,
            participant,
            port,
        });
    }
    let owners = Arc::new(owners);

    let covalidator = f.p3.participant_id.clone();
    let proposal_of = |party_hint: String, namespace_threshold: u32| PartyProposal {
        party_hint,
        owners: owners
            .iter()
            .map(|owner| ProposedOwner {
                party_id: owner.party.clone(),
                public_key: hex::encode(owner.key.public_key_bytes()),
                participant: owner.participant.clone(),
            })
            .collect(),
        signing_threshold: SIGNING_THRESHOLD,
        namespace_threshold,
        confirmation_threshold: CONFIRMATION_THRESHOLD,
        covalidators: vec![covalidator.clone()],
    };
    let party_hint = fresh_prefix("dapp-party");
    let plan = plan_party(&proposal_of(party_hint.clone(), NAMESPACE_THRESHOLD))?;
    let onboarding = onboarding_transactions(&plan, format);
    let create = create_proposal_command(&NewProposal {
        proposal: proposal_of(party_hint, NAMESPACE_THRESHOLD),
        topology_version: format.proto_version().unsigned_abs(),
        synchronizer_id: synchronizer_id.clone(),
        initiator: owners[0].party.clone(),
        signature: sign(&owners[0].key, &onboarding)?.signature,
        deadline: (Utc::now() + TimeDelta::days(DEADLINE_DAYS))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    })?;

    let found = Found::default();
    Scenario::new(format!(
        "owners sign the proposal for {} on the ledger",
        plan.party_id
    ))
    .then(
        "P1 hosts owner 1's party",
        Duration::from_secs(60),
        hosted_on(P1_JSON_API, &owners[0].party),
    )
    .then(
        "P2 hosts owner 2's party",
        Duration::from_secs(60),
        hosted_on(P2_JSON_API, &owners[1].party),
    )
    .then(
        "P1 hosts owner 3's party",
        Duration::from_secs(60),
        hosted_on(P1_JSON_API, &owners[2].party),
    )
    .when("the ledger user may act as each owner's party", {
        let owners = owners.clone();
        move |f, _| {
            let owners = owners.clone();
            Box::pin(async move {
                for owner in owners.iter() {
                    let name = format!("the participant on {}", owner.port);
                    grant_rights(f, owner.port, &owner.party, &name).await?;
                }
                Ok(())
            })
        }
    })
    .when("owner 1 creates the proposal on P1, with its signature", {
        let owners = owners.clone();
        move |f, _| {
            let owners = owners.clone();
            let create = create.clone();
            Box::pin(async move { submit_as(f, &owners[0], &create).await })
        }
    })
    .then(
        "owner 2 reads the proposal on P2, with one signature",
        Duration::from_secs(60),
        read_proposal(&owners, 1, 1, &found),
    )
    .when("owner 2 signs it on P2", sign_proposal(&owners, 1, &found))
    .then(
        "owner 3 reads the proposal on P1, with two signatures",
        Duration::from_secs(60),
        read_proposal(&owners, 2, 2, &found),
    )
    .when(
        "owner 3 signs it on P1, which completes it",
        sign_proposal(&owners, 2, &found),
    )
    .then(
        "owner 2 reads the completed proposal on P2",
        Duration::from_secs(60),
        read_proposal(&owners, 1, 3, &found),
    )
    .when("P2 refuses a signature once the proposal is complete", {
        let owners = owners.clone();
        let found = found.clone();
        move |f, _| {
            let owners = owners.clone();
            let found = found.clone();
            Box::pin(async move {
                let owner = &owners[1];
                let command = sign_command(owner, &found)?;
                let request = prepare_request(owner, &command);
                let (status, text) = f.post_expect_status(owner.port, PREPARE, &request).await?;
                anyhow::ensure!(
                    !status.is_success() && text.contains("The request is already completed."),
                    "AddSignatures on the complete proposal returned {status}: {text}"
                );
                Ok(())
            })
        }
    })
    .run(f)
    .await?;

    // The dApp builds the allocation from the contract, as each owner's tab
    // reads it.
    let (_, argument) = found
        .lock()
        .map_err(|_| anyhow::anyhow!("the proposal lock is poisoned"))?
        .take()
        .context("no owner read the completed proposal")?;
    let contract = parse_proposal_contract(&argument)?;
    anyhow::ensure!(
        contract.completed_by.as_deref() == Some(owners[2].party.as_str()),
        "The proposal names {:?} as the owner who completed it, not owner 3",
        contract.completed_by
    );
    let contract_plan = plan_party(&contract.proposal)?;
    anyhow::ensure!(
        contract_plan.party_id == plan.party_id,
        "The proposal on the ledger creates {}, not {}",
        contract_plan.party_id,
        plan.party_id
    );
    let contract_onboarding =
        onboarding_transactions(&contract_plan, topology_format(contract.topology_version)?);
    let signatures: Vec<OwnerSignature> = contract
        .signatures
        .into_iter()
        .map(|s| OwnerSignature {
            public_key: s.public_key,
            signature: s.signature,
        })
        .collect();
    let requests = allocation_requests(
        &contract_plan,
        &contract_onboarding,
        &contract.synchronizer_id,
        &signatures,
    )?;

    // Same owners, so the same namespace, but another namespace threshold.
    let conflicting_plan = plan_party(&proposal_of(
        fresh_prefix("dapp-party-conflict"),
        NAMESPACE_THRESHOLD - 1,
    ))?;
    anyhow::ensure!(
        conflicting_plan.namespace == plan.namespace,
        "The same owners must share one namespace"
    );
    let conflicting_onboarding = onboarding_transactions(&conflicting_plan, format);
    let conflicting_signatures = owners
        .iter()
        .map(|owner| sign(&owner.key, &conflicting_onboarding))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let conflicting_allocate = allocation_requests(
        &conflicting_plan,
        &conflicting_onboarding,
        &synchronizer_id,
        &conflicting_signatures,
    )?
    .allocate;
    let conflicting_party = conflicting_plan.party_id.clone();
    info!(
        "dApp party {} in format {format:?}, combined hash {}",
        plan.party_id, onboarding.combined_hash
    );

    let party_id = plan.party_id.clone();
    let expected_hosts = plan.hosts.clone();
    let mut expected_keys: Vec<Vec<u8>> = owners
        .iter()
        .map(|owner| party_signing_key(&owner.key.public_key_bytes()).public_key)
        .collect();
    expected_keys.sort();
    let namespace = plan.namespace.clone();
    let mut owner_namespaces: Vec<String> =
        plan.owners.iter().map(|o| o.namespace.clone()).collect();
    owner_namespaces.sort();

    let allocate = requests.allocate;
    Scenario::with_ctx(format!("create dApp party {party_id} on P1+P2+P3"), ())
        .when(
            "P1 and P2 receive every transaction at once, then P3 approves the hosting",
            {
                let approval = requests.hosting_approval;
                let allocate = allocate.clone();
                move |f, _| {
                    let approval = approval.clone();
                    let allocate = allocate.clone();
                    Box::pin(async move {
                        let f = &*f;
                        let (on_p1, on_p2) = tokio::join!(
                            allocate_on(f, P1_JSON_API, &allocate),
                            allocate_on(f, P2_JSON_API, &allocate),
                        );
                        on_p1?;
                        on_p2?;
                        allocate_on(f, P3_JSON_API, &approval).await
                    })
                }
            },
        )
        .then(
            "P1 hosts the party",
            Duration::from_secs(180),
            hosted_on(P1_JSON_API, &party_id),
        )
        .then(
            "P2 hosts the party",
            Duration::from_secs(60),
            hosted_on(P2_JSON_API, &party_id),
        )
        .then(
            "P3 hosts the party",
            Duration::from_secs(60),
            hosted_on(P3_JSON_API, &party_id),
        )
        .then(
            "every host confirms and the owners' keys sign for the party",
            Duration::from_secs(60),
            {
                let configs = configs.clone();
                let party_id = party_id.clone();
                move |_f, _| {
                    let configs = configs.clone();
                    let party_id = party_id.clone();
                    let expected_hosts = expected_hosts.clone();
                    let expected_keys = expected_keys.clone();
                    Box::pin(async move {
                        for config in &configs {
                            let current =
                                read_party_to_participant(config, &party_id).await.ok()??;
                            let mapping = current.mapping;
                            let mut hosts: Vec<String> = mapping
                                .participants
                                .iter()
                                .map(|p| p.participant_uid.clone())
                                .collect();
                            hosts.sort();
                            let all_confirm = mapping.participants.iter().all(|p| {
                                p.permission == ParticipantPermission::Confirmation as i32
                                    && p.onboarding.is_none()
                            });
                            let Some(keys) = mapping.party_signing_keys else {
                                return Some(Err(anyhow::anyhow!(
                                    "{party_id} has no party signing keys"
                                )));
                            };
                            let mut key_bytes: Vec<Vec<u8>> =
                                keys.keys.iter().map(|k| k.public_key.clone()).collect();
                            key_bytes.sort();
                            if current.serial != 1
                                || hosts != expected_hosts
                                || !all_confirm
                                || mapping.threshold != CONFIRMATION_THRESHOLD
                                || keys.threshold != SIGNING_THRESHOLD
                                || key_bytes != expected_keys
                                || !keys.keys.iter().all(signs_for_the_party)
                            {
                                return Some(Err(anyhow::anyhow!(
                                    "{party_id}'s mapping differs from the dApp's: serial {}, \
                                     hosts {hosts:?}, all confirm {all_confirm}, threshold {}, \
                                     {} keys at threshold {}",
                                    current.serial,
                                    mapping.threshold,
                                    keys.keys.len(),
                                    keys.threshold
                                )));
                            }
                        }
                        Some(Ok(()))
                    })
                }
            },
        )
        .then(
            "every host sees both owners' decentralized namespace",
            Duration::from_secs(60),
            {
                let configs = configs.clone();
                move |_f, _| {
                    let configs = configs.clone();
                    let physical_synchronizer = physical_synchronizer.clone();
                    let namespace = namespace.clone();
                    let owner_namespaces = owner_namespaces.clone();
                    Box::pin(async move {
                        for config in &configs {
                            let (serial, definition) =
                                topology::fetch_namespace_definition_at_head(
                                    config,
                                    &physical_synchronizer,
                                    &namespace,
                                )
                                .await
                                .ok()?;
                            let mut owners = definition.owners.clone();
                            owners.sort();
                            if serial != 1
                                || owners != owner_namespaces
                                || u32::try_from(definition.threshold).ok()
                                    != Some(NAMESPACE_THRESHOLD)
                            {
                                return Some(Err(anyhow::anyhow!(
                                    "{namespace}'s definition differs from the dApp's: serial \
                                     {serial}, owners {owners:?}, threshold {}",
                                    definition.threshold
                                )));
                            }
                        }
                        Some(Ok(()))
                    })
                }
            },
        )
        .when(
            "P1 refuses the bundle again because the party exists, which the dApp counts as success",
            {
                let party_id = party_id.clone();
                move |f, _| {
                    let allocate = allocate.clone();
                    let party_id = party_id.clone();
                    Box::pin(async move {
                        expect_refusal(f, P1_JSON_API, &allocate, &party_id, AllocateRefusal::PartyExists)
                            .await
                    })
                }
            },
        )
        .when(
            "P1 refuses another party that tries a new threshold on the shared namespace",
            move |f, _| {
                let allocate = conflicting_allocate.clone();
                let party_id = conflicting_party.clone();
                Box::pin(async move {
                    expect_refusal(
                        f,
                        P1_JSON_API,
                        &allocate,
                        &party_id,
                        AllocateRefusal::NamespaceConflict,
                    )
                    .await
                })
            },
        )
        .run(f)
        .await
}

/// Sends an allocate body that `port` must refuse, and checks how the dApp
/// reads the refusal.
async fn expect_refusal(
    f: &Fixture,
    port: u16,
    body: &Value,
    party_id: &str,
    expected: AllocateRefusal,
) -> anyhow::Result<()> {
    let (status, text) = f.post_expect_status(port, ALLOCATE, body).await?;
    anyhow::ensure!(
        !status.is_success(),
        "Allocate on {port} succeeded, but {expected:?} was expected"
    );
    let answer: Value = serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()));
    let refusal = allocate_refusal(&answer, party_id);
    anyhow::ensure!(
        refusal == expected,
        "Allocate on {port} returned {status} {text}, which reads as {refusal:?}, not {expected:?}"
    );
    Ok(())
}

/// The one synchronizer the participant on `port` is connected to.
pub(crate) async fn connected_synchronizer(f: &Fixture, port: u16) -> anyhow::Result<String> {
    let answer: Value = f
        .get_json(port, "/v2/state/connected-synchronizers")
        .await?;
    let synchronizers = answer["connectedSynchronizers"]
        .as_array()
        .context("connected-synchronizers answer has no list")?;
    let [synchronizer] = synchronizers.as_slice() else {
        anyhow::bail!("Expected one connected synchronizer, got {answer}");
    };
    synchronizer["synchronizerId"]
        .as_str()
        .map(str::to_owned)
        .context("connected synchronizer has no id")
}

/// The topology format P1 writes, read the way the dApp reads it.
pub(crate) async fn probe_format(
    f: &Fixture,
    synchronizer_id: &str,
    owner: &ExternalKeyPair,
) -> anyhow::Result<TopologyFormat> {
    let request =
        generate_topology_request(synchronizer_id, &hex::encode(owner.public_key_bytes()))?;
    let answer: Value = f
        .post_json(
            P1_JSON_API,
            "/v2/parties/external/generate-topology",
            &request,
        )
        .await?;
    Ok(topology_format_of_generated(&answer)?)
}

pub(crate) fn sign(
    owner: &ExternalKeyPair,
    onboarding: &Onboarding,
) -> anyhow::Result<OwnerSignature> {
    let message = hex::decode(&onboarding.combined_hash)?;
    Ok(OwnerSignature {
        public_key: hex::encode(owner.public_key_bytes()),
        signature: hex::encode(owner.sign(&message)),
    })
}

/// Allocates a one-key external party for `key` on the participant at
/// `port`, as a wallet does: the participant builds the topology, and the key
/// signs its multi-hash.
pub(crate) async fn allocate_owner_party(
    f: &Fixture,
    port: u16,
    synchronizer_id: &str,
    hint: &str,
    key: &ExternalKeyPair,
) -> anyhow::Result<String> {
    let mut request =
        generate_topology_request(synchronizer_id, &hex::encode(key.public_key_bytes()))?;
    request["partyHint"] = json!(hint);
    let generated: Value = f
        .post_json(port, "/v2/parties/external/generate-topology", &request)
        .await?;
    let field = |name: &str| {
        generated[name]
            .as_str()
            .with_context(|| format!("The generate-topology answer has no {name}: {generated}"))
    };
    let party = field("partyId")?.to_owned();
    let multi_hash = STANDARD.decode(field("multiHash")?)?;
    let transactions: Vec<Value> = generated["topologyTransactions"]
        .as_array()
        .context("The generate-topology answer has no transactions")?
        .iter()
        .map(|transaction| json!({ "transaction": transaction, "signatures": [] }))
        .collect();
    let body = json!({
        "synchronizer": synchronizer_id,
        "onboardingTransactions": transactions,
        "multiHashSignatures": [signature_by(key, &multi_hash)],
        "identityProviderId": "",
    });
    allocate_on(f, port, &body).await?;
    Ok(party)
}

/// A signature by `key` over `message`, in the JSON Ledger API's form.
pub(crate) fn signature_by(key: &ExternalKeyPair, message: &[u8]) -> Value {
    json!({
        "format": "SIGNATURE_FORMAT_CONCAT",
        "signature": key.sign_b64(message),
        "signedBy": key.fingerprint(),
        "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
    })
}

/// The prepare body that runs `command` as `owner`'s party.
fn prepare_request(owner: &Owner, command: &Value) -> Value {
    json!({
        "userId": LEDGER_USER,
        "commandId": format!("dapp-proposal-{}", Uuid::new_v4()),
        "commands": [command],
        "actAs": [owner.party],
        "readAs": [],
        "disclosedContracts": [],
        "synchronizerId": "",
        "packageIdSelectionPreference": [],
        "verboseHashing": false,
    })
}

/// Runs `command` as `owner`'s party, as the owner's wallet does: the
/// owner's participant prepares the transaction, the owner's key signs its
/// hash, and the participant executes it.
pub(crate) async fn submit_as(f: &Fixture, owner: &Owner, command: &Value) -> anyhow::Result<()> {
    let started = Instant::now();
    let prepared: PreparedSubmission = loop {
        let request = prepare_request(owner, command);
        let (status, text) = f.post_expect_status(owner.port, PREPARE, &request).await?;
        if status.is_success() {
            break serde_json::from_str(&text).context("read the prepare answer")?;
        }
        anyhow::ensure!(
            started.elapsed() < PREPARE_PATIENCE,
            "Prepare on {} returned {status}: {text}",
            owner.port
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let hash = STANDARD.decode(&prepared.prepared_transaction_hash)?;
    let request = ExecuteRequest {
        user_id: LEDGER_USER.to_owned(),
        submission_id: Uuid::new_v4().to_string(),
        prepared_transaction: prepared.prepared_transaction,
        hashing_scheme_version: prepared.hashing_scheme_version,
        deduplication_period: json!({ "Empty": {} }),
        party_signatures: json!({
            "signatures": [{ "party": owner.party, "signatures": [signature_by(&owner.key, &hash)] }],
        }),
    };
    let _: Executed = f.post_json(owner.port, EXECUTE, &request).await?;
    Ok(())
}

/// Reads the proposals of owner `index` on its participant, with the dApp's
/// request and parser, until the one proposal has `signatures` signatures.
/// Fails at once if the answer is not one JSON array, the only format that
/// the browser code reads. Keeps that proposal in `found`.
fn read_proposal(
    owners: &Arc<Vec<Owner>>,
    index: usize,
    signatures: usize,
    found: &Found,
) -> impl for<'a> FnMut(&'a mut Fixture, &'a mut ()) -> penelope::BoxProbe<'a> + Send + 'static {
    let owners = owners.clone();
    let found = found.clone();
    move |f, _| {
        let owners = owners.clone();
        let found = found.clone();
        Box::pin(async move {
            let owner = &owners[index];
            let read = async {
                let offset = f.ledger_end(owner.port).await?;
                let request = active_proposals_request(&owner.party, offset);
                f.active_contracts_text(owner.port, &request).await
            };
            let key = format!("proposals of owner {} on {}", index + 1, owner.port);
            let text = f.probe_diag.ok(&key, read.await)?;
            let answer = match browser_acs_body(&text) {
                Ok(answer) => answer,
                Err(e) => return Some(Err(e)),
            };
            let events: Vec<&Value> = answer
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.pointer("/contractEntry/JsActiveContract/createdEvent"))
                .collect();
            let [event] = events.as_slice() else {
                return (events.len() > 1).then(|| {
                    Err(anyhow::anyhow!(
                        "Owner {} sees {} proposals, not one",
                        index + 1,
                        events.len()
                    ))
                });
            };
            let argument = event["createArgument"].clone();
            let contract = match parse_proposal_contract(&argument) {
                Ok(contract) => contract,
                Err(e) => return Some(Err(e.into())),
            };
            if contract.signatures.len() != signatures {
                return None;
            }
            let contract_id = event["contractId"].as_str()?.to_owned();
            *found.lock().ok()? = Some((contract_id, argument));
            Some(Ok(()))
        })
    }
}

/// Owner `index` signs the proposal in `found`, as the dApp does.
fn sign_proposal(
    owners: &Arc<Vec<Owner>>,
    index: usize,
    found: &Found,
) -> impl for<'a> FnMut(&'a mut Fixture, &'a mut ()) -> penelope::BoxFut<'a> + Send + 'static {
    let owners = owners.clone();
    let found = found.clone();
    move |f, _| {
        let owners = owners.clone();
        let found = found.clone();
        Box::pin(async move {
            let owner = &owners[index];
            submit_as(f, owner, &sign_command(owner, &found)?).await
        })
    }
}

/// The `AddSignatures` command of `owner` on the proposal in `found`, with the
/// owner's signature on the transactions that the contract describes.
fn sign_command(owner: &Owner, found: &Found) -> anyhow::Result<Value> {
    let (contract_id, argument) = found
        .lock()
        .map_err(|_| anyhow::anyhow!("the proposal lock is poisoned"))?
        .clone()
        .context("no owner has read the proposal")?;
    let contract = parse_proposal_contract(&argument)?;
    let onboarding = onboarding_transactions(
        &plan_party(&contract.proposal)?,
        topology_format(contract.topology_version)?,
    );
    let signature = sign(&owner.key, &onboarding)?;
    let choice = ProposalChoice::Sign {
        signer: owner.party.clone(),
        public_key: signature.public_key,
        signature: signature.signature,
    };
    Ok(proposal_choice_command(&contract_id, &choice)?)
}

/// Sends an allocate body and keeps the participant's error text.
pub(crate) async fn allocate_on(f: &Fixture, port: u16, body: &Value) -> anyhow::Result<()> {
    let (status, text) = f.post_expect_status(port, ALLOCATE, body).await?;
    anyhow::ensure!(
        status.is_success(),
        "Allocate on {port} returned {status}: {text}"
    );
    Ok(())
}

/// Polls `GET /v2/parties/{party}` on `port` until the participant hosts it.
fn hosted_on(
    port: u16,
    party_id: &str,
) -> impl for<'a> FnMut(&'a mut Fixture, &'a mut ()) -> penelope::BoxProbe<'a> + Send + 'static {
    // As the dApp's encodeURIComponent does. A party id has no other
    // character that needs escaping.
    let path = format!("/v2/parties/{}", party_id.replace(':', "%3A"));
    let party_id = party_id.to_owned();
    move |f, _| {
        let path = path.clone();
        let party_id = party_id.clone();
        Box::pin(async move {
            let answer: Value = f.probe_get_json(port, &path).await?;
            party_hosted_locally(&answer, &party_id).then_some(Ok(()))
        })
    }
}

/// Canton may add usages, so the key needs at least these two.
fn signs_for_the_party(key: &SigningPublicKey) -> bool {
    [SigningKeyUsage::Namespace, SigningKeyUsage::Protocol]
        .iter()
        .all(|usage| key.usage.contains(&(*usage as i32)))
}
