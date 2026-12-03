//! Storage backend for workflow runtime artefacts.
//!
//! Step code reads/writes artefacts (signed proposals, namespace defs, signatures,
//! prepared submissions, …) through this trait instead of the file system. The
//! production impl is backed by SQLite — both control-plane state and data-plane
//! blobs live in the same DB so the run survives a node restart.
//!
//! Artefacts come in two shapes:
//! - **shared**: one per workflow run (e.g. `dns_proto`, `namespace_def`). Pass
//!   `peer = None`.
//! - **per-peer**: one per (run, peer) (e.g. `signed_dns_proposal`,
//!   `submission_signatures`). Pass `peer = Some(canton_id_string)`.

use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    db::schema::{Commitable, SchemaRead, SchemaWrite},
    error::Result,
};

/// Stable string identifiers for every artefact kind we persist. Step code
/// passes one of these into `WorkflowStorage::read_artifact` / `write_artifact`.
/// Keeping them here so the taxonomy is grep-able and we don't sprinkle
/// stringly-typed kinds across the step modules.
pub mod artifact_kinds {
    // Onboarding (workflow_artifacts during a run; identity ones get copied
    // into dec_party_identity at workflow completion)
    pub const DNS_PROTO: &str = "dns_proto";
    pub const P2P_PROTO: &str = "p2p_proto";
    pub const NAMESPACE_DEF: &str = "namespace_def";
    pub const SIGNED_DNS_PROPOSAL: &str = "signed_dns_proposal";
    pub const SIGNED_P2P_PROPOSAL: &str = "signed_p2p_proposal";
    pub const PEER_PUBLIC_KEYS: &str = "peer_public_keys";
    /// The name of the Daml key this node creates in an onboarding or
    /// add-party run. Plaintext UTF-8. A retry reads it to find the same
    /// key, and a new run picks a new name.
    pub const DAML_KEY_NAME: &str = "daml_key_name";
    pub const PARTICIPANT_ID: &str = "participant_id";
    /// Resolved decentralized party id (`{prefix}::{namespace_fingerprint}`)
    /// produced by onboarding's CreateProposals once all peer namespace
    /// keys are aggregated. Plaintext UTF-8. Read by the coordinator's HTTP
    /// path after the workflow finishes so it can return the new party id to
    /// the UI without round-tripping through the file system.
    pub const PARTY_ID: &str = "party_id";
    /// Decentralized namespace a peer validated and signed in the onboarding
    /// SignDns step. Plaintext UTF-8 hex. Read back in SignP2p so the two
    /// proposals a peer signs are pinned to the same party.
    pub const ACCEPTED_DNS_NAMESPACE: &str = "accepted_dns_namespace";

    // Contracts (workflow_artifacts during a run)
    pub const PREPARED_SUBMISSION: &str = "prepared_submission";
    pub const SUBMISSION_SIGNATURES: &str = "submission_signatures";

    // DARs (workflow_artifacts during a run)
    /// The DARs a distribution run sends, encoded as the `UploadDars` payload.
    /// They live here rather than in the run's `config_json`, which every
    /// query that lists runs reads. The run loads them once a peer joins.
    pub const DARS_BUNDLE: &str = "dars_bundle";

    /// Combined DNS/P2P uploads retained until workflow cleanup, so splitting
    /// can resume after a restart between the two output writes.
    pub const KICK_SIGNATURE_UPLOAD: &str = "kick_signature_upload";
    pub const ADD_PARTY_SIGNATURE_UPLOAD: &str = "add_party_signature_upload";
    pub const CHANGE_THRESHOLD_SIGNATURE_UPLOAD: &str = "change_threshold_signature_upload";

    // Kick (workflow_artifacts during a run)
    /// Current (pre-kick) decentralized namespace definition, exported from
    /// the topology snapshot in the ExportState step. Stored as a single
    /// length-prefixed protobuf message, shared across the run.
    pub const KICK_NAMESPACE_DEF: &str = "kick_namespace_def";
    /// Namespace fingerprint (DNS owner key hex) being kicked. Stored as
    /// plaintext UTF-8 (a trailing newline is fine; readers trim).
    pub const KICK_TARGET_NAMESPACE: &str = "kick_target_namespace";
    /// Canton participant id of the participant being kicked. Plaintext UTF-8.
    pub const KICK_TARGET_PARTICIPANT: &str = "kick_target_participant";
    /// New DNS threshold to apply after the kick. Plaintext UTF-8 integer.
    pub const KICK_NEW_THRESHOLD: &str = "kick_new_threshold";
    /// Unsigned DNS kick proposal protobuf (`SignedTopologyTransaction`)
    /// produced by the coordinator in CreateProposals. Length-prefixed proto.
    pub const KICK_DNS_PROPOSAL: &str = "kick_dns_proposal";
    /// Unsigned P2P kick proposal protobuf produced alongside the DNS one.
    pub const KICK_P2P_PROPOSAL: &str = "kick_p2p_proposal";
    /// Post-kick `DecentralizedNamespaceDefinition` protobuf — used by submit
    /// to wait for the new state to land in the topology.
    pub const KICK_NEW_NAMESPACE_DEF: &str = "kick_new_namespace_def";
    /// Full decentralized party id (`{prefix}::{namespace_hex}`). Plaintext.
    pub const KICK_PARTY_ID: &str = "kick_party_id";
    /// Per-peer signed DNS kick proposal — a single length-prefixed
    /// `SignedTopologyTransaction` protobuf containing only that peer's
    /// signature contribution.
    pub const SIGNED_KICK_DNS: &str = "signed_kick_dns";
    /// Per-peer signed P2P kick proposal — same shape as `SIGNED_KICK_DNS`.
    pub const SIGNED_KICK_P2P: &str = "signed_kick_p2p";

    // Add-party (workflow_artifacts during a run)
    /// Current (pre-add) decentralized namespace definition, exported from
    /// the topology snapshot in the ExportState step. Length-prefixed proto.
    pub const ADD_PARTY_NAMESPACE_DEF: &str = "add_party_namespace_def";
    /// Post-add `DecentralizedNamespaceDefinition` protobuf — used by submit
    /// to wait for the new owner set to land in the topology.
    pub const ADD_PARTY_NEW_NAMESPACE_DEF: &str = "add_party_new_namespace_def";
    /// Present when the member being added already owns the party's namespace:
    /// a former host being hosted again. The namespace is left as it is and
    /// only the `PartyToParticipant` is submitted.
    pub const ADD_PARTY_REHOST: &str = "add_party_rehost";
    /// Unsigned DNS add proposal (`SignedTopologyTransaction`) produced by
    /// the coordinator in CreateProposals. Length-prefixed proto.
    pub const ADD_PARTY_DNS_PROPOSAL: &str = "add_party_dns_proposal";
    /// Unsigned P2P add proposal produced alongside the DNS one.
    pub const ADD_PARTY_P2P_PROPOSAL: &str = "add_party_p2p_proposal";
    /// Per-peer signed DNS add proposal — single length-prefixed proto.
    pub const SIGNED_ADD_PARTY_DNS: &str = "signed_add_party_dns";
    /// Per-peer signed P2P add proposal — same shape.
    pub const SIGNED_ADD_PARTY_P2P: &str = "signed_add_party_p2p";
    /// Coordinator's ledger offset captured BEFORE the new topology is
    /// submitted. Passed to `ExportPartyAcs` as `begin_offset_exclusive` so
    /// Canton finds the party's activation on the new member after it.
    /// Plaintext UTF-8 integer.
    pub const ADD_PARTY_EXPORT_OFFSET: &str = "add_party_export_offset";
    /// New-member-side: its own ledger offset captured during GenerateKeys
    /// (before activation), used as `begin_offset_exclusive` for
    /// `ClearPartyOnboardingFlag`. Plaintext UTF-8 integer, keyed by self id.
    pub const ADD_PARTY_PRE_ACTIVATION_OFFSET: &str = "add_party_pre_activation_offset";
    /// New-member-side crash-safety marker for the offline ACS import. Written
    /// (presence only) right before the participant is disconnected from its
    /// synchronizers, and left in place for the rest of the run — there is no
    /// delete on `WorkflowStorage`, and clearing it isn't needed. Its presence
    /// on re-entry means the disconnect window was entered at least once, so
    /// `import_party_acs` conservatively recovers — reconnecting and
    /// health-verifying the participant — before retrying. That recovery is a
    /// no-op when the participant is already healthy, so leaving it set is safe.
    pub const ADD_PARTY_ACS_IMPORT_INFLIGHT: &str = "add_party_acs_import_inflight";

    /// Tenant add-hosts: the source host's ledger offset, captured at
    /// `/v0/tenant/add-hosts/prepare` — before the topology is submitted — so
    /// `ExportPartyAcs` finds the party's activation on the joiner after it.
    /// Plaintext UTF-8 integer.
    pub const TENANT_ADD_HOSTS_EXPORT_OFFSET: &str = "tenant_add_hosts_export_offset";
    /// Tenant add-hosts: the joiner's own pre-activation offset, captured at
    /// the same moment on its own node, used as `begin_offset_exclusive` for
    /// `ClearPartyOnboardingFlag`. Keyed by self id.
    pub const TENANT_ADD_HOSTS_PRE_ACTIVATION_OFFSET: &str =
        "tenant_add_hosts_pre_activation_offset";
    /// Tenant add-hosts: durable disconnect-window marker, same contract as
    /// [`ADD_PARTY_ACS_IMPORT_INFLIGHT`].
    pub const TENANT_ADD_HOSTS_IMPORT_INFLIGHT: &str = "tenant_add_hosts_import_inflight";
    /// The joiner's private signature and the request it signs, before publication.
    pub const TENANT_ADD_HOSTS_STAGED_SIGNATURES: &str = "tenant_add_hosts_staged_signatures";
    /// The joiner finishes disconnecting before it makes its signature available.
    pub const TENANT_ADD_HOSTS_STAGE_READY: &str = "tenant_add_hosts_stage_ready";
    /// Canton accepts the ACS before reconnect health and marker clearance finish.
    pub const TENANT_ADD_HOSTS_ACS_IMPORTED: &str = "tenant_add_hosts_acs_imported";
    /// A verified import releases its participant-wide offline window once.
    pub const TENANT_ADD_HOSTS_IMPORT_COMPLETED: &str = "tenant_add_hosts_import_completed";
    /// The assembled SyncAcs command payload (config + the package ids the
    /// target's preflight needs). The ACS itself is not in it: the target pulls
    /// the snapshot block by block straight into Canton's import.
    ///
    /// Startup seeds the bare config, so a resumed run has a non-empty payload
    /// without the package IDs. Restoration compares the complete payload
    /// rather than checking for absence.
    pub const ADD_PARTY_SYNC_ACS_COMMAND: &str = "add_party_sync_acs_command";
    /// JSON `AcsTransferProgress` for the run's ACS transfer, so the UI can
    /// show movement during a step that otherwise looks frozen for minutes.
    ///
    /// Display only — nothing reads it back to make a decision, so a stale or
    /// missing sample costs a readout, never correctness. Sampled every
    /// `PROGRESS_ARTIFACT_EVERY_BYTES` (16 MiB) rather than per block, which is
    /// 64 writes per GiB plus one each at the start and end. Deliberately finer
    /// than the 256 MiB log cadence, which is too coarse to look like movement.
    ///
    /// Target side only. The source's progress is live in its `WorkflowState`,
    /// so the API reads that directly and never writes this.
    pub const ADD_PARTY_ACS_PROGRESS: &str = "add_party_acs_progress";

    /// Raw new-member keys and participant identifier, stored before completion.
    pub const ADD_PARTY_KEYS_UPLOAD: &str = "add_party_keys_upload";
    /// Raw new-member clearing proposal, including the explicit empty skip marker.
    pub const ADD_PARTY_CLEAR_PROPOSAL_UPLOAD: &str = "add_party_clear_proposal_upload";

    /// New-member-authored onboarding-flag clearing proposal for the sign round.
    /// Empty payload marks an already-cleared flag. Nonempty payload is a length-prefixed proto.
    pub const ADD_PARTY_CLEAR_PROPOSAL: &str = "add_party_clear_proposal";
    /// Per-peer signed clearing proposal — single length-prefixed proto.
    pub const SIGNED_ADD_PARTY_CLEAR: &str = "signed_add_party_clear";
    /// The owner key that the DNS proposal a peer validated in SignAddParty
    /// adds, as a UTF-8 fingerprint. The completed run records it as the new
    /// member's key.
    pub const ADD_PARTY_ACCEPTED_OWNER_KEY: &str = "add_party_accepted_owner_key";

    // Change-threshold (workflow_artifacts during a run)
    /// Current decentralized namespace definition, exported in ExportState.
    /// Length-prefixed proto.
    pub const CHANGE_THRESHOLD_NAMESPACE_DEF: &str = "change_threshold_namespace_def";
    /// Re-issued `DecentralizedNamespaceDefinition` (same owners, new
    /// threshold) — used by submit to poll the topology. Length-prefixed proto.
    pub const CHANGE_THRESHOLD_NEW_NAMESPACE_DEF: &str = "change_threshold_new_namespace_def";
    /// Unsigned DNS threshold-change proposal (`SignedTopologyTransaction`)
    /// produced by the coordinator in CreateProposals. Length-prefixed proto.
    pub const CHANGE_THRESHOLD_DNS_PROPOSAL: &str = "change_threshold_dns_proposal";
    /// Unsigned P2P threshold-change proposal produced alongside the DNS one.
    pub const CHANGE_THRESHOLD_P2P_PROPOSAL: &str = "change_threshold_p2p_proposal";
    /// Per-peer signed DNS threshold-change proposal — single length-prefixed
    /// proto.
    pub const SIGNED_CHANGE_THRESHOLD_DNS: &str = "signed_change_threshold_dns";
    /// Per-peer signed P2P threshold-change proposal — same shape.
    pub const SIGNED_CHANGE_THRESHOLD_P2P: &str = "signed_change_threshold_p2p";
    /// Full party id (plaintext) — used by submit to poll the P2P mapping.
    pub const CHANGE_THRESHOLD_PARTY_ID: &str = "change_threshold_party_id";

    // Rotate-key (workflow_artifacts during a run)
    /// The coordinator's new Daml `SigningPublicKey`, written in GenerateKey.
    /// Length-prefixed proto.
    pub const ROTATE_KEY_NEW_KEY: &str = "rotate_key_new_key";
    /// The P2P proposal that swaps the coordinator's Daml key, signed by the
    /// coordinator in CreateProposal. Length-prefixed proto.
    pub const ROTATE_KEY_P2P_PROPOSAL: &str = "rotate_key_p2p_proposal";
    /// Per-peer signed rotation proposal — single length-prefixed proto.
    pub const SIGNED_ROTATE_KEY_P2P: &str = "signed_rotate_key_p2p";
    /// The new key a peer validated in SignProposal, as a UTF-8 fingerprint.
    /// RecordKey records only this key for the coordinator.
    pub const ROTATE_KEY_ACCEPTED_NEW_KEY: &str = "rotate_key_accepted_new_key";
}

/// Identity-table artefact kinds. These survive the originating workflow run's
/// dismissal and are read by post-onboarding workflows (contracts, kick, …).
pub mod identity_kinds {
    /// Each peer's exported namespace + Daml signing keys. Stored under
    /// `(dec_party_id, peer_id)` — the local node's own row is the
    /// canonical source for sign.rs's "load my Daml signing key" lookup.
    pub const PEER_PUBLIC_KEYS: &str = "peer_public_keys";
    /// Each peer's `participant_id` file content. Coordinator's row set
    /// holds one per peer; a peer's row set holds just their own.
    pub const PARTICIPANT_ID: &str = "participant_id";
}

/// Read/write surface for workflow runtime artefacts. Replaces the file-backed
/// `<kind>::Dirs` helpers that used to write under `workflow-data/<instance>/`.
///
/// All methods take `&self` and manage their own transactions internally — step
/// code stays linear and doesn't have to thread a transaction through.
#[allow(async_fn_in_trait)]
pub trait WorkflowStorage: Send + Sync {
    /// Persist the decentralized party resolved during onboarding on the
    /// workflow run itself. Unlike runtime artefacts, this survives terminal
    /// cleanup and lets topology refreshes discover newly-created parties.
    async fn write_run_party_id(&self, instance_name: &str, dec_party_id: &CantonId) -> Result;

    /// Read a single artefact. Returns `None` if it doesn't exist (the step
    /// caller decides whether that's an error or a "haven't generated yet"
    /// signal).
    async fn read_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
    ) -> Result<Option<Vec<u8>>>;

    /// List every per-peer artefact of a given kind for a run, returning
    /// `(peer_id, payload)` pairs sorted by peer id. Used by the
    /// coordinator to gather signatures, peer pubkeys, etc.
    async fn list_artifacts(
        &self,
        instance_name: &str,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>>;

    /// Write (insert or replace) an artefact. Idempotent — re-running a step
    /// after a restart overwrites the previous payload.
    async fn write_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
        payload: &[u8],
    ) -> Result;

    /// Read a per-(dec_party, peer) identity artefact. Returns `None` if
    /// no row exists for that combination.
    async fn read_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
    ) -> Result<Option<Vec<u8>>>;

    /// List every identity artefact of a given kind for a dec party,
    /// returning `(peer_id, payload)` pairs sorted by peer id.
    async fn list_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>>;

    /// Write an identity artefact. Used at onboarding completion to copy
    /// `participant_id` and `peer_public_keys` rows from
    /// `workflow_artifacts` into `dec_party_identity` keyed by the resolved
    /// dec_party_id.
    async fn write_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
        payload: &[u8],
    ) -> Result;
}

impl WorkflowStorage for SqlitePool {
    async fn write_run_party_id(&self, instance_name: &str, dec_party_id: &CantonId) -> Result {
        let mut tx = self.begin_transaction().await?;
        tx.set_workflow_run_dec_party_id(instance_name, dec_party_id)
            .await?;
        Commitable::commit(tx).await
    }

    async fn read_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        SchemaRead::read_workflow_artifact(self, instance_name, artifact_kind, peer).await
    }

    async fn list_artifacts(
        &self,
        instance_name: &str,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        SchemaRead::list_workflow_artifacts(self, instance_name, artifact_kind).await
    }

    async fn write_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
        payload: &[u8],
    ) -> Result {
        let mut tx = self.begin_transaction().await?;
        tx.write_workflow_artifact(instance_name, artifact_kind, peer, payload)
            .await?;
        Commitable::commit(tx).await
    }

    async fn read_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        SchemaRead::read_dec_party_identity(self, dec_party_id, artifact_kind, peer_id).await
    }

    async fn list_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        SchemaRead::list_dec_party_identity(self, dec_party_id, artifact_kind).await
    }

    async fn write_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
        payload: &[u8],
    ) -> Result {
        let mut tx = self.begin_transaction().await?;
        tx.write_dec_party_identity(dec_party_id, artifact_kind, peer_id, payload)
            .await?;
        Commitable::commit(tx).await
    }
}
