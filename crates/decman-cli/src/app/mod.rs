//! The terminal UI controller: the login loop, the background workers, the
//! App state, input handling and the actions behind each key.

mod composer_keys;
#[cfg(test)]
mod fixtures;
mod forms;
mod governance;
mod input;
mod login;
mod node;
mod overlay;
mod overlay_keys;
mod party;
mod state;
mod tabs;
mod worker;

pub use login::{Outcome, run_login};
#[cfg(test)]
pub use overlay::KickCandidate;
pub use overlay::{
    ChangeThresholdForm, ComposerKind, ComposerPick, DeployForm, DetailData, GovItem, GovView,
    GrantForm, IdpMode, MemberChange, MemberChangeForm, NetworkEditState, NodeInfoData,
    OnboardForm, Overlay, PartyConfigForm, PcRow, PeerChoice, PeerForm, RotateKeyForm,
};
pub use state::App;
pub use tabs::{Status, Tab, TabView};
pub use worker::{PEER_POLL_INTERVAL, spawn_workers};
