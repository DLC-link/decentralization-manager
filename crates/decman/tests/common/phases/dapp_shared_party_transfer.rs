//! A shared party's Canton Coin transfer through the dApp's transaction
//! requests, against real Canton.
//!
//! Two owners create a 2-of-2 shared party, hosted on P1 and P2. Owner 1
//! taps Canton Coin and sends 100 to the shared party, which the party must
//! accept. Then the party sends 10 back to owner 1. Each of the party's two
//! transactions runs through a `SigningRequest` with a `SubmitTransaction`
//! payload, built and read with the `decman-dapp` crate's Rust:
//!
//! 1. One owner's node prepares the transaction as the party alone.
//! 2. That owner signs the hash and creates the request.
//! 3. The other owner reads the request on its own node, and signs.
//! 4. An owner's node runs the transaction with both signatures, and that
//!    owner marks the request executed.
//!
//! The accept runs on the node that did not prepare it. Before the second
//! signature, both the dApp's execute body and the node refuse one signature.
//! The registry is the Splice scan, reached through a validator's scan proxy.

use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use decman_dapp::{
    Application, Error as DappError, NewTransactionProposal, PartyProposal, PreparedTransaction,
    ProposalChoice, ProposedOwner, TransactionProposal, TransactionToPrepare,
    active_proposals_request, allocation_requests, create_transaction_proposal_command,
    execute_transaction_request, onboarding_transactions, parse_transaction_proposal,
    party_hosted_locally, plan_party, prepare_transaction_request, proposal_choice_command,
};
use decman_wallet::{
    ExecuteRequest, Executed, ExternalKeyPair, TransferArgs,
    transfer::{
        ACCEPT_CHOICE, HOLDING_INTERFACE_ID, TRANSFER_CHOICE, TRANSFER_FACTORY_INTERFACE_ID,
        TRANSFER_INSTRUCTION_INTERFACE_ID, accept_choice_argument, transfer_choice_argument,
    },
};
use serde_json::{Value, json};
use tracing::info;
use uuid::Uuid;

use crate::common::{
    Fixture,
    chaos::{fresh_prefix, poll_for, poll_until},
    ledger_api::{P1_JSON_API, P2_JSON_API},
    phases::{
        dapp_party_onboarding::{
            EXECUTE, Owner, PREPARE, PREPARE_PATIENCE, PROPOSAL_DAR, allocate_on,
            allocate_owner_party, connected_synchronizer, probe_format, sign, signature_by,
            submit_as,
        },
        deploy_gov_core::grant_rights,
    },
};

/// The app provider's validator API, which serves the scan proxy.
const VALIDATOR_API: u16 = 3903;
const SCAN_PROXY: &str = "/api/validator/v0/scan-proxy";

const AMULET_RULES_TEMPLATE: &str = "#splice-amulet:Splice.AmuletRules:AmuletRules";
const AMULET: &str = "Amulet";
const TAP_AMOUNT: &str = "1000.0";
/// Each amount, and the same amount as the ledger writes it.
const FUNDING: (&str, &str) = ("100.0", "100.0000000000");
const PAYMENT: (&str, &str) = ("10.0", "10.0000000000");

/// How long the owners have to sign and run each transaction.
const LIFETIME: Duration = Duration::from_secs(60 * 60);
const WAIT: Duration = Duration::from_secs(60);

/// The shared party, the creation proposal that defines it, and the
/// registry's instrument admin.
struct Shared {
    party: String,
    proposal: PartyProposal,
    synchronizer_id: String,
    dso: String,
}

pub async fn run(f: &mut Fixture) -> anyhow::Result<()> {
    info!("Phase: dapp_shared_party_transfer");
    let f = &*f;
    let synchronizer_id = connected_synchronizer(f, P1_JSON_API).await?;
    let keys = [ExternalKeyPair::generate(), ExternalKeyPair::generate()];
    let format = probe_format(f, &synchronizer_id, &keys[0]).await?;

    let dar_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../releases/external")
        .join(PROPOSAL_DAR);
    let dar = tokio::fs::read(&dar_path)
        .await
        .with_context(|| format!("reading {}", dar_path.display()))?;
    for port in [P1_JSON_API, P2_JSON_API] {
        f.upload_dar(port, dar.clone()).await?;
    }

    let homes = [
        (P1_JSON_API, f.p1.participant_id.clone()),
        (P2_JSON_API, f.p2.participant_id.clone()),
    ];
    let mut owners = Vec::new();
    for (n, (key, (port, participant))) in keys.into_iter().zip(homes).enumerate() {
        let hint = format!("dapp-payer-{}", n + 1);
        let party = allocate_owner_party(f, port, &synchronizer_id, &hint, &key).await?;
        wait_hosted(f, port, &party).await?;
        grant_rights(f, port, &party, &format!("the participant on {port}")).await?;
        owners.push(Owner {
            key,
            party,
            participant,
            port,
        });
    }
    let [one, two] =
        <[Owner; 2]>::try_from(owners).map_err(|_| anyhow::anyhow!("expected two owners"))?;

    let proposal = PartyProposal {
        party_hint: fresh_prefix("dapp-treasury"),
        owners: [&one, &two]
            .iter()
            .map(|owner| ProposedOwner {
                party_id: owner.party.clone(),
                public_key: hex::encode(owner.key.public_key_bytes()),
                participant: owner.participant.clone(),
            })
            .collect(),
        signing_threshold: 2,
        namespace_threshold: 2,
        confirmation_threshold: 1,
        covalidators: vec![],
    };
    let plan = plan_party(&proposal)?;
    let onboarding = onboarding_transactions(&plan, format);
    let signatures = [&one, &two]
        .iter()
        .map(|owner| sign(&owner.key, &onboarding))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let allocate = allocation_requests(&plan, &onboarding, &synchronizer_id, &signatures)?.allocate;
    let (on_p1, on_p2) = tokio::join!(
        allocate_on(f, P1_JSON_API, &allocate),
        allocate_on(f, P2_JSON_API, &allocate),
    );
    on_p1?;
    on_p2?;
    for owner in [&one, &two] {
        wait_hosted(f, owner.port, &plan.party_id).await?;
        let name = format!("the participant on {}", owner.port);
        grant_rights(f, owner.port, &plan.party_id, &name).await?;
    }
    let dso: Value = f.get_json(VALIDATOR_API, &scan("/dso-party-id")).await?;
    let shared = Shared {
        party: plan.party_id.clone(),
        proposal,
        synchronizer_id,
        dso: dso["dso_party_id"]
            .as_str()
            .context("no DSO party id")?
            .to_owned(),
    };
    info!("Shared party {} on P1 and P2", shared.party);

    let (one, two) = (&one, &two);
    tap(f, one, &shared).await?;

    // Owner 1 offers 100 CC. The shared party accepts: owner 1 proposes on
    // P1, and owner 2 signs and runs it on P2.
    let (command, disclosed) =
        transfer(f, one, &one.party, &shared.party, FUNDING.0, &shared).await?;
    run_as(f, one, &command, &disclosed).await?;
    let offer = wait_instruction(f, one.port, &shared.party, FUNDING.1).await?;
    let (command, disclosed) = accept(f, &offer, &shared).await?;
    let update_id = shared_transaction(
        f,
        &shared,
        [one, two, two],
        &command,
        disclosed,
        "Accept 100 CC",
    )
    .await?;
    info!(
        "The shared party accepted {} CC in update {update_id}",
        FUNDING.0
    );
    let held = holdings_of(f, two.port, &shared.party).await?;
    anyhow::ensure!(
        held.iter().any(|h| h.amount == FUNDING.1 && !h.locked),
        "The shared party does not hold the CC it accepted: {held:?}"
    );

    // The shared party offers 10 CC to owner 1: owner 2 proposes on P2, and
    // owner 1 signs and runs it on P1. Owner 1 accepts with its own key.
    let (command, disclosed) =
        transfer(f, two, &shared.party, &one.party, PAYMENT.0, &shared).await?;
    let update_id = shared_transaction(
        f,
        &shared,
        [two, one, one],
        &command,
        disclosed,
        "Pay 10 CC",
    )
    .await?;
    info!(
        "The shared party sent {} CC in update {update_id}",
        PAYMENT.0
    );
    let offer = wait_instruction(f, one.port, &one.party, PAYMENT.1).await?;
    let (command, disclosed) = accept(f, &offer, &shared).await?;
    run_as(f, one, &command, &disclosed).await?;
    poll_until(WAIT, || async move {
        let held = holdings_of(f, one.port, &one.party).await?;
        Ok(held.iter().any(|h| h.amount == PAYMENT.1 && !h.locked))
    })
    .await
    .context("owner 1 never received the CC from the shared party")?;
    info!("Owner 1 received {} CC from the shared party", PAYMENT.0);
    Ok(())
}

/// The scan proxy path of a scan or registry path.
fn scan(path: &str) -> String {
    format!("{SCAN_PROXY}{path}")
}

async fn wait_hosted(f: &Fixture, port: u16, party: &str) -> anyhow::Result<()> {
    let path = format!("/v2/parties/{}", party.replace(':', "%3A"));
    let path = &path;
    poll_until(WAIT, || async move {
        let answer: Value = f.get_json(port, path).await?;
        Ok(party_hosted_locally(&answer, party))
    })
    .await
    .with_context(|| format!("the participant on {port} never hosted {party}"))
}

/// Taps Canton Coin for `owner`, which a localnet's DevNet rules allow.
async fn tap(f: &Fixture, owner: &Owner, shared: &Shared) -> anyhow::Result<()> {
    let rules: Value = f.get_json(VALIDATOR_API, &scan("/amulet-rules")).await?;
    let rules = &rules["amulet_rules"]["contract"];
    let rounds: Value = f
        .get_json(VALIDATOR_API, &scan("/open-and-issuing-mining-rounds"))
        .await?;
    let now = Utc::now();
    let round = rounds["open_mining_rounds"]
        .as_array()
        .context("no open mining rounds")?
        .iter()
        .map(|r| &r["contract"])
        .filter_map(|c| {
            let opens = DateTime::parse_from_rfc3339(c["payload"]["opensAt"].as_str()?).ok()?;
            (opens <= now).then_some((opens, c))
        })
        .max_by_key(|(opens, _)| *opens)
        .map(|(_, c)| c)
        .context("no open mining round has opened yet")?;
    let command = json!({ "ExerciseCommand": {
        "templateId": AMULET_RULES_TEMPLATE,
        "contractId": rules["contract_id"],
        "choice": "AmuletRules_DevNet_Tap",
        "choiceArgument": {
            "receiver": owner.party,
            "amount": TAP_AMOUNT,
            "openRound": round["contract_id"],
        },
    }});
    let disclose = |c: &Value| {
        json!({
            "templateId": c["template_id"],
            "contractId": c["contract_id"],
            "createdEventBlob": c["created_event_blob"],
            "synchronizerId": shared.synchronizer_id,
        })
    };
    run_as(f, owner, &command, &[disclose(rules), disclose(round)]).await?;
    info!("Owner {} tapped {TAP_AMOUNT} CC", owner.party);
    Ok(())
}

/// The `TransferFactory_Transfer` command from `sender`, and its disclosed
/// contracts. The registry must offer the transfer, since no receiver has a
/// preapproval.
async fn transfer(
    f: &Fixture,
    reader: &Owner,
    sender: &str,
    receiver: &str,
    amount: &str,
    shared: &Shared,
) -> anyhow::Result<(Value, Vec<Value>)> {
    let mut args = TransferArgs::new(sender, receiver, amount, &shared.dso, AMULET, LIFETIME);
    args.input_holding_cids = holdings_of(f, reader.port, sender)
        .await?
        .into_iter()
        .filter(|h| !h.locked)
        .map(|h| h.contract_id)
        .collect();
    let factory: Value = f
        .post_json(
            VALIDATOR_API,
            &scan("/registry/transfer-instruction/v1/transfer-factory"),
            &json!({
                "choiceArguments": transfer_choice_argument(&args, &Value::Null),
                "excludeDebugFields": true,
            }),
        )
        .await?;
    anyhow::ensure!(
        factory["transferKind"] == "offer",
        "The registry answered a {} transfer, not an offer",
        factory["transferKind"]
    );
    let context = &factory["choiceContext"];
    let command = json!({ "ExerciseCommand": {
        "templateId": TRANSFER_FACTORY_INTERFACE_ID,
        "contractId": factory["factoryId"],
        "choice": TRANSFER_CHOICE,
        "choiceArgument": transfer_choice_argument(&args, &context["choiceContextData"]),
    }});
    Ok((command, disclosed(context, &shared.synchronizer_id)?))
}

/// The `TransferInstruction_Accept` command for `instruction`, and its
/// disclosed contracts.
async fn accept(
    f: &Fixture,
    instruction: &str,
    shared: &Shared,
) -> anyhow::Result<(Value, Vec<Value>)> {
    let path = format!("/registry/transfer-instruction/v1/{instruction}/choice-contexts/accept");
    let context: Value = f
        .post_json(
            VALIDATOR_API,
            &scan(&path),
            &json!({ "excludeDebugFields": true }),
        )
        .await?;
    let command = json!({ "ExerciseCommand": {
        "templateId": TRANSFER_INSTRUCTION_INTERFACE_ID,
        "contractId": instruction,
        "choice": ACCEPT_CHOICE,
        "choiceArgument": accept_choice_argument(&context["choiceContextData"]),
    }});
    Ok((command, disclosed(&context, &shared.synchronizer_id)?))
}

/// The registry's disclosed contracts, in the prepare's shape.
fn disclosed(context: &Value, synchronizer_id: &str) -> anyhow::Result<Vec<Value>> {
    let contracts = context["disclosedContracts"]
        .as_array()
        .context("the registry's context has no disclosed contracts")?;
    Ok(contracts
        .iter()
        .map(|c| {
            let synchronizer = c["synchronizerId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(synchronizer_id);
            json!({
                "templateId": c["templateId"],
                "contractId": c["contractId"],
                "createdEventBlob": c["createdEventBlob"],
                "synchronizerId": synchronizer,
            })
        })
        .collect())
}

/// Runs `command` as the shared party through a `SigningRequest`. `owners`
/// are the proposer, who prepares on its node and signs first, the other
/// signer, and the owner who runs the transaction on its node. Returns the
/// update id.
async fn shared_transaction(
    f: &Fixture,
    shared: &Shared,
    [proposer, signer, executor]: [&Owner; 3],
    command: &Value,
    disclosed: Vec<Value>,
    description: &str,
) -> anyhow::Result<String> {
    let max_record_time = Utc::now() + TimeDelta::from_std(LIFETIME)?;
    let request = prepare_transaction_request(&TransactionToPrepare {
        party_id: shared.party.clone(),
        command_id: format!("decman-dapp-{}", Uuid::new_v4()),
        commands: vec![command.clone()],
        disclosed_contracts: disclosed,
        max_record_time: max_record_time.to_rfc3339_opts(SecondsFormat::Micros, true),
    })?;
    let request = &request;
    let answer: Value = poll_for(PREPARE_PATIENCE, || async move {
        let (status, text) = f
            .post_expect_status(proposer.port, PREPARE, request)
            .await?;
        if status.is_success() {
            return Ok(Some(serde_json::from_str::<Value>(&text)?));
        }
        info!(
            "Prepare as {} on {} returned {status}: {text}",
            shared.party, proposer.port
        );
        Ok(None)
    })
    .await
    .context("the proposer's node never prepared the transaction")?;
    let field = |name: &str| {
        answer[name]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("the prepare answer has no {name}"))
    };
    let prepared = PreparedTransaction {
        prepared_transaction: field("preparedTransaction")?,
        prepared_transaction_hash: field("preparedTransactionHash")?,
        hashing_scheme_version: field("hashingSchemeVersion")?,
    };
    let hash = base64_decode(&prepared.prepared_transaction_hash)?;
    let create = create_transaction_proposal_command(&NewTransactionProposal {
        party: shared.proposal.clone(),
        requester: proposer.party.clone(),
        prepared,
        signature: hex::encode(proposer.key.sign(&hash)),
        description: Some(description.to_owned()),
        application: Some(Application {
            name: "DecMan integration test".to_owned(),
            url: None,
        }),
    })?;
    let request_id = create["CreateCommand"]["createArguments"]["requestId"].clone();
    submit_as(f, proposer, &create).await?;

    let (contract_id, argument, read) = wait_request(f, signer, shared, &request_id, 1).await?;
    anyhow::ensure!(
        read.signatures.len() == 1 && read.description.as_deref() == Some(description),
        "The other owner read another request: {read:?}"
    );
    refuse_one_signature(f, signer, proposer, shared, &argument, &hash).await?;
    // The other owner signs the hash that it read on its own node, as an
    // independent owner does.
    let read_hash = hex::decode(&read.hash).context("the request's hash is not hex")?;
    anyhow::ensure!(
        read_hash == hash,
        "The other owner read hash {read} but the proposer's node prepared {prepared}",
        read = read.hash,
        prepared = hex::encode(&hash),
    );
    let choice = ProposalChoice::Sign {
        signer: signer.party.clone(),
        public_key: hex::encode(signer.key.public_key_bytes()),
        signature: hex::encode(signer.key.sign(&read_hash)),
    };
    submit_as(f, signer, &proposal_choice_command(&contract_id, &choice)?).await?;

    let (contract_id, argument, read) = wait_request(f, executor, shared, &request_id, 2).await?;
    anyhow::ensure!(
        read.completed_by.as_deref() == Some(signer.party.as_str()),
        "The request names {:?} as the owner who completed it",
        read.completed_by
    );
    let body =
        execute_transaction_request(&argument, &shared.proposal, &Uuid::new_v4().to_string())?;
    let executed: Executed = f.post_json(executor.port, EXECUTE, &body).await?;
    let choice = ProposalChoice::MarkExecuted {
        actor: executor.party.clone(),
        update_id: executed.update_id.clone(),
    };
    submit_as(
        f,
        executor,
        &proposal_choice_command(&contract_id, &choice)?,
    )
    .await?;
    poll_until(WAIT, || async move {
        Ok(requests_of(f, executor, shared).await?.is_empty())
    })
    .await
    .context("MarkExecuted did not archive the request")?;
    Ok(executed.update_id)
}

/// Before the threshold is met, the dApp builds no execute body, and
/// `owner`'s node refuses the transaction with the proposer's signature
/// alone.
async fn refuse_one_signature(
    f: &Fixture,
    owner: &Owner,
    proposer: &Owner,
    shared: &Shared,
    argument: &Value,
    hash: &[u8],
) -> anyhow::Result<()> {
    let refused = execute_transaction_request(argument, &shared.proposal, "early");
    anyhow::ensure!(
        matches!(
            refused,
            Err(DappError::SigningThresholdNotMet { have: 1, need: 2 })
        ),
        "The dApp built an execute body with one signature: {refused:?}"
    );
    let payload = &argument["payload"]["value"];
    let text = |name: &str| {
        payload[name]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("the request has no {name}"))
    };
    let request = ExecuteRequest {
        user_id: String::new(),
        submission_id: Uuid::new_v4().to_string(),
        prepared_transaction: text("preparedTransaction")?,
        hashing_scheme_version: text("hashingSchemeVersion")?,
        deduplication_period: json!({ "Empty": {} }),
        party_signatures: json!({ "signatures": [{
            "party": shared.party,
            "signatures": [signature_by(&proposer.key, hash)],
        }] }),
    };
    let (status, text) = f.post_expect_status(owner.port, EXECUTE, &request).await?;
    anyhow::ensure!(
        !status.is_success() && text.contains("expected at least 2"),
        "The node answered {status} to one signature of two: {text}"
    );
    Ok(())
}

/// The transaction requests of `shared` that `owner` sees on its node, each
/// with its contract id, its arguments and the dApp's reading of it.
async fn requests_of(
    f: &Fixture,
    owner: &Owner,
    shared: &Shared,
) -> anyhow::Result<Vec<(String, Value, TransactionProposal)>> {
    let offset = f.ledger_end(owner.port).await?;
    let answer = f
        .active_contracts_answer(owner.port, &active_proposals_request(&owner.party, offset))
        .await?;
    answer
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.pointer("/contractEntry/JsActiveContract/createdEvent"))
        .filter(|event| event["createArgument"]["payload"]["tag"] == "SubmitTransaction")
        .filter(|event| event["createArgument"]["partyId"] == shared.party.as_str())
        .map(|event| {
            let argument = event["createArgument"].clone();
            let read = parse_transaction_proposal(&argument, &shared.proposal)?;
            let contract_id = event["contractId"]
                .as_str()
                .context("a request has no contract id")?
                .to_owned();
            Ok((contract_id, argument, read))
        })
        .collect()
}

/// Waits until `owner` sees the request with `request_id` and `signatures`
/// signatures.
async fn wait_request(
    f: &Fixture,
    owner: &Owner,
    shared: &Shared,
    request_id: &Value,
    signatures: usize,
) -> anyhow::Result<(String, Value, TransactionProposal)> {
    poll_for(WAIT, || async move {
        let found = requests_of(f, owner, shared)
            .await?
            .into_iter()
            .find(|(_, _, read)| {
                *request_id == read.request_id.as_str() && read.signatures.len() == signatures
            });
        Ok(found)
    })
    .await
    .with_context(|| {
        format!(
            "owner {} never saw request {request_id} with {signatures} signatures",
            owner.party
        )
    })
}

/// Runs one command as `owner`'s own party, with disclosed contracts.
async fn run_as(
    f: &Fixture,
    owner: &Owner,
    command: &Value,
    disclosed: &[Value],
) -> anyhow::Result<Executed> {
    let request = json!({
        "userId": "",
        "commandId": format!("dapp-transfer-{}", Uuid::new_v4()),
        "commands": [command],
        "actAs": [owner.party],
        "readAs": [],
        "disclosedContracts": disclosed,
        "synchronizerId": "",
        "packageIdSelectionPreference": [],
        "verboseHashing": false,
    });
    let answer: Value = f.post_json(owner.port, PREPARE, &request).await?;
    let hash = base64_decode(
        answer["preparedTransactionHash"]
            .as_str()
            .context("no hash")?,
    )?;
    let request = ExecuteRequest {
        user_id: String::new(),
        submission_id: Uuid::new_v4().to_string(),
        prepared_transaction: answer["preparedTransaction"]
            .as_str()
            .context("no prepared transaction")?
            .to_owned(),
        hashing_scheme_version: answer["hashingSchemeVersion"]
            .as_str()
            .context("no hashing scheme")?
            .to_owned(),
        deduplication_period: json!({ "Empty": {} }),
        party_signatures: json!({
            "signatures": [{ "party": owner.party, "signatures": [signature_by(&owner.key, &hash)] }],
        }),
    };
    f.post_json(owner.port, EXECUTE, &request).await
}

/// One Token Standard holding, as its interface view describes it.
#[derive(Debug)]
struct Held {
    contract_id: String,
    amount: String,
    locked: bool,
}

/// The Canton Coin holdings that `party` owns, read on `port`.
async fn holdings_of(f: &Fixture, port: u16, party: &str) -> anyhow::Result<Vec<Held>> {
    let views = interface_views(f, port, party, HOLDING_INTERFACE_ID).await?;
    Ok(views
        .into_iter()
        .filter(|(_, view)| view["owner"] == party && view["instrumentId"]["id"] == AMULET)
        .map(|(contract_id, view)| Held {
            contract_id,
            amount: view["amount"].as_str().unwrap_or_default().to_owned(),
            locked: !view["lock"].is_null(),
        })
        .collect())
}

/// Waits until `receiver` sees, on `port`, an offer of `amount` as the
/// ledger writes it, and returns the transfer instruction's contract id.
async fn wait_instruction(
    f: &Fixture,
    port: u16,
    receiver: &str,
    amount: &str,
) -> anyhow::Result<String> {
    poll_for(WAIT, || async move {
        let views = interface_views(f, port, receiver, TRANSFER_INSTRUCTION_INTERFACE_ID).await?;
        Ok(views.into_iter().find_map(|(contract_id, view)| {
            let transfer = &view["transfer"];
            (transfer["receiver"] == receiver && transfer["amount"] == amount)
                .then_some(contract_id)
        }))
    })
    .await
    .with_context(|| format!("{receiver} never saw an offer of {amount} CC"))
}

/// The contracts that `party` sees through `interface`, with their views.
async fn interface_views(
    f: &Fixture,
    port: u16,
    party: &str,
    interface: &str,
) -> anyhow::Result<Vec<(String, Value)>> {
    let offset = f.ledger_end(port).await?;
    let filter = json!({ "cumulative": [{ "identifierFilter": { "InterfaceFilter": { "value": {
        "interfaceId": interface,
        "includeInterfaceView": true,
        "includeCreatedEventBlob": false,
    } } } }] });
    let answer = f
        .active_contracts_answer(
            port,
            &json!({
                "activeAtOffset": offset,
                "eventFormat": { "filtersByParty": { party: filter }, "verbose": false },
            }),
        )
        .await?;
    Ok(answer
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.pointer("/contractEntry/JsActiveContract/createdEvent"))
        .filter_map(|event| {
            let contract_id = event["contractId"].as_str()?.to_owned();
            let view = event["interfaceViews"][0]["viewValue"].clone();
            (!view.is_null()).then_some((contract_id, view))
        })
        .collect())
}

fn base64_decode(text: &str) -> anyhow::Result<Vec<u8>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    Ok(STANDARD.decode(text)?)
}
