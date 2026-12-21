//! A shared party's transactions, through Digital Asset's `SigningRequest`
//! contract with a `SubmitTransaction` payload.
//!
//! An owner's node prepares the transaction with the party as its only
//! acting party. The owner who proposes it signs its hash in their wallet and
//! creates the request with that signature. The other owners sign in their
//! own wallets, which decode the transaction and compute the hash
//! themselves. Once the party's signing threshold is met, an owner's node
//! executes the transaction through interactive submission with the
//! signatures on the request. That owner then marks the request executed.
//!
//! The browser cannot compute the transaction hash, so it checks each
//! signature against the hash on the request. A wallet signs the hash that
//! it computed, so a wrong hash on the request leaves the wallet's signature
//! unverified. Canton checks every signature against the transaction itself
//! when it executes.

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::interactive::PreparedTransaction as PreparedTransactionProto;
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Error, PartyPlan, PartyProposal,
    coordination::{
        PROPOSAL_TEMPLATE_ID, ProposalSignature, RequestArguments, SignatureEntry, ThresholdRule,
        Variant, check_requester, check_signers, owner_rejections, owner_signatures, signature_of,
        signer_of, threshold,
    },
    onboarding::{SIGNATURE_FORMAT, SIGNING_ALGORITHM},
    plan_party,
    signature::verify_signature,
};

const SUBMIT_TRANSACTION: &str = "SubmitTransaction";
/// The request id is this prefix and the transaction hash in hex, so one
/// prepared transaction has one id.
const REQUEST_ID_PREFIX: &str = "decman-tx-";
/// The scheme that the dApp asks the node for. Unlike V2, it covers the max
/// record time, and the owners' wallets refuse a V2 transaction that has one.
pub const HASHING_SCHEME_V3: &str = "HASHING_SCHEME_VERSION_V3";
const HASHING_SCHEMES: [&str; 2] = ["HASHING_SCHEME_VERSION_V2", HASHING_SCHEME_V3];
/// A prepared transaction hash is a SHA-256 digest.
const HASH_LENGTH: usize = 32;
/// Canton's default preparation time tolerance. A transaction without a max
/// record time runs at most this long after its preparation, unless the
/// synchronizer sets another tolerance.
const DEFAULT_PREPARATION_TOLERANCE_HOURS: i64 = 24;

/// A prepared transaction, as the JSON Ledger API's prepare returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreparedTransaction {
    /// The `PreparedTransaction` protobuf, base64.
    pub prepared_transaction: String,
    /// The hash that the owners sign, base64.
    pub prepared_transaction_hash: String,
    pub hashing_scheme_version: String,
}

/// What the dApp reads from a prepared transaction's bytes. Times are RFC
/// 3339 in UTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedSummary {
    pub acting_parties: Vec<String>,
    pub synchronizer_id: String,
    pub command_id: String,
    pub preparation_time: String,
    pub max_record_time: Option<String>,
    /// The latest ledger time at which the transaction is still valid, if
    /// the transaction limits it.
    pub max_ledger_effective_time: Option<String>,
}

/// The application that asked the party to act, as the request shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Application {
    pub name: String,
    pub url: Option<String>,
}

/// A transaction that an owner proposes to the party's other owners.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewTransactionProposal {
    /// The party's creation proposal, which names its owners and thresholds.
    pub party: PartyProposal,
    /// The party of the owner who creates the request.
    pub requester: String,
    pub prepared: PreparedTransaction,
    /// The requester's signature on the hash, hex-encoded.
    pub signature: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub application: Option<Application>,
}

/// The arguments of the prepare that runs `commands` as the party.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransactionToPrepare {
    pub party_id: String,
    pub command_id: String,
    /// JSON Ledger API commands, for example `{"ExerciseCommand": {...}}`.
    pub commands: Vec<Value>,
    #[serde(default)]
    pub disclosed_contracts: Vec<Value>,
    /// RFC 3339. The synchronizer refuses the transaction after this time.
    pub max_record_time: String,
}

/// A `SubmitTransaction` request that the browser checked against its party.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionProposal {
    pub requester: String,
    pub request_id: String,
    pub party_id: String,
    pub synchronizer_id: String,
    pub description: Option<String>,
    pub application: Option<Application>,
    pub prepared: PreparedTransaction,
    /// The hash that the owners sign, hex-encoded, for the signature checks.
    pub hash: String,
    pub preparation_time: String,
    pub max_record_time: Option<String>,
    pub deadline: String,
    pub signing_threshold: u32,
    pub signatures: Vec<ProposalSignature>,
    /// The parties of the owners who rejected.
    pub rejections: Vec<String>,
    pub completed_by: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubmitTransactionPayload {
    prepared_transaction: String,
    prepared_transaction_hash: String,
    hashing_scheme_version: String,
    preparation_time: String,
    max_record_time: Option<String>,
    application: Option<Application>,
}

/// Reads the acting parties, the synchronizer and the time bounds from a
/// prepared transaction's bytes.
///
/// # Errors
///
/// Errors when the bytes are not base64 or not a prepared transaction with
/// metadata.
pub fn read_prepared_transaction(prepared_base64: &str) -> Result<PreparedSummary, Error> {
    let invalid = |reason: &str| Error::InvalidPreparedTransaction(reason.to_owned());
    let bytes = STANDARD
        .decode(prepared_base64.trim())
        .map_err(|_| invalid("it is not base64"))?;
    let prepared = PreparedTransactionProto::decode(bytes.as_slice())
        .map_err(|e| Error::InvalidPreparedTransaction(e.to_string()))?;
    let metadata = prepared
        .metadata
        .ok_or_else(|| invalid("it has no metadata"))?;
    let submitter = metadata
        .submitter_info
        .ok_or_else(|| invalid("it names no submitter"))?;
    if metadata.synchronizer_id.is_empty() {
        return Err(invalid("it names no synchronizer"));
    }
    Ok(PreparedSummary {
        acting_parties: submitter.act_as,
        synchronizer_id: metadata.synchronizer_id,
        command_id: submitter.command_id,
        preparation_time: time_of(metadata.preparation_time)?,
        max_record_time: metadata.max_record_time.map(time_of).transpose()?,
        max_ledger_effective_time: metadata
            .max_ledger_effective_time
            .map(time_of)
            .transpose()?,
    })
}

/// The prepare body that runs `commands` as the party alone, with hashing
/// scheme V3 and a max record time.
///
/// # Errors
///
/// Errors when the party, the command id or the max record time is missing,
/// or there is no command.
pub fn prepare_transaction_request(prepare: &TransactionToPrepare) -> Result<Value, Error> {
    let invalid = |reason: &str| Error::InvalidPreparedTransaction(reason.to_owned());
    if prepare.party_id.trim().is_empty() {
        return Err(invalid("it names no party"));
    }
    if prepare.command_id.trim().is_empty() {
        return Err(invalid("it has no command id"));
    }
    if prepare.commands.is_empty() {
        return Err(invalid("it has no command"));
    }
    let max_record_time = parse_time(&prepare.max_record_time)
        .ok_or_else(|| invalid("its max record time is not an RFC 3339 time"))?;
    Ok(json!({
        "userId": "",
        "commandId": prepare.command_id.trim(),
        "commands": prepare.commands,
        "actAs": [prepare.party_id.trim()],
        "readAs": [],
        "disclosedContracts": prepare.disclosed_contracts,
        "synchronizerId": "",
        "packageIdSelectionPreference": [],
        "verboseHashing": false,
        "hashingSchemeVersion": HASHING_SCHEME_V3,
        "maxRecordTime": format_time(max_record_time),
    }))
}

/// The command that creates the request, with the requester's signature on
/// it. The signers are the party's owners, and the threshold is its signing
/// threshold. The deadline is the transaction's max record time, or
/// Canton's default preparation time tolerance after its preparation.
///
/// # Errors
///
/// Errors when the party fails its checks, the transaction does not act as
/// the party alone, its scheme is unknown, its hash is malformed, the
/// requester is not an owner, or the signature does not verify.
pub fn create_transaction_proposal_command(new: &NewTransactionProposal) -> Result<Value, Error> {
    let plan = plan_party(&new.party)?;
    let summary = check_prepared(&new.prepared, &plan)?;
    let hash = hash_hex(&new.prepared)?;
    let requester = plan
        .owners
        .iter()
        .find(|owner| owner.party_id == new.requester)
        .ok_or_else(|| Error::NotAnOwner(new.requester.clone()))?;
    if !verify_signature(&requester.public_key, &hash, new.signature.trim())? {
        return Err(Error::OwnerSignatureMismatch {
            namespace: requester.namespace.clone(),
        });
    }
    let deadline = format_time(deadline_of(&summary)?);
    let application = new
        .application
        .as_ref()
        .filter(|app| !app.name.trim().is_empty())
        .map(|app| Application {
            name: app.name.trim().to_owned(),
            url: non_empty(app.url.as_deref()),
        });
    let payload = SubmitTransactionPayload {
        prepared_transaction: new.prepared.prepared_transaction.clone(),
        prepared_transaction_hash: new.prepared.prepared_transaction_hash.clone(),
        hashing_scheme_version: new.prepared.hashing_scheme_version.clone(),
        preparation_time: summary.preparation_time,
        max_record_time: summary.max_record_time,
        application,
    };
    // With a signing threshold of 1 the requester's signature completes the
    // request, and the contract needs `completedBy` set exactly then.
    let completes = plan.signing_threshold <= 1;
    let arguments = RequestArguments {
        requester: requester.party_id.clone(),
        request_id: request_id_of(&hash),
        signers: plan.owners.iter().map(signer_of).collect(),
        supervisor: None,
        party_id: plan.party_id.clone(),
        synchronizer_id: summary.synchronizer_id,
        description: non_empty(new.description.as_deref()),
        payload: Variant {
            tag: SUBMIT_TRANSACTION.to_owned(),
            value: serde_json::to_value(payload)?,
        },
        completion_rule: ThresholdRule {
            threshold: plan.signing_threshold.to_string(),
            required_keys: Vec::new(),
        },
        deadline,
        signatures: vec![SignatureEntry {
            signature: signature_of(&requester.namespace, &new.signature)?,
            added_by: requester.party_id.clone(),
        }],
        rejected_keys: Vec::new(),
        completed_by: completes.then(|| requester.party_id.clone()),
    };
    Ok(json!({
        "CreateCommand": { "templateId": PROPOSAL_TEMPLATE_ID, "createArguments": arguments }
    }))
}

/// Reads a `SubmitTransaction` request from the arguments of its created
/// event, for the party that `party` created.
///
/// The request must be for that party, with its owners as the signers and
/// its signing threshold as the completion rule. Its transaction must act
/// as the party alone, on the request's synchronizer, with the preparation
/// time and max record time that the request states. Its id and its
/// deadline must be the ones that [`create_transaction_proposal_command`]
/// derives from the transaction. The signatures are not verified here:
/// [`execute_transaction_request`] uses only those that verify against the
/// hash.
///
/// # Errors
///
/// Errors when any of the above does not hold.
pub fn parse_transaction_proposal(
    create_argument: &Value,
    party: &PartyProposal,
) -> Result<TransactionProposal, Error> {
    let invalid = |reason: &str| Error::InvalidProposalContract(reason.to_owned());
    let arguments = RequestArguments::deserialize(create_argument)
        .map_err(|e| Error::InvalidProposalContract(e.to_string()))?;
    if arguments.payload.tag != SUBMIT_TRANSACTION {
        return Err(invalid("it does not submit a transaction"));
    }
    let payload = SubmitTransactionPayload::deserialize(&arguments.payload.value)
        .map_err(|e| Error::InvalidProposalContract(e.to_string()))?;
    let plan = plan_party(party)?;
    if plan.party_id != arguments.party_id {
        return Err(invalid("it is for another party"));
    }
    check_signers(&arguments, &plan)?;
    let rule = &arguments.completion_rule;
    if threshold(&rule.threshold)? != plan.signing_threshold || !rule.required_keys.is_empty() {
        return Err(invalid(
            "its threshold is not the party's signing threshold",
        ));
    }
    check_requester(&arguments, &plan)?;
    let prepared = PreparedTransaction {
        prepared_transaction: payload.prepared_transaction,
        prepared_transaction_hash: payload.prepared_transaction_hash,
        hashing_scheme_version: payload.hashing_scheme_version,
    };
    let summary = check_prepared(&prepared, &plan)?;
    if summary.synchronizer_id != arguments.synchronizer_id {
        return Err(invalid("its synchronizer is not the transaction's"));
    }
    if !same_time(
        Some(&payload.preparation_time),
        Some(&summary.preparation_time),
    ) {
        return Err(invalid("its preparation time is not the transaction's"));
    }
    if !same_time(
        payload.max_record_time.as_ref(),
        summary.max_record_time.as_ref(),
    ) {
        return Err(invalid("its max record time is not the transaction's"));
    }
    let hash = hash_hex(&prepared)?;
    if arguments.request_id != request_id_of(&hash) {
        return Err(invalid("its request id is not the transaction's"));
    }
    if parse_time(&arguments.deadline) != Some(deadline_of(&summary)?) {
        return Err(invalid("its deadline is not the transaction's"));
    }
    Ok(TransactionProposal {
        hash,
        signatures: owner_signatures(&arguments, &plan)?,
        rejections: owner_rejections(&arguments, &plan)?,
        requester: arguments.requester,
        request_id: arguments.request_id,
        party_id: arguments.party_id,
        synchronizer_id: arguments.synchronizer_id,
        description: arguments.description,
        application: payload.application,
        prepared,
        preparation_time: payload.preparation_time,
        max_record_time: payload.max_record_time,
        deadline: arguments.deadline,
        signing_threshold: plan.signing_threshold,
        completed_by: arguments.completed_by,
    })
}

/// The `executeAndWait` body that runs the request's transaction with every
/// owner signature that verifies against its hash.
///
/// # Errors
///
/// Errors when the request fails [`parse_transaction_proposal`], the
/// submission id is empty, or fewer signatures verify than the party's
/// signing threshold.
pub fn execute_transaction_request(
    create_argument: &Value,
    party: &PartyProposal,
    submission_id: &str,
) -> Result<Value, Error> {
    let proposal = parse_transaction_proposal(create_argument, party)?;
    if submission_id.trim().is_empty() {
        return Err(Error::InvalidPreparedTransaction(
            "the submission id is empty".to_owned(),
        ));
    }
    let plan = plan_party(party)?;
    let mut signatures = Vec::new();
    for owner in &plan.owners {
        let verified = proposal.signatures.iter().find(|s| {
            s.public_key == owner.public_key
                && verify_signature(&s.public_key, &proposal.hash, &s.signature).unwrap_or(false)
        });
        if let Some(signature) = verified {
            let bytes = hex::decode(&signature.signature).map_err(|_| Error::InvalidSignature)?;
            signatures.push(json!({
                "format": SIGNATURE_FORMAT,
                "signature": STANDARD.encode(bytes),
                "signedBy": owner.namespace,
                "signingAlgorithmSpec": SIGNING_ALGORITHM,
            }));
        }
    }
    if signatures.len() < usize::try_from(plan.signing_threshold).unwrap_or(usize::MAX) {
        return Err(Error::SigningThresholdNotMet {
            have: signatures.len(),
            need: plan.signing_threshold,
        });
    }
    Ok(json!({
        "userId": "",
        "submissionId": submission_id.trim(),
        "preparedTransaction": proposal.prepared.prepared_transaction,
        "hashingSchemeVersion": proposal.prepared.hashing_scheme_version,
        "deduplicationPeriod": { "Empty": {} },
        "partySignatures": {
            "signatures": [{ "party": proposal.party_id, "signatures": signatures }],
        },
    }))
}

/// Refuses a transaction that does not act as the party alone, or whose
/// scheme or hash the dApp cannot use. Returns what its bytes say.
fn check_prepared(
    prepared: &PreparedTransaction,
    plan: &PartyPlan,
) -> Result<PreparedSummary, Error> {
    if !HASHING_SCHEMES.contains(&prepared.hashing_scheme_version.as_str()) {
        return Err(Error::UnsupportedHashingScheme(
            prepared.hashing_scheme_version.clone(),
        ));
    }
    hash_hex(prepared)?;
    let summary = read_prepared_transaction(&prepared.prepared_transaction)?;
    if summary.acting_parties != [plan.party_id.as_str()] {
        return Err(Error::NotThePartysTransaction {
            party: plan.party_id.clone(),
            acting: summary.acting_parties.join(", "),
        });
    }
    Ok(summary)
}

fn request_id_of(hash: &str) -> String {
    format!("{REQUEST_ID_PREFIX}{hash}")
}

/// The request's deadline: the transaction's max record time, or Canton's
/// default preparation time tolerance after its preparation.
fn deadline_of(summary: &PreparedSummary) -> Result<DateTime<Utc>, Error> {
    let bad_time = || Error::InvalidPreparedTransaction("a time is not RFC 3339".to_owned());
    match &summary.max_record_time {
        Some(max_record_time) => parse_time(max_record_time).ok_or_else(bad_time),
        None => parse_time(&summary.preparation_time)
            .map(|prepared| prepared + TimeDelta::hours(DEFAULT_PREPARATION_TOLERANCE_HOURS))
            .ok_or_else(bad_time),
    }
}

fn hash_hex(prepared: &PreparedTransaction) -> Result<String, Error> {
    STANDARD
        .decode(prepared.prepared_transaction_hash.trim())
        .ok()
        .filter(|bytes| bytes.len() == HASH_LENGTH)
        .map(hex::encode)
        .ok_or_else(|| {
            Error::InvalidPreparedTransaction("its hash is not 32 bytes of base64".to_owned())
        })
}

/// A protobuf time, microseconds since the epoch, as RFC 3339.
fn time_of(micros: u64) -> Result<String, Error> {
    i64::try_from(micros)
        .ok()
        .and_then(DateTime::from_timestamp_micros)
        .map(format_time)
        .ok_or_else(|| Error::InvalidPreparedTransaction("a time is out of range".to_owned()))
}

fn format_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// The ledger may render a time with fewer digits, so times compare as
/// instants.
fn same_time(a: Option<&String>, b: Option<&String>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => parse_time(a).is_some() && parse_time(a) == parse_time(b),
        _ => false,
    }
}

fn non_empty(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use common::fingerprint::fingerprint_from_public_key;
    use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::interactive::{
        Metadata, metadata::SubmitterInfo,
    };
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;
    use crate::ProposedOwner;

    /// 2026-12-18T10:00:00Z in microseconds.
    const PREPARED_AT: u64 = 1_797_588_000_000_000;
    const HOUR: u64 = 3_600_000_000;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn fingerprint(seed: u8) -> String {
        fingerprint_from_public_key(key(seed).verifying_key().as_bytes()).to_string()
    }

    /// Two of three owners must sign.
    fn party() -> PartyProposal {
        PartyProposal {
            party_hint: "treasury".to_owned(),
            owners: [1_u8, 2, 3]
                .into_iter()
                .map(|seed| ProposedOwner {
                    party_id: format!("owner-{seed}::1220{seed:02x}"),
                    public_key: hex::encode(key(seed).verifying_key().as_bytes()),
                    participant: format!("participant-{seed}::1220{seed:02x}"),
                })
                .collect(),
            signing_threshold: 2,
            namespace_threshold: 2,
            confirmation_threshold: 1,
            covalidators: Vec::new(),
        }
    }

    fn party_id() -> String {
        plan_party(&party()).expect("a valid party").party_id
    }

    fn prepared_bytes(act_as: Vec<String>, max_record_time: Option<u64>) -> String {
        let prepared = PreparedTransactionProto {
            transaction: None,
            metadata: Some(Metadata {
                submitter_info: Some(SubmitterInfo {
                    act_as,
                    command_id: "send-1".to_owned(),
                }),
                synchronizer_id: "global-domain::1220abcd".to_owned(),
                preparation_time: PREPARED_AT,
                max_record_time,
                max_ledger_effective_time: Some(PREPARED_AT + 24 * HOUR),
                ..Metadata::default()
            }),
        };
        STANDARD.encode(prepared.encode_to_vec())
    }

    fn prepared(max_record_time: Option<u64>) -> PreparedTransaction {
        PreparedTransaction {
            prepared_transaction: prepared_bytes(vec![party_id()], max_record_time),
            prepared_transaction_hash: STANDARD.encode([9_u8; 32]),
            hashing_scheme_version: HASHING_SCHEME_V3.to_owned(),
        }
    }

    fn sign(seed: u8) -> String {
        hex::encode(key(seed).sign(&[9_u8; 32]).to_bytes())
    }

    fn new_proposal(max_record_time: Option<u64>) -> NewTransactionProposal {
        NewTransactionProposal {
            party: party(),
            requester: "owner-1::122001".to_owned(),
            prepared: prepared(max_record_time),
            signature: sign(1),
            description: Some(" Pay the supplier ".to_owned()),
            application: Some(Application {
                name: "Shop".to_owned(),
                url: Some(String::new()),
            }),
        }
    }

    fn create_arguments(new: &NewTransactionProposal) -> Value {
        let command = create_transaction_proposal_command(new).expect("the command builds");
        command["CreateCommand"]["createArguments"].clone()
    }

    /// Adds owner `seed`'s signature, as `AddSignatures` does.
    fn add_signature(arguments: &mut Value, seed: u8) {
        let entry = json!({
            "signature": {
                "format": "SIGNATURE_FORMAT_CONCAT",
                "bytes": STANDARD.encode(hex::decode(sign(seed)).expect("hex")),
                "signedBy": fingerprint(seed),
                "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
            },
            "addedBy": format!("owner-{seed}::1220{seed:02x}"),
        });
        arguments["signatures"]
            .as_array_mut()
            .expect("signatures")
            .push(entry);
    }

    #[test]
    fn the_bytes_say_who_acts_where_and_until_when() {
        let summary = read_prepared_transaction(&prepared_bytes(
            vec!["a::1220aa".to_owned()],
            Some(PREPARED_AT + HOUR),
        ))
        .expect("the bytes decode");
        assert_eq!(
            summary,
            PreparedSummary {
                acting_parties: vec!["a::1220aa".to_owned()],
                synchronizer_id: "global-domain::1220abcd".to_owned(),
                command_id: "send-1".to_owned(),
                preparation_time: "2026-12-18T10:00:00.000000Z".to_owned(),
                max_record_time: Some("2026-12-18T11:00:00.000000Z".to_owned()),
                max_ledger_effective_time: Some("2026-12-19T10:00:00.000000Z".to_owned()),
            }
        );
        for bytes in ["not base64", "AAAA", ""] {
            assert!(
                matches!(
                    read_prepared_transaction(bytes),
                    Err(Error::InvalidPreparedTransaction(_))
                ),
                "{bytes:?} must be refused"
            );
        }
    }

    #[test]
    fn the_prepare_acts_as_the_party_alone_with_scheme_v3() {
        let prepare = TransactionToPrepare {
            party_id: " treasury::1220ab ".to_owned(),
            command_id: "decman-dapp-1".to_owned(),
            commands: vec![json!({ "ExerciseCommand": {} })],
            disclosed_contracts: vec![json!({ "contractId": "00aa" })],
            max_record_time: "2026-12-18T11:00:00+00:00".to_owned(),
        };
        let expected = json!({
            "userId": "",
            "commandId": "decman-dapp-1",
            "commands": [{ "ExerciseCommand": {} }],
            "actAs": ["treasury::1220ab"],
            "readAs": [],
            "disclosedContracts": [{ "contractId": "00aa" }],
            "synchronizerId": "",
            "packageIdSelectionPreference": [],
            "verboseHashing": false,
            "hashingSchemeVersion": "HASHING_SCHEME_VERSION_V3",
            "maxRecordTime": "2026-12-18T11:00:00.000000Z",
        });
        assert_eq!(
            prepare_transaction_request(&prepare).expect("a body"),
            expected
        );
        let without_command = TransactionToPrepare {
            commands: Vec::new(),
            ..prepare
        };
        assert!(prepare_transaction_request(&without_command).is_err());
    }

    #[test]
    fn the_create_command_encodes_the_request_for_the_json_ledger_api() {
        let new = new_proposal(Some(PREPARED_AT + HOUR));
        let plan = plan_party(&new.party).expect("a valid party");
        let arguments = create_arguments(&new);
        assert_eq!(arguments.as_object().map(serde_json::Map::len), Some(13));
        assert_eq!(arguments["requester"], "owner-1::122001");
        assert_eq!(
            arguments["requestId"],
            format!("decman-tx-{}", hex::encode([9_u8; 32]))
        );
        assert_eq!(arguments["partyId"], plan.party_id);
        assert_eq!(arguments["synchronizerId"], "global-domain::1220abcd");
        assert_eq!(arguments["description"], "Pay the supplier");
        assert_eq!(arguments["signers"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            arguments["completionRule"],
            json!({ "threshold": "2", "requiredKeys": [] })
        );
        // The deadline is the transaction's max record time.
        assert_eq!(arguments["deadline"], "2026-12-18T11:00:00.000000Z");
        assert_eq!(
            arguments["payload"],
            json!({
                "tag": "SubmitTransaction",
                "value": {
                    "preparedTransaction": new.prepared.prepared_transaction,
                    "preparedTransactionHash": new.prepared.prepared_transaction_hash,
                    "hashingSchemeVersion": "HASHING_SCHEME_VERSION_V3",
                    "preparationTime": "2026-12-18T10:00:00.000000Z",
                    "maxRecordTime": "2026-12-18T11:00:00.000000Z",
                    "application": { "name": "Shop", "url": null },
                },
            })
        );
        assert_eq!(
            arguments["signatures"],
            json!([{
                "signature": {
                    "format": "SIGNATURE_FORMAT_CONCAT",
                    "bytes": STANDARD.encode(hex::decode(sign(1)).expect("hex")),
                    "signedBy": fingerprint(1),
                    "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
                },
                "addedBy": "owner-1::122001",
            }])
        );
        assert_eq!(arguments["completedBy"], Value::Null);
    }

    #[test]
    fn without_a_max_record_time_the_deadline_is_a_day_after_the_preparation() {
        let arguments = create_arguments(&new_proposal(None));
        assert_eq!(arguments["deadline"], "2026-12-19T10:00:00.000000Z");
        assert_eq!(arguments["payload"]["value"]["maxRecordTime"], Value::Null);
    }

    /// The contract needs `completedBy` exactly when the threshold is met.
    #[test]
    fn a_threshold_of_one_completes_the_request_at_once() {
        let mut new = new_proposal(None);
        new.party.signing_threshold = 1;
        new.prepared.prepared_transaction = prepared_bytes(
            vec![plan_party(&new.party).expect("a valid party").party_id],
            None,
        );
        let arguments = create_arguments(&new);
        assert_eq!(arguments["completedBy"], "owner-1::122001");
    }

    #[test]
    fn the_create_command_refuses_what_the_owners_must_not_sign() {
        type Change = fn(&mut NewTransactionProposal);
        let cases: [(&str, Change); 6] = [
            ("another acting party", |new| {
                new.prepared.prepared_transaction =
                    prepared_bytes(vec!["owner-1::122001".to_owned()], None);
            }),
            ("a second acting party", |new| {
                new.prepared.prepared_transaction =
                    prepared_bytes(vec![party_id(), "owner-1::122001".to_owned()], None);
            }),
            ("an unknown scheme", |new| {
                new.prepared.hashing_scheme_version = "HASHING_SCHEME_VERSION_V9".to_owned();
            }),
            ("a short hash", |new| {
                new.prepared.prepared_transaction_hash = STANDARD.encode([9_u8; 31]);
            }),
            ("a requester who is not an owner", |new| {
                new.requester = "eve::1220ee".to_owned();
            }),
            ("a signature over another hash", |new| {
                new.signature = hex::encode(key(1).sign(&[8_u8; 32]).to_bytes());
            }),
        ];
        for (name, change) in cases {
            let mut new = new_proposal(None);
            change(&mut new);
            assert!(
                create_transaction_proposal_command(&new).is_err(),
                "{name} must be refused"
            );
        }
    }

    #[test]
    fn a_request_reads_back_with_its_signatures() {
        let new = new_proposal(Some(PREPARED_AT + HOUR));
        let mut arguments = create_arguments(&new);
        add_signature(&mut arguments, 3);
        arguments["completedBy"] = json!("owner-3::122003");
        // The ledger renders times with fewer digits.
        arguments["payload"]["value"]["preparationTime"] = json!("2026-12-18T10:00:00Z");
        let proposal = parse_transaction_proposal(&arguments, &party()).expect("a valid request");
        assert_eq!(proposal.party_id, party_id());
        assert_eq!(proposal.requester, "owner-1::122001");
        assert_eq!(proposal.prepared, new.prepared);
        assert_eq!(proposal.hash, hex::encode([9_u8; 32]));
        assert_eq!(proposal.signing_threshold, 2);
        assert_eq!(proposal.deadline, "2026-12-18T11:00:00.000000Z");
        assert_eq!(proposal.description.as_deref(), Some("Pay the supplier"));
        assert_eq!(proposal.completed_by.as_deref(), Some("owner-3::122003"));
        let signers: Vec<&str> = proposal
            .signatures
            .iter()
            .map(|s| s.signer.as_str())
            .collect();
        assert_eq!(signers, ["owner-1::122001", "owner-3::122003"]);
        assert_eq!(proposal.signatures[1].signature, sign(3));
    }

    #[test]
    fn a_request_that_does_not_match_its_party_or_transaction_is_refused() {
        let other_party =
            prepared_bytes(vec!["owner-1::122001".to_owned()], Some(PREPARED_AT + HOUR));
        let changes = [
            ("/payload/tag", json!("CreateParty")),
            ("/partyId", json!("treasury::1220ff")),
            ("/completionRule/threshold", json!("3")),
            ("/completionRule/requiredKeys", json!([fingerprint(1)])),
            ("/signers/0/party", json!("eve::1220ee")),
            ("/requester", json!("eve::1220ee")),
            ("/synchronizerId", json!("other::1220ab")),
            (
                "/payload/value/preparationTime",
                json!("2026-12-18T10:00:01Z"),
            ),
            ("/payload/value/maxRecordTime", Value::Null),
            ("/payload/value/preparedTransaction", json!(other_party)),
            (
                "/payload/value/hashingSchemeVersion",
                json!("HASHING_SCHEME_VERSION_V1"),
            ),
            ("/signatures/0/signature/signedBy", json!("1220ff")),
            ("/rejectedKeys", json!(["1220ff"])),
            (
                "/requestId",
                json!(format!("decman-tx-{}", hex::encode([8_u8; 32]))),
            ),
            ("/deadline", json!("2026-12-18T11:00:01Z")),
        ];
        let arguments = create_arguments(&new_proposal(Some(PREPARED_AT + HOUR)));
        for (pointer, value) in changes {
            let mut changed = arguments.clone();
            *changed.pointer_mut(pointer).expect("the field exists") = value;
            let result = parse_transaction_proposal(&changed, &party());
            assert!(result.is_err(), "{pointer} gave {result:?}");
        }
        let mut other = party();
        other.signing_threshold = 3;
        assert!(parse_transaction_proposal(&arguments, &other).is_err());
    }

    /// The deadline compares as an instant, for both of the builder's rules.
    #[test]
    fn the_deadline_must_be_the_one_the_transaction_gives() {
        let cases = [
            // The max record time.
            (
                Some(PREPARED_AT + HOUR),
                "2026-12-18T11:00:00Z",
                ["2026-12-18T12:00:00Z", "2026-12-19T10:00:00Z"],
            ),
            // A day after the preparation.
            (
                None,
                "2026-12-19T12:00:00+02:00",
                ["2026-12-18T11:00:00Z", "9999-12-31T23:59:59Z"],
            ),
        ];
        for (max_record_time, same_instant, others) in cases {
            let mut arguments = create_arguments(&new_proposal(max_record_time));
            arguments["deadline"] = json!(same_instant);
            let proposal = parse_transaction_proposal(&arguments, &party());
            assert!(proposal.is_ok(), "{same_instant} gave {proposal:?}");
            for other in others.into_iter().chain(["not a time"]) {
                arguments["deadline"] = json!(other);
                assert!(
                    matches!(
                        parse_transaction_proposal(&arguments, &party()),
                        Err(Error::InvalidProposalContract(_))
                    ),
                    "{other} must be refused when the max record time is {max_record_time:?}"
                );
            }
        }
    }

    #[test]
    fn the_execute_body_carries_every_verified_signature_once_the_threshold_is_met() {
        let new = new_proposal(None);
        let mut arguments = create_arguments(&new);
        assert!(matches!(
            execute_transaction_request(&arguments, &party(), "s-1"),
            Err(Error::SigningThresholdNotMet { have: 1, need: 2 })
        ));
        // A signature over another hash does not count.
        let mut forged = arguments.clone();
        add_signature(&mut forged, 2);
        forged["signatures"][1]["signature"]["bytes"] =
            json!(STANDARD.encode(key(2).sign(&[8_u8; 32]).to_bytes()));
        assert!(matches!(
            execute_transaction_request(&forged, &party(), "s-1"),
            Err(Error::SigningThresholdNotMet { have: 1, need: 2 })
        ));

        add_signature(&mut arguments, 2);
        let plan = plan_party(&party()).expect("a valid party");
        let body = execute_transaction_request(&arguments, &party(), " s-1 ").expect("a body");
        let signature = |seed: u8| {
            json!({
                "format": "SIGNATURE_FORMAT_CONCAT",
                "signature": STANDARD.encode(hex::decode(sign(seed)).expect("hex")),
                "signedBy": fingerprint(seed),
                "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
            })
        };
        // In the plan's owner order.
        let mut signed = [1_u8, 2];
        signed.sort_by_key(|seed| fingerprint(*seed));
        let expected = json!({
            "userId": "",
            "submissionId": "s-1",
            "preparedTransaction": new.prepared.prepared_transaction,
            "hashingSchemeVersion": "HASHING_SCHEME_VERSION_V3",
            "deduplicationPeriod": { "Empty": {} },
            "partySignatures": { "signatures": [{
                "party": plan.party_id,
                "signatures": signed.map(signature),
            }] },
        });
        assert_eq!(body, expected);
        assert!(execute_transaction_request(&arguments, &party(), " ").is_err());
    }
}
