//! Digital Asset's `SigningRequest` contract, through which the owners of a
//! new party agree on the ledger: the commands that create a `CreateParty`
//! request and exercise its choices, the read that lists the requests, and
//! the check that turns a request back into a proposal. The `transaction`
//! module uses the same contract for a party's transactions.
//!
//! The values follow the JSON Ledger API v2 encoding: a variant is
//! `{"tag": ..., "value": ...}`, an enum is its constructor's name, a Daml
//! `Int` is a string, a `Time` is an ISO 8601 string, `None` is `null` and
//! `Some x` is `x`.

use base64::{Engine, engine::general_purpose::STANDARD};
use common::fingerprint::fingerprint_from_public_key;
use decman_lib::topology;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Error, PartyPlan, PartyProposal, PlannedOwner, ProposedOwner,
    onboarding::{
        KEY_FORMAT, KEY_SPEC, Onboarding, SIGNATURE_FORMAT, SIGNING_ALGORITHM,
        onboarding_transactions, topology_format,
    },
    plan_party,
    signature::{parse_public_key, verify_signature},
};

/// The template by package name, so that every version of the package matches.
pub const PROPOSAL_TEMPLATE_ID: &str = "#canton-signature-request:Signing.Request:SigningRequest";

const CREATE_PARTY: &str = "CreateParty";
const OWNER_PARTICIPANT: &str = "OwnerParticipant";
const COVALIDATOR: &str = "Covalidator";
/// The permission that `onboarding_transactions` gives every host in the
/// `PartyToParticipant`.
const HOST_PERMISSION: &str = "Confirmation";
/// The request id is this prefix and the combined hash, so one set of
/// transactions has one id.
const REQUEST_ID_PREFIX: &str = "decman-";
/// A raw Ed25519 public key ends its DER `SubjectPublicKeyInfo`.
const ED25519_KEY_LENGTH: usize = 32;
const ED25519_SIGNATURE_LENGTH: usize = 64;

/// The topology formats that the dApp builds.
const TOPOLOGY_VERSIONS: [u32; 2] = [30, 31];

/// A party proposal that its initiator creates on the ledger.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewProposal {
    pub proposal: PartyProposal,
    pub topology_version: u32,
    pub synchronizer_id: String,
    /// The party of the owner who creates the contract.
    pub initiator: String,
    /// The initiator's signature on the combined hash, hex-encoded.
    pub signature: String,
    /// When the proposal closes, as an ISO 8601 time.
    pub deadline: String,
}

/// A choice on a proposal contract, with its arguments. Each party is the
/// controller of its choice.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "choice",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProposalChoice {
    /// Adds the signer's signature on the combined hash, made with the
    /// signer's raw Ed25519 public key. Both are hex-encoded.
    Sign {
        signer: String,
        public_key: String,
        signature: String,
    },
    Reject {
        signer: String,
    },
    /// Only the proposer, the contract's requester, can withdraw.
    Withdraw {
        actor: String,
    },
    Close {
        signer: String,
    },
    /// Records that a `SubmitTransaction` request's transaction ran, and
    /// archives the request.
    MarkExecuted {
        actor: String,
        update_id: String,
    },
}

/// A proposal contract that the browser rebuilt from its parameters.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalContract {
    pub initiator: String,
    /// The owners come in the order of the contract's signers.
    pub proposal: PartyProposal,
    pub synchronizer_id: String,
    /// The topology format whose transactions are the contract's payload.
    pub topology_version: u32,
    pub deadline: String,
    pub signatures: Vec<ProposalSignature>,
    /// The parties of the owners who rejected.
    pub rejections: Vec<String>,
    pub completed_by: Option<String>,
}

/// One owner's signature on the combined hash, as the browser reads it from
/// the contract.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalSignature {
    pub signer: String,
    /// The signer's raw Ed25519 public key, hex-encoded.
    pub public_key: String,
    /// The 64-byte signature, hex-encoded.
    pub signature: String,
}

/// The template's arguments.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestArguments {
    pub(crate) requester: String,
    pub(crate) request_id: String,
    pub(crate) signers: Vec<Signer>,
    pub(crate) supervisor: Option<String>,
    pub(crate) party_id: String,
    pub(crate) synchronizer_id: String,
    pub(crate) description: Option<String>,
    pub(crate) payload: Variant,
    pub(crate) completion_rule: ThresholdRule,
    pub(crate) deadline: String,
    pub(crate) signatures: Vec<SignatureEntry>,
    pub(crate) rejected_keys: Vec<String>,
    pub(crate) completed_by: Option<String>,
}

/// A Daml variant: its constructor and the constructor's argument.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Variant {
    pub(crate) tag: String,
    pub(crate) value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublicKey {
    fingerprint: String,
    format: String,
    /// The DER `SubjectPublicKeyInfo`, base64-encoded.
    key_data: String,
    key_spec: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Signer {
    key: PublicKey,
    party: Option<String>,
    participant_id: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Signature {
    format: String,
    /// The signature, base64-encoded.
    bytes: String,
    /// The fingerprint of the signer's key.
    signed_by: String,
    signing_algorithm_spec: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignatureEntry {
    pub(crate) signature: Signature,
    pub(crate) added_by: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThresholdRule {
    pub(crate) threshold: String,
    pub(crate) required_keys: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatePartyPayload {
    party_hint: String,
    namespace_threshold: String,
    signing_threshold: String,
    participant_threshold: String,
    hosting: Vec<HostingParticipant>,
    topology_transactions: Vec<TopologyTransaction>,
    /// The combined hash, base64-encoded.
    multi_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostingParticipant {
    participant_id: String,
    permission: String,
    role: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TopologyTransaction {
    /// The transaction, base64-encoded as the wallet signs it.
    transaction: String,
    /// Its hash, base64-encoded.
    hash: String,
}

/// The command that creates the request, with the initiator's signature in
/// it. Every owner must sign, so the threshold is the owner count. The
/// signers come in the plan's owner order.
///
/// # Errors
///
/// Errors when the proposal fails its checks, the topology format is unknown,
/// the synchronizer id is empty, the initiator is not an owner, or the
/// signature does not verify.
pub fn create_proposal_command(new: &NewProposal) -> Result<Value, Error> {
    let plan = plan_party(&new.proposal)?;
    let onboarding = onboarding_transactions(&plan, topology_format(new.topology_version)?);
    let synchronizer_id = new.synchronizer_id.trim();
    if synchronizer_id.is_empty() {
        return Err(Error::MissingSynchronizer);
    }
    let initiator = plan
        .owners
        .iter()
        .find(|owner| owner.party_id == new.initiator)
        .ok_or_else(|| Error::NotAnOwner(new.initiator.clone()))?;
    let signature = new.signature.trim();
    if !verify_signature(&initiator.public_key, &onboarding.combined_hash, signature)? {
        return Err(Error::OwnerSignatureMismatch {
            namespace: initiator.namespace.clone(),
        });
    }
    let payload = create_party_payload(&plan, &new.proposal.party_hint, &onboarding)?;
    let arguments = RequestArguments {
        requester: initiator.party_id.clone(),
        request_id: format!("{REQUEST_ID_PREFIX}{}", onboarding.combined_hash),
        signers: plan.owners.iter().map(signer_of).collect(),
        supervisor: None,
        party_id: plan.party_id.clone(),
        synchronizer_id: synchronizer_id.to_owned(),
        description: None,
        payload: Variant {
            tag: CREATE_PARTY.to_owned(),
            value: serde_json::to_value(payload)?,
        },
        completion_rule: ThresholdRule {
            threshold: plan.owners.len().to_string(),
            required_keys: Vec::new(),
        },
        deadline: new.deadline.clone(),
        signatures: vec![SignatureEntry {
            signature: signature_of(&initiator.namespace, signature)?,
            added_by: initiator.party_id.clone(),
        }],
        rejected_keys: Vec::new(),
        completed_by: None,
    };
    Ok(json!({
        "CreateCommand": { "templateId": PROPOSAL_TEMPLATE_ID, "createArguments": arguments }
    }))
}

/// The command that exercises `choice` on the request `contract_id`.
///
/// # Errors
///
/// Errors when the contract id is empty, or a signature or its public key is
/// malformed.
pub fn proposal_choice_command(contract_id: &str, choice: &ProposalChoice) -> Result<Value, Error> {
    let contract_id = contract_id.trim();
    if contract_id.is_empty() {
        return Err(Error::MissingContractId);
    }
    let (name, argument) = match choice {
        ProposalChoice::Sign {
            signer,
            public_key,
            signature,
        } => {
            let key = parse_public_key(public_key.trim())?;
            let fingerprint = fingerprint_from_public_key(key.as_bytes()).to_string();
            let signature = signature_of(&fingerprint, signature)?;
            (
                "AddSignatures",
                json!({ "actor": signer, "newSignatures": [signature] }),
            )
        }
        ProposalChoice::Reject { signer } => ("Reject", json!({ "actor": signer })),
        ProposalChoice::Withdraw { actor } => ("Withdraw", json!({ "actor": actor })),
        ProposalChoice::Close { signer } => ("Close", json!({ "actor": signer })),
        ProposalChoice::MarkExecuted { actor, update_id } => {
            if update_id.trim().is_empty() {
                return Err(Error::MissingUpdateId);
            }
            (
                "MarkExecuted",
                json!({ "actor": actor, "updateId": update_id.trim(), "additionalSignatures": [] }),
            )
        }
    };
    Ok(json!({
        "ExerciseCommand": {
            "templateId": PROPOSAL_TEMPLATE_ID,
            "contractId": contract_id,
            "choice": name,
            "choiceArgument": argument,
        }
    }))
}

/// The `POST /v2/state/active-contracts` body that lists the proposals that
/// `party` sees at `offset`. The wallet gateway accepts exactly this shape,
/// with the wallet's own party.
pub fn active_proposals_request(party: &str, offset: i64) -> Value {
    let filter = json!({ "TemplateFilter": { "value": { "templateId": PROPOSAL_TEMPLATE_ID } } });
    json!({
        "activeAtOffset": offset,
        "eventFormat": {
            "filtersByParty": { party: { "cumulative": [{ "identifierFilter": filter }] } },
            "verbose": true,
        },
    })
}

/// Reads a request from the arguments of its created event.
///
/// The owners come from the signers, and the party hint, thresholds and
/// covalidators from the `CreateParty` payload. The browser builds the
/// party again from them, and accepts the request only when its party id,
/// signers, hosting and completion rule are what the dApp builds, and its
/// topology transactions and multi-hash are those of one topology format.
///
/// # Errors
///
/// Errors when the arguments do not parse, the request does not create a
/// party or names a supervisor, its parameters fail the proposal checks,
/// any of the above disagrees, the requester is not an owner, or a
/// signature or rejection names a key that is not an owner's.
pub fn parse_proposal_contract(create_argument: &Value) -> Result<ProposalContract, Error> {
    let invalid = |reason: &str| Error::InvalidProposalContract(reason.to_owned());
    let arguments = RequestArguments::deserialize(create_argument)
        .map_err(|e| Error::InvalidProposalContract(e.to_string()))?;
    if arguments.payload.tag != CREATE_PARTY {
        return Err(invalid("it does not create a party"));
    }
    // A supervisor sees the request and can add signatures, and the dApp
    // never names one. The owners would not see that role in the proposal.
    if arguments.supervisor.is_some() {
        return Err(invalid("it names a supervisor, which the dApp never sets"));
    }
    let payload = CreatePartyPayload::deserialize(&arguments.payload.value)
        .map_err(|e| Error::InvalidProposalContract(e.to_string()))?;
    let proposal = PartyProposal {
        party_hint: payload.party_hint.clone(),
        owners: arguments
            .signers
            .iter()
            .map(proposed_owner)
            .collect::<Result<_, _>>()?,
        signing_threshold: threshold(&payload.signing_threshold)?,
        namespace_threshold: threshold(&payload.namespace_threshold)?,
        confirmation_threshold: threshold(&payload.participant_threshold)?,
        covalidators: payload
            .hosting
            .iter()
            .filter(|host| host.role == COVALIDATOR)
            .map(|host| host.participant_id.clone())
            .collect(),
    };
    let plan = plan_party(&proposal)?;
    if plan.party_id != arguments.party_id {
        return Err(invalid("its owners create another party than its party id"));
    }
    check_signers(&arguments, &plan)?;
    let mut hosting = payload.hosting.clone();
    let mut expected = hosting_of(&plan);
    hosting.sort();
    expected.sort();
    if hosting != expected {
        return Err(invalid(
            "its hosts are not the owners' participants and the covalidators, each confirming",
        ));
    }
    let rule = &arguments.completion_rule;
    let every_owner = usize::try_from(threshold(&rule.threshold)?).ok() == Some(plan.owners.len());
    if !every_owner || !rule.required_keys.is_empty() {
        return Err(invalid("it does not need every owner's signature"));
    }
    check_requester(&arguments, &plan)?;
    let topology_version = TOPOLOGY_VERSIONS
        .into_iter()
        .find(|version| {
            topology_format(*version).is_ok_and(|format| {
                let onboarding = onboarding_transactions(&plan, format);
                topology_payload(&onboarding).is_ok_and(|(transactions, multi_hash)| {
                    transactions == payload.topology_transactions
                        && multi_hash == payload.multi_hash
                })
            })
        })
        .ok_or_else(|| {
            invalid("its payload is not the transactions that its parameters describe")
        })?;
    let signatures = owner_signatures(&arguments, &plan)?;
    let rejections = owner_rejections(&arguments, &plan)?;
    Ok(ProposalContract {
        initiator: arguments.requester,
        proposal,
        synchronizer_id: arguments.synchronizer_id,
        topology_version,
        deadline: arguments.deadline,
        signatures,
        rejections,
        completed_by: arguments.completed_by,
    })
}

/// Refuses a request whose signers are not exactly the owners of `plan`,
/// each with their key, party and participant, in any order.
pub(crate) fn check_signers(arguments: &RequestArguments, plan: &PartyPlan) -> Result<(), Error> {
    let identity = |signer: &Signer| {
        (
            signer.key.clone(),
            signer.party.clone(),
            signer.participant_id.clone(),
        )
    };
    let mut signers: Vec<_> = arguments.signers.iter().map(identity).collect();
    let mut expected: Vec<_> = plan
        .owners
        .iter()
        .map(|o| identity(&signer_of(o)))
        .collect();
    signers.sort();
    expected.sort();
    if signers != expected {
        return Err(Error::InvalidProposalContract(
            "its signers are not the owners' keys, parties and participants".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn check_requester(arguments: &RequestArguments, plan: &PartyPlan) -> Result<(), Error> {
    if plan
        .owners
        .iter()
        .any(|owner| owner.party_id == arguments.requester)
    {
        Ok(())
    } else {
        Err(Error::NotAnOwner(arguments.requester.clone()))
    }
}

/// The request's signatures, each named by its owner's party. Refuses a
/// signature by a key that is not an owner's, or one that is not Ed25519.
pub(crate) fn owner_signatures(
    arguments: &RequestArguments,
    plan: &PartyPlan,
) -> Result<Vec<ProposalSignature>, Error> {
    let invalid = |reason: &str| Error::InvalidProposalContract(reason.to_owned());
    arguments
        .signatures
        .iter()
        .map(|entry| {
            let signature = &entry.signature;
            let owner = owner_with_key(plan, &signature.signed_by)
                .ok_or_else(|| invalid("a signature names a key that is not an owner's"))?;
            if signature.format != SIGNATURE_FORMAT
                || signature.signing_algorithm_spec != SIGNING_ALGORITHM
            {
                return Err(invalid("a signature is not an Ed25519 signature"));
            }
            let bytes = STANDARD
                .decode(&signature.bytes)
                .map_err(|_| invalid("a signature is not base64"))?;
            Ok(ProposalSignature {
                signer: owner.party_id.clone(),
                public_key: owner.public_key.clone(),
                signature: hex::encode(bytes),
            })
        })
        .collect()
}

/// The parties of the owners who rejected the request.
pub(crate) fn owner_rejections(
    arguments: &RequestArguments,
    plan: &PartyPlan,
) -> Result<Vec<String>, Error> {
    arguments
        .rejected_keys
        .iter()
        .map(|key| {
            owner_with_key(plan, key)
                .map(|owner| owner.party_id.clone())
                .ok_or_else(|| {
                    Error::InvalidProposalContract(
                        "a rejection names a key that is not an owner's".to_owned(),
                    )
                })
        })
        .collect()
}

fn owner_with_key<'a>(plan: &'a PartyPlan, fingerprint: &str) -> Option<&'a PlannedOwner> {
    plan.owners
        .iter()
        .find(|owner| owner.namespace == fingerprint)
}

/// The request's signer for `owner`: the owner's key, party and participant.
pub(crate) fn signer_of(owner: &PlannedOwner) -> Signer {
    let spki = topology::party_signing_key(owner.key.as_bytes()).public_key;
    Signer {
        key: PublicKey {
            fingerprint: owner.namespace.clone(),
            format: KEY_FORMAT.to_owned(),
            key_data: STANDARD.encode(spki),
            key_spec: KEY_SPEC.to_owned(),
        },
        party: Some(owner.party_id.clone()),
        participant_id: Some(owner.participant.clone()),
        name: None,
    }
}

/// The owner that a signer describes. Its key is the last bytes of the
/// signer's `keyData`; the signer check compares the whole encoding.
fn proposed_owner(signer: &Signer) -> Result<ProposedOwner, Error> {
    let invalid = |reason: &str| Error::InvalidProposalContract(reason.to_owned());
    let (Some(party), Some(participant)) = (&signer.party, &signer.participant_id) else {
        return Err(invalid("an owner has no party or no participant"));
    };
    let der = STANDARD
        .decode(&signer.key.key_data)
        .map_err(|_| invalid("an owner's key is not base64"))?;
    let key = &der[der.len().saturating_sub(ED25519_KEY_LENGTH)..];
    Ok(ProposedOwner {
        party_id: party.clone(),
        public_key: hex::encode(key),
        participant: participant.clone(),
    })
}

/// Every host of `plan` with its role: the owners' participants first, then
/// the covalidators.
fn hosting_of(plan: &PartyPlan) -> Vec<HostingParticipant> {
    let role_of = |host: &str| {
        if plan.owners.iter().any(|owner| owner.participant == host) {
            OWNER_PARTICIPANT
        } else {
            COVALIDATOR
        }
    };
    let mut hosting: Vec<_> = plan
        .hosts
        .iter()
        .map(|host| HostingParticipant {
            participant_id: host.clone(),
            permission: HOST_PERMISSION.to_owned(),
            role: role_of(host).to_owned(),
        })
        .collect();
    hosting.sort_by_key(|host| host.role != OWNER_PARTICIPANT);
    hosting
}

fn create_party_payload(
    plan: &PartyPlan,
    party_hint: &str,
    onboarding: &Onboarding,
) -> Result<CreatePartyPayload, Error> {
    let (topology_transactions, multi_hash) = topology_payload(onboarding)?;
    Ok(CreatePartyPayload {
        party_hint: party_hint.to_owned(),
        namespace_threshold: plan.namespace_threshold.to_string(),
        signing_threshold: plan.signing_threshold.to_string(),
        participant_threshold: plan.confirmation_threshold.to_string(),
        hosting: hosting_of(plan),
        topology_transactions,
        multi_hash,
    })
}

/// The transactions in the order the wallet signs them, and the combined
/// hash, with every hash in base64.
fn topology_payload(onboarding: &Onboarding) -> Result<(Vec<TopologyTransaction>, String), Error> {
    let base64 = |hex_hash: &str| {
        hex::decode(hex_hash)
            .map(|bytes| STANDARD.encode(bytes))
            .map_err(|_| Error::InvalidDigest)
    };
    let transactions = onboarding
        .transactions
        .iter()
        .map(|transaction| {
            Ok(TopologyTransaction {
                transaction: transaction.transaction.clone(),
                hash: base64(&transaction.hash)?,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok((transactions, base64(&onboarding.combined_hash)?))
}

/// A hex-encoded Ed25519 signature by the key with `fingerprint`, as the
/// contract keeps it.
pub(crate) fn signature_of(fingerprint: &str, signature_hex: &str) -> Result<Signature, Error> {
    let bytes = hex::decode(signature_hex.trim())
        .ok()
        .filter(|bytes| bytes.len() == ED25519_SIGNATURE_LENGTH)
        .ok_or(Error::InvalidSignature)?;
    Ok(Signature {
        format: SIGNATURE_FORMAT.to_owned(),
        bytes: STANDARD.encode(bytes),
        signed_by: fingerprint.to_owned(),
        signing_algorithm_spec: SIGNING_ALGORITHM.to_owned(),
    })
}

pub(crate) fn threshold(text: &str) -> Result<u32, Error> {
    text.parse()
        .map_err(|_| Error::InvalidProposalContract(format!("{text} is not a threshold")))
}

#[cfg(test)]
mod tests {
    use decman_lib::canton_proto_rs::com::digitalasset::canton::protocol::v30::{
        enums::ParticipantPermission, topology_mapping::Mapping,
    };
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn fingerprint(seed: u8) -> String {
        fingerprint_from_public_key(key(seed).verifying_key().as_bytes()).to_string()
    }

    fn new_proposal(topology_version: u32) -> NewProposal {
        let proposal = PartyProposal {
            party_hint: "treasury".to_owned(),
            owners: [1_u8, 2]
                .into_iter()
                .map(|seed| ProposedOwner {
                    party_id: format!("owner-{seed}::1220{seed:02x}"),
                    public_key: hex::encode(key(seed).verifying_key().as_bytes()),
                    participant: format!("participant-{seed}::1220{seed:02x}"),
                })
                .collect(),
            signing_threshold: 2,
            namespace_threshold: 1,
            confirmation_threshold: 2,
            covalidators: vec!["covalidator::1220cc".to_owned()],
        };
        let plan = plan_party(&proposal).expect("the test proposal is valid");
        let format = topology_format(topology_version).expect("a known format");
        let hash = onboarding_transactions(&plan, format).combined_hash;
        let message = hex::decode(hash).expect("the combined hash is hex");
        NewProposal {
            proposal,
            topology_version,
            synchronizer_id: "global-domain::1220abcd".to_owned(),
            initiator: "owner-1::122001".to_owned(),
            signature: hex::encode(key(1).sign(&message).to_bytes()),
            deadline: "2026-12-15T12:00:00.000Z".to_owned(),
        }
    }

    fn create_arguments(new: &NewProposal) -> Value {
        let command = create_proposal_command(new).expect("the command builds");
        command["CreateCommand"]["createArguments"].clone()
    }

    fn base64_of_hex(hex_text: &str) -> String {
        STANDARD.encode(hex::decode(hex_text).expect("hex"))
    }

    #[test]
    fn the_create_command_encodes_the_request_for_the_json_ledger_api() {
        let new = new_proposal(31);
        let plan = plan_party(&new.proposal).expect("the test proposal is valid");
        let onboarding = onboarding_transactions(&plan, topology_format(31).expect("a format"));
        let command = create_proposal_command(&new).expect("the command builds");
        assert_eq!(command["CreateCommand"]["templateId"], PROPOSAL_TEMPLATE_ID);
        let arguments = &command["CreateCommand"]["createArguments"];
        assert_eq!(arguments.as_object().map(serde_json::Map::len), Some(13));
        assert_eq!(arguments["requester"], new.initiator);
        assert_eq!(
            arguments["requestId"],
            format!("decman-{}", onboarding.combined_hash)
        );
        let signers: Vec<Value> = plan
            .owners
            .iter()
            .map(|o| {
                let spki = topology::party_signing_key(o.key.as_bytes()).public_key;
                assert_eq!(spki.len(), 44);
                json!({
                    "key": {
                        "fingerprint": fingerprint_from_public_key(o.key.as_bytes()).to_string(),
                        "format": "CRYPTO_KEY_FORMAT_DER_X509_SUBJECT_PUBLIC_KEY_INFO",
                        "keyData": STANDARD.encode(spki),
                        "keySpec": "SIGNING_KEY_SPEC_EC_CURVE25519",
                    },
                    "party": o.party_id,
                    "participantId": o.participant,
                    "name": null,
                })
            })
            .collect();
        assert_eq!(arguments["signers"], json!(signers));
        assert_eq!(arguments["supervisor"], Value::Null);
        assert_eq!(arguments["partyId"], plan.party_id);
        assert_eq!(arguments["synchronizerId"], new.synchronizer_id);
        assert_eq!(arguments["description"], Value::Null);
        let transactions: Vec<Value> = onboarding
            .transactions
            .iter()
            .map(|t| json!({ "transaction": t.transaction, "hash": base64_of_hex(&t.hash) }))
            .collect();
        let host = |participant: &str, role: &str| json!({ "participantId": participant, "permission": "Confirmation", "role": role });
        let payload = json!({
            "tag": "CreateParty",
            "value": {
                "partyHint": "treasury",
                "namespaceThreshold": "1",
                "signingThreshold": "2",
                "participantThreshold": "2",
                "hosting": [
                    host("participant-1::122001", "OwnerParticipant"),
                    host("participant-2::122002", "OwnerParticipant"),
                    host("covalidator::1220cc", "Covalidator"),
                ],
                // Two root certificates, the namespace and the party-to-participant.
                "topologyTransactions": transactions,
                "multiHash": base64_of_hex(&onboarding.combined_hash),
            },
        });
        assert_eq!(arguments["payload"], payload);
        assert_eq!(
            arguments["completionRule"],
            json!({ "threshold": "2", "requiredKeys": [] })
        );
        assert_eq!(arguments["deadline"], new.deadline);
        let signature = json!([{
            "signature": {
                "format": "SIGNATURE_FORMAT_CONCAT",
                "bytes": base64_of_hex(&new.signature),
                "signedBy": fingerprint(1),
                "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
            },
            "addedBy": new.initiator,
        }]);
        assert_eq!(arguments["signatures"], signature);
        assert_eq!(arguments["rejectedKeys"], json!([]));
        assert_eq!(arguments["completedBy"], Value::Null);
    }

    /// The hosting that the contract shows is the hosting that the signed
    /// `PartyToParticipant` grants.
    #[test]
    fn the_hosting_is_what_the_party_to_participant_grants() {
        let new = new_proposal(30);
        let plan = plan_party(&new.proposal).expect("the test proposal is valid");
        let onboarding = onboarding_transactions(&plan, topology_format(30).expect("a format"));
        let last = onboarding.transactions.last().expect("transactions");
        let bytes = STANDARD.decode(&last.transaction).expect("base64");
        let mapping = topology::decode_transaction(&bytes)
            .expect("the transaction decodes")
            .mapping
            .and_then(|mapping| mapping.mapping);
        let Some(Mapping::PartyToParticipant(granted)) = mapping else {
            panic!("expected a party-to-participant mapping");
        };
        let mut granted: Vec<_> = granted
            .participants
            .iter()
            .map(|p| (p.participant_uid.clone(), p.permission))
            .collect();
        let mut shown: Vec<_> = hosting_of(&plan)
            .into_iter()
            .map(|h| {
                assert_eq!(h.permission, "Confirmation");
                (h.participant_id, ParticipantPermission::Confirmation as i32)
            })
            .collect();
        granted.sort();
        shown.sort();
        assert_eq!(shown, granted);
    }

    #[test]
    fn the_create_command_needs_the_initiators_signature() {
        let mut new = new_proposal(31);
        new.initiator = "eve::1220ee".to_owned();
        assert!(matches!(
            create_proposal_command(&new),
            Err(Error::NotAnOwner(_))
        ));

        let mut new = new_proposal(31);
        new.signature = new_proposal(30).signature;
        assert!(matches!(
            create_proposal_command(&new),
            Err(Error::OwnerSignatureMismatch { .. })
        ));
    }

    #[test]
    fn a_contract_reads_back_as_its_proposal_in_either_topology_format() {
        for version in TOPOLOGY_VERSIONS {
            let new = new_proposal(version);
            let contract =
                parse_proposal_contract(&create_arguments(&new)).expect("a valid contract");
            assert_eq!(contract.topology_version, version);
            assert_eq!(contract.initiator, new.initiator);
            assert_eq!(contract.synchronizer_id, new.synchronizer_id);
            assert_eq!(contract.deadline, new.deadline);
            assert_eq!(contract.signatures.len(), 1);
            assert_eq!(contract.signatures[0].signer, new.initiator);
            assert_eq!(
                contract.signatures[0].public_key,
                new.proposal.owners[0].public_key
            );
            assert_eq!(contract.signatures[0].signature, new.signature);
            assert!(contract.rejections.is_empty());
            assert_eq!(contract.completed_by, None);
            let plan = |proposal| {
                let plan = plan_party(proposal).expect("a valid proposal");
                serde_json::to_value(plan).expect("JSON")
            };
            assert_eq!(plan(&contract.proposal), plan(&new.proposal));
        }
    }

    /// Signatures and rejections name keys; the browser reads them as the
    /// owners' parties.
    #[test]
    fn signatures_and_rejections_map_to_the_owners_parties() {
        let new = new_proposal(31);
        let mut arguments = create_arguments(&new);
        arguments["rejectedKeys"] = json!([fingerprint(2)]);
        // Another order of the same signers is the same party.
        arguments["signers"]
            .as_array_mut()
            .expect("signers")
            .reverse();
        let contract = parse_proposal_contract(&arguments).expect("a valid contract");
        assert_eq!(contract.rejections, ["owner-2::122002"]);
        assert_eq!(
            json!(contract.proposal.owners[0].party_id),
            arguments["signers"][0]["party"]
        );

        let mut arguments = create_arguments(&new);
        let second = json!({
            "signature": {
                "format": "SIGNATURE_FORMAT_CONCAT",
                "bytes": STANDARD.encode([7_u8; 64]),
                "signedBy": fingerprint(2),
                "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
            },
            "addedBy": "owner-2::122002",
        });
        arguments["signatures"]
            .as_array_mut()
            .expect("signatures")
            .push(second);
        arguments["completedBy"] = json!("owner-2::122002");
        let contract = parse_proposal_contract(&arguments).expect("a valid contract");
        assert_eq!(contract.completed_by.as_deref(), Some("owner-2::122002"));
        let second = &contract.signatures[1];
        assert_eq!(second.signer, "owner-2::122002");
        assert_eq!(second.public_key, new.proposal.owners[1].public_key);
        assert_eq!(second.signature, hex::encode([7_u8; 64]));
    }

    /// The dApp creates every request without a supervisor. A request that
    /// names one, with every other field as the dApp builds it, is refused.
    #[test]
    fn a_contract_with_a_supervisor_is_refused() {
        let new = new_proposal(31);
        let mut arguments = create_arguments(&new);
        assert!(parse_proposal_contract(&arguments).is_ok());

        arguments["supervisor"] = json!("supervisor::1220ff");
        let result = parse_proposal_contract(&arguments);
        assert!(
            matches!(&result, Err(Error::InvalidProposalContract(reason)) if reason.contains("supervisor")),
            "{result:?}"
        );
    }

    #[test]
    fn a_contract_that_its_parameters_do_not_describe_is_refused() {
        let other_key = STANDARD
            .encode(topology::party_signing_key(key(3).verifying_key().as_bytes()).public_key);
        let changes = [
            ("/payload/value/namespaceThreshold", json!("2")),
            ("/payload/value/participantThreshold", json!("1")),
            ("/payload/value/hosting", json!([])),
            ("/payload/value/hosting/0/role", json!("Covalidator")),
            ("/payload/value/hosting/2/role", json!("OwnerParticipant")),
            ("/payload/value/hosting/2/permission", json!("Observation")),
            ("/payload/value/partyHint", json!("other")),
            ("/payload/value/topologyTransactions/0/hash", json!("AAAA")),
            ("/payload/value/multiHash", json!("AAAA")),
            ("/payload/tag", json!("SubmitTransaction")),
            ("/signers/0/participantId", json!("participant-9::122009")),
            ("/signers/0/participantId", Value::Null),
            ("/signers/0/party", Value::Null),
            ("/signers/0/key/fingerprint", json!("1220ff")),
            ("/signers/0/key/keyData", json!(other_key)),
            ("/signers/0/key/keySpec", json!("SIGNING_KEY_SPEC_EC_P256")),
            ("/partyId", json!("other::1220ab")),
            ("/completionRule/threshold", json!("1")),
            ("/completionRule/requiredKeys", json!([fingerprint(1)])),
            ("/requester", json!("eve::1220ee")),
            ("/signatures/0/signature/signedBy", json!("1220ff")),
            (
                "/signatures/0/signature/format",
                json!("SIGNATURE_FORMAT_DER"),
            ),
            ("/signatures/0/signature/bytes", json!("not base64")),
            ("/rejectedKeys", json!(["1220ff"])),
        ];
        let new = new_proposal(31);
        for (pointer, value) in changes {
            let mut arguments = create_arguments(&new);
            *arguments.pointer_mut(pointer).expect("the field exists") = value;
            let result = parse_proposal_contract(&arguments);
            assert!(
                matches!(
                    result,
                    Err(Error::InvalidProposalContract(_) | Error::NotAnOwner(_))
                ),
                "{pointer} gave {result:?}"
            );
        }
    }

    /// Each choice as the frontend sends it, with the argument it exercises.
    #[test]
    fn each_choice_names_its_template_choice_and_arguments() {
        let signer = "owner-1::122001";
        let public_key = hex::encode(key(1).verifying_key().as_bytes());
        let signature = hex::encode([7_u8; 64]);
        let added = json!({
            "format": "SIGNATURE_FORMAT_CONCAT",
            "bytes": STANDARD.encode([7_u8; 64]),
            "signedBy": fingerprint(1),
            "signingAlgorithmSpec": "SIGNING_ALGORITHM_SPEC_ED25519",
        });
        let cases = [
            (
                json!({ "choice": "sign", "signer": signer, "publicKey": public_key, "signature": signature }),
                "AddSignatures",
                json!({ "actor": signer, "newSignatures": [added] }),
            ),
            (
                json!({ "choice": "reject", "signer": signer }),
                "Reject",
                json!({ "actor": signer }),
            ),
            (
                json!({ "choice": "withdraw", "actor": signer }),
                "Withdraw",
                json!({ "actor": signer }),
            ),
            (
                json!({ "choice": "close", "signer": signer }),
                "Close",
                json!({ "actor": signer }),
            ),
            (
                json!({ "choice": "markExecuted", "actor": signer, "updateId": " 1220ab " }),
                "MarkExecuted",
                json!({ "actor": signer, "updateId": "1220ab", "additionalSignatures": [] }),
            ),
        ];
        for (sent, name, argument) in cases {
            let choice = ProposalChoice::deserialize(&sent).expect("a choice");
            let command = proposal_choice_command(" 00abcd ", &choice).expect("the command builds");
            let expected = json!({ "ExerciseCommand": {
                "templateId": PROPOSAL_TEMPLATE_ID,
                "contractId": "00abcd",
                "choice": name,
                "choiceArgument": argument,
            }});
            assert_eq!(command, expected);
        }
        let withdraw = ProposalChoice::Withdraw {
            actor: signer.to_owned(),
        };
        assert!(matches!(
            proposal_choice_command(" ", &withdraw),
            Err(Error::MissingContractId)
        ));
        let executed = ProposalChoice::MarkExecuted {
            actor: signer.to_owned(),
            update_id: " ".to_owned(),
        };
        assert!(matches!(
            proposal_choice_command("00abcd", &executed),
            Err(Error::MissingUpdateId)
        ));
        let sign = |public_key: &str, signature: &str| ProposalChoice::Sign {
            signer: signer.to_owned(),
            public_key: public_key.to_owned(),
            signature: signature.to_owned(),
        };
        assert!(matches!(
            proposal_choice_command("00abcd", &sign("abcd", &signature)),
            Err(Error::InvalidPublicKey)
        ));
        assert!(matches!(
            proposal_choice_command("00abcd", &sign(&public_key, "abcd")),
            Err(Error::InvalidSignature)
        ));
    }

    #[test]
    fn the_read_has_the_shape_that_the_wallet_gateway_accepts() {
        let expected = json!({
            "activeAtOffset": 42,
            "eventFormat": {
                "filtersByParty": { "owner-1::122001": { "cumulative": [{ "identifierFilter": {
                    "TemplateFilter": { "value": { "templateId": PROPOSAL_TEMPLATE_ID } }
                } }] } },
                "verbose": true,
            },
        });
        assert_eq!(active_proposals_request("owner-1::122001", 42), expected);
    }
}
