//! The `MultiSigProposal` contract, through which the owners of a new party
//! agree on the ledger: the commands that create it and exercise its choices,
//! the read that lists it, and the check that turns a contract back into a
//! proposal.
//!
//! The values follow the JSON Ledger API v2 encoding: a Daml `Int` is a
//! string, an empty `Optional` is `null`, an enum is its constructor's name,
//! and a `Time` is an ISO 8601 string.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Error, PartyProposal, ProposedOwner,
    onboarding::{onboarding_transactions, topology_format},
    plan_party,
    signature::verify_signature,
};

/// The template by package name, so that every version of the package matches.
pub const PROPOSAL_TEMPLATE_ID: &str =
    "#decman-multisig-proposal-v1:DecMan.MultiSigProposal:MultiSigProposal";

const PARTY_CREATION: &str = "PartyCreation";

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

/// A choice on a proposal contract, with its arguments.
#[derive(Debug, Deserialize)]
#[serde(tag = "choice", rename_all = "camelCase")]
pub enum ProposalChoice {
    Sign { signer: String, signature: String },
    Reject { signer: String },
    Withdraw,
    Close { signer: String },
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
    pub rejections: Vec<String>,
    pub completed_by: Option<String>,
}

/// One owner's signature on the combined hash, as the contract keeps it.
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
struct ProposalArguments {
    initiator: String,
    kind: String,
    /// The topology transactions, base64-encoded as the wallet signs them.
    payload: Vec<String>,
    synchronizer_id: String,
    subject_party: String,
    signers: Vec<Signer>,
    threshold: String,
    creation: Option<CreationParams>,
    deadline: String,
    signatures: Vec<ProposalSignature>,
    rejections: Vec<String>,
    completed_by: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Signer {
    party: String,
    /// The owner's raw Ed25519 public key, hex-encoded.
    public_key: String,
    participant: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreationParams {
    signing_threshold: String,
    namespace_threshold: String,
    confirmation_threshold: String,
    covalidators: Vec<String>,
}

/// The command that creates the proposal contract, with the initiator's
/// signature in it. Every owner must sign, so the threshold is the owner
/// count. The signers come in the plan's owner order.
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
    let arguments = ProposalArguments {
        initiator: initiator.party_id.clone(),
        kind: PARTY_CREATION.to_owned(),
        payload: onboarding
            .transactions
            .into_iter()
            .map(|transaction| transaction.transaction)
            .collect(),
        synchronizer_id: synchronizer_id.to_owned(),
        subject_party: plan.party_id.clone(),
        signers: plan
            .owners
            .iter()
            .map(|owner| Signer {
                party: owner.party_id.clone(),
                public_key: owner.public_key.clone(),
                participant: owner.participant.clone(),
            })
            .collect(),
        threshold: plan.owners.len().to_string(),
        creation: Some(CreationParams {
            signing_threshold: plan.signing_threshold.to_string(),
            namespace_threshold: plan.namespace_threshold.to_string(),
            confirmation_threshold: plan.confirmation_threshold.to_string(),
            covalidators: new.proposal.covalidators.clone(),
        }),
        deadline: new.deadline.clone(),
        signatures: vec![ProposalSignature {
            signer: initiator.party_id.clone(),
            public_key: initiator.public_key.clone(),
            signature: signature.to_owned(),
        }],
        rejections: Vec::new(),
        completed_by: None,
    };
    Ok(json!({
        "CreateCommand": { "templateId": PROPOSAL_TEMPLATE_ID, "createArguments": arguments }
    }))
}

/// The command that exercises `choice` on the proposal contract `contract_id`.
///
/// # Errors
///
/// Errors when the contract id is empty.
pub fn proposal_choice_command(contract_id: &str, choice: &ProposalChoice) -> Result<Value, Error> {
    let contract_id = contract_id.trim();
    if contract_id.is_empty() {
        return Err(Error::MissingContractId);
    }
    let (name, argument) = match choice {
        ProposalChoice::Sign { signer, signature } => (
            "MultiSigProposal_Sign",
            json!({ "signer": signer, "signature": signature }),
        ),
        ProposalChoice::Reject { signer } => {
            ("MultiSigProposal_Reject", json!({ "signer": signer }))
        }
        ProposalChoice::Withdraw => ("MultiSigProposal_Withdraw", json!({})),
        ProposalChoice::Close { signer } => ("MultiSigProposal_Close", json!({ "signer": signer })),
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

/// Reads a proposal contract from the arguments of its created event.
///
/// The party's name comes from `subjectParty`, the owners from `signers`, and
/// the thresholds and covalidators from `creation`. The browser builds the
/// topology transactions from them again, and accepts the contract only when
/// the transactions in one topology format are its payload.
///
/// # Errors
///
/// Errors when the arguments do not parse, the contract does not create a
/// party, its parameters fail the proposal checks or disagree with its
/// subject, threshold or initiator, or its payload is not the rebuilt
/// transactions.
pub fn parse_proposal_contract(create_argument: &Value) -> Result<ProposalContract, Error> {
    let invalid = |reason: &str| Error::InvalidProposalContract(reason.to_owned());
    let arguments = ProposalArguments::deserialize(create_argument)
        .map_err(|e| Error::InvalidProposalContract(e.to_string()))?;
    let creation = match (arguments.kind.as_str(), arguments.creation) {
        (PARTY_CREATION, Some(creation)) => creation,
        _ => return Err(invalid("it does not create a party")),
    };
    let (party_hint, _) = arguments
        .subject_party
        .split_once("::")
        .ok_or_else(|| invalid("its subject is not a party id"))?;
    let proposal = PartyProposal {
        party_hint: party_hint.to_owned(),
        owners: arguments
            .signers
            .into_iter()
            .map(|signer| ProposedOwner {
                party_id: signer.party,
                public_key: signer.public_key,
                participant: signer.participant,
            })
            .collect(),
        signing_threshold: threshold(&creation.signing_threshold)?,
        namespace_threshold: threshold(&creation.namespace_threshold)?,
        confirmation_threshold: threshold(&creation.confirmation_threshold)?,
        covalidators: creation.covalidators,
    };
    let plan = plan_party(&proposal)?;
    if plan.party_id != arguments.subject_party {
        return Err(invalid("its owners create another party than its subject"));
    }
    if usize::try_from(threshold(&arguments.threshold)?).ok() != Some(plan.owners.len()) {
        return Err(invalid("it does not need every owner's signature"));
    }
    if !plan
        .owners
        .iter()
        .any(|owner| owner.party_id == arguments.initiator)
    {
        return Err(Error::NotAnOwner(arguments.initiator));
    }
    let topology_version = TOPOLOGY_VERSIONS
        .into_iter()
        .find(|version| {
            topology_format(*version).is_ok_and(|format| {
                let onboarding = onboarding_transactions(&plan, format);
                let rebuilt = onboarding.transactions.iter().map(|t| &t.transaction);
                rebuilt.eq(&arguments.payload)
            })
        })
        .ok_or_else(|| {
            invalid("its payload is not the transactions that its parameters describe")
        })?;
    Ok(ProposalContract {
        initiator: arguments.initiator,
        proposal,
        synchronizer_id: arguments.synchronizer_id,
        topology_version,
        deadline: arguments.deadline,
        signatures: arguments.signatures,
        rejections: arguments.rejections,
        completed_by: arguments.completed_by,
    })
}

fn threshold(text: &str) -> Result<u32, Error> {
    text.parse()
        .map_err(|_| Error::InvalidProposalContract(format!("{text} is not a threshold")))
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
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

    #[test]
    fn the_create_command_encodes_the_contract_for_the_json_ledger_api() {
        let new = new_proposal(31);
        let plan = plan_party(&new.proposal).expect("the test proposal is valid");
        let command = create_proposal_command(&new).expect("the command builds");
        assert_eq!(command["CreateCommand"]["templateId"], PROPOSAL_TEMPLATE_ID);
        let arguments = &command["CreateCommand"]["createArguments"];
        assert_eq!(arguments.as_object().map(serde_json::Map::len), Some(12));
        assert_eq!(arguments["initiator"], new.initiator);
        assert_eq!(arguments["kind"], "PartyCreation");
        // Two root certificates, the namespace and the party-to-participant.
        assert_eq!(arguments["payload"].as_array().map(Vec::len), Some(4));
        assert_eq!(arguments["synchronizerId"], new.synchronizer_id);
        assert_eq!(arguments["subjectParty"], plan.party_id);
        let signers: Vec<Value> = plan
            .owners
            .iter()
            .map(|o| json!({ "party": o.party_id, "publicKey": o.public_key, "participant": o.participant }))
            .collect();
        assert_eq!(arguments["signers"], json!(signers));
        assert_eq!(arguments["threshold"], "2");
        let creation = json!({
            "signingThreshold": "2",
            "namespaceThreshold": "1",
            "confirmationThreshold": "2",
            "covalidators": ["covalidator::1220cc"],
        });
        assert_eq!(arguments["creation"], creation);
        assert_eq!(arguments["deadline"], new.deadline);
        let signature = json!([{
            "signer": new.initiator,
            "publicKey": new.proposal.owners[0].public_key,
            "signature": new.signature,
        }]);
        assert_eq!(arguments["signatures"], signature);
        assert_eq!(arguments["rejections"], json!([]));
        assert_eq!(arguments["completedBy"], Value::Null);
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
            assert_eq!(contract.signatures[0].signature, new.signature);
            let plan = |proposal| {
                let plan = plan_party(proposal).expect("a valid proposal");
                serde_json::to_value(plan).expect("JSON")
            };
            assert_eq!(plan(&contract.proposal), plan(&new.proposal));
        }
    }

    #[test]
    fn a_contract_that_its_parameters_do_not_describe_is_refused() {
        let changes = [
            ("/creation/namespaceThreshold", json!("2")),
            ("/creation/covalidators", json!([])),
            ("/signers/0/participant", json!("participant-9::122009")),
            ("/subjectParty", json!("other::1220ab")),
            ("/threshold", json!("1")),
            ("/initiator", json!("eve::1220ee")),
            ("/kind", json!("TopologyChange")),
            ("/creation", Value::Null),
            ("/payload/0", json!("AAAA")),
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
        let cases = [
            (
                "sign",
                "MultiSigProposal_Sign",
                json!({ "signer": signer, "signature": "ab" }),
            ),
            (
                "reject",
                "MultiSigProposal_Reject",
                json!({ "signer": signer }),
            ),
            ("withdraw", "MultiSigProposal_Withdraw", json!({})),
            (
                "close",
                "MultiSigProposal_Close",
                json!({ "signer": signer }),
            ),
        ];
        for (tag, name, argument) in cases {
            let mut sent = argument.clone();
            sent["choice"] = json!(tag);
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
        assert!(matches!(
            proposal_choice_command(" ", &ProposalChoice::Withdraw),
            Err(Error::MissingContractId)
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
