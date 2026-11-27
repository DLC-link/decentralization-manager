//! HTTP wire DTOs for the `decman` server's REST API, shared with the
//! `decman-cli` client and used to generate the frontend's TypeScript types
//! (see the `gen-types` binary, which derives them from this module via ts-rs).
//!
//! Like [`crate::types`], these are pure data-transfer types: no server-only
//! dependencies. The OpenAPI (`utoipa`) derives are gated behind the `openapi`
//! feature so dependency-light clients don't inherit them.
//!
//! Types that carry on-chain decimal amounts (`DamlDecimal`) or feed Canton
//! ledger-command construction (e.g. `ActionType`, `ProposalType`) stay in the
//! `decman` crate for now — moving them would pull the heavy `canton_common`
//! dependency into this lightweight crate.

use serde::{Deserialize, Serialize};

use crate::{
    canton_id::CantonId,
    types::{
        AuditLogEntry, DecentralizedParty, HandledInvitation, PendingInvitation, Permission,
        WorkflowKind, WorkflowProgress, WorkflowRun,
    },
};

/// Rows per page for every paginated list, on the wire and in the UI. Drives
/// the Canton `max_page_size` on ledger-API reads and the frontend's page size
/// (re-exported into `types.generated.ts` by `gen-types`, so the two cannot
/// drift). `i32` to match the ledger API's page-size fields.
pub const PAGE_SIZE: i32 = 25;

// ============================================================================
// Config DTOs (shared with the server's config layer)
// ============================================================================

/// Package identifiers used by the built-in Daml integrations
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PackageConfig {
    pub governance_action: Option<String>,
    pub governance_core: Option<String>,
    pub governance_rewards: Option<String>,
    pub governance_token_custody: Option<String>,
    pub governance_utility_credential: Option<String>,
    pub governance_utility_onboarding: Option<String>,
    /// Base credential package; defines the `Credential` template.
    pub utility_credential: Option<String>,
    /// Credential app package (services, offers). Bundles the base package
    /// as a dependency but does not define its templates.
    pub utility_credential_app: Option<String>,
    pub utility_registry: Option<String>,
}

// ============================================================================
// Contract / DAR workflow DTOs
// ============================================================================

/// A DAR file to upload
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DarFile {
    /// Filename (used as description when uploading)
    pub filename: String,
    /// Base64-encoded DAR file contents
    pub data: String,
}

/// Definition of a Daml contract to create on the ledger
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractDefinition {
    /// Unique identifier for this contract (used as command ID)
    pub id: String,
    /// Human-readable name for logging
    pub name: String,
    /// Package ID (can use # prefix for symbolic lookup)
    pub package_id: String,
    /// Module name (e.g., "CBTC.Governance")
    pub module_name: String,
    /// Entity/template name (e.g., "CBTCGovernanceRules")
    pub entity_name: String,
    /// Record fields for the create command
    pub fields: Vec<FieldDefinition>,
}

/// Definition of a field value in a Daml record
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(no_recursion))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldDefinition {
    /// The decentralized party ID
    DecentralizedParty,
    /// The operator party ID
    OperatorParty,
    /// A specific party ID
    ParticipantParty { id: CantonId },
    /// Static text value
    Text { value: String },
    /// Integer value
    Int64 { value: i64 },
    /// Boolean value
    Bool { value: bool },
    /// The instrument record (admin party + instrument id)
    Instrument { id: String },
    /// Set of all participant parties (as GenMap<Party, Unit>)
    AttestorsSet,
    /// Set of parties (as DA.Set.Types:Set Party - Record wrapped GenMap)
    PartySet { parties: Vec<CantonId> },
    /// Relative time value (as DA.Time.Types:RelTime - Record wrapped Int64 microseconds)
    RelTime { microseconds: i64 },
    /// Optional wrapper around another field
    Optional { inner: Box<FieldDefinition> },
    /// Nested record with fields
    Record { fields: Vec<FieldDefinition> },
    /// Governance threshold value
    GovernanceThreshold { value: Option<i64> },
    /// `None` value for any `Optional<T>` field — emits a typed-empty Optional.
    None,
}

// ============================================================================
// Decentralized party / workflow request + response DTOs
// ============================================================================

/// Where the response data came from
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub enum ResponseSource {
    /// Fresh data from Canton gRPC
    #[default]
    Live,
    /// Cached data from local database
    Cache,
}

/// One proposal card in the paged proposals feed.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProposalSummary {
    pub proposal_cid: String,
    /// Live confirmations, deduped to the newest per member and excluding
    /// expired ones — the same count the notifications feed shows.
    #[serde(default)]
    pub confirmation_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposer: Option<CantonId>,
    #[cfg_attr(feature = "typegen", ts(type = "number | null"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

/// A batch of proposals plus where to resume.
///
/// `next_cursor` is opaque: hand it back verbatim to get the following batch.
/// `None` means the party has no more open proposals.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProposalsPageResponse {
    pub proposals: Vec<ProposalSummary>,
    /// Confirmations needed to execute, so a card can render "n of threshold".
    #[serde(default)]
    pub threshold: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Response for the decentralized parties endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DecentralizedPartiesResponse {
    pub parties: Vec<DecentralizedParty>,
    /// Parties this participant hosts, before any paging window is applied.
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub source: ResponseSource,
    /// Whether a background refresh from Canton is currently in progress
    #[serde(default)]
    pub refreshing: bool,
}

/// Where the cleanup of a former party's leftover contracts stands.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub enum PurgeStatus {
    /// No purge has run.
    #[default]
    None,
    Running,
    Succeeded,
    Failed,
}

/// A decentralized party this participant hosted once and no longer hosts.
///
/// The participant keeps the contracts it held for the party, and stops
/// seeing their archives the moment it is removed, so they go stale.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct FormerParty {
    pub party_id: CantonId,
    /// When the first hosting mapping without this participant took effect,
    /// in seconds since the epoch.
    pub removed_at: i64,
    /// When this node noticed the removal, in seconds since the epoch.
    pub detected_at: i64,
    pub purge_status: PurgeStatus,
    #[cfg_attr(feature = "typegen", ts(type = "number | null"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge_started_at: Option<i64>,
    #[cfg_attr(feature = "typegen", ts(type = "number | null"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge_finished_at: Option<i64>,
    /// Contracts the last successful purge removed.
    #[cfg_attr(feature = "typegen", ts(type = "number | null"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged_count: Option<i64>,
    /// Contracts of the party the participant keeps, because another party
    /// it still hosts is a stakeholder of them.
    #[cfg_attr(feature = "typegen", ts(type = "number | null"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge_error: Option<String>,
}

/// Response for the former parties endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct FormerPartiesResponse {
    pub parties: Vec<FormerParty>,
}

/// What a purge of a former party would do right now.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PurgePreview {
    pub party_id: CantonId,
    /// Contracts no party this participant still hosts is a stakeholder of.
    pub purge_count: usize,
    /// Contracts another party this participant hosts is a stakeholder of.
    pub keep_count: usize,
}

/// Request to purge a former party's leftover contracts from this participant
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(deny_unknown_fields)]
pub struct PurgeFormerPartyRequest {
    pub party_id: String,
}

/// Request to reconnect this participant after a purge of a former party failed
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(deny_unknown_fields)]
pub struct ReconnectFormerPartyRequest {
    pub party_id: String,
}

/// Request to kick a participant from a decentralized party.
/// `deny_unknown_fields` rejects pre-fix requests carrying
/// `namespace_fingerprint` instead of silently ignoring it (the server now
/// derives it from cache; see `start_kick`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct KickRequest {
    pub decentralized_party_id: CantonId,
    /// The member to remove. A member that hosts the party is named by its
    /// participant. A member that only owns the namespace can be named by its
    /// participant when a peer has claimed its key, or by `owner_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_id: Option<CantonId>,
    /// The namespace owner key to remove. An owner key that no peer has
    /// claimed has no participant, so this is the only way to name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key: Option<String>,
    pub new_threshold: i32,
    /// The party's threshold *before* the kick. Display-only — surfaced on
    /// the workflow run card as "old → new" so the operator can see the
    /// change at a glance. Defaults to 0 (rendered as just the new value)
    /// when an older client omits it.
    #[serde(default)]
    pub previous_threshold: i32,
}

/// Request to add a new member to an existing decentralized party.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AddPartyRequest {
    pub decentralized_party_id: CantonId,
    pub new_participant_id: CantonId,
    pub new_threshold: i32,
    /// The party's threshold *before* the add. Display-only — surfaced on
    /// the workflow run card as "old → new". Defaults to 0 (rendered as
    /// just the new value) when an older client omits it.
    #[serde(default)]
    pub previous_threshold: i32,
}

/// Request to change the thresholds of an existing decentralized party.
/// Re-issues the namespace + party mappings; membership is unchanged.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ChangeThresholdRequest {
    pub decentralized_party_id: CantonId,
    /// How many namespace owners must sign a topology change. The party's
    /// signing keys use the same threshold.
    pub new_threshold: i32,
    /// How many hosting participants must confirm a transaction for the
    /// party. Omitted means the same value as `new_threshold`.
    #[serde(default)]
    pub confirmation_threshold: Option<i32>,
    /// The party's threshold *before* the change. Display-only — surfaced on
    /// the workflow run card as "old → new". Defaults to 0 (rendered as just
    /// the new value) when an older client omits it.
    #[serde(default)]
    pub previous_threshold: i32,
}

/// Request to replace this node's Daml signing key for a decentralized party
/// with a new key. The members and thresholds stay the same.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RotateKeyRequest {
    pub decentralized_party_id: CantonId,
}

/// Request to create a new decentralized party
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct OnboardingRequest {
    /// Party ID prefix for the decentralized party (e.g., "xyz-network")
    pub party_id_prefix: String,
    /// List of peer IDs to invite to the decentralized party
    pub peer_ids: Vec<CantonId>,
    /// Initial namespace threshold for the new party: how many owners must
    /// sign a topology change. The party's signing keys use the same value.
    /// Optional: when omitted the coordinator falls back to the default
    /// majority algorithm (`ceil(owner_count / 2)`, min 1). The frontend
    /// pre-fills this with the same default so the operator can see and
    /// adjust it.
    #[serde(default)]
    pub threshold: Option<i32>,
    /// How many hosting participants must confirm a transaction for the new
    /// party. Omitted means the same value as the namespace threshold.
    #[serde(default)]
    pub confirmation_threshold: Option<i32>,
}

/// Why a directed edge was reported missing. The frontend renders different
/// remediation hints depending on which kind it sees: `MeshHole` is a true
/// peer↔peer config gap ("on `from`, add `to` to the network config"), while
/// `UnreachableFromCoordinator` is a coordinator-side reachability problem
/// (the peer is unknown, has no public key, didn't answer, or replied with
/// a malformed payload — fix the coordinator's view of `to`, or `to` itself).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub enum MissingEdgeKind {
    UnreachableFromCoordinator,
    MeshHole,
}

/// One directed missing edge in the peer mesh: `from` does not have `to`
/// configured as a peer (`MeshHole`), or the coordinator could not query
/// `to` at all (`UnreachableFromCoordinator`, `from` is the coordinator).
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct MissingPeerEdge {
    pub from: String,
    pub to: String,
    pub kind: MissingEdgeKind,
}

/// Returned when onboarding pre-flight detects that selected peers are not
/// fully meshed. The workflow is not started.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct OnboardingMeshErrorResponse {
    pub error: String,
    pub missing_edges: Vec<MissingPeerEdge>,
}

/// Request to deploy contracts for a decentralized party
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractsRequest {
    /// Decentralized party ID to deploy contracts for
    pub decentralized_party_id: CantonId,
    /// List of participant IDs that will sign submissions
    pub participant_ids: Vec<CantonId>,
    /// List of party IDs for each participant (must match participant_ids order)
    pub participant_parties: Vec<CantonId>,
    /// Operator party ID
    pub operator_party: CantonId,
    /// Contract definitions to create after decentralized party setup
    #[serde(default)]
    pub contracts: Vec<ContractDefinition>,
}

/// Request to upload DARs across all participants
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DarsRequest {
    /// DAR files to upload (base64-encoded)
    pub dar_files: Vec<DarFile>,
    /// Peer IDs to distribute to (required non-empty for /dars/distribute, ignored by /dars/upload)
    #[serde(default)]
    pub peer_ids: Vec<CantonId>,
}

/// Request to distribute a DAR this node already holds, named by one of its
/// packages
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DistributePackageRequest {
    /// A package id in the DAR to distribute
    pub package_id: String,
    /// Peer IDs to distribute to (required non-empty)
    pub peer_ids: Vec<CantonId>,
}

/// Response for workflow initiation (kick, onboarding, etc.)
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct WorkflowResponse {
    pub status: WorkflowProgress,
    pub message: String,
    /// The freshly started run's `instance_name`, so callers can address it
    /// directly — with concurrent runs of the same kind, the legacy per-kind
    /// status/cancel endpoints are no longer unambiguous.
    pub instance_name: String,
}

/// Response wrapper for `GET /workflows`.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct WorkflowRunsResponse {
    pub runs: Vec<WorkflowRun>,
}

/// One external party this participant hosts, read from its own topology state
/// (an authorized `PartyToParticipant` mapping that names this participant with
/// Confirmation permission and whose namespace is a single self-signed key).
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartyInfo {
    /// The party id (`{hint}::{fingerprint}`).
    pub party_id: String,
    /// The party's namespace fingerprint (the `{fingerprint}` half of the id).
    pub fingerprint: String,
    /// How many of the hosting participants must confirm a transaction involving
    /// this party (the M in M-of-N). Distinct from the party's *signing* threshold,
    /// which for a wallet-held party is 1 — one key authorizes, M hosts confirm.
    pub threshold: u32,
    /// How many participants host the party (the N in M-of-N).
    pub host_count: u32,
    /// When the hosting mapping became effective, RFC 3339.
    pub created_at: Option<String>,
    /// Whether this node still carries Canton's onboarding marker for the party.
    /// `true` means the party is hosted here and suspended here — it holds none
    /// of the party's contracts and confirms nothing yet.
    pub onboarding: bool,
    /// The participants named by the hosting mapping, so the UI can show *which*
    /// nodes host the party rather than only how many. Ordered as the mapping
    /// lists them.
    pub hosts: Vec<ExternalPartyHost>,
    /// Whether this node hosts the party through hosting approval. Such a
    /// party may have a decentralized namespace.
    pub hosting_approval: bool,
}

/// One participant named by an external party's `PartyToParticipant` mapping.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartyHost {
    /// The hosting participant's uid (`{hint}::{fingerprint}`).
    pub participant_uid: String,
    /// What the mapping lets this participant do for the party.
    pub permission: Permission,
}

/// Response wrapper for `GET /external-parties`.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartiesResponse {
    pub parties: Vec<ExternalPartyInfo>,
    /// When the topology scan behind `parties` finished, RFC 3339. `None`
    /// until the first scan finishes, and `parties` is then not yet known.
    pub fetched_at: Option<String>,
    /// Whether a topology scan is running now.
    pub refreshing: bool,
    /// Why the latest scan failed, when `parties` comes from an earlier one.
    pub refresh_error: Option<String>,
}

// ============================================================================
// Hosting approval DTOs
// ============================================================================

/// How this node answers a hosting proposal that names its participant.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum HostingApprovalMode {
    /// The node reads no proposals. The default.
    #[default]
    Off,
    /// Every valid proposal waits for an operator.
    Manual,
    /// The node signs every valid proposal that passes the policy.
    Automatic,
}

impl HostingApprovalMode {
    /// Lowercase label, matching the serde wire representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Manual => "manual",
            Self::Automatic => "automatic",
        }
    }

    /// The mode a label names, if any.
    pub fn parse(label: &str) -> Option<Self> {
        [Self::Off, Self::Manual, Self::Automatic]
            .into_iter()
            .find(|mode| mode.as_str() == label)
    }
}

/// What automatic mode does with a valid proposal that fails the policy.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum OnPolicyFail {
    /// The proposal waits for an operator. The default.
    #[default]
    Manual,
    /// The proposal is recorded and never signed.
    Ignore,
}

impl OnPolicyFail {
    /// Lowercase label, matching the serde wire representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Ignore => "ignore",
        }
    }

    /// The setting a label names, if any.
    pub fn parse(label: &str) -> Option<Self> {
        [Self::Manual, Self::Ignore]
            .into_iter()
            .find(|setting| setting.as_str() == label)
    }
}

/// The operator's hosting-approval mode and policy. A proposal passes the
/// policy when it passes every rule that is set.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HostingApprovalConfig {
    pub mode: HostingApprovalMode,
    pub on_policy_fail: OnPolicyFail,
    /// Every owner of the party's namespace must be in this list. Empty means
    /// the rule is not set.
    #[serde(default)]
    pub allowed_owners: Vec<String>,
    /// Every other host of the party must be in this list. Empty means the
    /// rule is not set.
    #[serde(default)]
    pub allowed_cohosts: Vec<String>,
    /// The party must have at least this many hosts.
    #[serde(default)]
    pub min_hosts: Option<u32>,
    /// This node must host fewer approved parties than this.
    #[serde(default)]
    pub max_parties: Option<u32>,
    /// This node approves fewer than this many proposals automatically in
    /// any 24 hours.
    #[serde(default)]
    pub max_approvals_per_day: Option<u32>,
}

/// Where a hosting request stands on this node.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum HostingRequestState {
    /// The structure is valid, and more owner signatures are needed.
    Waiting,
    /// Valid, and waiting for an operator.
    Queued,
    /// This node signed it, and the party is not active here yet.
    Approved,
    /// The party is active on this node.
    Active,
    /// An operator declined it. This node never signs it.
    Declined,
    /// It failed the policy in automatic mode, which ignores such proposals.
    Ignored,
    /// It failed a structure check. This node never signs it.
    Invalid,
    /// The proposal left the store before this node signed it.
    Superseded,
}

impl HostingRequestState {
    pub const ALL: [Self; 8] = [
        Self::Waiting,
        Self::Queued,
        Self::Approved,
        Self::Active,
        Self::Declined,
        Self::Ignored,
        Self::Invalid,
        Self::Superseded,
    ];

    /// Lowercase label, matching the serde wire representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::Approved => "approved",
            Self::Active => "active",
            Self::Declined => "declined",
            Self::Ignored => "ignored",
            Self::Invalid => "invalid",
            Self::Superseded => "superseded",
        }
    }

    /// The state a label names, if any.
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == label)
    }
}

/// What a hosting proposal asks of this node, decoded for the operator.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HostingRequestDetails {
    /// The party the proposal would create.
    pub party_id: String,
    /// The serial of the proposed transaction.
    pub serial: u32,
    /// The owners of the party's namespace: the members of a decentralized
    /// namespace, or the one key of a single-key namespace.
    pub owners: Vec<String>,
    /// How many owner signatures the namespace needs.
    pub owner_threshold: u32,
    /// The owners whose signatures the proposal carries.
    pub owner_signatures: Vec<String>,
    /// Every host the mapping names, this node included.
    pub hosts: Vec<ExternalPartyHost>,
    /// How many hosts must confirm a transaction of the party.
    pub confirmation_threshold: u32,
    /// The fingerprints of the party's signing keys.
    pub signing_keys: Vec<String>,
    /// How many signing keys must sign a transaction of the party.
    pub signing_threshold: u32,
    /// A property the operator should know before approving.
    pub warning: Option<String>,
}

/// Response of `GET` and `PUT /hosting-approval/config`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HostingApprovalConfigResponse {
    pub config: HostingApprovalConfig,
    /// Unix seconds of the last change. `None` until an operator saves.
    pub updated_at: Option<i64>,
    /// Who made the last change.
    pub updated_by: Option<String>,
}

/// One hosting proposal that names this participant, and where it stands.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HostingRequest {
    /// The hash of the proposed transaction, in hex.
    pub transaction_hash: String,
    pub party_id: String,
    pub state: HostingRequestState,
    /// Why the request is in its state.
    pub check_result: String,
    /// Unix seconds when this node first saw the proposal.
    pub first_seen_at: i64,
    /// Unix seconds of the last change of state.
    pub updated_at: i64,
    pub details: HostingRequestDetails,
}

/// Response of `GET /hosting-requests`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HostingRequestsResponse {
    /// The requests, newest first.
    pub requests: Vec<HostingRequest>,
}

// ============================================================================
// Tenant API DTOs (wallet-facing `/v0/tenant/*`)
//
// Wallet-driven flow: the wallet generates and holds the Ed25519 key and DPM
// relays. Every binary field on the wire is base64 (STANDARD engine).
//
// Both halves of each pair derive `Serialize` + `Deserialize`: the server reads
// the requests and writes the responses, and the `decman-wallet` client does the
// mirror image. One definition per message keeps the two ends from drifting.
// ============================================================================

/// Request to prepare the onboarding topology for a wallet-held external party.
/// The wallet sends only its public key; DPM relays it to Canton and returns the
/// unsigned topology for the wallet to sign.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantPrepareRequest {
    /// Human-readable hint forming the party id's identifier segment.
    pub party_hint: String,
    /// The party's raw 32-byte Ed25519 public key, base64-encoded.
    pub public_key: String,
    /// Participants that will host the party (beyond this host).
    #[serde(default)]
    pub hosting_peers: Vec<CantonId>,
    /// Confirmation threshold for the hosting set. `None` defaults to `N-1` (one
    /// less than the number of hosting participants), never `N`, so a host can
    /// always exit later.
    #[serde(default)]
    pub confirmation_threshold: Option<u32>,
}

/// The unsigned onboarding topology for the wallet to sign. Every entry of
/// `transaction_hashes` and `topology_transactions` is base64-encoded, and the two
/// are index-aligned: `transaction_hashes[i]` is the hash to sign for
/// `topology_transactions[i]`.
///
/// The wallet signs each hash separately rather than one combined hash. Canton
/// hands us these hashes, so nothing here re-derives a Canton hash — and the
/// signatures go straight onto the transactions the node submits.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantPrepareResponse {
    /// The party id Canton derived (`{party_hint}::{fingerprint}`).
    pub party_id: String,
    /// The hash to sign for each transaction, base64-encoded, index-aligned with
    /// `topology_transactions`.
    pub transaction_hashes: Vec<String>,
    /// The serialized topology transactions, each base64-encoded.
    pub topology_transactions: Vec<String>,
}

/// Request to onboard a wallet-held external party from its signed topology.
/// `public_key` and every `topology_transactions` / `signatures` entry are
/// base64-encoded.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantExecuteRequest {
    pub party_hint: String,
    /// The party's raw Ed25519 public key, base64-encoded.
    pub public_key: String,
    /// The (unchanged) topology transactions from `TenantPrepareResponse`. The
    /// host set and confirmation threshold are carried inside these signed
    /// transactions, so they are not (and must not be) passed separately.
    pub topology_transactions: Vec<String>,
    /// One base64-encoded Ed25519 signature per transaction, index-aligned with
    /// `topology_transactions`: `signatures[i]` signs the hash the prepare step
    /// returned for `topology_transactions[i]`.
    pub signatures: Vec<String>,
    /// Fingerprint of the signing key (the `{fingerprint}` party-id segment).
    pub signed_by: String,
}

/// Response to a wallet onboarding request. Reports this host's view only: the
/// wallet calls `/execute` on every host and aggregates. `Completed` means this
/// host's authorized `PartyToParticipant` names it; `InProgress` means the
/// topology is still a proposal here (more hosts must sign).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantExecuteResponse {
    pub status: WorkflowProgress,
    pub party_id: String,
}

/// What permission a joining host gets.
///
/// Two shapes, and the plan calls them B1 and B2. `Confirmation` is the
/// co-validated one: several hosts confirm for the party and the threshold can
/// rise above 1. `Submission` is failover-only: any single host can submit for
/// the party, so uptime improves with no change to the party's application, but
/// each host acts alone.
///
/// Canton fixes the boundary between them — `topology.proto`: "if threshold > 1,
/// must be Confirmation or Observation" — so `Submission` is available only
/// while the threshold stays 1.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum HostPermission {
    /// Co-validating. The default, and the only option once the threshold is
    /// above 1.
    #[default]
    Confirmation,
    /// Failover-only. Requires the party's threshold to be 1.
    Submission,
}

/// Request to prepare an add-hosts topology for an existing external party.
///
/// The wallet pins `base_serial` — the serial it read from the party's current
/// mapping — so every host builds the same serial N+1 transaction. A host whose
/// own view has moved on refuses rather than quietly preparing different bytes.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsRequest {
    /// Full party id (`{hint}::{fingerprint}`) of the party gaining hosts.
    pub party_id: String,
    /// Permission the joining hosts get. Defaults to `Confirmation`.
    ///
    /// `Submission` is the failover-only offer: it needs no change to the
    /// party's application, because the host keeps submitting on its behalf
    /// rather than the party signing for itself. It is refused unless the
    /// party's threshold is 1, which is Canton's rule, not ours.
    #[serde(default)]
    pub permission: HostPermission,
    /// Participants to add. Each lands at `permission` with Canton's onboarding
    /// marker, and none may already host the party.
    pub new_hosts: Vec<CantonId>,
    /// The serial the wallet read from the party's current `PartyToParticipant`.
    pub base_serial: u32,
}

/// The unsigned add-hosts topology for the wallet to sign. Base64 and
/// index-aligned exactly as [`TenantPrepareResponse`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsPrepareResponse {
    /// The party gaining hosts, echoed back.
    pub party_id: String,
    /// The serial the returned transactions carry (`base_serial + 1`).
    pub serial: u32,
    /// The hash to sign for each transaction, base64-encoded.
    pub transaction_hashes: Vec<String>,
    /// The serialized topology transactions, each base64-encoded.
    pub topology_transactions: Vec<String>,
}

/// Request to submit a wallet-signed add-hosts topology on one host.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsExecuteRequest {
    /// Full party id of the party gaining hosts.
    pub party_id: String,
    /// The serial the wallet pinned when it prepared. Re-checked against this
    /// host's head state before anything is signed.
    pub base_serial: u32,
    /// The (unchanged) transactions from `TenantAddHostsPrepareResponse`. The
    /// host set rides inside them and must not be passed separately.
    pub topology_transactions: Vec<String>,
    /// One base64-encoded signature per transaction, index-aligned.
    pub signatures: Vec<String>,
    /// Fingerprint of the party key that produced the signatures.
    pub signed_by: String,
}

/// Response to an add-hosts submission. Reports this host's view only.
/// `Completed` means this host's authorized mapping already carries the new
/// hosts; `InProgress` means the change is still a proposal here.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsExecuteResponse {
    pub status: WorkflowProgress,
    pub party_id: String,
    /// The serial this host now has for the party. Advances once the change is
    /// authorized; still the base serial while it is a proposal.
    pub serial: u32,
}

/// Joining-host signatures returned only after the participant disconnects.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsStageResponse {
    pub party_id: String,
    pub base_serial: u32,
    /// Base64-encoded versioned SignedTopologyTransaction envelopes.
    pub signed_topology_transactions: Vec<String>,
}

/// Relay the disconnected joiners' signatures through a current hosting participant.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAddHostsPublishRequest {
    pub party_id: String,
    #[serde(default)]
    pub permission: HostPermission,
    pub new_hosts: Vec<CantonId>,
    pub base_serial: u32,
    /// Base64-encoded versioned SignedTopologyTransaction envelopes from stage.
    pub signed_topology_transactions: Vec<String>,
}

/// One block of the party's ACS, plus the packages needed to validate it.
///
/// The wallet is the transport: it reads block N here and hands block N to the
/// joining host, which feeds it straight into its open `ImportPartyAcs` stream.
/// Nothing lands on disk at either end, so the size of the party stops deciding
/// whether the transfer is possible — the same property the add-party path gets
/// from its node-to-node pipe.
///
/// Forward-only. The export stream cannot rewind, so a broken transfer restarts
/// from block 1 with a fresh export rather than resuming.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAcsBlockResponse {
    /// The party the block belongs to.
    pub party_id: String,
    /// This block's sequence number, 1-based. Echoed so the wallet can prove a
    /// response belongs to the block it asked for.
    #[cfg_attr(feature = "typegen", ts(type = "number"))]
    pub seq: u64,
    /// The block's bytes, base64-encoded. Empty on the final block.
    pub chunk: String,
    /// Whether this is the final block. The wallet relays it like any other;
    /// the joiner treats it as the end of the stream.
    pub end: bool,
    /// Total bytes the export produced. Only meaningful when `end`.
    #[cfg_attr(feature = "typegen", ts(type = "number"))]
    pub total_len: u64,
    /// SHA-256 over everything the export produced, hex. Only meaningful when
    /// `end`, and what lets the joiner prove after the fact what it fed Canton.
    pub sha256: String,
    /// Package ids the joiner must have vetted before it can validate the
    /// snapshot. Repeated on every block so a wallet need not have kept the
    /// first response.
    pub package_ids: Vec<String>,
    /// Whether `package_ids` is trustworthy.
    ///
    /// The scan reads the party's contracts over the **Ledger** API, which needs
    /// a credential for that party. A node hosting an external party holds no
    /// such credential — the whole point is that the key is the wallet's — so on
    /// those deployments the scan cannot run and this is `false` with
    /// `package_ids` empty.
    ///
    /// `false` does not make the import unsafe: Canton re-validates every
    /// contract during `ImportPartyAcs` and fails on a missing package. It means
    /// that failure arrives *after* the joiner has disconnected rather than
    /// before, so an operator should confirm the joiner has the party's DARs
    /// vetted first.
    pub package_preflight: bool,
}

/// One relayed ACS block, handed to the joining host.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAcsImportRequest {
    /// The party being replicated onto this host.
    pub party_id: String,
    /// The serial the add-hosts write was pinned to. Keys this replication, so
    /// a target that was removed and later re-added does not inherit the first
    /// attempt's state.
    pub base_serial: u32,
    /// This block's sequence number, 1-based. Block 1 starts a fresh import;
    /// anything else must be the block this host is waiting for.
    #[cfg_attr(feature = "typegen", ts(type = "number"))]
    pub seq: u64,
    /// The block's bytes, base64-encoded. Empty on the final block.
    pub chunk: String,
    /// Whether this is the final block.
    pub end: bool,
    /// The export's total length, from the source's final block.
    #[serde(default)]
    #[cfg_attr(feature = "typegen", ts(type = "number"))]
    pub total_len: u64,
    /// The export's SHA-256, from the source's final block.
    #[serde(default)]
    pub sha256: String,
    /// The package ids that came with it.
    #[serde(default)]
    pub package_ids: Vec<String>,
}

/// What the joining host did with a relayed block.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantAcsImportResponse {
    pub party_id: String,
    /// The block this host took. The call returns only once Canton has consumed
    /// it, which is what paces the wallet — neither end buffers.
    #[cfg_attr(feature = "typegen", ts(type = "number"))]
    pub seq: u64,
    /// Whether the final block landed and the import finished.
    pub complete: bool,
    /// Whether the snapshot was imported. `false` with `complete` means it was
    /// empty and the import was skipped, which is a success, not a failure.
    pub imported: bool,
    /// Whether Canton's onboarding marker is gone, i.e. the party is live on
    /// this host. `false` means the clearing transaction is proposed but not
    /// yet authorized — the party is hosted here but still suspended.
    pub marker_cleared: bool,
}

/// Request to prepare a confirmation-threshold change for an existing external
/// party. Separate from add-hosts on purpose: a newly added host cannot confirm
/// until its onboarding marker clears, so the two writes must not be combined.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantThresholdRequest {
    pub party_id: String,
    /// The threshold to move to. Must be between 1 and the number of hosts
    /// currently able to confirm — marked hosts do not count.
    pub new_threshold: u32,
    /// The serial the wallet read from the party's current mapping.
    pub base_serial: u32,
}

/// Request to submit a wallet-signed threshold change on one host.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantThresholdExecuteRequest {
    pub party_id: String,
    pub base_serial: u32,
    pub topology_transactions: Vec<String>,
    pub signatures: Vec<String>,
    pub signed_by: String,
}

/// Request to prepare a local party's conversion to an externally-signed one.
///
/// Only the node whose namespace owns the party can do this, and even it cannot
/// do it alone: the returned hash must be signed by the key being adopted.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct LocalPartyAdoptRequest {
    /// The local party. Its namespace must be this participant's.
    pub party_id: String,
    /// The raw 32-byte Ed25519 public key to adopt, base64-encoded.
    pub public_key: String,
    /// The serial the caller read from the party's current mapping.
    pub base_serial: u32,
}

/// Request to submit the owner-signed conversion.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct LocalPartyAdoptExecuteRequest {
    pub party_id: String,
    pub base_serial: u32,
    /// The adopted key, so the host can rebuild what the mapping must carry
    /// rather than trusting the submitted bytes.
    pub public_key: String,
    pub topology_transactions: Vec<String>,
    pub signatures: Vec<String>,
    pub signed_by: String,
}

/// A hosted party's current topology, as this host sees it.
///
/// Exists because `base_serial` is required by every write in this API and was
/// otherwise undiscoverable: a wallet has no Canton Admin API access, and
/// neither the status endpoint nor `/external-parties` reported the serial. The
/// writes were only usable by a caller that already knew something it had no way
/// to learn.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantPartyStateResponse {
    pub party_id: String,
    /// The authorized mapping's serial. Pin this as `base_serial` on the next
    /// write.
    pub serial: u32,
    /// How many hosts must confirm.
    pub threshold: u32,
    /// How many participants host the party.
    pub host_count: u32,
    /// Hosts still carrying Canton's onboarding marker, which confirm nothing
    /// until it clears. A threshold above `host_count - onboarding_hosts` is one
    /// the party cannot currently meet.
    pub onboarding_hosts: u32,
    /// Whether the party carries its own signing key, i.e. whether it is
    /// externally signed.
    ///
    /// This is the line the runbook routes on: a local party without one is a
    /// candidate for conversion, and one with it has already been converted (or
    /// was external from the start). Nothing else on the node reported it, so
    /// an operator learned which case they had by calling prepare and reading
    /// the 400.
    pub has_signing_key: bool,
}

/// A wallet provider's request that THIS host stop hosting an external party.
///
/// The host removes only itself, with its own key, so no party signature is
/// involved. Canton accepts that when the threshold is unchanged and exactly one
/// host leaves.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantUnhostRequest {
    /// Full party id of the party this host leaves.
    pub party_id: String,
    /// This host's own participant id. A request naming another participant is
    /// refused, so a caller cannot mistake which host it is talking to.
    pub participant_id: CantonId,
    /// The serial the caller read from the party's current mapping.
    pub base_serial: u32,
    /// Whether to archive the Splice contracts this host's validator holds for
    /// the party first. Omitted means yes. Send `false` only for a host that
    /// never acted as the party's Splice validator.
    pub splice_cleanup: Option<bool>,
}

/// An operator's request that this node stop hosting an external party. The
/// party is named in the path.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartyUnhostRequest {
    /// The serial the preview reported.
    pub base_serial: u32,
    /// As on [`TenantUnhostRequest`]: omitted means yes.
    pub splice_cleanup: Option<bool>,
}

/// What an unhost attempt did, from either entry point.
///
/// `Completed` means this host's head state no longer lists it. `InProgress`
/// means the topology write was accepted but is not effective yet; repeat the
/// call to see it finish. `Failed` means a step failed after work started; the
/// audit row holds the reason.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartyUnhostResponse {
    pub status: WorkflowProgress,
    pub party_id: String,
    /// The serial this host reads for the party now.
    pub serial: u32,
    /// `ValidatorRight` contracts this attempt archived.
    pub validator_rights_archived: Vec<String>,
    /// `TransferPreapproval` contracts this attempt cancelled.
    pub preapprovals_cancelled: Vec<String>,
    /// The audit row that records this attempt.
    pub audit_id: i64,
}

/// What an unhost would do on this node right now. Nothing is written.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExternalPartyUnhostPreview {
    pub party_id: String,
    /// The serial to pin as `base_serial` on the unhost.
    pub serial: u32,
    /// How many hosts must confirm. The unhost leaves it unchanged.
    pub threshold: u32,
    /// The hosts that remain once this node leaves.
    pub remaining_hosts: Vec<String>,
    /// This node's validator operator party, or `None` when
    /// `DECPM_VALIDATOR_OPERATOR_PARTY` is unset and no Splice cleanup can run.
    pub validator_operator_party: Option<String>,
    /// `ValidatorRight` contracts the unhost archives.
    pub validator_rights: Vec<String>,
    /// `TransferPreapproval` contracts the unhost cancels.
    pub preapprovals_to_cancel: Vec<String>,
    /// `TransferPreapproval` contracts past their expiry. The DSO expires
    /// these, so the unhost leaves them alone.
    pub preapprovals_expired: Vec<String>,
    /// Why the unhost would be refused, or `None` when it can go ahead.
    pub blocker: Option<String>,
}

/// One attempt to make this node leave an external party.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct UnhostAuditEntry {
    pub id: i64,
    pub party_id: String,
    pub participant_id: String,
    /// `operator` or `tenant`.
    pub requested_via: String,
    /// The admin user, or `tenant-key-N` for the Nth configured tenant key.
    pub requested_by: String,
    pub serial_before: Option<u32>,
    pub serial_after: Option<u32>,
    pub validator_rights_archived: Vec<String>,
    pub preapprovals_cancelled: Vec<String>,
    pub splice_cleanup: bool,
    /// The step the attempt reached: `preconditions`, `splice_cleanup`,
    /// `topology` or `done`.
    pub step: String,
    /// The earlier attempt this one resumed, if any.
    pub resumed_from: Option<i64>,
    /// Unix seconds.
    pub started_at: i64,
    /// Unix seconds. `None` while the attempt runs, or after a crash.
    pub finished_at: Option<i64>,
    /// `in_progress`, `completed` or `failed`.
    pub status: String,
    pub error: Option<String>,
}

/// Response wrapper for `GET /external-parties/{party_id}/unhost-audit`,
/// newest first.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct UnhostAuditResponse {
    pub entries: Vec<UnhostAuditEntry>,
}

/// One tenant API call that wrote topology or state on this node, or the end
/// of one ACS import.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantCallAuditEntry {
    pub id: i64,
    /// Unix seconds.
    pub called_at: i64,
    /// The index of the caller's key in `DECPM_TENANT_API_KEYS`, or in
    /// `DECPM_OPERATOR_API_KEYS` for an operator key. `key_id` tells the two
    /// apart. `None` in insecure mode, where no key is checked.
    pub key_index: Option<u32>,
    /// The first 16 hex characters of the SHA-256 of the caller's key. It
    /// still names the key after `DECPM_TENANT_API_KEYS` is reordered. `None`
    /// in insecure mode.
    pub key_id: Option<String>,
    /// The route that was called, such as `/v0/tenant/add-hosts/execute`. An
    /// ACS import row adds `(start)`, `(end)`, `(completed)` or `(abandoned)`
    /// to its route.
    pub endpoint: String,
    /// At most 256 characters. A longer value ends in `…[truncated]`.
    pub party_id: Option<String>,
    /// The HTTP status the call answered with. `None` for the end of an ACS
    /// import (`(completed)` or `(abandoned)`), which no call answers.
    pub http_status: Option<u16>,
    /// The error the call answered with, or why an import was abandoned.
    /// `None` on success. At most 1024 characters, like `party_id`.
    pub error: Option<String>,
}

/// Response wrapper for `GET /tenant-call-audit`, newest first.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TenantCallAuditResponse {
    pub entries: Vec<TenantCallAuditEntry>,
}

/// Response for key status check
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct KeyStatusResponse {
    pub has_keys: bool,
    pub public_key: Option<String>,
}

/// Payload sent inside an `InviteOnboarding` Noise message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct OnboardingInvitePayload {
    pub prefix: String,
    pub participants: Vec<CantonId>,
    /// Initial signing threshold the coordinator will use, so the invitation
    /// and run cards can show it before the proposals are built. `None` from
    /// an older coordinator that predates the field (the card then omits it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<i32>,
    /// The confirmation threshold the coordinator will propose. `None` means
    /// it equals `threshold`, which is all an older coordinator sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    /// The coordinator's `workflow_runs` instance name for this run. Echoed
    /// back in `DeclineInvitationPayload` so the coordinator can tell a
    /// decline of THIS run apart from a stale invite of an earlier run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Payload sent inside a `DeclineInvitation` Noise message — peer telling
/// the coordinator that it has rejected an outstanding invitation so the
/// coordinator can fail its matching in-progress run with a clear error.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DeclineInvitationPayload {
    pub kind: WorkflowKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The coordinator run this decline targets (from the invite payload).
    /// `None` when the invite predates this field — the coordinator then
    /// falls back to kind + membership checks only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
    /// Set when the peer accepted the invitation and later gave up on the
    /// run, with `reason` saying why. The coordinator then counts the peer
    /// out of the run instead of treating it as a decline. A coordinator
    /// that predates the field ignores it and fails the run as declined.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub abandoned: bool,
}

/// Payload sent inside an `InviteDars` Noise message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DarsInvitePayload {
    pub dar_filenames: Vec<String>,
    /// SHA-256 of each DAR's content, hex encoded and index-aligned with
    /// `dar_filenames`. A peer pins the accepted content with these, so a
    /// coordinator cannot get a different DAR vetted under an accepted name.
    /// Empty from a coordinator that predates the field; the peer then falls
    /// back to checking filenames only.
    #[serde(default)]
    pub dar_hashes: Vec<String>,
    /// The member set (selected peers) this distribution targets, so the peer
    /// card can render the same participant list the coordinator shows.
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Peer -> coordinator: "send me this DAR of that run, I want to read it
/// before I accept". The index is into the invite's `dar_filenames`, so a peer
/// can only name a DAR it was offered, and the filename rides along for the
/// coordinator to check that the two still agree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestDarPayload {
    /// The coordinator's run instance name, from the invite.
    pub workflow_instance: String,
    /// Index into the invite's `dar_filenames`.
    pub index: usize,
    /// The filename at that index, as the invite gave it.
    pub filename: String,
}

/// Payload sent inside an `InviteKick` Noise message — gives the peer enough
/// context to show "kicking X from dec party Y, threshold a→b" before the kick
/// proposals arrive later in the workflow.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct KickInvitePayload {
    pub dec_party_id: CantonId,
    /// The participant that leaves. `None` for an owner key that no peer has
    /// claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_participant: Option<CantonId>,
    /// The namespace owner key the kick removes. Absent from coordinators
    /// that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked_owner_key: Option<String>,
    pub new_threshold: i32,
    pub previous_threshold: i32,
    /// The confirmation threshold the coordinator will propose. `None` means
    /// it equals `new_threshold`, which is all an older coordinator sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    /// The surviving member set the kick targets, so the peer card renders
    /// the same participant list the coordinator shows.
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Payload sent inside an `InviteAddParty` Noise message — gives the peer
/// enough context to show "adding X to dec party Y, threshold a→b" before
/// the proposals arrive. Sent both to the existing members and to the new
/// member itself (which recognises its own id in `new_participant`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AddPartyInvitePayload {
    pub dec_party_id: CantonId,
    pub new_participant: CantonId,
    pub new_threshold: i32,
    pub previous_threshold: i32,
    /// The confirmation threshold the coordinator will propose. `None` means
    /// it equals `new_threshold`, which is all an older coordinator sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    /// The full post-add member set, so the peer card renders the same
    /// participant list the coordinator shows.
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Payload sent inside an `InviteChangeThreshold` Noise message — gives the
/// peer enough context to show "changing dec party Y threshold a→b" before the
/// proposals arrive.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ChangeThresholdInvitePayload {
    pub dec_party_id: CantonId,
    pub new_threshold: i32,
    pub previous_threshold: i32,
    /// The confirmation threshold the coordinator will propose. `None` means
    /// it equals `new_threshold`, which is all an older coordinator sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_threshold: Option<i32>,
    /// The party's member set, so the peer card renders the same participant
    /// list the coordinator shows.
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Payload sent inside an `InviteRotateKey` Noise message. It names the key
/// the coordinator replaces, and the thresholds the proposal keeps, so the
/// peer can check the proposal against what its operator accepted.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RotateKeyInvitePayload {
    pub dec_party_id: CantonId,
    /// Fingerprint of the coordinator's Daml key that leaves the party.
    pub rotated_key: String,
    /// The namespace threshold, which the party's signing keys also use.
    pub threshold: i32,
    /// The confirmation threshold of the party's P2P mapping.
    pub confirmation_threshold: i32,
    /// The party's member set, the coordinator included.
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// Payload sent inside an `InviteContracts` Noise message — mirrors the rich
/// Kick payload so the peer card can show the dec party, member set, and the
/// package/contract names being deployed before the proposals arrive.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractsInvitePayload {
    pub dec_party_id: CantonId,
    #[serde(default)]
    pub participants: Vec<CantonId>,
    /// Human-readable contract/package names (from `ContractDefinition.name`).
    #[serde(default)]
    pub package_names: Vec<String>,
    /// Ordered creates committed to before acceptance, independent of ledger preparation.
    #[serde(default)]
    pub contract_intents: Vec<ContractDeploymentIntent>,
    /// The coordinator's run instance name (see `OnboardingInvitePayload`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_instance: Option<String>,
}

/// The exact create a contracts invitation authorizes. The argument hash uses
/// DecMan's normalized Daml value encoding (record labels and type annotations omitted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractDeploymentIntent {
    pub package_id: String,
    pub module_name: String,
    pub entity_name: String,
    pub argument_hash: String,
}

/// Response for pending invitations endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PendingInvitationsResponse {
    pub invitations: Vec<PendingInvitation>,
}

/// Response for the handled invitations endpoint, newest first
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct HandledInvitationsResponse {
    pub invitations: Vec<HandledInvitation>,
}

/// Request to accept or decline an invitation
#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InvitationActionRequest {
    pub id: String,
}

// ============================================================================
// Auth DTOs
// ============================================================================

/// Authentication status for a party
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum AuthStatus {
    Authenticated,
    Mock,
    Failed { error: String },
    NotConfigured,
}

/// User rights validation result
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RightsStatus {
    /// Whether user can actAs the member party
    pub member_party_act_as: bool,
    /// Whether user can readAs the member party
    pub member_party_read_as: bool,
    /// Whether user can actAs the decentralized party
    pub dec_party_act_as: bool,
    /// Whether user can readAs the decentralized party
    pub dec_party_read_as: bool,
}

impl RightsStatus {
    /// Check if all required rights are present
    pub fn is_valid(&self) -> bool {
        self.member_party_act_as
            && self.member_party_read_as
            && self.dec_party_act_as
            && self.dec_party_read_as
    }
}

/// Authentication status for a single party
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PartyAuthStatus {
    pub dec_party_id: CantonId,
    pub member_party_id: CantonId,
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keycloak_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keycloak_realm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_audience: Option<String>,
    pub status: AuthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights: Option<RightsStatus>,
}

/// Response for the auth status endpoint
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AuthStatusResponse {
    pub parties: Vec<PartyAuthStatus>,
}

/// Result of an authentication test
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AuthTestResult {
    pub party_id: CantonId,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response for the auth test endpoint
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AuthTestResponse {
    pub results: Vec<AuthTestResult>,
}

/// One participant's member party for a given dec party. `None`
/// member_party_id = peer not configured / unreachable.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct KnownMember {
    pub participant_uid: CantonId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_party_id: Option<CantonId>,
}

/// Response for `GET /governance/known-members`.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct KnownMembersResponse {
    pub members: Vec<KnownMember>,
}

/// Request body for `POST /party-config/discover-member-party`. Mirrors the
/// `PartyConfigRequest` shape: either Keycloak fields or Auth0 fields are
/// supplied, used to mint a one-shot token and look up the authenticated
/// user's primary party from Canton's UserManagementService.
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DiscoverMemberPartyRequest {
    #[serde(default)]
    pub keycloak_url: String,
    #[serde(default)]
    pub keycloak_realm: String,
    #[serde(default)]
    pub keycloak_client_id: String,
    #[serde(default)]
    pub keycloak_client_secret: Option<String>,
    #[serde(default)]
    pub keycloak_username: Option<String>,
    #[serde(default)]
    pub keycloak_password: Option<String>,
    #[serde(default)]
    pub auth0_domain: Option<String>,
    #[serde(default)]
    pub auth0_audience: Option<String>,
    #[serde(default)]
    pub auth0_client_id: Option<String>,
    #[serde(default)]
    pub auth0_client_secret: Option<String>,
}

/// Response for `POST /party-config/discover-member-party`. `primary_party`
/// is `None` when Canton's user has no primary party assigned.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DiscoverMemberPartyResponse {
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_party: Option<CantonId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Request to grant the configured user the rights they need to act on a dec party
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct GrantRightsRequest {
    /// Decentralized party whose coordinator user should receive rights
    pub dec_party_id: CantonId,
    /// Keycloak client_id of the admin (validator) client whose service-account
    /// user has ParticipantAdmin on Canton. Provided per-call by the operator;
    /// never stored.
    pub admin_client_id: String,
    /// Keycloak client_secret matching admin_client_id. Provided per-call by
    /// the operator; never stored.
    pub admin_client_secret: String,
}

/// Response for the grant-rights endpoint
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct GrantRightsResponse {
    /// Refreshed rights status after the grant call
    pub rights: RightsStatus,
}

// ============================================================================
// Governance building-block DTOs (no on-chain decimals)
// ============================================================================

/// Instrument identifier (admin + id)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentId {
    pub admin: String,
    pub id: String,
}

/// Credential claim (subject, property, value)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct Claim {
    pub subject: String,
    pub property: String,
    pub value: String,
}

/// One claim a `PartyCredentialRequirement` demands: a credential's claims
/// must contain this `(property, value)` pair. The Daml side is a
/// `DA.Types:Tuple2 Text Text`; the wire shape names the halves instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RequiredClaim {
    pub property: String,
    pub value: String,
}

/// A credential requirement on a party: `issuer` must have issued the party
/// a credential whose claims contain every entry of `required_claims`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PartyCredentialRequirement {
    pub issuer: CantonId,
    #[serde(default)]
    pub required_claims: Vec<RequiredClaim>,
}

/// One offboarded instrument issuer and the credentials to revoke for it. The
/// Daml side checks that every claim on each credential names this issuer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentIssuerCredentials {
    pub instrument_issuer: CantonId,
    #[serde(default)]
    pub credential_cids: Vec<String>,
}

/// Which governance system a request targets
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub enum GovernanceType {
    /// GovernanceRules self-management (GovernanceSelfAction)
    #[default]
    CoreSelf,
    /// GovernanceRules domain actions (GovernableAction proposals)
    CoreDomain,
}

/// Instrument allowance for token preapproval
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentAllowance {
    pub id: String,
}

/// Additional identifier for an instrument, supplied at `SetupUtility` time.
/// Mirrors `Utility.Registry.Holding.V0.Types.InstrumentIdentifier` — used to
/// record standard market symbols (e.g. Ticker, ISIN) alongside the primary
/// `instrument_id_text` UUID.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentIdentifier {
    pub source: CantonId,
    pub id: String,
    pub scheme: String,
}

/// A disclosed contract to include in the ledger submission
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct DisclosedContractInput {
    pub contract_id: String,
    pub blob: String, // base64-encoded created_event_blob
}

/// Request to expire a stale confirmation
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ExpireConfirmationRequest {
    pub party_id: CantonId,
    pub rules_contract_id: String,
    pub confirmation_cid: String,
    #[serde(default)]
    pub governance_type: GovernanceType,
}

/// Request to cancel (revoke) own confirmation
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct CancelConfirmationRequest {
    pub party_id: CantonId,
    pub confirmation_cid: String,
    #[serde(default)]
    pub governance_type: GovernanceType,
}

/// Request to retract a proposal the caller proposed.
///
/// `confirmation_cid` carries the caller's own confirmation on that proposal,
/// which `/governance/propose` always creates. The server archives it in the
/// same transaction, because a confirmation that outlives its proposal can
/// only be cleared by its own confirmer, and only `GovernanceConfirmation_Cancel`
/// clears it without waiting for the expiry time.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct CancelProposalRequest {
    pub party_id: CantonId,
    pub proposal_cid: String,
    #[serde(default)]
    pub confirmation_cid: Option<String>,
}

/// State of a GovernanceRules contract
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct GovernanceState {
    pub contract_id: String,
    pub governance_party: CantonId,
    pub members: Vec<CantonId>,
    pub threshold: i64,
    /// Parties that may propose governance actions but not confirm or execute
    /// them (`GovernanceRules.additionalProposers`). Empty when the rules
    /// contract sets none; `default` accepts a response from a node that
    /// predates the field.
    #[serde(default)]
    pub additional_proposers: Vec<CantonId>,
    /// Parties that observe the rules contract without hosting the governance
    /// party (`GovernanceRules.disclosureObservers`). Empty when the rules
    /// contract sets none or predates the field; `default` accepts a response
    /// from a node that predates it.
    #[serde(default)]
    pub disclosure_observers: Vec<CantonId>,
    // Optional on the wire: older governance rules contracts predate this field.
    // `skip_serializing_if` omits it when None and `default` accepts it missing;
    // ts-rs renders it as an optional TS property via the type's `optional_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_confirmation_timeout_microseconds: Option<i64>,
    /// The package-name ref the active rules contract actually lives under,
    /// e.g. `#governance-core-v0-rc4`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_ref: Option<String>,
    /// True when the active governance-core rules contract was found under an
    /// older package than the configured `governance_core` ref (a fallback
    /// hit) — the party should be migrated to the latest package.
    #[serde(default)]
    pub out_of_date: bool,
}

/// Response for the governance state endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct GovernanceStateResponse {
    pub state: Option<GovernanceState>,
}

/// Information about a ProviderService contract
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProviderServiceInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub provider: CantonId,
}

/// Response for the provider services endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProviderServicesResponse {
    pub services: Vec<ProviderServiceInfo>,
}

/// Information about a UserService contract
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct UserServiceInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub user: CantonId,
}

/// Response for the user services endpoint
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct UserServicesResponse {
    pub services: Vec<UserServiceInfo>,
}

/// Information about an InstrumentConfiguration contract (one "token" the
/// governance party can mint/burn against). `instrument_admin` and
/// `instrument_id` are read off the contract's `defaultIdentifier` field and
/// match the `InstrumentId { admin, id }` shape required by Mint/Burn
/// proposals.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentInfo {
    pub contract_id: String,
    pub instrument_admin: CantonId,
    pub instrument_id: String,
    /// The fields an `update_instrument_configuration` proposal replaces, so
    /// its form can start from the current values. `None` when the contract
    /// could not be read.
    #[serde(default)]
    pub configuration: Option<InstrumentConfigurationFields>,
}

/// The replaceable fields of an `InstrumentConfiguration`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentConfigurationFields {
    pub additional_identifiers: Vec<InstrumentIdentifier>,
    pub issuer_requirements: Vec<PartyCredentialRequirement>,
    pub holder_requirements: Vec<PartyCredentialRequirement>,
    pub check_block_list: Option<bool>,
}

/// Response for the instruments endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct InstrumentsResponse {
    pub instruments: Vec<InstrumentInfo>,
}

/// Active `Splice.Api.Token.TransferInstructionV1:TransferFactory` contract
/// visible to the party. The frontend joins these to the party's holdings by
/// `expected_admin == holding.instrument_admin` to prefill the TransferFactory
/// CID and expected-admin fields on the Transfer Proposal form.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TransferFactoryInfo {
    pub contract_id: String,
    pub expected_admin: CantonId,
}

/// Response for the transfer-factories endpoint.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TransferFactoriesResponse {
    pub transfer_factories: Vec<TransferFactoryInfo>,
}

/// A `Utility.Credential.V0.Credential:Credential` contract visible to the
/// party. The accept mint/burn request forms list these so the issuer
/// credentials backing the accept no longer have to be pasted in by hand.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct CredentialInfo {
    pub contract_id: String,
    pub issuer: CantonId,
    pub holder: CantonId,
    /// The template's `id` field — the credential's identifier.
    pub credential_id: String,
    pub description: String,
    /// The credential's claims. Each claim's `subject` names the party the
    /// credential attests for.
    pub claims: Vec<Claim>,
}

/// Response for the credentials endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct CredentialsResponse {
    pub credentials: Vec<CredentialInfo>,
}

/// Information about a RegistrarService contract
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RegistrarServiceInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub registrar: CantonId,
}

/// Response for the registrar services endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RegistrarServicesResponse {
    pub services: Vec<RegistrarServiceInfo>,
}

/// A pending `RegistrarServiceRequest` contract visible to the party. The
/// OnboardRegistrar form lists these so the request backing the onboard can
/// be picked instead of pasted in by hand.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RegistrarServiceRequestInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub provider: CantonId,
    pub registrar: CantonId,
    /// The request's `createTransferRule` flag. The SDK treats an absent
    /// flag like `false`, and this field mirrors that reading.
    pub create_transfer_rule: bool,
    /// The request's `createAllocationFactory` flag, read like
    /// `create_transfer_rule`.
    pub create_allocation_factory: bool,
}

/// Response for the registrar service requests endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct RegistrarServiceRequestsResponse {
    pub registrar_service_requests: Vec<RegistrarServiceRequestInfo>,
}

/// A `ProviderConfiguration` contract visible to the party. The
/// OnboardRegistrar form lists these so the configuration backing the
/// onboard can be picked instead of pasted in by hand.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProviderConfigurationInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub provider: CantonId,
}

/// Response for the provider configurations endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ProviderConfigurationsResponse {
    pub provider_configurations: Vec<ProviderConfigurationInfo>,
}

/// A `StoredBlockListPartyShas` shard of a registrar's block list, visible
/// to the party. The accept mint and burn request forms list these, so the
/// shards for an instrument that checks a block list can be picked.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct BlockListShardInfo {
    pub contract_id: String,
    pub operator: CantonId,
    pub registrar: CantonId,
    /// Hex prefix of the party hashes the shard covers.
    pub prefix: String,
}

/// Response for the block list shards endpoint
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct BlockListShardsResponse {
    pub block_list_shards: Vec<BlockListShardInfo>,
}

/// A contract ID with its blob
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractWithBlob {
    pub contract_id: String,
    pub blob: String,
    /// The contract's decoded fields, only when the query asked for
    /// `include_payload`: the create arguments for a template query, the
    /// queried interface's view for an interface query. Same JSON shape as the
    /// chain audit's `details`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typegen", ts(type = "any"))]
    pub payload: Option<serde_json::Value>,
}

/// DSO network info (amulet rules + DSO party)
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct NetworkInfo {
    pub dso_party_id: CantonId,
    pub amulet_rules_cid: String,
    pub amulet_rules_blob: String,
}

/// The newest open `OpenMiningRound`, as the scan API lists it. A paid
/// credential accept pins this round.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct OpenMiningRoundInfo {
    pub contract_id: String,
    /// The round number.
    pub round: u64,
    /// When the round opened, as RFC 3339.
    pub opens_at: String,
    /// When the round is due to close, as RFC 3339.
    pub target_closes_at: String,
}

/// DA Utility operator info (operator party id)
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct OperatorInfo {
    pub party_id: CantonId,
}

/// Count of active `TransferPreapproval` contracts a governance party already
/// has, split by direction. The UI uses this to warn the user that re-issuing
/// a `SetupCcPreapproval` / `SetupTokenPreapproval` proposal is pointless
/// (the on-chain choice would fail when executed).
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct TransferPreapprovalsResponse {
    /// `Splice.Wallet.TransferPreapproval:TransferPreapproval` — Canton Coin
    pub cc: usize,
    /// `Utility.Registry.App.V0.Model.TransferPreapproval:TransferPreapproval`
    pub token: usize,
}

/// Response for the generic contract query endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ContractQueryResponse {
    pub contracts: Vec<ContractWithBlob>,
}

// ============================================================================
// Party-config DTOs
// ============================================================================

/// Request to save or update party configuration. Operators submit *either*
/// the Keycloak shape (url+realm+client_id+...) or the Auth0 shape
/// (auth0_domain+audience+client_id+secret), matching whichever top-level
/// provider gates the frontend.
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
#[serde(deny_unknown_fields)]
pub struct PartyConfigRequest {
    /// The decentralized party ID
    pub dec_party_id: CantonId,
    /// The member party ID (local to this node)
    pub member_party_id: CantonId,
    /// Canton/Ledger API user ID
    pub user_id: String,
    /// Keycloak server URL
    #[serde(default)]
    pub keycloak_url: String,
    /// Keycloak realm name
    #[serde(default)]
    pub keycloak_realm: String,
    /// OAuth2 client ID
    #[serde(default)]
    pub keycloak_client_id: String,
    /// Client secret for M2M flow (None = keep existing, "" = clear)
    #[serde(default)]
    pub keycloak_client_secret: Option<String>,
    /// Username for password flow (None = keep existing, "" = clear)
    #[serde(default)]
    pub keycloak_username: Option<String>,
    /// Password for password flow (None = keep existing, "" = clear)
    #[serde(default)]
    pub keycloak_password: Option<String>,
    /// Auth0 tenant domain. When set together with the other auth0_*
    /// fields, supersedes the Keycloak fields.
    #[serde(default)]
    pub auth0_domain: Option<String>,
    /// Auth0 API audience.
    #[serde(default)]
    pub auth0_audience: Option<String>,
    /// Auth0 M2M client ID.
    #[serde(default)]
    pub auth0_client_id: Option<String>,
    /// Auth0 M2M client secret. None = keep existing, "" = clear.
    #[serde(default)]
    pub auth0_client_secret: Option<String>,
}

/// Response with party configuration (secrets masked)
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct PartyConfigResponse {
    /// The decentralized party ID
    pub dec_party_id: CantonId,
    /// `None` when no credentials are saved yet — operator must provide one via PUT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_party_id: Option<CantonId>,
    /// `None` when no credentials are saved yet — operator picks via Discover or types.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Keycloak server URL
    pub keycloak_url: String,
    /// Keycloak realm name
    pub keycloak_realm: String,
    /// OAuth2 client ID
    pub keycloak_client_id: String,
    /// Whether a client secret is configured
    pub has_client_secret: bool,
    /// Whether a username is configured
    pub has_username: bool,
    /// Whether a password is configured
    pub has_password: bool,
    /// Auth0 tenant domain (None when Auth0 not configured)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_domain: Option<String>,
    /// Auth0 API audience
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_audience: Option<String>,
    /// Auth0 M2M client ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_client_id: Option<String>,
    /// Whether an Auth0 client secret is configured
    pub has_auth0_client_secret: bool,
    /// Package identifiers for deployed Daml contracts
    pub packages: PackageConfig,
}

// ============================================================================
// Generic + audit DTOs
// ============================================================================

/// A decparty's active `CouponReassignmentDelegation`.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct CouponReassignmentDelegationSummary {
    pub cid: String,
    /// The DSO whose coupons this delegation may assign.
    pub dso: CantonId,
    pub assigners: Vec<CantonId>,
    pub beneficiary_count: usize,
}

/// A decparty's active `CouponReassignmentDelegation` contracts, newest first.
///
/// The vote forms read this so a human never pastes a contract id that a typo
/// would invalidate for the delegation's whole life. Setup prefills
/// `prior_delegation` from it; revoke prefills the contract to archive.
///
/// **Normally this holds zero or one entry.** It can hold more: the template is
/// keyless, so Canton cannot enforce the per-decparty singleton, and the
/// propose-time guard is best-effort. Two proposals racing, or a direct ledger
/// submit, can leave several active. The list reports what is really there, and
/// the **first entry is the one the automation acts on**.
///
/// Contains only the configured package's delegations. One in a superseded
/// package is not exerciseable by the actions this build proposes.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ActiveCouponReassignmentDelegation {
    /// Newest first. Empty when this decparty has none, in which case there is
    /// nothing to replace and nothing to revoke.
    pub delegations: Vec<CouponReassignmentDelegationSummary>,
}

/// Generic error response
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ErrorResponse {
    pub error: String,
}

/// Generic success response
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct MessageResponse {
    pub message: String,
}

/// Generic success boolean response
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct SuccessResponse {
    pub success: bool,
}

/// Response for workflow status check endpoints
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct WorkflowStatusResponse {
    pub status: WorkflowProgress,
    // Omit when absent so the wire matches the generated `error?: string`
    // (without `skip_serializing_if`, `None` serializes as `null`, which the
    // optional TS type does not accept).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response for the governance audit endpoint
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct AuditLogResponse {
    pub entries: Vec<AuditLogEntry>,
    pub total_returned: usize,
}

/// A single on-chain governance audit entry
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ChainAuditEntry {
    /// Ledger offset (used for sort/pagination)
    pub offset: i64,
    /// Transaction effective_at in epoch seconds
    pub timestamp: i64,
    /// propose | confirm | execute | expire | cancel | create | other
    pub event_type: String,
    pub contract_id: String,
    /// "Module:Entity"
    pub template_id: String,
    pub package_id: String,
    /// core_self | core_domain | cbtc | unknown
    pub governance_type: String,
    pub action_summary: String,
    /// Exercised choice name (None for Created events)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    /// Signatories (Created) or actingParties (Exercised)
    pub acting_parties: Vec<String>,
    pub update_id: String,
    /// Create arguments or choice argument as JSON
    #[cfg_attr(feature = "typegen", ts(type = "any"))]
    pub details: serde_json::Value,
}

/// Response for the on-chain governance audit endpoint
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typegen", derive(ts_rs::TS), ts(optional_fields))]
pub struct ChainAuditResponse {
    pub entries: Vec<ChainAuditEntry>,
    pub total_returned: usize,
    /// Cursor for the next (older) page: pass back as `before_offset`. `None`
    /// when the page was short, i.e. there is nothing older left to read.
    pub next_before_offset: Option<i64>,
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    fn party(prefix: &str) -> Result<CantonId> {
        CantonId::parse(&format!("{prefix}::1220{}", "ab".repeat(32)))
    }

    /// The database stores these labels, so each must parse back to itself
    /// and match the wire form.
    #[test]
    fn hosting_approval_labels_round_trip() -> Result<()> {
        for mode in [
            HostingApprovalMode::Off,
            HostingApprovalMode::Manual,
            HostingApprovalMode::Automatic,
        ] {
            assert_eq!(HostingApprovalMode::parse(mode.as_str()), Some(mode));
            assert_eq!(
                serde_json::to_string(&mode)?,
                format!("\"{}\"", mode.as_str())
            );
        }
        for setting in [OnPolicyFail::Manual, OnPolicyFail::Ignore] {
            assert_eq!(OnPolicyFail::parse(setting.as_str()), Some(setting));
            assert_eq!(
                serde_json::to_string(&setting)?,
                format!("\"{}\"", setting.as_str())
            );
        }
        for state in HostingRequestState::ALL {
            assert_eq!(HostingRequestState::parse(state.as_str()), Some(state));
            assert_eq!(
                serde_json::to_string(&state)?,
                format!("\"{}\"", state.as_str())
            );
        }
        assert_eq!(HostingApprovalMode::parse("always"), None);
        assert_eq!(HostingRequestState::parse("signed"), None);
        Ok(())
    }

    /// A saved config may omit every rule; each then reads as not set.
    #[test]
    fn a_hosting_approval_config_with_no_rules_parses() -> Result<()> {
        let config: HostingApprovalConfig =
            serde_json::from_str(r#"{"mode":"automatic","on_policy_fail":"ignore"}"#)?;
        assert_eq!(config.mode, HostingApprovalMode::Automatic);
        assert_eq!(config.on_policy_fail, OnPolicyFail::Ignore);
        assert!(config.allowed_owners.is_empty());
        assert_eq!(config.min_hosts, None);
        Ok(())
    }

    /// The response DTOs are deserialized by the integration-test harness and
    /// the CLI, not just serialized by the server. A `skip_serializing_if`
    /// without a matching `default` makes the omitted field a hard
    /// "missing field" error on the way back in, so round-trip the shape the
    /// server actually emits when every optional field is absent.
    #[test]
    fn governance_state_round_trips_with_every_optional_field_omitted() -> Result<()> {
        let state = GovernanceState {
            contract_id: "00rules".to_owned(),
            governance_party: party("mgr")?,
            members: vec![party("m1")?],
            threshold: 2,
            additional_proposers: vec![],
            disclosure_observers: vec![],
            action_confirmation_timeout_microseconds: None,
            package_ref: None,
            out_of_date: false,
        };
        let json = serde_json::to_string(&state)?;
        assert!(!json.contains("package_ref"), "omitted on the wire: {json}");
        let back: GovernanceState = serde_json::from_str(&json)?;
        assert_eq!(back.contract_id, state.contract_id);
        assert_eq!(back.package_ref, None);

        // A node that predates `additional_proposers` or
        // `disclosure_observers` omits it entirely.
        let mut older = serde_json::to_value(&state)?;
        let fields = older.as_object_mut().expect("an object");
        fields.remove("additional_proposers");
        fields.remove("disclosure_observers");
        let back: GovernanceState = serde_json::from_value(older)?;
        assert!(back.additional_proposers.is_empty());
        assert!(back.disclosure_observers.is_empty());

        let json = serde_json::to_string(&GovernanceStateResponse { state: None })?;
        let back: GovernanceStateResponse = serde_json::from_str(&json)?;
        assert!(back.state.is_none());
        Ok(())
    }

    /// The `CantonId` fields cross the wire as `prefix::namespace` strings and
    /// must parse back into the same id.
    #[test]
    fn canton_id_fields_round_trip() -> Result<()> {
        let net = NetworkInfo {
            dso_party_id: party("DSO")?,
            amulet_rules_cid: "00amulet".to_owned(),
            amulet_rules_blob: "blob".to_owned(),
        };
        let json = serde_json::to_string(&net)?;
        let back: NetworkInfo = serde_json::from_str(&json)?;
        assert_eq!(back.dso_party_id, net.dso_party_id);

        let services = ProviderServicesResponse {
            services: vec![ProviderServiceInfo {
                contract_id: "00svc".to_owned(),
                operator: party("op")?,
                provider: party("prov")?,
            }],
        };
        let json = serde_json::to_string(&services)?;
        let back: ProviderServicesResponse = serde_json::from_str(&json)?;
        assert_eq!(
            back.services.first().map(|s| &s.operator),
            Some(&party("op")?)
        );

        let delegations = ActiveCouponReassignmentDelegation {
            delegations: vec![CouponReassignmentDelegationSummary {
                cid: "00del".to_owned(),
                dso: party("DSO")?,
                assigners: vec![party("a1")?],
                beneficiary_count: 1,
            }],
        };
        let json = serde_json::to_string(&delegations)?;
        let back: ActiveCouponReassignmentDelegation = serde_json::from_str(&json)?;
        assert_eq!(
            back.delegations.first().map(|d| d.assigners.as_slice()),
            Some([party("a1")?].as_slice())
        );
        Ok(())
    }
}
