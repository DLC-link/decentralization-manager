//! The decman HTTP API client: wire types, display helpers, the HTTP core,
//! login and one method per route.

mod client;
mod display;
#[cfg(test)]
mod fixtures;
mod login;
mod routes;
mod types;

pub use client::{ApiError, AuthSettings, DecmanClient, for_terminal};
pub use display::{PeerView, audit_action, invitation_name, mesh_error_hint, party_name, run_name};
#[cfg(test)]
pub use types::AuthRights;
pub use types::{
    AuthStatusKind, ChainAuditEntry, DiscoverResult, DomainGovAction, ExecuteParams, FeedItem,
    GovAction, GovConfirmation, GovState, GovernanceConfirmations, Holding, KeyStatus, KnownMember,
    NetworkInfo, PartyAuthStatus, PartyConfigView, PeerEntry,
};
