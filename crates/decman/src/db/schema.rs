use super::rows::{
    ChainAuditCacheRow, DecPartyContractRow, DecPartyOwnerRow, DecPartyParticipantRow, DecPartyRow,
    DecPartyTopologyVersion, FormerDecPartyRow, GovernanceAuditRow,
    GovernanceHiddenConfirmationRow, GovernanceMediatorTimeoutRow, OwnerKeyRefusal,
};
use crate::{
    canton_id::{CantonId, Fingerprint},
    config::{PartyCredentials, Peer},
    error::Result,
    server::{
        HandledInvitation, InvitationOutcome, PendingInvitation, WorkflowKind, WorkflowProgress,
        WorkflowRole, WorkflowRun,
    },
};

/// Read operations on the database
#[allow(async_fn_in_trait)]
pub trait SchemaRead {
    /// Get all peers
    async fn get_all_peers(&self) -> Result<Vec<Peer>>;

    /// Get all party credentials
    async fn get_all_party_credentials(&self) -> Result<Vec<PartyCredentials>>;

    /// Get a peer by its Noise public key
    async fn get_peer_by_public_key(&self, public_key: &str) -> Result<Option<Peer>>;

    /// Get party credentials by decentralized party ID
    async fn get_party_credentials(
        &self,
        dec_party_id: &CantonId,
    ) -> Result<Option<PartyCredentials>>;

    /// Get cached decentralized parties by prefix
    async fn get_dec_parties_by_prefix(&self, prefix: &str) -> Result<Vec<DecPartyRow>>;

    /// Whether this participant is quarantined for `party_id` — a previous
    /// transfer fed part of the ACS to it before failing, and Canton cannot say
    /// how much landed. Returns the recorded reason.
    ///
    /// Keyed by party and participant rather than by workflow run: the fact
    /// outlives the run that discovered it, and a fresh add-party must see it.
    async fn get_acs_import_quarantine(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
    ) -> Result<Option<String>>;

    /// Former parties an operator has not dismissed, oldest removal first.
    async fn get_former_dec_parties(&self) -> Result<Vec<FormerDecPartyRow>>;

    /// One former party, dismissed or not.
    async fn get_former_dec_party(&self, party_id: &CantonId) -> Result<Option<FormerDecPartyRow>>;

    /// Get the owner keys of a decentralized party, with the participant
    /// that claimed each one.
    async fn get_dec_party_owners(&self, party_id: &CantonId) -> Result<Vec<DecPartyOwnerRow>>;

    /// Get participants for a decentralized party
    async fn get_dec_party_participants(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<DecPartyParticipantRow>>;

    /// Get the owner key for a specific participant in a decentralized party.
    /// Returns `None` if the row is missing or the `owner_key` column is NULL.
    async fn get_dec_party_participant_owner_key(
        &self,
        party_id: &CantonId,
        participant_uid: &str,
    ) -> Result<Option<String>>;

    /// Get all owners for parties matching a prefix (bulk query)
    async fn get_all_dec_party_owners(&self, prefix: &str) -> Result<Vec<DecPartyOwnerRow>>;

    /// Get all participants for parties matching a prefix (bulk query)
    async fn get_all_dec_party_participants(
        &self,
        prefix: &str,
    ) -> Result<Vec<DecPartyParticipantRow>>;

    /// Get all contracts for parties matching a prefix (bulk query)
    async fn get_all_dec_party_contracts(&self, prefix: &str) -> Result<Vec<DecPartyContractRow>>;

    /// Get recorded confirmation archival timeouts, scoped to a party.
    ///
    /// # Errors
    /// Returns an error if the database read fails.
    async fn get_mediator_timeouts(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<GovernanceMediatorTimeoutRow>>;

    /// Get the confirmations an operator hid on this node, scoped to a party.
    ///
    /// # Errors
    /// Returns an error if the database read fails.
    async fn get_hidden_confirmations(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<GovernanceHiddenConfirmationRow>>;

    /// Get paginated governance audit entries for a party, newest first
    async fn get_governance_audit(
        &self,
        party_id: &CantonId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<GovernanceAuditRow>>;

    /// Get paginated governance audit entries across every party, newest first.
    /// Entries recorded in the same second keep their insertion order.
    async fn get_recent_governance_audit(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<GovernanceAuditRow>>;

    /// Get cached chain audit entries for a party, newest first
    async fn get_chain_audit_cache(
        &self,
        party_id: &CantonId,
        limit: i64,
        before_offset: Option<i64>,
    ) -> Result<Vec<ChainAuditCacheRow>>;

    /// Get all persisted pending invitations. Accepted and declined ones are
    /// history and not included.
    async fn get_all_pending_invitations(&self) -> Result<Vec<PendingInvitation>>;

    /// Get the most recently accepted or declined invitations, newest first.
    async fn get_handled_invitations(&self, limit: i64) -> Result<Vec<HandledInvitation>>;

    /// Get every workflow run that's currently in progress (any role).
    /// Used at startup to drive recovery.
    async fn get_in_progress_workflow_runs(&self) -> Result<Vec<WorkflowRun>>;

    /// Get a single workflow run by its instance name.
    async fn get_workflow_run(&self, instance_name: &str) -> Result<Option<WorkflowRun>>;

    /// Name every coordinator DAR run whose `config_json` still carries the
    /// DAR bytes, as rows written before the `dars_bundle` artefact did.
    async fn get_dars_runs_with_inline_bytes(&self) -> Result<Vec<String>>;

    /// Look up an in-progress run for a given (kind, role) on this node. With
    /// concurrent same-kind runs (the per-kind unique index was dropped in
    /// migration 000013) several may match; returns the lowest `instance_name`.
    async fn get_active_workflow_run(
        &self,
        kind: WorkflowKind,
        role: WorkflowRole,
    ) -> Result<Option<WorkflowRun>>;

    /// Get all workflow runs that should appear in the notification feed:
    /// every InProgress run plus any terminal run the user hasn't dismissed
    /// yet. Newest-updated first.
    async fn get_visible_workflow_runs(&self) -> Result<Vec<WorkflowRun>>;

    /// Get every workflow run of a given kind (any role, any status),
    /// newest-created first. Used to list e.g. external-party onboardings.
    async fn get_workflow_runs_by_kind(&self, kind: WorkflowKind) -> Result<Vec<WorkflowRun>>;

    /// Read a single artefact for a workflow run. `peer` may be None for
    /// shared artefacts (proposals, namespace defs).
    async fn read_workflow_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
    ) -> Result<Option<Vec<u8>>>;

    /// List all artefacts of a given kind for a workflow run, returning
    /// `(peer_id, payload)` pairs. Used when the coordinator needs to
    /// gather one-per-peer artefacts (signatures, peer pubkeys).
    async fn list_workflow_artifacts(
        &self,
        instance_name: &str,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>>;

    /// Read an identity artefact for a dec party. Used by post-onboarding
    /// workflows (contracts, kick) that need participant_id / signing-key
    /// material that survives the originating onboarding run's dismissal.
    async fn read_dec_party_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
    ) -> Result<Option<Vec<u8>>>;

    /// List every identity artefact of a given kind for a dec party,
    /// returning `(peer_id, payload)` pairs sorted by peer_id.
    async fn list_dec_party_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>>;
}

/// Write operations on the database
#[allow(async_fn_in_trait)]
pub trait SchemaWrite {
    type Transaction: Commitable + Send + Sync;

    /// Begin a new database transaction
    async fn begin_transaction(&self) -> Result<Self::Transaction>;

    /// Insert or refresh the most recent timeout for a confirmation.
    ///
    /// # Errors
    /// Returns an error if serialization or the database write fails.
    async fn record_mediator_timeout(
        &self,
        party_id: &CantonId,
        contract_id: &str,
        unresponsive: &[String],
    ) -> Result<()>;

    /// Clear a timeout after successfully archiving the same confirmation.
    ///
    /// # Errors
    /// Returns an error if the database write fails.
    async fn clear_mediator_timeout(&self, party_id: &CantonId, contract_id: &str) -> Result<()>;

    /// Hide confirmations on this node. A confirmation already hidden keeps
    /// its first record.
    ///
    /// # Errors
    /// Returns an error if the database write fails. Then nothing is stored.
    async fn hide_confirmations(
        &self,
        party_id: &CantonId,
        contract_ids: &[String],
        hidden_by: &str,
    ) -> Result<()>;

    /// Unhide hidden confirmations, and return how many were hidden.
    ///
    /// # Errors
    /// Returns an error if the database write fails. Then nothing is unhidden.
    async fn unhide_confirmations(
        &self,
        party_id: &CantonId,
        contract_ids: &[String],
    ) -> Result<u64>;

    /// Record that `participant_id` holds an unknown fraction of `party_id`'s
    /// ACS. Idempotent: re-recording keeps the first reason.
    async fn quarantine_acs_import(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
        reason: &str,
        bytes_imported: u64,
    ) -> Result<()>;

    /// Lift the quarantine, once an operator has repaired or restored the
    /// participant. Returns whether a row was actually removed.
    async fn clear_acs_import_quarantine(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
    ) -> Result<bool>;

    /// Record that this participant no longer hosts `party_id`, as of
    /// `removed_at`. The same removal seen again changes nothing. A newer
    /// removal resets the row, because a rehost and a second removal leave new
    /// leftovers: the old purge and dismissal no longer cover them. A row with
    /// a running purge is left alone. Returns whether a row was added or reset.
    async fn record_former_dec_party(&self, party_id: &CantonId, removed_at: i64) -> Result<bool>;

    /// Forget former parties this participant hosts again. A row whose purge
    /// is running is kept, so the purge can record its outcome.
    async fn forget_former_dec_parties(&self, party_ids: &[String]) -> Result<u64>;

    /// Mark a purge of `party_id` as running. Returns `false`, and changes
    /// nothing, when the party is not a visible former party, or when any
    /// purge or workflow run is in progress on this node. A purge takes the
    /// participant off the synchronizer, so it must overlap with neither.
    /// While it runs, no workflow run can become in progress either.
    async fn claim_former_party_purge(&self, party_id: &CantonId) -> Result<bool>;

    /// Record a purge that finished and left only shared contracts behind.
    async fn complete_former_party_purge(
        &self,
        party_id: &CantonId,
        purged: i64,
        kept: i64,
    ) -> Result<()>;

    /// Record a purge that failed.
    async fn fail_former_party_purge(&self, party_id: &CantonId, error: &str) -> Result<()>;

    /// Mark every running purge as failed with `error`. Run at startup: a
    /// purge runs inside this process, so one still marked running there was
    /// cut off by the restart. Returns the ids of the parties whose purge
    /// it marked as failed.
    async fn fail_interrupted_purges(&self, error: &str) -> Result<Vec<String>>;

    /// Hide a former party whose purge succeeded. Returns whether a row
    /// changed.
    async fn dismiss_former_dec_party(&self, party_id: &CantonId) -> Result<bool>;
}

/// A transaction that can be committed
#[allow(async_fn_in_trait)]
pub trait Commitable {
    /// Commit the transaction
    async fn commit(self) -> Result;

    /// Delete all peers
    async fn delete_all_peers(&mut self) -> Result;

    /// Hide confirmations on this node. A confirmation already hidden keeps
    /// its first record.
    async fn hide_confirmations(
        &mut self,
        party_id: &CantonId,
        contract_ids: &[String],
        hidden_by: &str,
    ) -> Result;

    /// Unhide hidden confirmations, and return how many were hidden.
    async fn unhide_confirmations(
        &mut self,
        party_id: &CantonId,
        contract_ids: &[String],
    ) -> Result<u64>;

    /// Insert a single peer
    async fn insert_peer(&mut self, peer: &Peer) -> Result;

    /// Insert or replace party credentials
    async fn upsert_party_credentials(&mut self, creds: &PartyCredentials) -> Result;

    /// Upsert a decentralized party
    async fn upsert_dec_party(&mut self, row: &DecPartyRow) -> Result;

    /// Claim a cached topology version only when neither component moves
    /// backwards. Call before writing a discovery's rows in this transaction.
    async fn advance_dec_party_topology_version(
        &mut self,
        party_id: &CantonId,
        version: DecPartyTopologyVersion,
    ) -> Result<bool>;

    /// Apply a completed kick's confirmed thresholds unless discovery already
    /// cached a later DNS or P2P mapping. Existing unversioned rows initialize
    /// from the confirmed snapshot atomically.
    async fn update_dec_party_thresholds_after_kick(
        &mut self,
        party_id: &CantonId,
        confirmed_version: DecPartyTopologyVersion,
        namespace_threshold: i64,
        confirmation_threshold: Option<i64>,
    ) -> Result<bool>;

    /// Cache a confirmed snapshot and a verified new member's owner claim.
    /// A newer cached DNS or P2P serial leaves every row unchanged.
    async fn record_dec_party_owner_after_add(
        &mut self,
        party: &DecPartyRow,
        version: DecPartyTopologyVersion,
        owners: &[String],
        participants: &[DecPartyParticipantRow],
        participant_uid: &str,
        owner_key: &str,
    ) -> Result<bool>;

    /// Replace all owners for a decentralized party. An owner that stays
    /// keeps the participant that claimed it.
    async fn replace_dec_party_owners(&mut self, party_id: &CantonId, owners: &[String]) -> Result;

    /// Remove a single owner key from a decentralized party.
    async fn delete_dec_party_owner(&mut self, party_id: &CantonId, owner_key: &str) -> Result;

    /// Record the participant that holds an owner key of a decentralized
    /// party. A key the party does not list is left alone. So is a key
    /// another participant has on record, or a second key for a participant
    /// whose recorded key is still an owner.
    async fn update_owner_claim(
        &mut self,
        party_id: &CantonId,
        owner_key: &str,
        participant_uid: &str,
    ) -> Result<Option<OwnerKeyRefusal>>;

    /// Replace all participants for a decentralized party
    async fn replace_dec_party_participants(
        &mut self,
        party_id: &CantonId,
        participants: &[DecPartyParticipantRow],
    ) -> Result;

    /// Remove a single participant from a decentralized party.
    ///
    /// Targeted so callers that know exactly which member left do not have to
    /// read every row and write it back: that pattern reverts a `permission`
    /// change made by a concurrent `/decentralized-parties` refresh.
    async fn delete_dec_party_participant(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
    ) -> Result;

    /// Replace all contracts for a decentralized party
    async fn replace_dec_party_contracts(
        &mut self,
        party_id: &CantonId,
        contracts: &[DecPartyContractRow],
    ) -> Result;

    /// Delete decentralized parties by prefix (cascades to owners, participants, contracts)
    async fn delete_dec_parties_by_prefix(&mut self, prefix: &str) -> Result;

    /// Delete decentralized parties not in the given set of IDs (within a prefix scope)
    async fn delete_stale_dec_parties(&mut self, prefix: &str, fresh_ids: &[String]) -> Result;

    /// Update the owner key for a specific participant in a decentralized
    /// party. The key is left alone when another participant has it on
    /// record, or when the participant has another key on record that is
    /// still an owner.
    async fn update_participant_owner_key(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
        owner_key: &str,
    ) -> Result<Option<OwnerKeyRefusal>>;

    /// Update the Daml signing-key fingerprint for a specific participant in
    /// a decentralized party
    async fn update_participant_signing_key(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
        signing_key: &Fingerprint,
    ) -> Result;

    /// Insert or replace a pending invitation. A handled invitation with the
    /// same id becomes pending again: the coordinator sent it anew.
    async fn upsert_pending_invitation(&mut self, inv: &PendingInvitation) -> Result;

    /// Store a pending invitation that carries its coordinator's run instance,
    /// unless this node already handled that run's invitation. A handled row
    /// with the same id keeps its status, and a peer run of the same kind for
    /// the same coordinator run blocks the insert. Returns whether a row was
    /// written. The receiver uses it for DAR invitations only.
    async fn insert_pending_invitation_unless_handled(
        &mut self,
        inv: &PendingInvitation,
    ) -> Result<bool>;

    /// Delete a pending invitation by its id (no-op if absent or handled)
    async fn delete_pending_invitation(&mut self, id: &str) -> Result;

    /// Delete every pending invitation matching a coordinator's Noise pubkey.
    /// Handled invitations are history and stay.
    async fn delete_pending_invitations_by_coordinator(
        &mut self,
        coordinator_pubkey: &str,
    ) -> Result;

    /// Insert or replace an invitation as answered with `outcome`. Used for a
    /// card that lived only in memory because persisting it on receipt
    /// failed, so its answer still reaches the history.
    async fn insert_handled_invitation(
        &mut self,
        inv: &PendingInvitation,
        outcome: InvitationOutcome,
        handled_at: i64,
    ) -> Result;

    /// Record that the operator accepted or declined a pending invitation.
    /// Returns false, and changes nothing, when no pending invitation has
    /// this id.
    async fn mark_invitation_handled(
        &mut self,
        id: &str,
        outcome: InvitationOutcome,
        handled_at: i64,
    ) -> Result<bool>;

    /// Delete handled invitations beyond the newest `keep`. Pending ones are
    /// never touched. Returns how many rows were deleted.
    async fn prune_handled_invitations(&mut self, keep: i64) -> Result<u64>;

    /// Insert or replace a workflow run. Used on initial start, on every
    /// state-machine advance, and on resume. Fails for an in-progress run
    /// while a purge of former-party contracts runs.
    async fn upsert_workflow_run(&mut self, run: &WorkflowRun) -> Result;

    /// Update the per-step progress fields without touching status.
    async fn update_workflow_run_step(
        &mut self,
        instance_name: &str,
        current_step: &str,
        step_index: i64,
        completed_peers: &[CantonId],
        updated_at: i64,
    ) -> Result;

    /// Flip the status (and optional error) of a workflow run. Fails on a
    /// flip to in progress while a purge of former-party contracts runs.
    async fn set_workflow_run_status(
        &mut self,
        instance_name: &str,
        status: WorkflowProgress,
        error: Option<&str>,
        updated_at: i64,
    ) -> Result;

    /// Flip a run from Failed back to InProgress and clear its error. Returns
    /// whether this call moved it. `false` means the run is missing or no longer
    /// Failed, so a cancel or another retry won and its status stays. Fails
    /// while a purge of former-party contracts runs.
    async fn reopen_failed_workflow_run(
        &mut self,
        instance_name: &str,
        updated_at: i64,
    ) -> Result<bool>;

    /// Move a run that is still Idle or InProgress to the terminal `status`.
    /// Returns whether this call moved it. `false` means a terminal status was
    /// already recorded and stays: the first terminal write wins.
    async fn finish_workflow_run(
        &mut self,
        instance_name: &str,
        status: WorkflowProgress,
        error: Option<&str>,
        updated_at: i64,
    ) -> Result<bool>;

    /// Persist the resolved party id on a run whose party is created mid-workflow
    /// (e.g. an external party, whose id isn't known until its key is generated).
    /// Unlike `workflow_artifacts` — wiped when the run reaches a terminal state —
    /// this column survives, so a completed run still carries its party id.
    async fn set_workflow_run_dec_party_id(
        &mut self,
        instance_name: &str,
        dec_party_id: &CantonId,
    ) -> Result;

    /// Replace a run's `config_json`. Leaves `updated_at` alone, because a DAR
    /// run counts its wait for peers from it.
    async fn set_workflow_run_config(&mut self, instance_name: &str, config_json: &str) -> Result;

    /// Mark a terminal-state run as dismissed by the operator, hiding it
    /// from the notification feed. No-op when the run is still InProgress.
    async fn dismiss_workflow_run(&mut self, instance_name: &str) -> Result;

    /// Write (insert or replace) a single artefact blob.
    async fn write_workflow_artifact(
        &mut self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
        payload: &[u8],
    ) -> Result;

    /// Insert/replace a single identity artefact for a dec party.
    async fn write_dec_party_identity(
        &mut self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
        payload: &[u8],
    ) -> Result;
}
