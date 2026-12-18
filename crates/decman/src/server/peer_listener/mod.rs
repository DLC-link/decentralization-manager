//! The always-on Noise listener: one connection per inbound peer message,
//! the shared workflow triggers, the ping loop and the replies to peers.

mod connection;
#[cfg(test)]
mod connection_tests;
mod heartbeat;
mod ping;
mod replies;
#[cfg(test)]
mod test_support;
mod triggers;

pub(super) use heartbeat::run_heartbeat;
pub(super) use triggers::WorkflowTriggers;
// The peer failure tests drive a connection directly.
#[cfg(test)]
pub(super) use connection::handle_incoming_connection;
// The workflow tests check receipts through crate::server.
#[cfg(test)]
pub(crate) use connection::validate_add_party_receipt;
