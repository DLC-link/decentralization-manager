//! Browser-side Rust for the DecMan dApp.
//!
//! The dApp's TypeScript makes every network call and talks to the owners'
//! wallets. This crate computes what must match the server and Canton: the
//! party id that a set of owners derives, the topology transactions that
//! create the party, the hash every owner signs, the signature checks, the
//! JSON Ledger API bodies, and the signing request contract's commands and
//! checks. It does no I/O, so the native tests run the same code as the
//! browser.
//!
//! The functions marked `#[wasm_bindgen]` are the JavaScript surface. They
//! take and return strings, and they turn errors into JavaScript exceptions.

mod coordination;
mod error;
mod onboarding;
mod party;
mod signature;
mod transaction;

use serde::de::DeserializeOwned;
use serde_json::Value;
use wasm_bindgen::prelude::*;

pub use coordination::{
    NewProposal, PROPOSAL_TEMPLATE_ID, ProposalChoice, ProposalContract, ProposalSignature,
    active_proposals_request, create_proposal_command, parse_proposal_contract,
    proposal_choice_command,
};
pub use error::Error;
pub use onboarding::{
    AllocateRefusal, AllocationRequests, Onboarding, OnboardingTransaction, OwnerSignature,
    allocate_refusal, allocation_requests, check_owner_signatures, generate_topology_request,
    onboarding_transactions, party_hosted_locally, topology_format, topology_format_of_generated,
};
pub use party::{
    MAX_OWNERS, PartyPlan, PartyProposal, PlannedOwner, ProposedOwner, is_party_id, plan_party,
};
pub use signature::{parse_public_key, verify_signature};
pub use transaction::{
    Application, HASHING_SCHEME_V3, NewTransactionProposal, PreparedSummary, PreparedTransaction,
    TransactionProposal, TransactionToPrepare, create_transaction_proposal_command,
    execute_transaction_request, parse_transaction_proposal, prepare_transaction_request,
    read_prepared_transaction,
};

fn parse<T: DeserializeOwned>(json: &str) -> Result<T, Error> {
    Ok(serde_json::from_str(json)?)
}

/// Checks a party proposal and returns its plan, both as JSON.
///
/// # Errors
///
/// Throws when the JSON does not parse or the proposal fails a check.
#[wasm_bindgen(js_name = planParty)]
pub fn plan_party_js(proposal_json: &str) -> Result<String, JsError> {
    let plan = plan_party(&parse(proposal_json)?)?;
    Ok(serde_json::to_string(&plan)?)
}

/// The onboarding transactions and the hash every owner signs, as JSON.
///
/// # Errors
///
/// Throws when the proposal fails a check or the topology version is not
/// one that the dApp supports.
#[wasm_bindgen(js_name = onboardingTransactions)]
pub fn onboarding_transactions_js(
    proposal_json: &str,
    topology_version: u32,
) -> Result<String, JsError> {
    let plan = plan_party(&parse(proposal_json)?)?;
    let onboarding = onboarding_transactions(&plan, topology_format(topology_version)?);
    Ok(serde_json::to_string(&onboarding)?)
}

/// The two `AllocateExternalParty` bodies, as JSON. Throws unless every owner
/// signed the combined hash.
///
/// # Errors
///
/// Throws when the JSON does not parse, the proposal fails a check, or an
/// owner's signature is missing or does not verify.
#[wasm_bindgen(js_name = allocationRequests)]
pub fn allocation_requests_js(
    proposal_json: &str,
    topology_version: u32,
    synchronizer_id: &str,
    signatures_json: &str,
) -> Result<String, JsError> {
    let plan = plan_party(&parse(proposal_json)?)?;
    let onboarding = onboarding_transactions(&plan, topology_format(topology_version)?);
    let signatures: Vec<OwnerSignature> = parse(signatures_json)?;
    let requests = allocation_requests(&plan, &onboarding, synchronizer_id, &signatures)?;
    Ok(serde_json::to_string(&requests)?)
}

/// The generate-topology body that probes a participant's topology format.
///
/// # Errors
///
/// Throws when the public key is not a valid Ed25519 key.
#[wasm_bindgen(js_name = generateTopologyRequest)]
pub fn generate_topology_request_js(
    synchronizer_id: &str,
    public_key_hex: &str,
) -> Result<String, JsError> {
    let request = generate_topology_request(synchronizer_id, public_key_hex)?;
    Ok(serde_json::to_string(&request)?)
}

/// The topology format (30 or 31) of a generate-topology answer.
///
/// # Errors
///
/// Throws when the answer does not parse or holds no topology transaction
/// of one supported format.
#[wasm_bindgen(js_name = topologyVersionOfGenerated)]
pub fn topology_version_of_generated_js(response_json: &str) -> Result<u32, JsError> {
    let format = topology_format_of_generated(&parse(response_json)?)?;
    Ok(format.proto_version().unsigned_abs())
}

/// Why a participant refused an allocate body for `party_id`:
/// `"partyExists"`, `"namespaceConflict"`, `"notPermitted"` or `"other"`.
///
/// # Errors
///
/// Throws when the answer is not JSON.
#[wasm_bindgen(js_name = allocateRefusal)]
pub fn allocate_refusal_js(answer_json: &str, party_id: &str) -> Result<String, JsError> {
    let refusal = allocate_refusal(&parse(answer_json)?, party_id);
    Ok(serde_json::to_value(refusal)?
        .as_str()
        .unwrap_or("other")
        .to_owned())
}

/// Whether a get-party answer says the participant hosts `party_id`.
///
/// # Errors
///
/// Throws when the answer is not JSON.
#[wasm_bindgen(js_name = partyHostedLocally)]
pub fn party_hosted_locally_js(response_json: &str, party_id: &str) -> Result<bool, JsError> {
    Ok(party_hosted_locally(&parse(response_json)?, party_id))
}

/// Whether `party_id` has the shape of a Canton party id, as the party plan
/// checks each owner's party.
#[wasm_bindgen(js_name = isPartyId)]
pub fn is_party_id_js(party_id: &str) -> bool {
    is_party_id(party_id)
}

/// The command that creates a proposal contract, as JSON. Throws unless the
/// initiator is an owner whose signature verifies.
///
/// # Errors
///
/// Throws when the JSON does not parse, the proposal fails a check, the
/// initiator is not an owner, or the initiator's signature does not verify.
#[wasm_bindgen(js_name = createProposalCommand)]
pub fn create_proposal_command_js(new_proposal_json: &str) -> Result<String, JsError> {
    let command = create_proposal_command(&parse(new_proposal_json)?)?;
    Ok(serde_json::to_string(&command)?)
}

/// The command that exercises a choice on a proposal contract, as JSON.
///
/// # Errors
///
/// Throws when the JSON does not parse, the contract id is empty, or the
/// choice's key or signature is malformed.
#[wasm_bindgen(js_name = proposalChoiceCommand)]
pub fn proposal_choice_command_js(contract_id: &str, choice_json: &str) -> Result<String, JsError> {
    let command = proposal_choice_command(contract_id, &parse(choice_json)?)?;
    Ok(serde_json::to_string(&command)?)
}

/// The active-contracts body that lists the proposals `party` sees at
/// `offset`, as JSON.
///
/// # Errors
///
/// Throws only when the body does not serialize, which does not happen.
#[wasm_bindgen(js_name = activeProposalsRequest)]
pub fn active_proposals_request_js(party: &str, offset: i64) -> Result<String, JsError> {
    let request = active_proposals_request(party, offset);
    Ok(serde_json::to_string(&request)?)
}

/// A proposal contract read from its created event's arguments, as JSON.
/// Throws unless its payload is the transactions that its parameters build.
///
/// # Errors
///
/// Throws when the arguments are not JSON, or the contract is not one that
/// the dApp builds.
#[wasm_bindgen(js_name = parseProposalContract)]
pub fn parse_proposal_contract_js(create_argument_json: &str) -> Result<String, JsError> {
    let contract = parse_proposal_contract(&parse::<Value>(create_argument_json)?)?;
    Ok(serde_json::to_string(&contract)?)
}

/// What a prepared transaction's bytes say: its acting parties, its
/// synchronizer and its time bounds, as JSON.
///
/// # Errors
///
/// Throws when the bytes are not base64 or not a prepared transaction with
/// metadata.
#[wasm_bindgen(js_name = readPreparedTransaction)]
pub fn read_prepared_transaction_js(prepared_base64: &str) -> Result<String, JsError> {
    let summary = read_prepared_transaction(prepared_base64)?;
    Ok(serde_json::to_string(&summary)?)
}

/// The prepare body that runs commands as a shared party alone, as JSON.
///
/// # Errors
///
/// Throws when the JSON does not parse, or the party, the command id, the
/// max record time or the commands are missing.
#[wasm_bindgen(js_name = prepareTransactionRequest)]
pub fn prepare_transaction_request_js(prepare_json: &str) -> Result<String, JsError> {
    let request = prepare_transaction_request(&parse(prepare_json)?)?;
    Ok(serde_json::to_string(&request)?)
}

/// The command that creates a transaction request, as JSON. Throws unless
/// the transaction acts as the party alone and the requester's signature on
/// its hash verifies.
///
/// # Errors
///
/// Throws when the JSON does not parse, the party fails its checks, the
/// transaction does not act as the party alone, or the signature does not
/// verify.
#[wasm_bindgen(js_name = createTransactionProposalCommand)]
pub fn create_transaction_proposal_command_js(new_json: &str) -> Result<String, JsError> {
    let command = create_transaction_proposal_command(&parse(new_json)?)?;
    Ok(serde_json::to_string(&command)?)
}

/// A transaction request read from its created event's arguments, for the
/// party that `party_json` creates, as JSON.
///
/// # Errors
///
/// Throws when the JSON does not parse, or the request does not match the
/// party or its own transaction.
#[wasm_bindgen(js_name = parseTransactionProposal)]
pub fn parse_transaction_proposal_js(
    create_argument_json: &str,
    party_json: &str,
) -> Result<String, JsError> {
    let proposal =
        parse_transaction_proposal(&parse::<Value>(create_argument_json)?, &parse(party_json)?)?;
    Ok(serde_json::to_string(&proposal)?)
}

/// The executeAndWait body for a transaction request, as JSON. Throws unless
/// enough owner signatures verify.
///
/// # Errors
///
/// Throws when the JSON does not parse, the request fails its checks, the
/// submission id is empty, or too few owner signatures verify.
#[wasm_bindgen(js_name = executeTransactionRequest)]
pub fn execute_transaction_request_js(
    create_argument_json: &str,
    party_json: &str,
    submission_id: &str,
) -> Result<String, JsError> {
    let request = execute_transaction_request(
        &parse::<Value>(create_argument_json)?,
        &parse(party_json)?,
        submission_id,
    )?;
    Ok(serde_json::to_string(&request)?)
}

/// The Canton namespace of a hex-encoded raw Ed25519 public key.
///
/// # Errors
///
/// Throws when the key is not a valid Ed25519 public key.
#[wasm_bindgen(js_name = publicKeyNamespace)]
pub fn public_key_namespace_js(public_key_hex: &str) -> Result<String, JsError> {
    let key = parse_public_key(public_key_hex)?;
    Ok(common::fingerprint::fingerprint_from_public_key(key.as_bytes()).to_string())
}

/// Whether `signature_hex` is a valid Ed25519 signature of `digest_hex`.
///
/// # Errors
///
/// Throws when the key, the digest or the signature is malformed.
#[wasm_bindgen(js_name = verifySignature)]
pub fn verify_signature_js(
    public_key_hex: &str,
    digest_hex: &str,
    signature_hex: &str,
) -> Result<bool, JsError> {
    Ok(verify_signature(public_key_hex, digest_hex, signature_hex)?)
}

#[cfg(test)]
mod tests {
    //! The frontend's `checks.ts` declares these JSON shapes by hand. These
    //! tests use its field names, so a rename in Rust fails here instead of
    //! in the browser.

    use base64::{Engine, engine::general_purpose::STANDARD};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::{Value, json};

    use super::*;

    fn public_key(seed: u8) -> String {
        hex::encode(
            SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .as_bytes(),
        )
    }

    fn proposal_json() -> String {
        json!({
            "partyHint": "treasury",
            "owners": [
                { "partyId": "alice::1220a1", "publicKey": public_key(1), "participant": "participant-1::1220a1" },
                { "partyId": "bob::1220b2", "publicKey": public_key(2), "participant": "participant-2::1220b2" },
            ],
            "signingThreshold": 2,
            "namespaceThreshold": 1,
            "confirmationThreshold": 3,
            "covalidators": ["participant-3::1220c3"],
        })
        .to_string()
    }

    fn parsed(json: Result<String, JsError>) -> Value {
        let json = json.expect("the call succeeds");
        serde_json::from_str(&json).expect("the call returns JSON")
    }

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn plan_party_returns_the_fields_the_frontend_reads() {
        let plan = parsed(plan_party_js(&proposal_json()));
        assert_eq!(
            keys(&plan),
            [
                "confirmationThreshold",
                "hosts",
                "namespace",
                "namespaceThreshold",
                "owners",
                "partyId",
                "signingThreshold"
            ]
        );
        assert_eq!(plan["signingThreshold"], 2);
        assert_eq!(plan["namespaceThreshold"], 1);
        assert_eq!(plan["confirmationThreshold"], 3);
        assert_eq!(plan["hosts"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            keys(&plan["owners"][0]),
            ["namespace", "participant", "partyId", "publicKey"]
        );
    }

    #[test]
    fn the_signing_flow_round_trips_through_the_frontends_json() {
        let onboarding = parsed(onboarding_transactions_js(&proposal_json(), 31));
        assert_eq!(keys(&onboarding), ["combinedHash", "transactions"]);
        assert_eq!(
            keys(&onboarding["transactions"][0]),
            ["hash", "mapping", "transaction"]
        );

        let combined_hash = onboarding["combinedHash"].as_str().expect("a string");
        let message = hex::decode(combined_hash).expect("hex");
        let signatures: Vec<Value> = [1, 2]
            .into_iter()
            .map(|seed| {
                let key = SigningKey::from_bytes(&[seed; 32]);
                json!({
                    "publicKey": public_key(seed),
                    "signature": hex::encode(key.sign(&message).to_bytes()),
                })
            })
            .collect();
        let requests = parsed(allocation_requests_js(
            &proposal_json(),
            31,
            "global-domain::1220abcd",
            &Value::Array(signatures).to_string(),
        ));
        assert_eq!(keys(&requests), ["allocate", "hostingApproval"]);
        assert_eq!(
            requests["allocate"]["multiHashSignatures"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn the_format_probe_reads_a_participants_json_answer() {
        let request = parsed(generate_topology_request_js(
            "global-domain::1220abcd",
            &public_key(1),
        ));
        assert_eq!(request["partyHint"], "decman-dapp-format-probe");
        assert_eq!(
            request["publicKey"]["keyData"]
                .as_str()
                .and_then(|data| STANDARD.decode(data).ok())
                .map(|der| der.len()),
            Some(44)
        );

        let onboarding = parsed(onboarding_transactions_js(&proposal_json(), 30));
        let transaction = onboarding["transactions"][0]["transaction"].clone();
        let answer = json!({ "partyId": "probe::1220aa", "topologyTransactions": [transaction] });
        assert_eq!(
            topology_version_of_generated_js(&answer.to_string()).ok(),
            Some(30)
        );
    }

    #[test]
    fn a_proposal_contract_round_trips_through_the_frontends_json() {
        let onboarding = parsed(onboarding_transactions_js(&proposal_json(), 31));
        let combined_hash = onboarding["combinedHash"].as_str().expect("a string");
        let message = hex::decode(combined_hash).expect("hex");
        let signature = SigningKey::from_bytes(&[1; 32]).sign(&message);
        let new = json!({
            "proposal": serde_json::from_str::<Value>(&proposal_json()).expect("JSON"),
            "topologyVersion": 31,
            "synchronizerId": "global-domain::1220abcd",
            "initiator": "alice::1220a1",
            "signature": hex::encode(signature.to_bytes()),
            "deadline": "2026-12-15T12:00:00.000Z",
        });
        let command = parsed(create_proposal_command_js(&new.to_string()));
        let arguments = command["CreateCommand"]["createArguments"].to_string();
        let contract = parsed(parse_proposal_contract_js(&arguments));
        assert_eq!(
            keys(&contract),
            [
                "completedBy",
                "deadline",
                "initiator",
                "proposal",
                "rejections",
                "signatures",
                "synchronizerId",
                "topologyVersion"
            ]
        );
        assert_eq!(
            keys(&contract["signatures"][0]),
            ["publicKey", "signature", "signer"]
        );
        assert!(plan_party_js(&contract["proposal"].to_string()).is_ok());

        let choice = json!({
            "choice": "sign",
            "signer": "bob::1220b2",
            "publicKey": public_key(2),
            "signature": hex::encode([7_u8; 64]),
        });
        let sign = parsed(proposal_choice_command_js("00abcd", &choice.to_string()));
        assert_eq!(sign["ExerciseCommand"]["choice"], "AddSignatures");
        let choice = json!({ "choice": "withdraw", "actor": "alice::1220a1" });
        let withdraw = parsed(proposal_choice_command_js("00abcd", &choice.to_string()));
        assert_eq!(
            withdraw["ExerciseCommand"]["choiceArgument"],
            json!({ "actor": "alice::1220a1" })
        );
        let read = parsed(active_proposals_request_js("alice::1220a1", 7));
        assert_eq!(read["activeAtOffset"], 7);
    }

    /// A transaction request through every JSON call the frontend makes.
    #[test]
    fn a_transaction_proposal_round_trips_through_the_frontends_json() {
        use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::interactive::{
            Metadata, PreparedTransaction as Proto, metadata::SubmitterInfo,
        };
        use prost::Message;

        let party: Value = serde_json::from_str(&proposal_json()).expect("JSON");
        let plan = parsed(plan_party_js(&proposal_json()));
        let prepared = Proto {
            transaction: None,
            metadata: Some(Metadata {
                submitter_info: Some(SubmitterInfo {
                    act_as: vec![plan["partyId"].as_str().expect("a party").to_owned()],
                    command_id: "c-1".to_owned(),
                }),
                synchronizer_id: "global-domain::1220abcd".to_owned(),
                preparation_time: 1_797_588_000_000_000,
                ..Metadata::default()
            }),
        };
        let bytes = STANDARD.encode(prepared.encode_to_vec());
        let summary = parsed(read_prepared_transaction_js(&bytes));
        assert_eq!(
            keys(&summary),
            [
                "actingParties",
                "commandId",
                "maxLedgerEffectiveTime",
                "maxRecordTime",
                "preparationTime",
                "synchronizerId"
            ]
        );
        let prepare = json!({
            "partyId": plan["partyId"],
            "commandId": "c-1",
            "commands": [{ "ExerciseCommand": {} }],
            "disclosedContracts": [],
            "maxRecordTime": "2026-12-18T11:00:00Z",
        });
        let body = parsed(prepare_transaction_request_js(&prepare.to_string()));
        assert_eq!(body["actAs"], json!([plan["partyId"]]));

        let hash = [9_u8; 32];
        let new = json!({
            "party": party,
            "requester": "alice::1220a1",
            "prepared": {
                "preparedTransaction": bytes,
                "preparedTransactionHash": STANDARD.encode(hash),
                "hashingSchemeVersion": "HASHING_SCHEME_VERSION_V2",
            },
            "signature": hex::encode(SigningKey::from_bytes(&[1; 32]).sign(&hash).to_bytes()),
            "description": "Pay",
            "application": { "name": "Shop", "url": "https://shop.example" },
        });
        let command = parsed(create_transaction_proposal_command_js(&new.to_string()));
        let arguments = command["CreateCommand"]["createArguments"].to_string();
        let proposal = parsed(parse_transaction_proposal_js(
            &arguments,
            &party.to_string(),
        ));
        assert_eq!(
            keys(&proposal),
            [
                "application",
                "completedBy",
                "deadline",
                "description",
                "hash",
                "maxRecordTime",
                "partyId",
                "preparationTime",
                "prepared",
                "rejections",
                "requestId",
                "requester",
                "signatures",
                "signingThreshold",
                "synchronizerId"
            ]
        );
        assert_eq!(proposal["hash"], hex::encode(hash));
        // Two of two owners must sign, so one signature is not enough.
        let argument: Value = serde_json::from_str(&arguments).expect("JSON");
        let party = serde_json::from_value(party).expect("a party");
        assert!(matches!(
            execute_transaction_request(&argument, &party, "s-1"),
            Err(Error::SigningThresholdNotMet { have: 1, need: 2 })
        ));
        let executed =
            json!({ "choice": "markExecuted", "actor": "alice::1220a1", "updateId": "1220ab" });
        let mark = parsed(proposal_choice_command_js("00abcd", &executed.to_string()));
        assert_eq!(mark["ExerciseCommand"]["choice"], "MarkExecuted");
    }

    #[test]
    fn party_hosted_locally_reads_a_get_party_answer() {
        let answer = json!({ "partyDetails": [{ "party": "p::1220aa", "isLocal": true }] });
        assert_eq!(
            party_hosted_locally_js(&answer.to_string(), "p::1220aa").ok(),
            Some(true)
        );
    }

    #[test]
    fn allocate_refusal_returns_the_names_the_frontend_compares() {
        let party = "treasury::1220aa";
        let exists = json!({
            "code": "INVALID_ARGUMENT",
            "cause": format!("Party {party} already exists on synchronizer global::1220bb"),
        });
        let conflict = json!({ "code": "TOPOLOGY_SERIAL_MISMATCH", "cause": "" });
        let not_permitted = json!({ "code": "NA", "errorCategory": -1, "grpcCodeValue": 7 });
        let other = json!({ "code": "INTERNAL", "cause": "" });
        for (answer, name) in [
            (exists, "partyExists"),
            (conflict, "namespaceConflict"),
            (not_permitted, "notPermitted"),
            (other, "other"),
        ] {
            assert_eq!(
                allocate_refusal_js(&answer.to_string(), party).expect("the call succeeds"),
                name
            );
        }
    }
}
