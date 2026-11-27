//! Hosting approval: this node finds the `PartyToParticipant` proposals that
//! name its participant as a new host, checks them, and signs the ones its
//! operator approves.
//!
//! The owners of the party build and sign the proposal themselves and submit
//! it through their own participants. The synchronizer delivers it to this
//! node's store, so the owners send this node no message.

pub mod checks;
pub mod db;
pub mod policy;

use canton_proto_rs::com::digitalasset::canton::protocol::v30::{
    TopologyTransaction, topology_mapping,
};

use crate::{
    canton_id::CantonId,
    config::NodeConfig,
    error::Result,
    signing::key_store::topology_transaction_hash,
    workflow::{
        external_party::add_hosts::pending_proposals,
        hosting_approval::checks::{CheckInput, Checked, check, owners_of},
        signing_keys::namespaces_held,
        topology::{self, ListedProposal},
    },
};

/// Read what the checks need for one listed proposal, and run them.
///
/// Returns `None` when the party's mapping in force already names this
/// participant. Canton needs no signature of a host for a change to a party
/// it already hosts, so such a proposal is no hosting request.
///
/// # Errors
/// Returns an error if the party id does not parse, or a read fails.
pub async fn inspect(
    config: &NodeConfig,
    synchronizer_id: &str,
    this_participant: &str,
    listed: &ListedProposal,
) -> Result<Option<Checked>> {
    let party = CantonId::parse(&listed.mapping.party)?;
    let head = topology::party_to_participant_head(config, synchronizer_id, &party).await?;
    if head
        .as_ref()
        .is_some_and(|head| names(head, this_participant))
    {
        return Ok(None);
    }
    let namespace = party.namespace.to_hex();
    let definition =
        topology::find_namespace_definition_at_head(config, synchronizer_id, &namespace)
            .await?
            .map(|(_, definition)| definition);
    let pending = pending_proposals(config, &namespace).await?;
    let stored = pending.iter().find(|proposal| {
        topology_transaction_hash(&proposal.transaction) == listed.transaction_hash
    });
    let (owners, _) = owners_of(&listed.mapping.party, definition.as_ref());
    let held = namespaces_held(config, &owners).await?;
    Ok(Some(check(&CheckInput {
        this_participant,
        listed,
        stored,
        definition: definition.as_ref(),
        head: head.as_ref(),
        held: &held,
    })))
}

/// Whether a `PartyToParticipant` transaction names `participant`.
fn names(transaction: &TopologyTransaction, participant: &str) -> bool {
    matches!(
        transaction.mapping.as_ref().and_then(|m| m.mapping.as_ref()),
        Some(topology_mapping::Mapping::PartyToParticipant(p2p))
            if p2p.participants.iter().any(|host| host.participant_uid == participant)
    )
}
