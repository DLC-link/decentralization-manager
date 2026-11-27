//! Hosting approval: P1 and P2 sign a hosting proposal that the owners of a
//! decentralized party built and submitted themselves.
//!
//! The phase plays the owners. It creates three owner keys and three party
//! signing keys, and builds the owners' root delegations, a 2-of-3
//! decentralized namespace and the party's `PartyToParticipant`. The mapping
//! needs 2 of the 3 signing keys and names P1 and P2 as hosts. The owners sign
//! every transaction with one multi-transaction signature, and P3 submits
//! them. No DecMan endpoint takes part in the request.
//!
//! It then checks each mode:
//!
//! * With both nodes off, the proposal stays pending and no node records it.
//! * P1 in manual mode queues it, and an operator approval signs it.
//! * P2 in automatic mode signs it unprompted, which activates the party.
//! * Each node records its decision, P1 lists the party under External
//!   Parties, and P2 then stops hosting it.
//!
//! Two proposals must never get a signature, whatever the mode: one that only
//! a host signed, without the owners, and one the owners signed that gives P1
//! Submission permission.
//!
//! Localnet only: each run leaves a new decentralized party on the network.

use std::{collections::HashSet, time::Duration};

use anyhow::Context;
use canton_proto_rs::com::digitalasset::canton::{
    crypto::v30::{
        Signature, SignatureFormat, SigningAlgorithmSpec, SigningKeyUsage,
        SigningKeysWithThreshold, SigningPublicKey,
    },
    protocol::v30::{
        DecentralizedNamespaceDefinition, MultiTransactionSignatures, NamespaceDelegation,
        PartyToParticipant, SignedTopologyTransaction, TopologyMapping,
        enums::{ParticipantPermission, TopologyChangeOp},
        namespace_delegation,
        party_to_participant::HostingParticipant,
        topology_mapping,
    },
    topology::admin::v30::{
        AddTransactionsRequest, AuthorizeRequest, ForceFlag, GenerateTransactionsRequest,
        authorize_request, generate_transactions_request,
        topology_manager_write_service_client::TopologyManagerWriteServiceClient,
    },
};
use common::api::{
    HostingApprovalConfig, HostingApprovalConfigResponse, HostingApprovalMode, HostingRequest,
    HostingRequestState, HostingRequestsResponse,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::info;

use dec_party_manager::{
    config::NodeConfig,
    utils::get_synchronizer_id,
    workflow::{
        external_party::{add_hosts::read_party_to_participant, steps::party_signing_key},
        onboarding::steps::proposals::create::compute_decentralized_namespace,
        topology::{
            ListedProposal, authorize_with_topology_retry, list_hosting_proposals,
            synchronizer_store_id,
        },
        topology_version::ProposalFormat,
    },
};
use decman_wallet::ExternalKeyPair;

use crate::common::{
    Fixture, TestTarget,
    chaos::{fresh_prefix, poll_for},
    db::hosting_decisions,
    phases::local_party_decentralization::node_config,
};

/// Canton's hash purpose for a signature over several transaction hashes.
const MULTI_TOPOLOGY_TRANSACTION_PURPOSE: i32 = 55;

/// How long a node may take to see, decide or follow a proposal. The node
/// reads every two seconds here (`integration-tests/env.sh`).
const DECIDE_WITHIN: Duration = Duration::from_secs(120);

/// How long the phase watches a proposal that must not be signed.
const WATCH_FOR: Duration = Duration::from_secs(20);

/// The owners and signing keys of the test party, all held by the phase.
struct Owners {
    owners: [ExternalKeyPair; 3],
    signing: [ExternalKeyPair; 3],
}

impl Owners {
    fn generate() -> Self {
        Self {
            owners: std::array::from_fn(|_| ExternalKeyPair::generate()),
            signing: std::array::from_fn(|_| ExternalKeyPair::generate()),
        }
    }

    fn owner_fingerprints(&self) -> Vec<String> {
        self.owners
            .iter()
            .map(ExternalKeyPair::fingerprint)
            .collect()
    }

    fn namespace(&self) -> String {
        compute_decentralized_namespace(&self.owner_fingerprints().into_iter().collect())
    }

    /// The party's signing keys at 2 of 3.
    fn signing_keys(&self) -> SigningKeysWithThreshold {
        SigningKeysWithThreshold {
            keys: self
                .signing
                .iter()
                .map(|key| {
                    with_usage(
                        key,
                        &[SigningKeyUsage::Protocol, SigningKeyUsage::ProofOfOwnership],
                    )
                })
                .collect(),
            threshold: 2,
        }
    }
}

/// An Ed25519 key as Canton lists it, with `usage`.
fn with_usage(key: &ExternalKeyPair, usage: &[SigningKeyUsage]) -> SigningPublicKey {
    let mut public = party_signing_key(&key.public_key_bytes());
    public.usage = usage.iter().map(|usage| *usage as i32).collect();
    public
}

fn signature(key: &ExternalKeyPair, message: &[u8]) -> Signature {
    Signature {
        format: SignatureFormat::Concat as i32,
        signature: key.sign(message).to_vec(),
        signed_by: key.fingerprint(),
        signing_algorithm_spec: SigningAlgorithmSpec::Ed25519 as i32,
        signature_delegation: None,
    }
}

/// The hash a multi-transaction signature covers: Canton's hash builder over
/// the purpose, the number of hashes, and each hash in sorted order with its
/// length.
fn combined_hash(hashes: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let mut sorted = hashes.to_vec();
    sorted.sort();
    let mut hasher = Sha256::new();
    hasher.update(MULTI_TOPOLOGY_TRANSACTION_PURPOSE.to_be_bytes());
    hasher.update(i32::try_from(sorted.len())?.to_be_bytes());
    for hash in &sorted {
        hasher.update(i32::try_from(hash.len())?.to_be_bytes());
        hasher.update(hash);
    }
    Ok([&[0x12, 0x20][..], hasher.finalize().as_slice()].concat())
}

fn p2p(
    party: &str,
    hosts: &[(&str, ParticipantPermission)],
    owners: &Owners,
) -> PartyToParticipant {
    PartyToParticipant {
        party: party.to_string(),
        threshold: 1,
        participants: hosts
            .iter()
            .map(|(uid, permission)| HostingParticipant {
                participant_uid: uid.to_string(),
                permission: *permission as i32,
                onboarding: None,
            })
            .collect(),
        party_signing_keys: Some(owners.signing_keys()),
    }
}

/// One unsigned serial-1 transaction from Canton, and its hash.
struct Generated {
    transaction: Vec<u8>,
    hash: Vec<u8>,
}

/// Ask `config`'s participant to build each mapping at serial 1.
async fn generate(
    config: &NodeConfig,
    mappings: Vec<topology_mapping::Mapping>,
) -> anyhow::Result<Vec<Generated>> {
    let synchronizer_id = get_synchronizer_id(config).await?;
    let mut client = TopologyManagerWriteServiceClient::new(config.admin_channel().await?);
    let generated = client
        .generate_transactions(tonic::Request::new(GenerateTransactionsRequest {
            proposals: mappings
                .into_iter()
                .map(|mapping| generate_transactions_request::Proposal {
                    operation: TopologyChangeOp::AddReplace as i32,
                    serial: 1,
                    mapping: Some(generate_transactions_request::proposal::Mapping::V30(
                        TopologyMapping {
                            mapping: Some(mapping),
                        },
                    )),
                    store: Some(synchronizer_store_id(&synchronizer_id)),
                })
                .collect(),
            base_request: None,
        }))
        .await
        .context("GenerateTransactions failed")?
        .into_inner()
        .generated_transactions;
    Ok(generated
        .into_iter()
        .map(|tx| Generated {
            transaction: tx.serialized_transaction,
            hash: tx.transaction_hash,
        })
        .collect())
}

/// Submit signed transactions through `config`'s participant.
async fn submit(
    config: &NodeConfig,
    transactions: Vec<SignedTopologyTransaction>,
) -> anyhow::Result<()> {
    let synchronizer_id = get_synchronizer_id(config).await?;
    let mut client = TopologyManagerWriteServiceClient::new(config.admin_channel().await?);
    client
        .add_transactions(tonic::Request::new(AddTransactionsRequest {
            transactions,
            force_changes: vec![ForceFlag::AllowUnvalidatedSigningKeys as i32],
            store: Some(synchronizer_store_id(&synchronizer_id)),
            wait_to_become_effective: None,
        }))
        .await
        .context("AddTransactions failed")?;
    Ok(())
}

/// The owners' root delegations, the namespace and the party, signed as the
/// owners sign a whole onboarding: one signature each over every hash. Two
/// owners sign the party, as its namespace needs. The signing keys each sign
/// the party, which proves they hold the keys it names.
async fn submit_the_owners_proposal(
    p3: &NodeConfig,
    owners: &Owners,
    party_id: &str,
    hosts: &[(&str, ParticipantPermission)],
) -> anyhow::Result<()> {
    let mut mappings: Vec<topology_mapping::Mapping> = owners
        .owners
        .iter()
        .map(|owner| {
            topology_mapping::Mapping::NamespaceDelegation(NamespaceDelegation {
                namespace: owner.fingerprint(),
                target_key: Some(with_usage(owner, &[SigningKeyUsage::Namespace])),
                #[allow(deprecated)]
                is_root_delegation: false,
                restriction: Some(namespace_delegation::Restriction::CanSignAllMappings(
                    namespace_delegation::CanSignAllMappings {},
                )),
            })
        })
        .collect();
    mappings.push(topology_mapping::Mapping::DecentralizedNamespaceDefinition(
        DecentralizedNamespaceDefinition {
            decentralized_namespace: owners.namespace(),
            threshold: 2,
            owners: owners.owner_fingerprints(),
        },
    ));
    mappings.push(topology_mapping::Mapping::PartyToParticipant(p2p(
        party_id, hosts, owners,
    )));
    let generated = generate(p3, mappings).await?;
    anyhow::ensure!(
        generated.len() == 5,
        "Canton built {} transactions",
        generated.len()
    );

    let hashes: Vec<Vec<u8>> = generated.iter().map(|tx| tx.hash.clone()).collect();
    let combined = combined_hash(&hashes)?;
    let multi = |signers: &[&ExternalKeyPair]| MultiTransactionSignatures {
        transaction_hashes: hashes.clone(),
        signatures: signers
            .iter()
            .map(|key| signature(key, &combined))
            .collect(),
    };
    let [o1, o2, o3] = &owners.owners;
    let signed = generated
        .iter()
        .enumerate()
        .map(|(index, tx)| {
            let (signers, singles, proposal): (Vec<&ExternalKeyPair>, Vec<Signature>, bool) =
                match index {
                    0..=2 => (vec![&owners.owners[index]], vec![], false),
                    3 => (vec![o1, o2, o3], vec![], false),
                    _ => (
                        vec![o1, o2],
                        owners
                            .signing
                            .iter()
                            .map(|key| signature(key, &tx.hash))
                            .collect(),
                        true,
                    ),
                };
            SignedTopologyTransaction {
                transaction: tx.transaction.clone(),
                signatures: singles,
                proposal,
                multi_transaction_signatures: vec![multi(&signers)],
            }
        })
        .collect();
    submit(p3, signed).await
}

/// A proposal for a new party under the owners' namespace, signed one
/// transaction at a time by `owner_signers` and by every signing key.
async fn submit_a_signed_party(
    p3: &NodeConfig,
    owners: &Owners,
    mapping: PartyToParticipant,
    owner_signers: &[&ExternalKeyPair],
) -> anyhow::Result<()> {
    let generated = generate(
        p3,
        vec![topology_mapping::Mapping::PartyToParticipant(mapping)],
    )
    .await?;
    let tx = generated.first().context("Canton built no transaction")?;
    let signatures = owner_signers
        .iter()
        .copied()
        .chain(owners.signing.iter())
        .map(|key| signature(key, &tx.hash))
        .collect();
    submit(
        p3,
        vec![SignedTopologyTransaction {
            transaction: tx.transaction.clone(),
            signatures,
            proposal: true,
            multi_transaction_signatures: vec![],
        }],
    )
    .await
}

/// A proposal that only P3 signs, as a host it adds. The owners never sign
/// it, so a node must leave it waiting.
async fn submit_a_host_only_party(
    p3: &NodeConfig,
    mapping: PartyToParticipant,
) -> anyhow::Result<()> {
    let synchronizer_id = get_synchronizer_id(p3).await?;
    authorize_with_topology_retry(
        p3,
        AuthorizeRequest {
            r#type: Some(authorize_request::Type::Proposal(
                ProposalFormat::for_synchronizer(&synchronizer_id)
                    .proposal(1, topology_mapping::Mapping::PartyToParticipant(mapping)),
            )),
            must_fully_authorize: false,
            force_changes: vec![ForceFlag::AllowUnvalidatedSigningKeys as i32],
            signed_by: vec![],
            store: Some(synchronizer_store_id(&synchronizer_id)),
            wait_to_become_effective: None,
        },
        "hosting approval phase: host-only proposal",
    )
    .await?;
    Ok(())
}

/// The proposal for `party_id` that P1 lists, once it has reached P1.
async fn listed_on(config: &NodeConfig, party_id: &str) -> anyhow::Result<ListedProposal> {
    let synchronizer_id = get_synchronizer_id(config).await?;
    let me = config.participant_id().to_string();
    poll_for(DECIDE_WITHIN, || async {
        Ok(list_hosting_proposals(config, &synchronizer_id, &me)
            .await?
            .into_iter()
            .find(|proposal| proposal.mapping.party == party_id))
    })
    .await
    .with_context(|| format!("the proposal for {party_id} never reached {me}"))
}

async fn set_mode(
    f: &Fixture,
    port: u16,
    mode: HostingApprovalMode,
    allowed_owners: Vec<String>,
) -> anyhow::Result<()> {
    let _: HostingApprovalConfigResponse = f
        .put_json(
            port,
            "/hosting-approval/config",
            &HostingApprovalConfig {
                mode,
                allowed_owners,
                ..Default::default()
            },
        )
        .await?;
    Ok(())
}

async fn request_for(
    f: &Fixture,
    port: u16,
    party_id: &str,
) -> anyhow::Result<Option<HostingRequest>> {
    let listed: HostingRequestsResponse = f.get_json(port, "/hosting-requests").await?;
    Ok(listed
        .requests
        .into_iter()
        .find(|request| request.party_id == party_id))
}

async fn wait_for_state(
    f: &Fixture,
    port: u16,
    party_id: &str,
    state: HostingRequestState,
) -> anyhow::Result<HostingRequest> {
    poll_for(DECIDE_WITHIN, || async {
        Ok(request_for(f, port, party_id)
            .await?
            .filter(|request| request.state == state))
    })
    .await
    .with_context(|| format!("{party_id} never reached {state:?} on port {port}"))
}

pub async fn run(f: &mut Fixture) -> anyhow::Result<()> {
    if f.target != TestTarget::Localnet {
        info!("Phase: hosting_approval skipped: it leaves a new party on a shared network");
        return Ok(());
    }
    info!("Phase: hosting_approval");
    let outcome = exercise(f).await;
    // Later phases create proposals that name these nodes. Turn the feature
    // off again whether or not the assertions held.
    let reset = async {
        set_mode(f, f.p1.http, HostingApprovalMode::Off, vec![]).await?;
        set_mode(f, f.p2.http, HostingApprovalMode::Off, vec![]).await
    }
    .await;
    outcome?;
    reset
}

async fn exercise(f: &mut Fixture) -> anyhow::Result<()> {
    let p1 = node_config(&f.p1.participant_id, "P1_CANTON_ADMIN", "P1_CANTON_LEDGER")?;
    let p3 = node_config(&f.p3.participant_id, "P3_CANTON_ADMIN", "P3_CANTON_LEDGER")?;
    let owners = Owners::generate();
    let namespace = owners.namespace();
    let party_id = format!("{}::{namespace}", fresh_prefix("hosted"));
    let hosts = [
        (
            f.p1.participant_id.as_str(),
            ParticipantPermission::Confirmation,
        ),
        (
            f.p2.participant_id.as_str(),
            ParticipantPermission::Confirmation,
        ),
    ];

    info!("  GIVEN the owners submit a 2-of-3 party for P1 and P2 through P3");
    submit_the_owners_proposal(&p3, &owners, &party_id, &hosts).await?;
    let listed = listed_on(&p1, &party_id).await?;
    let hash = hex::encode(&listed.transaction_hash);

    info!("  WHEN both nodes are off");
    tokio::time::sleep(WATCH_FOR).await;
    info!("  THEN the proposal stays pending and no node records it");
    anyhow::ensure!(
        read_party_to_participant(&p1, &party_id).await?.is_none(),
        "{party_id} went in force with both nodes off"
    );
    for port in [f.p1.http, f.p2.http] {
        anyhow::ensure!(
            request_for(f, port, &party_id).await?.is_none(),
            "a node in off mode recorded a request"
        );
    }

    info!("  WHEN P1 runs in manual mode");
    set_mode(f, f.p1.http, HostingApprovalMode::Manual, vec![]).await?;
    info!("  THEN P1 queues the request, and an operator approval signs it");
    let queued = wait_for_state(f, f.p1.http, &party_id, HostingRequestState::Queued).await?;
    anyhow::ensure!(queued.transaction_hash == hash, "P1 queued another hash");
    anyhow::ensure!(
        queued.details.owner_signatures.len() == 2,
        "P1 counted {} owner signatures from the multi-transaction signature",
        queued.details.owner_signatures.len()
    );
    let approved: HostingRequest = f
        .post_json(
            f.p1.http,
            &format!("/hosting-requests/{hash}/approve"),
            &json!({}),
        )
        .await?;
    anyhow::ensure!(approved.state == HostingRequestState::Approved);

    info!("  WHEN P2 runs in automatic mode for these owners");
    set_mode(
        f,
        f.p2.http,
        HostingApprovalMode::Automatic,
        owners.owner_fingerprints(),
    )
    .await?;
    info!("  THEN P2 signs unprompted and the party is active on both nodes");
    wait_for_state(f, f.p2.http, &party_id, HostingRequestState::Active).await?;
    wait_for_state(f, f.p1.http, &party_id, HostingRequestState::Active).await?;
    for (participant, decided_by_policy) in [(1u8, false), (2, true)] {
        let decisions = hosting_decisions(&f.db_path(participant), &party_id).await?;
        anyhow::ensure!(
            decisions
                .iter()
                .any(|(decision, decided_by, error)| decision == "approve"
                    && (decided_by == "policy") == decided_by_policy
                    && error.is_none()),
            "participant {participant} recorded no approval: {decisions:?}"
        );
    }

    info!("  AND P1 lists the party under External Parties");
    poll_for(DECIDE_WITHIN, || async {
        let listed: Value = f.get_json(f.p1.http, "/external-parties").await?;
        Ok(listed["parties"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|party| party["party_id"] == party_id.as_str())
            .filter(|party| party["hosting_approval"] == true)
            .map(|_| ()))
    })
    .await
    .context("P1 never listed the approved party")?;

    info!("  AND P2 stops hosting it");
    let preview: Value = f
        .get_json(
            f.p2.http,
            &format!("/external-parties/{party_id}/unhost/preview"),
        )
        .await?;
    anyhow::ensure!(
        preview["blocker"].is_null(),
        "the preview reports a blocker: {preview}"
    );
    let serial = preview["serial"]
        .as_u64()
        .context("preview without serial")?;
    poll_for(DECIDE_WITHIN, || async {
        let (status, body) = f
            .post_expect_status(
                f.p2.http,
                &format!("/external-parties/{party_id}/unhost"),
                &json!({ "base_serial": serial, "splice_cleanup": false }),
            )
            .await?;
        match status.as_u16() {
            200 => Ok(Some(())),
            202 | 409 => Ok(None),
            _ => anyhow::bail!("unhost answered {status}: {body}"),
        }
    })
    .await?;
    let after = read_party_to_participant(&p1, &party_id)
        .await?
        .context("the party left head state")?;
    anyhow::ensure!(
        after
            .mapping
            .participants
            .iter()
            .all(|host| host.participant_uid != f.p2.participant_id),
        "P2 still hosts {party_id}"
    );

    refuses_proposals_without_a_valid_structure(f, &p1, &p3, &owners).await
}

/// With both nodes in automatic mode, a proposal without the owners'
/// signatures and one that gives P1 Submission permission stay unsigned.
async fn refuses_proposals_without_a_valid_structure(
    f: &Fixture,
    p1: &NodeConfig,
    p3: &NodeConfig,
    owners: &Owners,
) -> anyhow::Result<()> {
    let namespace = owners.namespace();
    for port in [f.p1.http, f.p2.http] {
        set_mode(
            f,
            port,
            HostingApprovalMode::Automatic,
            owners.owner_fingerprints(),
        )
        .await?;
    }

    info!("  GIVEN a proposal that only P3 signs, as a host it adds");
    let unsigned = format!("{}::{namespace}", fresh_prefix("host-only"));
    submit_a_host_only_party(
        p3,
        p2p(
            &unsigned,
            &[
                (
                    f.p1.participant_id.as_str(),
                    ParticipantPermission::Confirmation,
                ),
                (
                    f.p2.participant_id.as_str(),
                    ParticipantPermission::Confirmation,
                ),
                (
                    f.p3.participant_id.as_str(),
                    ParticipantPermission::Confirmation,
                ),
            ],
            owners,
        ),
    )
    .await?;
    info!("  AND an owner-signed proposal that gives P1 Submission");
    let submitting = format!("{}::{namespace}", fresh_prefix("submission"));
    let [o1, o2, _] = &owners.owners;
    submit_a_signed_party(
        p3,
        owners,
        p2p(
            &submitting,
            &[
                (
                    f.p1.participant_id.as_str(),
                    ParticipantPermission::Submission,
                ),
                (
                    f.p2.participant_id.as_str(),
                    ParticipantPermission::Confirmation,
                ),
            ],
            owners,
        ),
        &[o1, o2],
    )
    .await?;

    let before: Vec<(String, HashSet<String>)> = vec![
        (unsigned.clone(), signers(&listed_on(p1, &unsigned).await?)),
        (
            submitting.clone(),
            signers(&listed_on(p1, &submitting).await?),
        ),
    ];

    info!("  WHEN both nodes run in automatic mode for a while");
    tokio::time::sleep(WATCH_FOR).await;

    info!("  THEN neither proposal carries a new signature");
    for (party_id, signed_before) in &before {
        let now = signers(&listed_on(p1, party_id).await?);
        anyhow::ensure!(
            now == *signed_before,
            "{party_id} gained signatures: {now:?}, was {signed_before:?}"
        );
    }
    wait_for_state(f, f.p1.http, &unsigned, HostingRequestState::Waiting).await?;
    wait_for_state(f, f.p2.http, &unsigned, HostingRequestState::Waiting).await?;
    wait_for_state(f, f.p1.http, &submitting, HostingRequestState::Invalid).await?;
    wait_for_state(f, f.p2.http, &submitting, HostingRequestState::Invalid).await?;
    Ok(())
}

fn signers(proposal: &ListedProposal) -> HashSet<String> {
    proposal.signed_by.iter().cloned().collect()
}
