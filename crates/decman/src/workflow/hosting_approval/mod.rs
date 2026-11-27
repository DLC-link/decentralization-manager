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
