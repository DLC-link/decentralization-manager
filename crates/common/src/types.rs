//! Wire DTOs shared between the `decman` server and the `decman-cli` client.
//!
//! These are pure data-transfer types: they carry no server-only dependencies
//! (no sqlx/tonic/actix). The OpenAPI (`utoipa`) schema derives are gated behind
//! the `openapi` feature so dependency-light clients don't inherit them — see
//! the `cfg_attr` pattern used throughout and in [`crate::canton_id`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{api::ContractDeploymentIntent, canton_id::CantonId};

/// Implements `as_str` for a fieldless enum from a variant-to-name table, and
/// the traits listed after the table over the same names: `Display` writes
/// `as_str`, and `FromStr(prefix)` parses each name back and rejects any other
/// string with `"{prefix}: {input}"`. Each name must equal the variant's serde
/// name; the tests at the end of this file check that.
macro_rules! string_enum {
    (@traits $ty:ident { $($variant:ident => $name:literal,)+ }) => {};
    (@traits $ty:ident { $($variant:ident => $name:literal,)+ } Display; $($rest:tt)*) => {
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
        string_enum!(@traits $ty { $($variant => $name,)+ } $($rest)*);
    };
    (
        @traits $ty:ident { $($variant:ident => $name:literal,)+ }
        FromStr($prefix:literal); $($rest:tt)*
    ) => {
        impl std::str::FromStr for $ty {
            type Err = anyhow::Error;

            fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
                match s {
                    $($name => Ok(Self::$variant),)+
                    other => Err(anyhow::anyhow!("{}: {other}", $prefix)),
                }
            }
        }
        string_enum!(@traits $ty { $($variant => $name,)+ } $($rest)*);
    };
    (
        $(#[$doc:meta])*
        $ty:ident::as_str(self) { $($variant:ident => $name:literal,)+ }
        $($rest:tt)*
    ) => {
        impl $ty {
            $(#[$doc])*
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
        string_enum!(@traits $ty { $($variant => $name,)+ } $($rest)*);
    };
    (
        $(#[$doc:meta])*
        $ty:ident::as_str(&self) { $($variant:ident => $name:literal,)+ }
        $($rest:tt)*
    ) => {
        impl $ty {
            $(#[$doc])*
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
        string_enum!(@traits $ty { $($variant => $name,)+ } $($rest)*);
    };
}

/// Participant permission level
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Submission,
    Confirmation,
    Observation,
    Unknown,
}

string_enum! {
    /// Lowercase label, matching the serde wire representation.
    Permission::as_str(&self) {
        Submission => "submission",
        Confirmation => "confirmation",
        Observation => "observation",
        Unknown => "unknown",
    }
    Display;
}

/// Participant in a decentralized party
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ParticipantInfo {
    pub participant_uid: CantonId,
    pub permission: Permission,
    /// Namespace key fingerprint for this participant (if they are an owner)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key: Option<String>,
}

/// A namespace owner of a decentralized party that does not host the party.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct NonHostingOwner {
    /// The owner's namespace key fingerprint, as the party's owner set lists it.
    pub owner_key: String,
    /// The participant that reported holding the key. `None` when no peer has
    /// claimed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_uid: Option<CantonId>,
}

/// Contract information surfaced in the dec_party detail view.
///
/// `template_id` is the short `Module.Path:Entity` form (NOT the fully
/// qualified package_id-prefixed form). `package_name` is the human-readable
/// Daml package name (from verbose ACS); `package_version` is joined in from
/// the participant Admin API's PackageService. `created_at` is the ISO 8601
/// timestamp Canton stamps on the create event.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractInfo {
    pub contract_id: String,
    pub template_id: String,
    pub package_id: String,
    #[serde(default)]
    pub package_name: String,
    #[serde(default)]
    pub package_version: String,
    #[serde(default)]
    pub created_at: String,
}

/// Vetted package information
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct VettedPackageInfo {
    pub package_id: String,
    pub package_name: String,
    pub package_version: String,
}

/// A package version that a trusted source says the network runs
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExpectedPackageVersion {
    pub package_name: String,
    pub version: String,
}

/// Expected package versions, for the package families that have a trusted
/// source. A package missing from `packages` has no expected version.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExpectedVersionsResponse {
    /// Where the versions come from, e.g. the DSO's AmuletRules
    pub source: String,
    /// When this node read the source, in seconds since the epoch
    pub fetched_at: i64,
    pub packages: Vec<ExpectedPackageVersion>,
}

/// Package info for peer comparison
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PackageInfo {
    pub package_id: String,
    pub name: String,
    pub version: String,
}

/// Reason a peer was reported `reachable: false` in `PeerPackageResult`.
///
/// Why this node has no package list for a peer, at a granularity that's
/// stable on the wire — so the UI can distinguish failure modes without
/// having to scan logs.
///
/// The package comparison reads the synchronizer's topology store and contacts
/// no peer, so both kinds describe that read.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "snake_case")]
pub enum PeerErrorKind {
    /// This node's topology read for the peer failed.
    TopologyReadFailed,
    /// The read succeeded and the peer has vetted no package.
    NoVettedPackages,
}

/// One peer's packages, as this node reads them.
///
/// `error_kind` is `None` when `reachable: true`, and always `Some(_)` when
/// `reachable: false`. `reachable` predates the synchronizer read and now
/// means "this node has that peer's package list", not that anything was
/// contacted.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PeerPackageResult {
    pub participant_id: String,
    pub name: String,
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<PeerErrorKind>,
    #[serde(default)]
    pub packages: Vec<PackageInfo>,
}

/// Response from the peer DAR comparison endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PeerPackageComparison {
    pub local_packages: Vec<PackageInfo>,
    pub peers: Vec<PeerPackageResult>,
}

/// Party metadata from Ledger API
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PartyMetadata {
    pub annotations: HashMap<String, String>,
}

/// Decentralized party information
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DecentralizedParty {
    pub party_id: CantonId,
    /// How many namespace owners must sign a topology change.
    pub threshold: i32,
    /// How many hosting participants must confirm a transaction for the
    /// party. `None` when the cached row predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    pub owners: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub my_owner_key: Option<String>,
    pub participants: Vec<ParticipantInfo>,
    /// Namespace owners that do not host the party.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_hosting_owners: Vec<NonHostingOwner>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<ContractInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_metadata: Option<PartyMetadata>,
}

/// Connection status for a participant
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "PascalCase")]
pub enum ConnectionStatus {
    /// Current node (always reachable)
    CurrentNode,
    /// Successfully connected via Noise protocol
    Connected,
    /// Failed to establish TCP connection (peer not reachable)
    Unreachable,
    /// Noise handshake/decryption failed (likely wrong public key configured).
    /// Also covers a peer that refused our frame because it speaks a different
    /// wire version; `ParticipantStatus::wire_version` then carries its byte.
    HandshakeFailed,
}

/// Status of a single participant
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ParticipantStatus {
    pub id: String,
    pub status: ConnectionStatus,
    /// Round-trip latency of the health probe, in milliseconds. `None` when the
    /// peer is the current node or was unreachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// The workflow this peer is currently participating in, if any and if it
    /// reported one (peers on older code report `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowInfo>,
    /// dec-party-manager semver: this node's own version for the current
    /// node, or the version a peer reported in its health response. `None` for
    /// unreachable peers and peers on older code that don't report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Display build identity (image tag / short SHA / `<semver>-dev`) for this
    /// node or the one a peer reported. `None` for unreachable peers and peers
    /// on code that predates the field. This is what the peers table shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
    /// Noise wire version the peer's listener speaks, when known: ours for the
    /// current node and for a `Connected` peer, the peer's own byte when it
    /// refused our frame, `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_version: Option<u8>,
}

/// Response for the participants status endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ParticipantsStatusResponse {
    pub statuses: Vec<ParticipantStatus>,
    /// Noise wire version this node speaks. Set even when this node is not in
    /// its own peers table, so a client can always tell which side of a
    /// mismatch is older. `None` only from a node that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_version: Option<u8>,
}

/// Progress status of a workflow (kick, onboarding, etc.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "lowercase")]
pub enum WorkflowProgress {
    #[default]
    Idle,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

string_enum! {
    /// Lowercase label, matching the serde wire representation.
    WorkflowProgress::as_str(self) {
        Idle => "idle",
        InProgress => "inprogress",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
    }
    Display;
}

/// Which workflow this run belongs to. Mirrors InvitationType, but lives on
/// every persisted run (coordinator + peer) regardless of how it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "PascalCase")]
pub enum WorkflowKind {
    Onboarding,
    Kick,
    Contracts,
    Dars,
    AddParty,
    ChangeThreshold,
    RotateKey,
}

string_enum! {
    WorkflowKind::as_str(self) {
        Onboarding => "Onboarding",
        Kick => "Kick",
        Contracts => "Contracts",
        Dars => "Dars",
        AddParty => "AddParty",
        ChangeThreshold => "ChangeThreshold",
        RotateKey => "RotateKey",
    }
    Display;
    FromStr("unknown workflow kind");
}

impl From<InvitationType> for WorkflowKind {
    fn from(t: InvitationType) -> Self {
        match t {
            InvitationType::Onboarding => Self::Onboarding,
            InvitationType::Kick => Self::Kick,
            InvitationType::Contracts => Self::Contracts,
            InvitationType::Dars => Self::Dars,
            InvitationType::AddParty => Self::AddParty,
            InvitationType::ChangeThreshold => Self::ChangeThreshold,
            InvitationType::RotateKey => Self::RotateKey,
        }
    }
}

/// Whether this node is driving the workflow (Coordinator) or signing /
/// participating because it accepted an invite (Peer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "PascalCase")]
pub enum WorkflowRole {
    Coordinator,
    Peer,
}

string_enum! {
    WorkflowRole::as_str(self) {
        Coordinator => "Coordinator",
        Peer => "Peer",
    }
    Display;
    FromStr("unknown workflow role");
}

/// `current_step` of the first step of every workflow kind, where the
/// coordinator waits for its invitees to join. Progress on this step is
/// [`WorkflowRun::connected_peers`], not `completed_peers` — nothing completes
/// a step that carries no command.
pub const WAITING_FOR_PEERS_STEP: &str = "WaitingForPeers";

/// Which end of an ACS transfer this node is on.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "lowercase")]
pub enum AcsTransferDirection {
    /// This node is the source, serving blocks out of its export stream.
    Export,
    /// This node is the target, feeding blocks into its Canton import.
    Import,
}

/// How far an offline ACS transfer has got.
///
/// Deliberately carries no total, because there isn't one to carry:
/// `ExportPartyAcsResponse` is a bare `bytes chunk` with no length or count,
/// and counting the party's contracts up front would materialize the whole ACS
/// — the read that has OOM'd nodes. So this drives an indeterminate bar with a
/// throughput readout, never a percentage.
///
/// Sampled rather than continuous. The source reports live session state on
/// every read; the target records a sample every 16 MiB, so `bytes` trails the
/// true figure by up to one sample and `updated_at_ms` is when the counters
/// last moved, not when the run was last polled. A sample that stops advancing
/// is the signal that the transfer has stalled.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AcsTransferProgress {
    pub direction: AcsTransferDirection,
    /// Bytes moved so far in this attempt.
    pub bytes: i64,
    /// Sequence number of the most recent block moved.
    pub block: i64,
    /// Unix milliseconds this attempt started. A transfer that breaks restarts
    /// from block 1, so this resets with it and the rate stays honest.
    pub started_at_ms: i64,
    /// Unix milliseconds of this sample, so a stalled transfer is visible as a
    /// timestamp that stops advancing.
    pub updated_at_ms: i64,
}

/// A single persisted workflow run — control-plane state for either the
/// coordinator side or an peer side. The matching artefacts live in
/// `workflow_artifacts` and are looked up by `instance_name`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct WorkflowRun {
    pub instance_name: String,
    pub kind: WorkflowKind,
    pub role: WorkflowRole,
    pub status: WorkflowProgress,
    pub current_step: String,
    pub step_index: i64,
    pub step_total: i64,
    /// JSON-encoded copy of the original *Config struct that started the
    /// workflow — the resume path round-trips it back through serde. Kept off
    /// the wire: a Dars config holds every DAR's bytes, so the 2-second
    /// `/workflows` poll shipped 8 MB per tick. Everything the feed renders is
    /// lifted out of it into the derived fields below.
    #[serde(default, skip_serializing)]
    pub config_json: String,
    /// Hex pubkey of the coordinator. None for coordinator-side rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_pubkey: Option<String>,
    /// The coordinator's own run `instance_name` this peer-side row belongs to
    /// (the invite's `workflow_instance`). Lets instance-scoped CancelInvite /
    /// RetryWorkflow target exactly one of several concurrent runs from the
    /// same coordinator, and gives peer resume its routing key. None for
    /// coordinator-side rows and for rows that predate instance routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_instance: Option<String>,
    /// Resolved coordinator name from the peers table (server-side join,
    /// like get_invitations does for PendingInvitation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_name: Option<String>,
    pub expected_peers: Vec<CantonId>,
    pub completed_peers: Vec<CantonId>,
    /// Peers that have joined this run — the set the `WaitingForPeers` gate
    /// counts, and the only progress a run has to show before its first
    /// peer-gated step. Live in-memory state merged in by the API layer from
    /// the workflow registry (not a DB column), so it is empty for a run this
    /// node does not currently coordinate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_peers: Vec<CantonId>,
    /// How far this run's ACS transfer has got, when one is moving. Merged in
    /// by the API layer from the run's artefacts, so it is `None` for every
    /// run and step that shifts no ACS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acs_progress: Option<AcsTransferProgress>,
    /// DAR coordinator runs only: the delivery and acceptance of the
    /// invitation at each recipient. Merged in by the API layer from the
    /// recipient records, so it is empty for every other run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invitation_recipients: Vec<InvitationRecipient>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dec_party_id: Option<CantonId>,
    /// Dec party prefix associated with this run (e.g. "UAT"). Populated by
    /// the API layer from `config_json` so the frontend can display a chip
    /// without parsing JSON blobs itself. Not persisted as a column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Participants involved in this run (same source as `prefix`). Empty
    /// when missing from the config payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<CantonId>,
    /// Kick runs only: the threshold before and after the kick, lifted from
    /// `config_json` so the run card can show "old → new". `None` for every
    /// other workflow kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_threshold: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_threshold: Option<i32>,
    /// Kick runs only: the participant being kicked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_participant: Option<CantonId>,
    /// Kick runs only: the namespace owner key being removed. It is the only
    /// name for a member that owns the namespace without hosting the party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_owner_key: Option<String>,
    /// AddParty runs only: the participant being added. Lifted from
    /// `config_json` by the API layer (not a DB column), same as `prefix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_participant: Option<CantonId>,
    /// Contracts runs only: package/contract names being deployed. Lifted from
    /// `config_json` by the API layer (not a DB column), same as `prefix`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_names: Vec<String>,
    /// Dars runs only: DAR filenames being distributed. Lifted from
    /// `config_json` by the API layer (not a DB column).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dar_filenames: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub dismissed: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Whether the coordinator's invitation reached one recipient.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "snake_case")]
pub enum InvitationDelivery {
    /// The coordinator has not tried to send the invitation yet.
    NotSent,
    /// The recipient acknowledged the invitation, or later reported that it
    /// holds or answered it.
    Delivered,
    /// The last attempt did not reach the recipient. `last_error` says why.
    Failed,
    /// The run predates delivery records, so nothing says what happened.
    Unknown,
}

impl InvitationDelivery {
    /// Stable label for DB storage. Matches the serde repr.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSent => "not_sent",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for InvitationDelivery {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(match s {
            "not_sent" => Self::NotSent,
            "delivered" => Self::Delivered,
            "failed" => Self::Failed,
            "unknown" => Self::Unknown,
            other => anyhow::bail!("unknown invitation delivery: {other}"),
        })
    }
}

/// What a recipient did with an invitation, as far as the coordinator knows.
///
/// A receiver also answers an invitation status query with one of these.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "snake_case")]
pub enum InvitationAcceptance {
    /// Nothing confirms the recipient's state. An older receiver cannot
    /// report it, and pruned history can hide an answer. The operator decides
    /// whether to resend.
    Unknown,
    /// The recipient holds the invitation and has not answered it.
    Pending,
    /// The recipient accepted the invitation or joined the run.
    Accepted,
    /// The recipient declined the invitation.
    Declined,
    /// The recipient cancelled its side of the run.
    Cancelled,
    /// The recipient confirms that it holds no record of the invitation.
    Absent,
}

impl InvitationAcceptance {
    /// Stable label for DB storage. Matches the serde repr.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Cancelled => "cancelled",
            Self::Absent => "absent",
        }
    }

    /// Whether the recipient has answered for good. A final answer is never
    /// replaced, so a resend cannot undo an acceptance or a cancellation.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Accepted | Self::Declined | Self::Cancelled)
    }
}

impl std::str::FromStr for InvitationAcceptance {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(match s {
            "unknown" => Self::Unknown,
            "pending" => Self::Pending,
            "accepted" => Self::Accepted,
            "declined" => Self::Declined,
            "cancelled" => Self::Cancelled,
            "absent" => Self::Absent,
            other => anyhow::bail!("unknown invitation acceptance: {other}"),
        })
    }
}

/// The coordinator's record of one recipient's invitation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InvitationRecipient {
    pub participant_id: CantonId,
    pub delivery: InvitationDelivery,
    pub acceptance: InvitationAcceptance,
    /// How many times the coordinator tried to send the invitation.
    pub attempts: i64,
    /// Unix seconds of the last send attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<i64>,
    /// Unix seconds of the last confirmed delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<i64>,
    /// Why the last send attempt failed. A later delivery clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl InvitationRecipient {
    /// Whether the operator must act: the run waits on this recipient, and
    /// nothing confirms that the recipient holds the invitation.
    pub fn needs_attention(&self) -> bool {
        if self.acceptance.is_final() {
            return false;
        }
        self.delivery != InvitationDelivery::Delivered
            || matches!(
                self.acceptance,
                InvitationAcceptance::Absent | InvitationAcceptance::Unknown
            )
    }
}

/// Type of workflow invitation
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "PascalCase")]
pub enum InvitationType {
    Onboarding,
    Kick,
    Contracts,
    Dars,
    AddParty,
    ChangeThreshold,
    RotateKey,
}

string_enum! {
    /// Stable string label used for DB storage. Matches the PascalCase serde repr.
    InvitationType::as_str(self) {
        Onboarding => "Onboarding",
        Kick => "Kick",
        Contracts => "Contracts",
        Dars => "Dars",
        AddParty => "AddParty",
        ChangeThreshold => "ChangeThreshold",
        RotateKey => "RotateKey",
    }
    Display;
    FromStr("unknown invitation type");
}

/// A pending invitation from a coordinator
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PendingInvitation {
    pub id: String,
    pub invitation_type: InvitationType,
    pub coordinator_pubkey: String,
    #[serde(default)]
    pub coordinator_name: Option<String>,
    pub received_at: i64,
    /// Onboarding-only: party ID prefix the coordinator chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Onboarding-only: full participant list the coordinator selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<CantonId>,
    /// Dars-only: filenames the coordinator is distributing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dar_filenames: Vec<String>,
    /// Dars-only: SHA-256 of each DAR, index-aligned with `dar_filenames`.
    /// Recorded at accept time so the peer can pin the content it agreed to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dar_hashes: Vec<String>,
    /// Kick-only: the participant being removed from the party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_participant: Option<CantonId>,
    /// Kick-only: the namespace owner key being removed from the party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_owner_key: Option<String>,
    /// Kick-only: threshold after the kick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_threshold: Option<i32>,
    /// Kick-only: threshold before the kick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_threshold: Option<i32>,
    /// The confirmation threshold the coordinator will propose. `None` means
    /// it equals `new_threshold`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    /// Kick-only: dec party the kick targets. Lets the peer card render the
    /// same "Dec party" row the coordinator shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dec_party_id: Option<CantonId>,
    /// AddParty-only: the participant being added to the party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_participant: Option<CantonId>,
    /// Contracts-only: human-readable package/contract names being deployed,
    /// so the peer card shows the same "Packages" row the coordinator shows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_intents: Vec<ContractDeploymentIntent>,
    /// RotateKey-only: fingerprint of the coordinator's Daml key that the
    /// rotation replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_key: Option<String>,
    /// The coordinator's run instance name from the invite payload. Echoed
    /// back on decline so the coordinator only fails the matching run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// What the operator did with an invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(rename_all = "lowercase")]
pub enum InvitationOutcome {
    Accepted,
    Declined,
}

string_enum! {
    /// Stable string label used for DB storage. Matches the lowercase serde repr.
    InvitationOutcome::as_str(self) {
        Accepted => "accepted",
        Declined => "declined",
    }
    FromStr("unknown invitation outcome");
}

/// An invitation the operator accepted or declined, kept so the notification
/// feed can list it under Completed.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HandledInvitation {
    pub invitation: PendingInvitation,
    pub outcome: InvitationOutcome,
    /// Unix seconds when the operator accepted or declined it.
    pub handled_at: i64,
}

/// Frontend authentication configuration response
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(default)]
pub struct AuthConfigResponse {
    /// Whether auth is required (false in test mode or when no provider is configured)
    pub auth_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keycloak_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keycloak_realm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keycloak_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_audience: Option<String>,
    /// Extra space-separated scopes the SPA appends to Auth0's default
    /// `openid profile email` request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_scope: Option<String>,
}

/// A single governance audit log entry
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AuditLogEntry {
    pub id: i64,
    pub timestamp: i64,
    pub event_type: String,
    pub party_id: CantonId,
    pub member_party_id: CantonId,
    pub governance_type: String,
    pub action_summary: String,
    #[cfg_attr(feature = "typegen", ts(type = "any"))]
    pub details: serde_json::Value,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: i64,
}

/// The workflow a node is currently participating in, if any.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct WorkflowInfo {
    pub kind: WorkflowKind,
    pub role: WorkflowRole,
    pub step: String,
    pub step_index: i64,
    pub step_total: i64,
}

#[cfg(test)]
mod tests {
    use std::{fmt::Debug, str::FromStr};

    use serde::de::DeserializeOwned;

    use super::*;

    /// The serde name of `value`. Every string conversion must equal it.
    fn serde_name<T: Serialize>(value: &T) -> String {
        match serde_json::to_value(value) {
            Ok(serde_json::Value::String(name)) => name,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    /// `value` read back from its serde name.
    fn from_serde_name<T: DeserializeOwned>(name: &str) -> T {
        match serde_json::from_value(serde_json::Value::String(name.to_string())) {
            Ok(value) => value,
            Err(e) => panic!("{name} must deserialize: {e}"),
        }
    }

    /// `T::from_str(input)` must fail with exactly `message`.
    fn assert_parse_error<T: FromStr<Err = anyhow::Error> + Debug>(input: &str, message: &str) {
        match T::from_str(input) {
            Ok(value) => panic!("{input} must not parse, got {value:?}"),
            Err(e) => assert_eq!(e.to_string(), message),
        }
    }

    #[test]
    fn permission_strings_match_serde() {
        let all = [
            Permission::Submission,
            Permission::Confirmation,
            Permission::Observation,
            Permission::Unknown,
        ];
        let names = ["submission", "confirmation", "observation", "unknown"];
        for (permission, name) in all.into_iter().zip(names) {
            assert_eq!(serde_name(&permission), name);
            assert_eq!(permission.as_str(), name);
            assert_eq!(permission.to_string(), name);
        }
    }

    #[test]
    fn workflow_progress_strings_match_serde() {
        let all = [
            WorkflowProgress::Idle,
            WorkflowProgress::InProgress,
            WorkflowProgress::Completed,
            WorkflowProgress::Failed,
            WorkflowProgress::Cancelled,
        ];
        let names = ["idle", "inprogress", "completed", "failed", "cancelled"];
        for (progress, name) in all.into_iter().zip(names) {
            assert_eq!(serde_name(&progress), name);
            assert_eq!(from_serde_name::<WorkflowProgress>(name), progress);
            assert_eq!(progress.as_str(), name);
            assert_eq!(progress.to_string(), name);
        }
    }

    #[test]
    fn workflow_kind_strings_round_trip() {
        let all = [
            WorkflowKind::Onboarding,
            WorkflowKind::Kick,
            WorkflowKind::Contracts,
            WorkflowKind::Dars,
            WorkflowKind::AddParty,
            WorkflowKind::ChangeThreshold,
            WorkflowKind::RotateKey,
        ];
        let names = [
            "Onboarding",
            "Kick",
            "Contracts",
            "Dars",
            "AddParty",
            "ChangeThreshold",
            "RotateKey",
        ];
        for (kind, name) in all.into_iter().zip(names) {
            assert_eq!(serde_name(&kind), name);
            assert_eq!(from_serde_name::<WorkflowKind>(name), kind);
            assert_eq!(kind.as_str(), name);
            assert_eq!(kind.to_string(), name);
            assert_eq!(WorkflowKind::from_str(name).ok(), Some(kind));
        }
        assert_parse_error::<WorkflowKind>("onboarding", "unknown workflow kind: onboarding");
        assert_parse_error::<WorkflowKind>("", "unknown workflow kind: ");
    }

    #[test]
    fn workflow_role_strings_round_trip() {
        for (role, name) in [
            (WorkflowRole::Coordinator, "Coordinator"),
            (WorkflowRole::Peer, "Peer"),
        ] {
            assert_eq!(serde_name(&role), name);
            assert_eq!(from_serde_name::<WorkflowRole>(name), role);
            assert_eq!(role.as_str(), name);
            assert_eq!(role.to_string(), name);
            assert_eq!(WorkflowRole::from_str(name).ok(), Some(role));
        }
        assert_parse_error::<WorkflowRole>("peer", "unknown workflow role: peer");
    }

    #[test]
    fn invitation_type_strings_round_trip() {
        let all = [
            InvitationType::Onboarding,
            InvitationType::Kick,
            InvitationType::Contracts,
            InvitationType::Dars,
            InvitationType::AddParty,
            InvitationType::ChangeThreshold,
            InvitationType::RotateKey,
        ];
        let names = [
            "Onboarding",
            "Kick",
            "Contracts",
            "Dars",
            "AddParty",
            "ChangeThreshold",
            "RotateKey",
        ];
        for (kind, name) in all.into_iter().zip(names) {
            assert_eq!(serde_name(&kind), name);
            assert_eq!(from_serde_name::<InvitationType>(name), kind);
            assert_eq!(kind.as_str(), name);
            assert_eq!(kind.to_string(), name);
            assert_eq!(InvitationType::from_str(name).ok(), Some(kind));
        }
        assert_parse_error::<InvitationType>("kick", "unknown invitation type: kick");
    }

    #[test]
    fn invitation_outcome_strings_round_trip() {
        for (outcome, name) in [
            (InvitationOutcome::Accepted, "accepted"),
            (InvitationOutcome::Declined, "declined"),
        ] {
            assert_eq!(serde_name(&outcome), name);
            assert_eq!(from_serde_name::<InvitationOutcome>(name), outcome);
            assert_eq!(outcome.as_str(), name);
            assert_eq!(InvitationOutcome::from_str(name).ok(), Some(outcome));
        }
        assert_parse_error::<InvitationOutcome>("Accepted", "unknown invitation outcome: Accepted");
    }
}
