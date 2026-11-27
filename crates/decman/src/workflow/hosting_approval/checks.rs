//! The structure checks a hosting proposal passes before this node signs it.
//!
//! Every check here is pure. The caller reads the listing, the stored bytes,
//! the namespace definition, the head state and this node's vault, and hands
//! them in. Each check runs on the decoded bytes of the exact transaction
//! whose hash the node would authorize, so the node never signs a transaction
//! it did not check.
//!
//! A proposal ends in one of three outcomes. It passes, it waits for more
//! owner signatures, or it fails a check. Only a failure is terminal: the
//! owners may still add their signatures to a waiting proposal.

use std::collections::HashSet;

use canton_proto_rs::com::digitalasset::canton::{
    crypto::v30::{SigningKeyUsage, SigningKeysWithThreshold},
    protocol::v30::{
        DecentralizedNamespaceDefinition, PartyToParticipant, SignedTopologyTransaction,
        TopologyTransaction,
    },
};
use common::api::{ExternalPartyHost, HostingRequestDetails};

use crate::{
    server::permission_from_proto,
    signing::key_store::topology_transaction_hash,
    utils,
    workflow::{
        external_party::steps::{
            OnboardingParty, ThresholdCap, check_key_usage, check_onboarding_mapping,
        },
        topology::ListedProposal,
        topology_version,
    },
};

/// Shown when every host must confirm, because no host can then leave alone.
pub const EVERY_HOST_MUST_CONFIRM: &str = "The confirmation threshold equals the number of \
     hosts, so no host can stop hosting the party on its own key";

/// What the checks read for one proposal.
pub struct CheckInput<'a> {
    pub this_participant: &'a str,
    /// The proposal as `ListPartyToParticipant` reports it.
    pub listed: &'a ListedProposal,
    /// The pending proposal the store holds under the listed hash, if found.
    pub stored: Option<&'a SignedTopologyTransaction>,
    /// The decentralized namespace definition in force for the party's
    /// namespace. `None` means a single-key namespace.
    pub definition: Option<&'a DecentralizedNamespaceDefinition>,
    /// The party's `PartyToParticipant` in force, if any.
    pub head: Option<&'a TopologyTransaction>,
    /// The owners this node holds a key for, from
    /// [`crate::workflow::signing_keys::namespaces_held`].
    pub held: &'a [String],
}

/// The result of the checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every check passed.
    Valid,
    /// The structure is valid, but the owners have not all signed yet.
    Waiting(String),
    /// A check failed. The node never signs this transaction.
    Invalid(String),
}

/// The outcome, and the proposal decoded for the operator.
#[derive(Clone, Debug)]
pub struct Checked {
    pub details: HostingRequestDetails,
    pub outcome: Outcome,
}

/// The owners of a party's namespace and how many of them must sign.
///
/// A decentralized namespace has the owners of its definition. A single-key
/// namespace has one owner: the key whose fingerprint is the namespace.
pub fn owners_of(
    party_id: &str,
    definition: Option<&DecentralizedNamespaceDefinition>,
) -> (Vec<String>, u32) {
    match definition {
        Some(definition) => {
            let owners = definition.owners.clone();
            // Canton keeps the threshold at 1 or more. A malformed one asks
            // for every owner rather than for none.
            let threshold = u32::try_from(definition.threshold)
                .ok()
                .filter(|threshold| *threshold >= 1)
                .unwrap_or_else(|| u32::try_from(owners.len()).unwrap_or(u32::MAX));
            (owners, threshold)
        }
        None => (
            party_id
                .rsplit_once("::")
                .map(|(_, namespace)| vec![namespace.to_string()])
                .unwrap_or_default(),
            1,
        ),
    }
}

/// Run every check on one proposal.
pub fn check(input: &CheckInput<'_>) -> Checked {
    let mut details = describe(input);
    let outcome = match run(input, &mut details) {
        Ok(outcome) => outcome,
        Err(reason) => Outcome::Invalid(reason),
    };
    Checked { details, outcome }
}

/// The decoded content, from the listing. The listing always decodes, even
/// when the stored bytes do not.
fn describe(input: &CheckInput<'_>) -> HostingRequestDetails {
    let mapping = &input.listed.mapping;
    let (owners, owner_threshold) = owners_of(&mapping.party, input.definition);
    let keys = mapping.party_signing_keys.as_ref();
    let warning = (usize::try_from(mapping.threshold).ok() == Some(mapping.participants.len()))
        .then(|| EVERY_HOST_MUST_CONFIRM.to_string());
    HostingRequestDetails {
        party_id: mapping.party.clone(),
        serial: input.listed.serial,
        owners,
        owner_threshold,
        owner_signatures: Vec::new(),
        hosts: mapping
            .participants
            .iter()
            .map(|host| ExternalPartyHost {
                participant_uid: host.participant_uid.clone(),
                permission: permission_from_proto(host.permission),
            })
            .collect(),
        confirmation_threshold: mapping.threshold,
        signing_keys: keys
            .map(|keys| {
                keys.keys
                    .iter()
                    .map(|key| utils::compute_fingerprint(key).to_string())
                    .collect()
            })
            .unwrap_or_default(),
        signing_threshold: keys.map_or(0, |keys| keys.threshold),
        warning,
    }
}

fn run(input: &CheckInput<'_>, details: &mut HostingRequestDetails) -> Result<Outcome, String> {
    let listed = input.listed;
    let Some(stored) = input.stored else {
        return Ok(Outcome::Waiting(
            "the store does not hold the listed proposal yet".to_string(),
        ));
    };
    if topology_transaction_hash(&stored.transaction) != listed.transaction_hash {
        return Err("the stored bytes do not have the listed transaction hash".to_string());
    }
    let transaction = topology_version::decode_transaction(&stored.transaction)
        .map_err(|e| format!("the proposal is not a topology transaction: {e:#}"))?;

    let p2p = check_onboarding_mapping(
        &OnboardingParty {
            this_participant: input.this_participant,
            party_id: &listed.mapping.party,
            party_source: "the party the listing names",
        },
        "the proposal",
        &transaction,
        ThresholdCap::AllHosts,
    )
    .map_err(|e| format!("{e:#}"))?;
    if *p2p != listed.mapping || transaction.serial != listed.serial {
        return Err("the stored proposal differs from the listed one".to_string());
    }
    let keys = check_signing_keys(p2p).map_err(|e| format!("{e:#}"))?;

    // The checks above take one field at a time. This refuses a field that a
    // later Canton version adds to the mapping, so it cannot ride along.
    let expected = PartyToParticipant {
        party: listed.mapping.party.clone(),
        threshold: p2p.threshold,
        participants: p2p.participants.clone(),
        party_signing_keys: Some(SigningKeysWithThreshold {
            keys: keys.keys.clone(),
            threshold: keys.threshold,
        }),
    };
    if *p2p != expected {
        return Err(
            "the proposal carries fields beyond a plain external-party PartyToParticipant"
                .to_string(),
        );
    }

    if let Some(head) = input.head {
        return Err(format!(
            "{party} already has a PartyToParticipant in force at serial {serial}; this node \
             approves only a new party",
            party = listed.mapping.party,
            serial = head.serial
        ));
    }

    if let Some(owner) = input.held.first() {
        return Err(format!(
            "this node holds a key of {owner}, which owns the namespace of {party}; its \
             signature would also count as that owner's approval",
            party = listed.mapping.party
        ));
    }

    let signers = signers(stored, &listed.transaction_hash, &listed.signed_by);
    details.owner_signatures = details
        .owners
        .iter()
        .filter(|owner| signers.contains(owner.as_str()))
        .cloned()
        .collect();
    let signed = details.owner_signatures.len();
    let needed = details.owner_threshold as usize;
    if signed < needed {
        return Ok(Outcome::Waiting(format!(
            "{signed} of the {needed} owner signatures the namespace needs are present"
        )));
    }
    Ok(Outcome::Valid)
}

/// A party's signing keys: at least one, none twice, each able to sign
/// transactions, at a threshold the keys can meet.
fn check_signing_keys(p2p: &PartyToParticipant) -> anyhow::Result<&SigningKeysWithThreshold> {
    let Some(keys) = p2p
        .party_signing_keys
        .as_ref()
        .filter(|keys| !keys.keys.is_empty())
    else {
        anyhow::bail!("the proposal carries no party signing keys");
    };
    let mut seen = HashSet::with_capacity(keys.keys.len());
    for key in &keys.keys {
        let fingerprint = utils::compute_fingerprint(key);
        if !seen.insert(fingerprint.clone()) {
            anyhow::bail!("the proposal lists the party signing key {fingerprint} twice");
        }
        // Without Protocol usage the key can never sign for the party.
        check_key_usage(
            "the proposal",
            &format!("the party signing key {fingerprint}"),
            key,
            &[SigningKeyUsage::Protocol],
        )?;
    }
    let max_threshold = u32::try_from(keys.keys.len()).unwrap_or(u32::MAX);
    if keys.threshold < 1 || keys.threshold > max_threshold {
        anyhow::bail!(
            "the proposal has signing threshold {t}, which must be between 1 and \
             {max_threshold} (the number of party signing keys)",
            t = keys.threshold
        );
    }
    Ok(keys)
}

/// The keys that signed the proposal, as both the stored bytes and the
/// listing report them.
///
/// A signature counts from either field of the stored transaction. A
/// multi-transaction signature counts only when it covers this hash. Canton
/// verified the stored signatures; requiring the listing to agree keeps a
/// signer out that only one of the two reads reports.
fn signers<'a>(
    stored: &'a SignedTopologyTransaction,
    hash: &[u8],
    listed: &[String],
) -> HashSet<&'a str> {
    stored
        .signatures
        .iter()
        .chain(
            stored
                .multi_transaction_signatures
                .iter()
                .filter(|multi| multi.transaction_hashes.iter().any(|h| h == hash))
                .flat_map(|multi| multi.signatures.iter()),
        )
        .map(|signature| signature.signed_by.as_str())
        .filter(|signer| listed.iter().any(|l| l == signer))
        .collect()
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::{
        crypto::v30::{Signature, SigningPublicKey},
        protocol::v30::{
            MultiTransactionSignatures, TopologyMapping,
            enums::{ParticipantPermission, TopologyChangeOp},
            party_to_participant::{HostingParticipant, hosting_participant},
            topology_mapping,
        },
        version::v1::{UntypedVersionedMessage, untyped_versioned_message},
    };
    use prost::Message as _;

    use super::*;
    use crate::workflow::external_party::steps::party_signing_key;

    fn participant(tag: u8) -> String {
        format!("participant-{tag}::1220{}", format!("{tag:02x}").repeat(32))
    }

    fn owner(tag: u8) -> String {
        format!("1220{}", format!("e{tag}").repeat(32))
    }

    fn namespace() -> String {
        format!("1220{}", "dd".repeat(32))
    }

    fn party() -> String {
        format!("dapp-party::{}", namespace())
    }

    fn hosting(tag: u8, permission: ParticipantPermission) -> HostingParticipant {
        HostingParticipant {
            participant_uid: participant(tag),
            permission: permission as i32,
            onboarding: None,
        }
    }

    fn signing_keys(count: u8) -> Vec<SigningPublicKey> {
        (1..=count).map(|i| party_signing_key(&[i; 32])).collect()
    }

    /// A party with `key_count` signing keys at `signing_threshold`, hosted
    /// on participants 1..=3 at confirmation threshold 2.
    fn mapping(key_count: u8, signing_threshold: u32) -> PartyToParticipant {
        PartyToParticipant {
            party: party(),
            threshold: 2,
            participants: vec![
                hosting(1, ParticipantPermission::Confirmation),
                hosting(2, ParticipantPermission::Confirmation),
                hosting(3, ParticipantPermission::Confirmation),
            ],
            party_signing_keys: Some(SigningKeysWithThreshold {
                keys: signing_keys(key_count),
                threshold: signing_threshold,
            }),
        }
    }

    fn encode(transaction: &TopologyTransaction) -> Vec<u8> {
        UntypedVersionedMessage {
            wrapper: Some(untyped_versioned_message::Wrapper::Data(
                transaction.encode_to_vec(),
            )),
            version: 30,
        }
        .encode_to_vec()
    }

    fn transaction(mapping: topology_mapping::Mapping, serial: u32) -> TopologyTransaction {
        TopologyTransaction {
            operation: TopologyChangeOp::AddReplace as i32,
            serial,
            mapping: Some(TopologyMapping {
                mapping: Some(mapping),
            }),
        }
    }

    fn signature(signed_by: &str) -> Signature {
        Signature {
            signed_by: signed_by.to_string(),
            ..Default::default()
        }
    }

    /// One proposal as the listing and the store both report it.
    struct Proposal {
        listed: ListedProposal,
        stored: SignedTopologyTransaction,
    }

    impl Proposal {
        /// `mapping` at serial 1, signed one transaction at a time by `signers`.
        fn of(mapping: PartyToParticipant, signers: &[String]) -> Self {
            Self::of_transaction(
                mapping.clone(),
                transaction(topology_mapping::Mapping::PartyToParticipant(mapping), 1),
                signers,
            )
        }

        /// A listing of `listed`, whose stored bytes carry `transaction`.
        fn of_transaction(
            listed: PartyToParticipant,
            transaction: TopologyTransaction,
            signers: &[String],
        ) -> Self {
            let bytes = encode(&transaction);
            Self {
                listed: ListedProposal {
                    mapping: listed,
                    serial: transaction.serial,
                    transaction_hash: topology_transaction_hash(&bytes),
                    signed_by: signers.to_vec(),
                },
                stored: SignedTopologyTransaction {
                    transaction: bytes,
                    signatures: signers.iter().map(|s| signature(s)).collect(),
                    proposal: true,
                    multi_transaction_signatures: vec![],
                },
            }
        }
    }

    fn definition() -> DecentralizedNamespaceDefinition {
        DecentralizedNamespaceDefinition {
            decentralized_namespace: namespace(),
            threshold: 2,
            owners: vec![owner(1), owner(2), owner(3)],
        }
    }

    fn two_owners() -> Vec<String> {
        vec![owner(1), owner(2)]
    }

    /// Check `proposal` as participant 1 under the 2-of-3 namespace, with no
    /// mapping in force and no owner key held.
    fn check_2_of_3(proposal: &Proposal) -> Checked {
        let definition = definition();
        check(&CheckInput {
            this_participant: &participant(1),
            listed: &proposal.listed,
            stored: Some(&proposal.stored),
            definition: Some(&definition),
            head: None,
            held: &[],
        })
    }

    fn invalid(proposal: &Proposal) -> String {
        match check_2_of_3(proposal).outcome {
            Outcome::Invalid(reason) => reason,
            other => panic!("expected the proposal to be invalid, got {other:?}"),
        }
    }

    fn assert_valid(proposal: &Proposal) {
        let outcome = check_2_of_3(proposal).outcome;
        assert_eq!(outcome, Outcome::Valid);
    }

    #[test]
    fn accepts_any_number_of_signing_keys_at_any_threshold() {
        for (keys, thresholds) in [
            (1, &[1][..]),
            (2, &[1, 2]),
            (3, &[1, 2, 3]),
            (10, &[1, 5, 10]),
        ] {
            for &threshold in thresholds {
                let outcome =
                    check_2_of_3(&Proposal::of(mapping(keys, threshold), &two_owners())).outcome;
                assert_eq!(outcome, Outcome::Valid, "{keys} keys at {threshold}");
            }
        }
    }

    #[test]
    fn the_details_describe_the_proposal() {
        let checked = check_2_of_3(&Proposal::of(mapping(3, 2), &two_owners()));
        let details = checked.details;
        assert_eq!(details.party_id, party());
        assert_eq!(details.serial, 1);
        assert_eq!(details.owners, vec![owner(1), owner(2), owner(3)]);
        assert_eq!(details.owner_threshold, 2);
        assert_eq!(details.owner_signatures, two_owners());
        assert_eq!(details.hosts.len(), 3);
        assert_eq!(details.hosts[0].participant_uid, participant(1));
        assert_eq!(details.confirmation_threshold, 2);
        assert_eq!(details.signing_keys.len(), 3);
        assert_eq!(details.signing_threshold, 2);
        assert_eq!(details.warning, None);
    }

    #[test]
    fn refuses_bytes_whose_hash_differs_from_the_listing() {
        let mut proposal = Proposal::of(mapping(2, 2), &two_owners());
        proposal.listed.transaction_hash = vec![0x12, 0x20, 0x00];
        assert!(invalid(&proposal).contains("listed transaction hash"));
    }

    #[test]
    fn refuses_stored_bytes_that_differ_from_the_listed_mapping() {
        let mut other = mapping(2, 2);
        other.threshold = 1;
        let proposal = Proposal::of_transaction(
            mapping(2, 2),
            transaction(topology_mapping::Mapping::PartyToParticipant(other), 1),
            &two_owners(),
        );
        assert!(invalid(&proposal).contains("differs from the listed one"));
    }

    #[test]
    fn refuses_bytes_that_are_not_a_topology_transaction() {
        let mut proposal = Proposal::of(mapping(2, 2), &two_owners());
        proposal.stored.transaction = b"not a transaction".to_vec();
        proposal.listed.transaction_hash = topology_transaction_hash(&proposal.stored.transaction);
        assert!(invalid(&proposal).contains("not a topology transaction"));
    }

    #[test]
    fn a_proposal_the_store_does_not_hold_yet_waits() {
        let proposal = Proposal::of(mapping(2, 2), &two_owners());
        let definition = definition();
        let checked = check(&CheckInput {
            this_participant: &participant(1),
            listed: &proposal.listed,
            stored: None,
            definition: Some(&definition),
            head: None,
            held: &[],
        });
        assert!(matches!(checked.outcome, Outcome::Waiting(_)));
    }

    #[test]
    fn refuses_an_operation_other_than_add_replace() {
        let mut removal = transaction(
            topology_mapping::Mapping::PartyToParticipant(mapping(2, 2)),
            1,
        );
        removal.operation = TopologyChangeOp::Remove as i32;
        let proposal = Proposal::of_transaction(mapping(2, 2), removal, &two_owners());
        assert!(invalid(&proposal).contains("ADD_REPLACE"));
    }

    /// Serial 1 creates the party. A later serial changes one that exists.
    #[test]
    fn refuses_a_serial_other_than_one() {
        let later = transaction(
            topology_mapping::Mapping::PartyToParticipant(mapping(2, 2)),
            2,
        );
        let proposal = Proposal::of_transaction(mapping(2, 2), later, &two_owners());
        assert!(invalid(&proposal).contains("serial 1"));
    }

    #[test]
    fn refuses_a_mapping_that_is_not_party_to_participant() {
        let other = transaction(
            topology_mapping::Mapping::DecentralizedNamespaceDefinition(definition()),
            1,
        );
        let proposal = Proposal::of_transaction(mapping(2, 2), other, &two_owners());
        assert!(invalid(&proposal).contains("PartyToParticipant"));
    }

    /// Submission permission lets a host act for the party.
    #[test]
    fn refuses_submission_permission() {
        let mut submitting = mapping(2, 2);
        submitting.participants[0] = hosting(1, ParticipantPermission::Submission);
        assert!(invalid(&Proposal::of(submitting, &two_owners())).contains("Confirmation"));
        assert_valid(&Proposal::of(mapping(2, 2), &two_owners()));
    }

    /// Other hosts are shown, not trusted: any host at Submission is refused.
    #[test]
    fn refuses_submission_permission_for_another_host() {
        let mut submitting = mapping(2, 2);
        submitting.participants[2] = hosting(3, ParticipantPermission::Submission);
        assert!(invalid(&Proposal::of(submitting, &two_owners())).contains("Confirmation"));
    }

    /// A new party has no contracts to replicate, so no host carries a marker.
    #[test]
    fn refuses_an_onboarding_marker() {
        let mut marked = mapping(2, 2);
        marked.participants[0].onboarding = Some(hosting_participant::Onboarding {});
        assert!(invalid(&Proposal::of(marked, &two_owners())).contains("onboarding details"));
    }

    #[test]
    fn refuses_a_host_listed_twice() {
        let mut twice = mapping(2, 2);
        twice.participants[2] = hosting(1, ParticipantPermission::Confirmation);
        assert!(invalid(&Proposal::of(twice, &two_owners())).contains("twice"));
    }

    #[test]
    fn refuses_a_proposal_that_does_not_name_this_participant() {
        let mut elsewhere = mapping(2, 2);
        elsewhere.participants[0] = hosting(4, ParticipantPermission::Confirmation);
        assert!(
            invalid(&Proposal::of(elsewhere, &two_owners()))
                .contains("does not name this participant")
        );
    }

    #[test]
    fn refuses_a_confirmation_threshold_out_of_range() {
        for threshold in [0, 4] {
            let mut out_of_range = mapping(2, 2);
            out_of_range.threshold = threshold;
            assert!(
                invalid(&Proposal::of(out_of_range, &two_owners()))
                    .contains("confirmation threshold"),
                "confirmation threshold {threshold}"
            );
        }
    }

    /// Every host may be required to confirm. The operator is warned, because
    /// no host can then leave on its own key.
    #[test]
    fn accepts_every_host_confirming_with_a_warning() {
        let mut every_host = mapping(2, 2);
        every_host.threshold = 3;
        let checked = check_2_of_3(&Proposal::of(every_host, &two_owners()));
        assert_eq!(checked.outcome, Outcome::Valid);
        assert_eq!(
            checked.details.warning.as_deref(),
            Some(EVERY_HOST_MUST_CONFIRM)
        );
    }

    #[test]
    fn refuses_a_party_without_signing_keys() {
        let mut none = mapping(2, 2);
        none.party_signing_keys = None;
        assert!(invalid(&Proposal::of(none, &two_owners())).contains("no party signing keys"));
        let empty = mapping(0, 0);
        assert!(invalid(&Proposal::of(empty, &two_owners())).contains("no party signing keys"));
    }

    /// One key listed twice would count twice toward the signing threshold.
    #[test]
    fn refuses_a_signing_key_listed_twice() {
        let mut twice = mapping(2, 2);
        if let Some(keys) = twice.party_signing_keys.as_mut() {
            let mut copy = keys.keys[0].clone();
            copy.usage.reverse();
            keys.keys[1] = copy;
        }
        assert!(invalid(&Proposal::of(twice, &two_owners())).contains("twice"));
    }

    /// A key without Protocol usage can never sign a transaction of the party.
    #[test]
    fn refuses_a_signing_key_without_protocol_usage() {
        let mut namespace_only = mapping(3, 2);
        if let Some(keys) = namespace_only.party_signing_keys.as_mut() {
            keys.keys[1].usage = vec![SigningKeyUsage::Namespace as i32];
        }
        assert!(invalid(&Proposal::of(namespace_only, &two_owners())).contains("missing Protocol"));
    }

    /// The owners' root keys authorize the party's topology, so its signing
    /// keys need Protocol usage alone.
    #[test]
    fn accepts_signing_keys_with_protocol_usage_alone() {
        let mut protocol_only = mapping(3, 2);
        if let Some(keys) = protocol_only.party_signing_keys.as_mut() {
            for key in &mut keys.keys {
                key.usage = vec![SigningKeyUsage::Protocol as i32];
            }
        }
        assert_valid(&Proposal::of(protocol_only, &two_owners()));
    }

    #[test]
    fn refuses_a_signing_threshold_out_of_range() {
        for threshold in [0, 4] {
            assert!(
                invalid(&Proposal::of(mapping(3, threshold), &two_owners()))
                    .contains("signing threshold"),
                "signing threshold {threshold}"
            );
        }
    }

    /// Onboarding creates a party. A mapping in force means the party exists.
    #[test]
    fn refuses_a_party_with_a_mapping_in_force() {
        let proposal = Proposal::of(mapping(2, 2), &two_owners());
        let in_force = transaction(
            topology_mapping::Mapping::PartyToParticipant(mapping(2, 2)),
            1,
        );
        let definition = definition();
        let checked = check(&CheckInput {
            this_participant: &participant(1),
            listed: &proposal.listed,
            stored: Some(&proposal.stored),
            definition: Some(&definition),
            head: Some(&in_force),
            held: &[],
        });
        let Outcome::Invalid(reason) = checked.outcome else {
            panic!("a party with a mapping in force must be refused");
        };
        assert!(
            reason.contains("already has a PartyToParticipant"),
            "{reason}"
        );
    }

    /// A covalidator is never an owner: its signature would also count as
    /// that owner's approval.
    #[test]
    fn refuses_a_party_whose_namespace_this_node_co_owns() {
        let proposal = Proposal::of(mapping(2, 2), &two_owners());
        let definition = definition();
        let held = [owner(3)];
        let checked = check(&CheckInput {
            this_participant: &participant(1),
            listed: &proposal.listed,
            stored: Some(&proposal.stored),
            definition: Some(&definition),
            head: None,
            held: &held,
        });
        let Outcome::Invalid(reason) = checked.outcome else {
            panic!("a co-owned party must be refused");
        };
        assert!(reason.contains(&owner(3)), "{reason}");
    }

    /// Too few owner signatures is not terminal: the owners may still sign.
    #[test]
    fn waits_for_the_owner_threshold() {
        let one = Proposal::of(mapping(2, 2), &[owner(1)]);
        let checked = check_2_of_3(&one);
        let Outcome::Waiting(reason) = checked.outcome else {
            panic!("one of two owner signatures must wait");
        };
        assert!(reason.contains("1 of the 2"), "{reason}");
        assert_eq!(checked.details.owner_signatures, vec![owner(1)]);

        assert_valid(&Proposal::of(mapping(2, 2), &[owner(3), owner(1)]));
    }

    /// Any participant can create a proposal that names this one. Its own
    /// signature is not an owner's.
    #[test]
    fn a_proposal_without_owner_signatures_waits() {
        let stranger = Proposal::of(mapping(2, 2), &[participant(4)]);
        assert!(matches!(
            check_2_of_3(&stranger).outcome,
            Outcome::Waiting(_)
        ));
    }

    /// Only root keys count in this milestone. A key an owner delegated to is
    /// not the owner's namespace fingerprint.
    #[test]
    fn a_delegated_key_does_not_count_as_its_owner() {
        let delegated = Proposal::of(
            mapping(2, 2),
            &[owner(1), format!("1220{}", "aa".repeat(32))],
        );
        assert!(matches!(
            check_2_of_3(&delegated).outcome,
            Outcome::Waiting(_)
        ));
    }

    /// Owners who sign a whole onboarding bundle at once leave a
    /// multi-transaction signature. It counts when it covers this hash.
    #[test]
    fn counts_a_multi_transaction_signature_that_covers_this_hash() {
        let mut bundled = Proposal::of(mapping(2, 2), &[owner(1)]);
        bundled.listed.signed_by.push(owner(2));
        bundled
            .stored
            .multi_transaction_signatures
            .push(MultiTransactionSignatures {
                transaction_hashes: vec![
                    vec![0x12, 0x20, 0x01],
                    bundled.listed.transaction_hash.clone(),
                ],
                signatures: vec![signature(&owner(2))],
            });
        assert_valid(&bundled);
    }

    #[test]
    fn ignores_a_multi_transaction_signature_for_other_hashes() {
        let mut elsewhere = Proposal::of(mapping(2, 2), &[owner(1)]);
        elsewhere.listed.signed_by.push(owner(2));
        elsewhere
            .stored
            .multi_transaction_signatures
            .push(MultiTransactionSignatures {
                transaction_hashes: vec![vec![0x12, 0x20, 0x01]],
                signatures: vec![signature(&owner(2))],
            });
        assert!(matches!(
            check_2_of_3(&elsewhere).outcome,
            Outcome::Waiting(_)
        ));
    }

    /// A signature only the stored bytes report is not counted.
    #[test]
    fn a_signer_the_listing_does_not_report_does_not_count() {
        let mut unlisted = Proposal::of(mapping(2, 2), &two_owners());
        unlisted.listed.signed_by = vec![owner(1)];
        assert!(matches!(
            check_2_of_3(&unlisted).outcome,
            Outcome::Waiting(_)
        ));
    }

    fn single_key_party() -> (PartyToParticipant, String) {
        let key = party_signing_key(&[7; 32]);
        let fingerprint = utils::compute_fingerprint(&key).to_string();
        let mut single = mapping(1, 1);
        single.party = format!("wallet::{fingerprint}");
        single.party_signing_keys = Some(SigningKeysWithThreshold {
            keys: vec![key],
            threshold: 1,
        });
        (single, fingerprint)
    }

    fn check_single(proposal: &Proposal) -> Checked {
        check(&CheckInput {
            this_participant: &participant(1),
            listed: &proposal.listed,
            stored: Some(&proposal.stored),
            definition: None,
            head: None,
            held: &[],
        })
    }

    /// A single-key namespace has one owner: the key that is the namespace.
    #[test]
    fn a_single_key_party_needs_its_namespace_signature() {
        let (single, fingerprint) = single_key_party();

        let signed = check_single(&Proposal::of(
            single.clone(),
            std::slice::from_ref(&fingerprint),
        ));
        assert_eq!(signed.outcome, Outcome::Valid);
        assert_eq!(signed.details.owners, vec![fingerprint.clone()]);
        assert_eq!(signed.details.owner_threshold, 1);

        let unsigned = check_single(&Proposal::of(single, &[participant(2)]));
        assert!(matches!(unsigned.outcome, Outcome::Waiting(_)));
    }

    #[test]
    fn a_malformed_namespace_threshold_asks_every_owner() {
        let mut malformed = definition();
        malformed.threshold = 0;
        assert_eq!(owners_of(&party(), Some(&malformed)).1, 3);
    }

    #[test]
    fn owners_of_a_single_key_party_is_its_namespace() {
        assert_eq!(
            owners_of(&party(), None),
            (vec![namespace()], 1),
            "the namespace is the one owner"
        );
        assert_eq!(
            owners_of(&party(), Some(&definition())),
            (vec![owner(1), owner(2), owner(3)], 2)
        );
    }
}
