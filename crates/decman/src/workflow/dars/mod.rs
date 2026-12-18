pub mod bundle;
pub mod config;
pub mod coordinator;
pub mod peer;
pub mod recipients;

#[cfg(test)]
mod peer_tests;

pub use bundle::{bundle_of, load_bundle, move_inline_dars};
pub use config::{DarListing, DarsConfig};

use crate::{
    noise::MessageType,
    server::WorkflowKind,
    workflow::state::{WorkflowStep, workflow_steps},
};

workflow_steps! {
    /// DARs upload workflow steps
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum DarsStep {
        /// Waiting for all peers to connect
        WaitingForPeers,
        /// The coordinator loads the DARs from its database. A waiting run holds
        /// none of them in memory, and peers get `Wait` until they are loaded.
        LoadDars,
        /// Upload DARs
        UploadDars,
        /// Workflow complete
        Complete,
    }
}

impl WorkflowStep for DarsStep {
    fn to_command(&self) -> Option<MessageType> {
        match self {
            Self::UploadDars => Some(MessageType::UploadDars),
            Self::Complete => Some(MessageType::Disconnect),
            Self::WaitingForPeers | Self::LoadDars => None,
        }
    }

    fn requires_peers(&self) -> bool {
        *self == Self::UploadDars
    }

    fn is_waiting_for_peers(&self) -> bool {
        *self == Self::WaitingForPeers
    }

    fn kind() -> WorkflowKind {
        WorkflowKind::Dars
    }
}
