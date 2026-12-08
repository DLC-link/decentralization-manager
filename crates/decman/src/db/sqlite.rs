use std::{path::Path, str::FromStr, time::Duration};

use anyhow::Context;
use sqlx::{
    SqliteConnection, SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};

use super::{
    crypto,
    rows::{
        ChainAuditCacheRow, DecPartyContractRow, DecPartyIdentityRow, DecPartyOwnerRow,
        DecPartyParticipantRow, DecPartyRow, DecPartyTopologyVersion, FormerDecPartyRow,
        GovernanceAuditRow, GovernanceHiddenConfirmationRow, GovernanceMediatorTimeoutRow,
        HandledInvitationRow, OwnerKeyRefusal, PartyCredentialsRow, PeerRow, PendingInvitationRow,
        WorkflowArtifactRow, WorkflowRunRow,
    },
    schema::{Commitable, SchemaRead, SchemaWrite},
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

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The newest audit rows across every party. Shared with the test that checks
/// it walks `idx_governance_audit_created` instead of sorting the table.
const RECENT_GOVERNANCE_AUDIT_SQL: &str = r"
    SELECT * FROM governance_audit
    ORDER BY created_at DESC, id DESC
    LIMIT ? OFFSET ?
";

/// A staged tenant import excludes new or resumed workflows on this participant.
const WORKFLOW_BLOCKED_BY_IMPORT: &str = "A tenant ACS import owns this participant. Complete the import before starting another workflow";

/// SQL condition that holds while a purge runs on this node. A purge takes
/// the participant off its synchronizer, so neither a second purge nor a
/// workflow run may start under it.
const PURGE_RUNNING_SQL: &str =
    "EXISTS (SELECT 1 FROM former_dec_party WHERE purge_status = 'running')";

/// The refusal of a workflow run that would become in progress during a purge
/// of former-party contracts. The purge takes the participant off its
/// synchronizer, so a run would fail underneath it.
const WORKFLOW_BLOCKED_BY_PURGE: &str = "A purge of former-party contracts is running on this \
     node. Start the workflow again after the purge finishes";

/// Checksum rewrites for migration files that were edited in place after
/// operators had already applied them: (version, checksum recorded by the old
/// file, checksum of the current file). Every entry must be a semantically
/// neutral edit (comments, whitespace) — an edit that changes what the
/// migration does needs a new migration, never an entry here.
///
/// Version 4: #239 changed "DAML" to "Daml" in a comment of
/// `000004_workflow_runs.up.sql` after the migration had shipped, so databases
/// initialized before that commit fail sqlx's checksum validation with
/// "migration 4 was previously applied but has been modified".
const MIGRATION_CHECKSUM_REPAIRS: &[(i64, &str, &str)] = &[(
    4,
    "137f46dbb8207525f71a15371f122ac9a22bddf6dfed826ff1d8dc1dd46e5b80965e1b8e46a0b7943b4a67ca9ddc5b33",
    "eda7576bac7480932ea8b0a8e3d6ddddb65d045a3cec2ccff85a425ee8b89baf64dc5ca8e5482f5670198aafe350eb9e",
)];

/// Rewrite the recorded checksums of known post-ship-edited migrations to
/// match the files this binary embeds. Run this before `MIGRATOR.run`, which
/// otherwise refuses to start on a database that applied the pre-edit file.
///
/// # Errors
///
/// Returns an error if the `_sqlx_migrations` table cannot be read or updated.
pub async fn repair_migration_checksums(pool: &SqlitePool) -> Result<()> {
    // A fresh database has no `_sqlx_migrations` table yet — nothing to repair.
    let table_exists = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?
    .is_some();
    if !table_exists {
        return Ok(());
    }

    for (version, old_checksum, new_checksum) in MIGRATION_CHECKSUM_REPAIRS {
        // The checksums are compile-time hex constants, so inlining the blob
        // literal is safe; version and the old checksum are bound.
        let result = sqlx::query(&format!(
            "UPDATE _sqlx_migrations SET checksum = X'{new_checksum}' \
             WHERE version = ? AND lower(hex(checksum)) = ?"
        ))
        .bind(version)
        .bind(old_checksum)
        .execute(pool)
        .await?;
        if result.rows_affected() > 0 {
            tracing::info!(
                "Repaired the recorded checksum of migration {version} \
                 (applied by an older build from a since-edited file)"
            );
        }
    }

    Ok(())
}

/// Create a new SQLite connection pool
///
/// # Errors
///
/// Returns an error if the database file cannot be created or opened
pub async fn connect(db_path: &Path) -> Result<SqlitePool> {
    // Ensure parent directory exists
    if let Some(parent) = db_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let db_url = format!("sqlite:{}", db_path.display());

    let options = SqliteConnectOptions::from_str(&db_url)?
        .create_if_missing(true)
        // Enforce foreign keys explicitly. The schema relies on
        // `ON DELETE CASCADE` (e.g. dec_party -> dec_party_owner/participant);
        // sqlx defaults this pragma on, but pinning it here means a future
        // driver/default change can't silently disable cascade enforcement.
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(30));

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    Ok(pool)
}

impl SchemaRead for SqlitePool {
    async fn get_all_peers(&self) -> Result<Vec<Peer>> {
        let rows = sqlx::query_as::<_, PeerRow>("SELECT * FROM peers ORDER BY name")
            .fetch_all(self)
            .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_peer_by_public_key(&self, public_key: &str) -> Result<Option<Peer>> {
        let row = sqlx::query_as::<_, PeerRow>("SELECT * FROM peers WHERE public_key = ?")
            .bind(public_key)
            .fetch_optional(self)
            .await?;

        row.map(|r| r.into_domain()).transpose()
    }

    async fn get_all_party_credentials(&self) -> Result<Vec<PartyCredentials>> {
        let rows = sqlx::query_as::<_, PartyCredentialsRow>("SELECT * FROM party_credentials")
            .fetch_all(self)
            .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_party_credentials(
        &self,
        dec_party_id: &CantonId,
    ) -> Result<Option<PartyCredentials>> {
        let row = sqlx::query_as::<_, PartyCredentialsRow>(
            "SELECT * FROM party_credentials WHERE dec_party_id = ?",
        )
        .bind(dec_party_id.to_string())
        .fetch_optional(self)
        .await?;

        row.map(|r| r.into_domain()).transpose()
    }

    async fn get_acs_import_quarantine(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
    ) -> Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT reason FROM acs_import_quarantine \
             WHERE party_id = ? AND participant_id = ?",
        )
        .bind(party_id.to_string())
        .bind(participant_id.to_string())
        .fetch_optional(self)
        .await?;
        Ok(row.map(|(reason,)| reason))
    }

    async fn get_former_dec_parties(&self) -> Result<Vec<FormerDecPartyRow>> {
        Ok(sqlx::query_as::<_, FormerDecPartyRow>(
            "SELECT * FROM former_dec_party WHERE dismissed_at IS NULL \
             ORDER BY removed_at, party_id",
        )
        .fetch_all(self)
        .await?)
    }

    async fn get_former_dec_party(&self, party_id: &CantonId) -> Result<Option<FormerDecPartyRow>> {
        Ok(sqlx::query_as::<_, FormerDecPartyRow>(
            "SELECT * FROM former_dec_party WHERE party_id = ?",
        )
        .bind(party_id.to_string())
        .fetch_optional(self)
        .await?)
    }

    async fn get_dec_parties_by_prefix(&self, prefix: &str) -> Result<Vec<DecPartyRow>> {
        let rows = if prefix.is_empty() {
            sqlx::query_as::<_, DecPartyRow>("SELECT * FROM dec_party")
                .fetch_all(self)
                .await?
        } else {
            sqlx::query_as::<_, DecPartyRow>("SELECT * FROM dec_party WHERE prefix = ?")
                .bind(prefix)
                .fetch_all(self)
                .await?
        };

        Ok(rows)
    }

    async fn get_dec_party_owners(&self, party_id: &CantonId) -> Result<Vec<DecPartyOwnerRow>> {
        let rows = sqlx::query_as::<_, DecPartyOwnerRow>(
            r"
            SELECT dec_party_id, owner_key, participant_uid
            FROM dec_party_owner WHERE dec_party_id = ?
            ",
        )
        .bind(party_id.to_string())
        .fetch_all(self)
        .await?;

        Ok(rows)
    }

    async fn get_dec_party_participants(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<DecPartyParticipantRow>> {
        let rows = sqlx::query_as::<_, DecPartyParticipantRow>(
            "SELECT * FROM dec_party_participant WHERE dec_party_id = ?",
        )
        .bind(party_id.to_string())
        .fetch_all(self)
        .await?;

        Ok(rows)
    }

    async fn get_dec_party_participant_owner_key(
        &self,
        party_id: &CantonId,
        participant_uid: &str,
    ) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            r"
            SELECT owner_key FROM dec_party_participant
            WHERE dec_party_id = ? AND participant_uid = ?
            ",
        )
        .bind(party_id.to_string())
        .bind(participant_uid)
        .fetch_optional(self)
        .await?;
        Ok(row.and_then(|(k,)| k))
    }

    async fn get_all_dec_party_owners(&self, prefix: &str) -> Result<Vec<DecPartyOwnerRow>> {
        let rows = if prefix.is_empty() {
            sqlx::query_as::<_, DecPartyOwnerRow>(
                r"
                SELECT o.dec_party_id, o.owner_key, o.participant_uid
                FROM dec_party_owner o
                INNER JOIN dec_party p ON p.party_id = o.dec_party_id
                ",
            )
            .fetch_all(self)
            .await?
        } else {
            sqlx::query_as::<_, DecPartyOwnerRow>(
                r"
                SELECT o.dec_party_id, o.owner_key, o.participant_uid
                FROM dec_party_owner o
                INNER JOIN dec_party p ON p.party_id = o.dec_party_id
                WHERE p.prefix = ?
                ",
            )
            .bind(prefix)
            .fetch_all(self)
            .await?
        };

        Ok(rows)
    }

    async fn get_all_dec_party_participants(
        &self,
        prefix: &str,
    ) -> Result<Vec<DecPartyParticipantRow>> {
        let rows = if prefix.is_empty() {
            sqlx::query_as::<_, DecPartyParticipantRow>(
                r"
                SELECT dp.*
                FROM dec_party_participant dp
                INNER JOIN dec_party p ON p.party_id = dp.dec_party_id
                ",
            )
            .fetch_all(self)
            .await?
        } else {
            sqlx::query_as::<_, DecPartyParticipantRow>(
                r"
                SELECT dp.*
                FROM dec_party_participant dp
                INNER JOIN dec_party p ON p.party_id = dp.dec_party_id
                WHERE p.prefix = ?
                ",
            )
            .bind(prefix)
            .fetch_all(self)
            .await?
        };

        Ok(rows)
    }

    async fn get_all_dec_party_contracts(&self, prefix: &str) -> Result<Vec<DecPartyContractRow>> {
        let rows = if prefix.is_empty() {
            sqlx::query_as::<_, DecPartyContractRow>(
                r"
                SELECT dc.*
                FROM dec_party_contract dc
                INNER JOIN dec_party p ON p.party_id = dc.dec_party_id
                ",
            )
            .fetch_all(self)
            .await?
        } else {
            sqlx::query_as::<_, DecPartyContractRow>(
                r"
                SELECT dc.*
                FROM dec_party_contract dc
                INNER JOIN dec_party p ON p.party_id = dc.dec_party_id
                WHERE p.prefix = ?
                ",
            )
            .bind(prefix)
            .fetch_all(self)
            .await?
        };

        Ok(rows)
    }

    async fn get_mediator_timeouts(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<GovernanceMediatorTimeoutRow>> {
        Ok(sqlx::query_as::<_, GovernanceMediatorTimeoutRow>(
            "SELECT * FROM governance_mediator_timeout WHERE party_id = ? ORDER BY contract_id",
        )
        .bind(party_id.to_string())
        .fetch_all(self)
        .await?)
    }

    async fn get_hidden_confirmations(
        &self,
        party_id: &CantonId,
    ) -> Result<Vec<GovernanceHiddenConfirmationRow>> {
        Ok(sqlx::query_as::<_, GovernanceHiddenConfirmationRow>(
            "SELECT * FROM governance_hidden_confirmation WHERE party_id = ? \
             ORDER BY contract_id",
        )
        .bind(party_id.to_string())
        .fetch_all(self)
        .await?)
    }

    async fn get_governance_audit(
        &self,
        party_id: &CantonId,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<GovernanceAuditRow>> {
        let rows = sqlx::query_as::<_, GovernanceAuditRow>(
            r"
            SELECT * FROM governance_audit
            WHERE party_id = ?
            ORDER BY created_at DESC, id DESC
            LIMIT ? OFFSET ?
            ",
        )
        .bind(party_id.to_string())
        .bind(limit)
        .bind(offset)
        .fetch_all(self)
        .await?;

        Ok(rows)
    }

    async fn get_recent_governance_audit(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<GovernanceAuditRow>> {
        let rows = sqlx::query_as::<_, GovernanceAuditRow>(RECENT_GOVERNANCE_AUDIT_SQL)
            .bind(limit)
            .bind(offset)
            .fetch_all(self)
            .await?;

        Ok(rows)
    }

    async fn get_chain_audit_cache(
        &self,
        party_id: &CantonId,
        limit: i64,
        before_offset: Option<i64>,
    ) -> Result<Vec<ChainAuditCacheRow>> {
        // Selects whole offset groups for the newest `limit` distinct offsets
        // rather than the newest `limit` rows. One transaction can produce
        // several entries sharing an offset, and the cursor handed to the
        // client is an offset — a page cut mid-offset would make the next page
        // skip the remainder. Matches how the live path pages.
        let rows = sqlx::query_as::<_, ChainAuditCacheRow>(
            r"
            SELECT * FROM chain_audit_cache
            WHERE party_id = ?1
              AND (?2 IS NULL OR offset < ?2)
              AND offset >= (
                SELECT MIN(offset) FROM (
                  SELECT DISTINCT offset FROM chain_audit_cache
                  WHERE party_id = ?1
                    AND (?2 IS NULL OR offset < ?2)
                  ORDER BY offset DESC
                  LIMIT ?3
                )
              )
            ORDER BY offset DESC
            ",
        )
        .bind(party_id.to_string())
        .bind(before_offset)
        .bind(limit)
        .fetch_all(self)
        .await?;

        Ok(rows)
    }

    async fn get_all_pending_invitations(&self) -> Result<Vec<PendingInvitation>> {
        let rows = sqlx::query_as::<_, PendingInvitationRow>(
            "SELECT * FROM pending_invitations WHERE status = 'pending' ORDER BY received_at ASC",
        )
        .fetch_all(self)
        .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_handled_invitations(&self, limit: i64) -> Result<Vec<HandledInvitation>> {
        let rows = sqlx::query_as::<_, HandledInvitationRow>(
            r"
            SELECT * FROM pending_invitations
            WHERE status != 'pending' AND handled_at IS NOT NULL
            ORDER BY handled_at DESC, id ASC
            LIMIT ?
            ",
        )
        .bind(limit)
        .fetch_all(self)
        .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_in_progress_workflow_runs(&self) -> Result<Vec<WorkflowRun>> {
        let rows = sqlx::query_as::<_, WorkflowRunRow>(
            "SELECT * FROM workflow_runs WHERE status = 'inprogress' ORDER BY created_at ASC",
        )
        .fetch_all(self)
        .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_workflow_run(&self, instance_name: &str) -> Result<Option<WorkflowRun>> {
        let row = sqlx::query_as::<_, WorkflowRunRow>(
            "SELECT * FROM workflow_runs WHERE instance_name = ?",
        )
        .bind(instance_name)
        .fetch_optional(self)
        .await?;

        row.map(|r| r.into_domain()).transpose()
    }

    async fn get_dars_runs_with_inline_bytes(&self) -> Result<Vec<String>> {
        // A plain text match, so one malformed row cannot fail the query. A row
        // it matches by mistake is parsed and left alone.
        Ok(sqlx::query_scalar(
            r#"
            SELECT instance_name FROM workflow_runs
            WHERE kind = ? AND role = ? AND config_json LIKE '%"data":%'
            ORDER BY created_at ASC
            "#,
        )
        .bind(WorkflowKind::Dars.as_str())
        .bind(WorkflowRole::Coordinator.as_str())
        .fetch_all(self)
        .await?)
    }

    async fn get_active_workflow_run(
        &self,
        kind: WorkflowKind,
        role: WorkflowRole,
    ) -> Result<Option<WorkflowRun>> {
        // ORDER BY instance_name so that, with concurrent same-kind runs (the
        // per-kind unique index was dropped in migration 000013), this picks the
        // same run as `pick_coordinator_run` (lowest instance_name) — the
        // persisted-row cancel path must not target a different run than the feed.
        let row = sqlx::query_as::<_, WorkflowRunRow>(
            "SELECT * FROM workflow_runs \
             WHERE kind = ? AND role = ? AND status = 'inprogress' \
             ORDER BY instance_name \
             LIMIT 1",
        )
        .bind(kind.as_str())
        .bind(role.as_str())
        .fetch_optional(self)
        .await?;

        row.map(|r| r.into_domain()).transpose()
    }

    async fn get_visible_workflow_runs(&self) -> Result<Vec<WorkflowRun>> {
        let rows = sqlx::query_as::<_, WorkflowRunRow>(
            "SELECT * FROM workflow_runs \
             WHERE status = 'inprogress' OR dismissed = 0 \
             ORDER BY updated_at DESC",
        )
        .fetch_all(self)
        .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn get_workflow_runs_by_kind(&self, kind: WorkflowKind) -> Result<Vec<WorkflowRun>> {
        let rows = sqlx::query_as::<_, WorkflowRunRow>(
            "SELECT * FROM workflow_runs WHERE kind = ? ORDER BY created_at DESC",
        )
        .bind(kind.as_str())
        .fetch_all(self)
        .await?;

        rows.into_iter().map(|r| r.into_domain()).collect()
    }

    async fn read_workflow_artifact(
        &self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let row = sqlx::query_as::<_, WorkflowArtifactRow>(
            "SELECT * FROM workflow_artifacts \
             WHERE instance_name = ? AND artifact_kind = ? AND peer_id = ?",
        )
        .bind(instance_name)
        .bind(artifact_kind)
        .bind(peer.unwrap_or(""))
        .fetch_optional(self)
        .await?;

        row.map(|r| crypto::decrypt_bytes(&r.payload)).transpose()
    }

    async fn list_workflow_artifacts(
        &self,
        instance_name: &str,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        let rows = sqlx::query_as::<_, WorkflowArtifactRow>(
            "SELECT * FROM workflow_artifacts \
             WHERE instance_name = ? AND artifact_kind = ? \
             ORDER BY peer_id ASC",
        )
        .bind(instance_name)
        .bind(artifact_kind)
        .fetch_all(self)
        .await?;

        rows.into_iter()
            .map(|r| Ok((r.peer_id, crypto::decrypt_bytes(&r.payload)?)))
            .collect()
    }

    async fn read_dec_party_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        let row = sqlx::query_as::<_, DecPartyIdentityRow>(
            "SELECT * FROM dec_party_identity \
             WHERE dec_party_id = ? AND artifact_kind = ? AND peer_id = ?",
        )
        .bind(dec_party_id.to_string())
        .bind(artifact_kind)
        .bind(peer_id)
        .fetch_optional(self)
        .await?;

        row.map(|r| crypto::decrypt_bytes(&r.payload)).transpose()
    }

    async fn list_dec_party_identity(
        &self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        let rows = sqlx::query_as::<_, DecPartyIdentityRow>(
            "SELECT * FROM dec_party_identity \
             WHERE dec_party_id = ? AND artifact_kind = ? \
             ORDER BY peer_id ASC",
        )
        .bind(dec_party_id.to_string())
        .bind(artifact_kind)
        .fetch_all(self)
        .await?;

        rows.into_iter()
            .map(|r| Ok((r.peer_id, crypto::decrypt_bytes(&r.payload)?)))
            .collect()
    }
}

impl SchemaWrite for SqlitePool {
    type Transaction = sqlx::Transaction<'static, sqlx::Sqlite>;

    async fn begin_transaction(&self) -> Result<Self::Transaction> {
        Ok(self.begin().await?)
    }

    async fn record_mediator_timeout(
        &self,
        party_id: &CantonId,
        contract_id: &str,
        unresponsive: &[String],
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO governance_mediator_timeout \
             (party_id, contract_id, unresponsive, observed_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(party_id, contract_id) DO UPDATE SET \
             unresponsive = excluded.unresponsive, observed_at = excluded.observed_at",
        )
        .bind(party_id.to_string())
        .bind(contract_id)
        .bind(serde_json::to_string(unresponsive)?)
        .bind(chrono::Utc::now().timestamp())
        .execute(self)
        .await?;
        Ok(())
    }

    async fn clear_mediator_timeout(&self, party_id: &CantonId, contract_id: &str) -> Result<()> {
        sqlx::query(
            "DELETE FROM governance_mediator_timeout WHERE party_id = ? AND contract_id = ?",
        )
        .bind(party_id.to_string())
        .bind(contract_id)
        .execute(self)
        .await?;
        Ok(())
    }

    async fn hide_confirmations(
        &self,
        party_id: &CantonId,
        contract_ids: &[String],
        hidden_by: &str,
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        Commitable::hide_confirmations(&mut tx, party_id, contract_ids, hidden_by).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn unhide_confirmations(
        &self,
        party_id: &CantonId,
        contract_ids: &[String],
    ) -> Result<u64> {
        let mut tx = self.begin().await?;
        let unhidden = Commitable::unhide_confirmations(&mut tx, party_id, contract_ids).await?;
        tx.commit().await?;
        Ok(unhidden)
    }

    async fn quarantine_acs_import(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
        reason: &str,
        bytes_imported: u64,
    ) -> Result<()> {
        // First reason wins: a later attempt that trips the same guard is not
        // new information, and the original is the one describing the failure
        // that actually reached Canton.
        sqlx::query(
            "INSERT OR IGNORE INTO acs_import_quarantine \
             (party_id, participant_id, reason, bytes_imported, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(party_id.to_string())
        .bind(participant_id.to_string())
        .bind(reason)
        .bind(i64::try_from(bytes_imported).unwrap_or(i64::MAX))
        .bind(chrono::Utc::now().timestamp())
        .execute(self)
        .await?;
        Ok(())
    }

    async fn clear_acs_import_quarantine(
        &self,
        party_id: &CantonId,
        participant_id: &CantonId,
    ) -> Result<bool> {
        let result = sqlx::query(
            "DELETE FROM acs_import_quarantine WHERE party_id = ? AND participant_id = ?",
        )
        .bind(party_id.to_string())
        .bind(participant_id.to_string())
        .execute(self)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn record_former_dec_party(&self, party_id: &CantonId, removed_at: i64) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO former_dec_party (party_id, removed_at, detected_at) VALUES (?, ?, ?) \
             ON CONFLICT(party_id) DO UPDATE SET \
                 removed_at = excluded.removed_at, detected_at = excluded.detected_at, \
                 purge_status = 'none', purge_started_at = NULL, purge_finished_at = NULL, \
                 purged_count = NULL, kept_count = NULL, purge_error = NULL, \
                 dismissed_at = NULL \
             WHERE excluded.removed_at > former_dec_party.removed_at \
               AND former_dec_party.purge_status != 'running'",
        )
        .bind(party_id.to_string())
        .bind(removed_at)
        .bind(chrono::Utc::now().timestamp())
        .execute(self)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn forget_former_dec_parties(&self, party_ids: &[String]) -> Result<u64> {
        if party_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = vec!["?"; party_ids.len()].join(",");
        let query = format!(
            "DELETE FROM former_dec_party \
             WHERE purge_status != 'running' AND party_id IN ({placeholders})"
        );
        let mut q = sqlx::query(&query);
        for party_id in party_ids {
            q = q.bind(party_id);
        }
        Ok(q.execute(self).await?.rows_affected())
    }

    async fn claim_former_party_purge(&self, party_id: &CantonId) -> Result<bool> {
        // One statement, so the "nothing else is running" check and the claim
        // cannot interleave with another purge or with a workflow start.
        let result = sqlx::query(&format!(
            "UPDATE former_dec_party \
             SET purge_status = 'running', purge_started_at = ?, purge_finished_at = NULL, \
                 purged_count = NULL, kept_count = NULL, purge_error = NULL \
             WHERE party_id = ? AND dismissed_at IS NULL \
               AND NOT {PURGE_RUNNING_SQL} \
               AND NOT EXISTS (SELECT 1 FROM workflow_runs WHERE status = 'inprogress') \
               AND NOT EXISTS (SELECT 1 FROM tenant_import_window)",
        ))
        .bind(chrono::Utc::now().timestamp())
        .bind(party_id.to_string())
        .execute(self)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn complete_former_party_purge(
        &self,
        party_id: &CantonId,
        purged: i64,
        kept: i64,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE former_dec_party \
             SET purge_status = 'succeeded', purge_finished_at = ?, purged_count = ?, \
                 kept_count = ?, purge_error = NULL \
             WHERE party_id = ?",
        )
        .bind(chrono::Utc::now().timestamp())
        .bind(purged)
        .bind(kept)
        .bind(party_id.to_string())
        .execute(self)
        .await?;
        Ok(())
    }

    async fn fail_former_party_purge(&self, party_id: &CantonId, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE former_dec_party \
             SET purge_status = 'failed', purge_finished_at = ?, purge_error = ? \
             WHERE party_id = ?",
        )
        .bind(chrono::Utc::now().timestamp())
        .bind(error)
        .bind(party_id.to_string())
        .execute(self)
        .await?;
        Ok(())
    }

    async fn fail_interrupted_purges(&self, error: &str) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "UPDATE former_dec_party \
             SET purge_status = 'failed', purge_finished_at = ?, purge_error = ? \
             WHERE purge_status = 'running' \
             RETURNING party_id",
        )
        .bind(chrono::Utc::now().timestamp())
        .bind(error)
        .fetch_all(self)
        .await?;
        Ok(rows.into_iter().map(|(party_id,)| party_id).collect())
    }

    async fn dismiss_former_dec_party(&self, party_id: &CantonId) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE former_dec_party SET dismissed_at = ? \
             WHERE party_id = ? AND purge_status = 'succeeded' AND dismissed_at IS NULL",
        )
        .bind(chrono::Utc::now().timestamp())
        .bind(party_id.to_string())
        .execute(self)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}

/// Insert or replace an invitation row with the given status. A pending row
/// has no `handled_at`; an accepted or declined one has the time of the answer.
async fn write_invitation(
    conn: &mut SqliteConnection,
    inv: &PendingInvitation,
    status: &str,
    handled_at: Option<i64>,
) -> Result {
    let row = PendingInvitationRow::from_domain(inv)?;

    // The replacement loses an answer that the row may hold.
    sqlx::query(
        r"
        UPDATE invitation_history_floor
        SET complete_after = MAX(complete_after, (
            SELECT handled_at FROM pending_invitations
            WHERE id = ? AND status != 'pending' AND handled_at IS NOT NULL
        ))
        WHERE EXISTS (
            SELECT 1 FROM pending_invitations
            WHERE id = ? AND status != 'pending' AND handled_at IS NOT NULL
        )
        ",
    )
    .bind(&row.id)
    .bind(&row.id)
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        r"
        INSERT OR REPLACE INTO pending_invitations (
            id,
            invitation_type,
            coordinator_pubkey,
            received_at,
            prefix,
            participants,
            dar_filenames,
            dar_hashes,
            kicked_participant,
            kicked_owner_key,
            rotated_key,
            new_participant,
            new_threshold,
            previous_threshold,
            confirmation_threshold,
            dec_party_id,
            package_names,
            contract_intents,
            workflow_instance,
            status,
            handled_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ",
    )
    .bind(&row.id)
    .bind(&row.invitation_type)
    .bind(&row.coordinator_pubkey)
    .bind(row.received_at)
    .bind(&row.prefix)
    .bind(&row.participants)
    .bind(&row.dar_filenames)
    .bind(&row.dar_hashes)
    .bind(&row.kicked_participant)
    .bind(&row.kicked_owner_key)
    .bind(&row.rotated_key)
    .bind(&row.new_participant)
    .bind(row.new_threshold)
    .bind(row.previous_threshold)
    .bind(row.confirmation_threshold)
    .bind(&row.dec_party_id)
    .bind(&row.package_names)
    .bind(&row.contract_intents)
    .bind(&row.workflow_instance)
    .bind(status)
    .bind(handled_at)
    .execute(conn)
    .await?;

    Ok(())
}

/// Why `owner_key` must not go on record for `participant_uid`: another
/// participant has the key on record, as a host's key or as a claim, or
/// `participant_uid` has another key on record that is still an owner.
async fn owner_key_refusal(
    conn: &mut SqliteConnection,
    party_id: &str,
    owner_key: &str,
    participant_uid: &str,
) -> Result<Option<OwnerKeyRefusal>> {
    let holder: Option<String> = sqlx::query_scalar(
        r"
        SELECT participant_uid FROM dec_party_participant
        WHERE dec_party_id = ? AND owner_key = ? AND participant_uid != ?
        UNION
        SELECT participant_uid FROM dec_party_owner
        WHERE dec_party_id = ? AND owner_key = ? AND participant_uid != ?
        LIMIT 1
        ",
    )
    .bind(party_id)
    .bind(owner_key)
    .bind(participant_uid)
    .bind(party_id)
    .bind(owner_key)
    .bind(participant_uid)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(holder) = holder {
        return Ok(Some(OwnerKeyRefusal::HeldBy(holder)));
    }

    // Every dec_party_owner row is a current owner of the party.
    let kept: Option<String> = sqlx::query_scalar(
        r"
        SELECT owner.owner_key FROM dec_party_owner AS owner
        WHERE owner.dec_party_id = ?
            AND owner.owner_key != ?
            AND (
                owner.participant_uid = ?
                OR EXISTS (
                    SELECT 1 FROM dec_party_participant AS participant
                    WHERE participant.dec_party_id = owner.dec_party_id
                        AND participant.participant_uid = ?
                        AND participant.owner_key = owner.owner_key
                )
            )
        LIMIT 1
        ",
    )
    .bind(party_id)
    .bind(owner_key)
    .bind(participant_uid)
    .bind(participant_uid)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(kept.map(OwnerKeyRefusal::KeepsKey))
}

impl Commitable for sqlx::Transaction<'static, sqlx::Sqlite> {
    async fn commit(self) -> Result {
        Ok(self.commit().await?)
    }

    async fn delete_all_peers(&mut self) -> Result {
        sqlx::query("DELETE FROM peers")
            .execute(&mut **self)
            .await?;

        Ok(())
    }

    async fn hide_confirmations(
        &mut self,
        party_id: &CantonId,
        contract_ids: &[String],
        hidden_by: &str,
    ) -> Result {
        let now = chrono::Utc::now().timestamp();
        for contract_id in contract_ids {
            sqlx::query(
                "INSERT INTO governance_hidden_confirmation \
                 (party_id, contract_id, hidden_by, hidden_at) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(party_id, contract_id) DO NOTHING",
            )
            .bind(party_id.to_string())
            .bind(contract_id)
            .bind(hidden_by)
            .bind(now)
            .execute(&mut **self)
            .await?;
        }
        Ok(())
    }

    async fn unhide_confirmations(
        &mut self,
        party_id: &CantonId,
        contract_ids: &[String],
    ) -> Result<u64> {
        let mut unhidden = 0;
        for contract_id in contract_ids {
            unhidden += sqlx::query(
                "DELETE FROM governance_hidden_confirmation \
                 WHERE party_id = ? AND contract_id = ?",
            )
            .bind(party_id.to_string())
            .bind(contract_id)
            .execute(&mut **self)
            .await?
            .rows_affected();
        }
        Ok(unhidden)
    }

    async fn insert_peer(&mut self, peer: &Peer) -> Result {
        let row = PeerRow::from_domain(peer);

        sqlx::query(
            r"
            INSERT INTO peers (
                participant_id,
                name,
                address,
                port,
                public_key,
                party
            ) VALUES (?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(&row.participant_id)
        .bind(&row.name)
        .bind(&row.address)
        .bind(row.port)
        .bind(&row.public_key)
        .bind(&row.party)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn upsert_party_credentials(&mut self, creds: &PartyCredentials) -> Result {
        let row = PartyCredentialsRow::from_domain(creds)?;

        sqlx::query(
            r"
            INSERT OR REPLACE INTO party_credentials (
                dec_party_id,
                member_party_id,
                user_id,
                keycloak_url,
                keycloak_realm,
                keycloak_client_id,
                keycloak_client_secret,
                keycloak_username,
                keycloak_password,
                auth0_domain,
                auth0_audience,
                auth0_client_id,
                auth0_client_secret
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(&row.dec_party_id)
        .bind(&row.member_party_id)
        .bind(&row.user_id)
        .bind(&row.keycloak_url)
        .bind(&row.keycloak_realm)
        .bind(&row.keycloak_client_id)
        .bind(&row.keycloak_client_secret)
        .bind(&row.keycloak_username)
        .bind(&row.keycloak_password)
        .bind(&row.auth0_domain)
        .bind(&row.auth0_audience)
        .bind(&row.auth0_client_id)
        .bind(&row.auth0_client_secret)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn upsert_dec_party(&mut self, row: &DecPartyRow) -> Result {
        // ON CONFLICT DO UPDATE preserves the dec_party row's identity, so the
        // ON DELETE CASCADE on dec_party_participant.dec_party_id does NOT fire.
        // Using INSERT OR REPLACE here would delete-and-reinsert the parent,
        // cascading the delete and wiping participant rows — defeating the
        // owner_key-preservation invariant established by
        // replace_dec_party_participants.
        sqlx::query(
            r"
            INSERT INTO dec_party (
                party_id,
                prefix,
                threshold,
                updated_at,
                my_owner_key,
                confirmation_threshold
            ) VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(party_id) DO UPDATE SET
                prefix = excluded.prefix,
                threshold = excluded.threshold,
                updated_at = excluded.updated_at,
                my_owner_key = excluded.my_owner_key,
                confirmation_threshold = excluded.confirmation_threshold
            ",
        )
        .bind(&row.party_id)
        .bind(&row.prefix)
        .bind(row.threshold)
        .bind(row.updated_at)
        .bind(&row.my_owner_key)
        .bind(row.confirmation_threshold)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn advance_dec_party_topology_version(
        &mut self,
        party_id: &CantonId,
        version: DecPartyTopologyVersion,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO dec_party_topology_version (party_id, namespace_serial, p2p_serial) \
             VALUES (?, ?, ?) ON CONFLICT(party_id) DO UPDATE SET \
                 namespace_serial = excluded.namespace_serial, p2p_serial = excluded.p2p_serial \
             WHERE dec_party_topology_version.namespace_serial <= excluded.namespace_serial \
               AND dec_party_topology_version.p2p_serial <= excluded.p2p_serial",
        )
        .bind(party_id.to_string())
        .bind(version.namespace_serial)
        .bind(version.p2p_serial)
        .execute(&mut **self)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn update_dec_party_thresholds_after_kick(
        &mut self,
        party_id: &CantonId,
        confirmed_version: DecPartyTopologyVersion,
        namespace_threshold: i64,
        confirmation_threshold: Option<i64>,
    ) -> Result<bool> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM dec_party WHERE party_id = ?)")
                .bind(party_id.to_string())
                .fetch_one(&mut **self)
                .await?;
        if !exists
            || !self
                .advance_dec_party_topology_version(party_id, confirmed_version)
                .await?
        {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE dec_party SET threshold = ?, confirmation_threshold = ? WHERE party_id = ?",
        )
        .bind(namespace_threshold)
        .bind(confirmation_threshold)
        .bind(party_id.to_string())
        .execute(&mut **self)
        .await?;
        Ok(true)
    }

    async fn record_dec_party_owner_after_add(
        &mut self,
        party: &DecPartyRow,
        version: DecPartyTopologyVersion,
        owners: &[String],
        participants: &[DecPartyParticipantRow],
        participant_uid: &str,
        owner_key: &str,
    ) -> Result<bool> {
        let party_id = CantonId::parse(&party.party_id)?;
        anyhow::ensure!(
            owners.iter().any(|key| key == owner_key),
            "Proven key is not an owner"
        );
        anyhow::ensure!(
            participants
                .iter()
                .any(|member| member.participant_uid == participant_uid),
            "Proven participant does not host the party"
        );
        if !self
            .advance_dec_party_topology_version(&party_id, version)
            .await?
        {
            return Ok(false);
        }
        let cached_owner: Option<String> =
            sqlx::query_scalar("SELECT my_owner_key FROM dec_party WHERE party_id = ?")
                .bind(&party.party_id)
                .fetch_optional(&mut **self)
                .await?
                .flatten();
        let snapshot = DecPartyRow {
            party_id: party.party_id.clone(),
            prefix: party.prefix.clone(),
            threshold: party.threshold,
            updated_at: party.updated_at,
            my_owner_key: party.my_owner_key.clone().or(cached_owner),
            confirmation_threshold: party.confirmation_threshold,
        };
        self.upsert_dec_party(&snapshot).await?;
        self.replace_dec_party_owners(&party_id, owners).await?;
        self.replace_dec_party_participants(&party_id, participants)
            .await?;
        if let Some(refusal) =
            owner_key_refusal(self, &party.party_id, owner_key, participant_uid).await?
        {
            anyhow::bail!("Proven owner claim conflicts with cached claim: {refusal:?}");
        }
        self.update_owner_claim(&party_id, owner_key, participant_uid)
            .await?;
        self.update_participant_owner_key(&party_id, participant_uid, owner_key)
            .await?;
        Ok(true)
    }

    async fn replace_dec_party_owners(&mut self, party_id: &CantonId, owners: &[String]) -> Result {
        let party_id_str = party_id.to_string();
        // An owner that stays keeps its claim. The live Canton fetch carries
        // no claims, and a refresh that wiped them would hide every owner that
        // does not host the party until the next OwnerKeys round.
        if owners.is_empty() {
            sqlx::query("DELETE FROM dec_party_owner WHERE dec_party_id = ?")
                .bind(&party_id_str)
                .execute(&mut **self)
                .await?;
        } else {
            let placeholders = owners.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let query = format!(
                "DELETE FROM dec_party_owner WHERE dec_party_id = ? \
                 AND owner_key NOT IN ({placeholders})"
            );
            let mut q = sqlx::query(&query).bind(&party_id_str);
            for owner in owners {
                q = q.bind(owner);
            }
            q.execute(&mut **self).await?;
        }

        for owner in owners {
            sqlx::query(
                r"
                INSERT INTO dec_party_owner (dec_party_id, owner_key)
                VALUES (?, ?)
                ON CONFLICT(dec_party_id, owner_key) DO NOTHING
                ",
            )
            .bind(&party_id_str)
            .bind(owner)
            .execute(&mut **self)
            .await?;
        }

        Ok(())
    }

    async fn delete_dec_party_owner(&mut self, party_id: &CantonId, owner_key: &str) -> Result {
        sqlx::query("DELETE FROM dec_party_owner WHERE dec_party_id = ? AND owner_key = ?")
            .bind(party_id.to_string())
            .bind(owner_key)
            .execute(&mut **self)
            .await?;
        Ok(())
    }

    async fn update_owner_claim(
        &mut self,
        party_id: &CantonId,
        owner_key: &str,
        participant_uid: &str,
    ) -> Result<Option<OwnerKeyRefusal>> {
        let party_id = party_id.to_string();
        if let Some(refusal) =
            owner_key_refusal(self, &party_id, owner_key, participant_uid).await?
        {
            return Ok(Some(refusal));
        }
        sqlx::query(
            r"
            UPDATE dec_party_owner
            SET participant_uid = ?
            WHERE dec_party_id = ? AND owner_key = ?
            ",
        )
        .bind(participant_uid)
        .bind(&party_id)
        .bind(owner_key)
        .execute(&mut **self)
        .await?;
        Ok(None)
    }

    async fn replace_dec_party_participants(
        &mut self,
        party_id: &CantonId,
        participants: &[DecPartyParticipantRow],
    ) -> Result {
        let party_id_str = party_id.to_string();
        // UPSERT each fresh row. permission may change (e.g., submission ->
        // confirmation); owner_key and signing_key only ever transition
        // NULL -> Some, never back to NULL. COALESCE keeps a previously-known
        // fingerprint when the live Canton fetch carries None for it.
        for p in participants {
            sqlx::query(
                r"
                INSERT INTO dec_party_participant (
                    dec_party_id,
                    participant_uid,
                    permission,
                    owner_key,
                    signing_key
                ) VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(dec_party_id, participant_uid) DO UPDATE SET
                    permission = excluded.permission,
                    owner_key = COALESCE(excluded.owner_key, dec_party_participant.owner_key),
                    signing_key =
                        COALESCE(excluded.signing_key, dec_party_participant.signing_key)
                ",
            )
            .bind(&party_id_str)
            .bind(&p.participant_uid)
            .bind(&p.permission)
            .bind(&p.owner_key)
            .bind(&p.signing_key)
            .execute(&mut **self)
            .await?;
        }

        // Delete rows for this party that aren't in the fresh set (a
        // participant left the party).
        let fresh_uids: Vec<&str> = participants
            .iter()
            .map(|p| p.participant_uid.as_str())
            .collect();
        if fresh_uids.is_empty() {
            sqlx::query("DELETE FROM dec_party_participant WHERE dec_party_id = ?")
                .bind(&party_id_str)
                .execute(&mut **self)
                .await?;
        } else {
            let placeholders = fresh_uids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let query = format!(
                "DELETE FROM dec_party_participant WHERE dec_party_id = ? \
                 AND participant_uid NOT IN ({placeholders})"
            );
            let mut q = sqlx::query(&query).bind(&party_id_str);
            for uid in fresh_uids {
                q = q.bind(uid);
            }
            q.execute(&mut **self).await?;
        }

        Ok(())
    }

    async fn delete_dec_party_participant(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
    ) -> Result {
        sqlx::query(
            "DELETE FROM dec_party_participant WHERE dec_party_id = ? AND participant_uid = ?",
        )
        .bind(party_id.to_string())
        .bind(participant_uid)
        .execute(&mut **self)
        .await?;
        Ok(())
    }

    async fn replace_dec_party_contracts(
        &mut self,
        party_id: &CantonId,
        contracts: &[DecPartyContractRow],
    ) -> Result {
        let party_id_str = party_id.to_string();
        sqlx::query("DELETE FROM dec_party_contract WHERE dec_party_id = ?")
            .bind(&party_id_str)
            .execute(&mut **self)
            .await?;

        for c in contracts {
            sqlx::query(
                r"
                INSERT INTO dec_party_contract (
                    dec_party_id,
                    contract_id,
                    template_id,
                    package_id,
                    package_name,
                    package_version,
                    created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?)
                ",
            )
            .bind(&party_id_str)
            .bind(&c.contract_id)
            .bind(&c.template_id)
            .bind(&c.package_id)
            .bind(&c.package_name)
            .bind(&c.package_version)
            .bind(&c.created_at)
            .execute(&mut **self)
            .await?;
        }

        Ok(())
    }

    async fn delete_dec_parties_by_prefix(&mut self, prefix: &str) -> Result {
        if prefix.is_empty() {
            sqlx::query("DELETE FROM dec_party")
                .execute(&mut **self)
                .await?;
        } else {
            sqlx::query("DELETE FROM dec_party WHERE prefix = ?")
                .bind(prefix)
                .execute(&mut **self)
                .await?;
        }

        Ok(())
    }

    async fn delete_stale_dec_parties(&mut self, prefix: &str, fresh_ids: &[String]) -> Result {
        if fresh_ids.is_empty() {
            // No fresh parties — delete all for this prefix
            self.delete_dec_parties_by_prefix(prefix).await?;
            return Ok(());
        }

        // Build placeholders for the IN clause
        let placeholders: Vec<&str> = fresh_ids.iter().map(|_| "?").collect();
        let in_clause = placeholders.join(",");

        if prefix.is_empty() {
            let query = format!("DELETE FROM dec_party WHERE party_id NOT IN ({in_clause})");
            let mut q = sqlx::query(&query);
            for id in fresh_ids {
                q = q.bind(id);
            }
            q.execute(&mut **self).await?;
        } else {
            let query =
                format!("DELETE FROM dec_party WHERE prefix = ? AND party_id NOT IN ({in_clause})");
            let mut q = sqlx::query(&query);
            q = q.bind(prefix);
            for id in fresh_ids {
                q = q.bind(id);
            }
            q.execute(&mut **self).await?;
        }

        Ok(())
    }

    async fn update_participant_owner_key(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
        owner_key: &str,
    ) -> Result<Option<OwnerKeyRefusal>> {
        let party_id = party_id.to_string();
        if let Some(refusal) =
            owner_key_refusal(self, &party_id, owner_key, participant_uid).await?
        {
            return Ok(Some(refusal));
        }
        sqlx::query(
            r"
            UPDATE dec_party_participant
            SET owner_key = ?
            WHERE dec_party_id = ? AND participant_uid = ?
            ",
        )
        .bind(owner_key)
        .bind(&party_id)
        .bind(participant_uid)
        .execute(&mut **self)
        .await?;

        Ok(None)
    }

    async fn update_participant_signing_key(
        &mut self,
        party_id: &CantonId,
        participant_uid: &str,
        signing_key: &Fingerprint,
    ) -> Result {
        sqlx::query(
            r"
            UPDATE dec_party_participant
            SET signing_key = ?
            WHERE dec_party_id = ? AND participant_uid = ?
            ",
        )
        .bind(signing_key.as_str())
        .bind(party_id.to_string())
        .bind(participant_uid)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn upsert_pending_invitation(&mut self, inv: &PendingInvitation) -> Result {
        write_invitation(self, inv, "pending", None).await
    }

    async fn insert_pending_invitation_unless_handled(
        &mut self,
        inv: &PendingInvitation,
    ) -> Result<bool> {
        let row = PendingInvitationRow::from_domain(inv)?;
        // One statement, so an accept or a cancel cannot slip between the
        // check and the write.
        let result = sqlx::query(
            r"
            INSERT INTO pending_invitations (
                id,
                invitation_type,
                coordinator_pubkey,
                received_at,
                prefix,
                participants,
                dar_filenames,
                dar_hashes,
                kicked_participant,
                kicked_owner_key,
                rotated_key,
                new_participant,
                new_threshold,
                previous_threshold,
                confirmation_threshold,
                dec_party_id,
                package_names,
                contract_intents,
                workflow_instance,
                status,
                handled_at
            )
            SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', NULL
            WHERE NOT EXISTS (
                SELECT 1 FROM workflow_runs
                WHERE role = ? AND kind = ? AND coordinator_pubkey = ?
                    AND coordinator_instance = ?
            )
            ON CONFLICT (id) DO UPDATE SET
                invitation_type = excluded.invitation_type,
                received_at = excluded.received_at,
                prefix = excluded.prefix,
                participants = excluded.participants,
                dar_filenames = excluded.dar_filenames,
                dar_hashes = excluded.dar_hashes,
                kicked_participant = excluded.kicked_participant,
                kicked_owner_key = excluded.kicked_owner_key,
                rotated_key = excluded.rotated_key,
                new_participant = excluded.new_participant,
                new_threshold = excluded.new_threshold,
                previous_threshold = excluded.previous_threshold,
                confirmation_threshold = excluded.confirmation_threshold,
                dec_party_id = excluded.dec_party_id,
                package_names = excluded.package_names,
                contract_intents = excluded.contract_intents,
                workflow_instance = excluded.workflow_instance
            WHERE pending_invitations.status = 'pending'
            ",
        )
        .bind(&row.id)
        .bind(&row.invitation_type)
        .bind(&row.coordinator_pubkey)
        .bind(row.received_at)
        .bind(&row.prefix)
        .bind(&row.participants)
        .bind(&row.dar_filenames)
        .bind(&row.dar_hashes)
        .bind(&row.kicked_participant)
        .bind(&row.kicked_owner_key)
        .bind(&row.rotated_key)
        .bind(&row.new_participant)
        .bind(row.new_threshold)
        .bind(row.previous_threshold)
        .bind(row.confirmation_threshold)
        .bind(&row.dec_party_id)
        .bind(&row.package_names)
        .bind(&row.contract_intents)
        .bind(&row.workflow_instance)
        .bind(WorkflowRole::Peer.as_str())
        .bind(WorkflowKind::from(inv.invitation_type).as_str())
        .bind(&row.coordinator_pubkey)
        .bind(&row.workflow_instance)
        .execute(&mut **self)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn insert_handled_invitation(
        &mut self,
        inv: &PendingInvitation,
        outcome: InvitationOutcome,
        handled_at: i64,
    ) -> Result {
        write_invitation(self, inv, outcome.as_str(), Some(handled_at)).await
    }

    async fn delete_pending_invitation(&mut self, id: &str) -> Result {
        sqlx::query("DELETE FROM pending_invitations WHERE id = ? AND status = 'pending'")
            .bind(id)
            .execute(&mut **self)
            .await?;

        Ok(())
    }

    async fn delete_pending_invitations_by_coordinator(
        &mut self,
        coordinator_pubkey: &str,
    ) -> Result {
        sqlx::query(
            "DELETE FROM pending_invitations WHERE coordinator_pubkey = ? AND status = 'pending'",
        )
        .bind(coordinator_pubkey)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn mark_invitation_handled(
        &mut self,
        id: &str,
        outcome: InvitationOutcome,
        handled_at: i64,
    ) -> Result<bool> {
        let result = sqlx::query(
            r"
            UPDATE pending_invitations SET status = ?, handled_at = ?
            WHERE id = ? AND status = 'pending'
            ",
        )
        .bind(outcome.as_str())
        .bind(handled_at)
        .bind(id)
        .execute(&mut **self)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn prune_handled_invitations(&mut self, keep: i64) -> Result<u64> {
        let keep = keep.max(0);
        // Record the newest answer that the prune deletes, so the history
        // never claims to hold it.
        sqlx::query(
            r"
            UPDATE invitation_history_floor
            SET complete_after = MAX(complete_after, (
                SELECT MAX(handled_at) FROM pending_invitations
                WHERE status != 'pending' AND id NOT IN (
                    SELECT id FROM pending_invitations
                    WHERE status != 'pending'
                    ORDER BY handled_at DESC, id ASC
                    LIMIT ?
                )
            ))
            WHERE EXISTS (
                SELECT 1 FROM pending_invitations
                WHERE status != 'pending' AND handled_at IS NOT NULL AND id NOT IN (
                    SELECT id FROM pending_invitations
                    WHERE status != 'pending'
                    ORDER BY handled_at DESC, id ASC
                    LIMIT ?
                )
            )
            ",
        )
        .bind(keep)
        .bind(keep)
        .execute(&mut **self)
        .await?;

        let result = sqlx::query(
            r"
            DELETE FROM pending_invitations
            WHERE status != 'pending' AND id NOT IN (
                SELECT id FROM pending_invitations
                WHERE status != 'pending'
                ORDER BY handled_at DESC, id ASC
                LIMIT ?
            )
            ",
        )
        .bind(keep)
        .execute(&mut **self)
        .await?;

        Ok(result.rows_affected())
    }

    async fn upsert_workflow_run(&mut self, run: &WorkflowRun) -> Result {
        let row = WorkflowRunRow::from_domain(run)?;

        // ON CONFLICT(instance_name) so re-saving the same run (resume,
        // step advance, etc.) replaces in place. Migration 000013 dropped the
        // partial unique index that once forbade two InProgress runs per
        // (kind, role) — concurrency is governed by the in-memory registry.
        // The WHERE refuses an in-progress run while a purge runs.
        let result = sqlx::query(&format!(
            r"
            INSERT INTO workflow_runs (
                instance_name,
                kind,
                role,
                status,
                current_step,
                step_index,
                step_total,
                config_json,
                coordinator_pubkey,
                coordinator_instance,
                expected_peers_json,
                completed_peers_json,
                dec_party_id,
                error,
                dismissed,
                created_at,
                updated_at
            )
            SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
            WHERE ? != 'inprogress'
               OR (NOT {PURGE_RUNNING_SQL}
                   AND NOT EXISTS (SELECT 1 FROM tenant_import_window))
            ON CONFLICT(instance_name) DO UPDATE SET
                kind                     = excluded.kind,
                role                     = excluded.role,
                status                   = excluded.status,
                current_step             = excluded.current_step,
                step_index               = excluded.step_index,
                step_total               = excluded.step_total,
                config_json              = excluded.config_json,
                coordinator_pubkey       = excluded.coordinator_pubkey,
                coordinator_instance     = excluded.coordinator_instance,
                expected_peers_json  = excluded.expected_peers_json,
                completed_peers_json = excluded.completed_peers_json,
                dec_party_id             = excluded.dec_party_id,
                error                    = excluded.error,
                dismissed                = excluded.dismissed,
                updated_at               = excluded.updated_at
            ",
        ))
        .bind(&row.instance_name)
        .bind(&row.kind)
        .bind(&row.role)
        .bind(&row.status)
        .bind(&row.current_step)
        .bind(row.step_index)
        .bind(row.step_total)
        .bind(&row.config_json)
        .bind(&row.coordinator_pubkey)
        .bind(&row.coordinator_instance)
        .bind(&row.expected_peers_json)
        .bind(&row.completed_peers_json)
        .bind(&row.dec_party_id)
        .bind(&row.error)
        .bind(row.dismissed)
        .bind(row.created_at)
        .bind(row.updated_at)
        .bind(&row.status)
        .execute(&mut **self)
        .await?;

        if result.rows_affected() == 0 {
            let (importing,): (bool,) =
                sqlx::query_as("SELECT EXISTS (SELECT 1 FROM tenant_import_window)")
                    .fetch_one(&mut **self)
                    .await?;
            anyhow::ensure!(!importing, WORKFLOW_BLOCKED_BY_IMPORT);
            anyhow::bail!(WORKFLOW_BLOCKED_BY_PURGE);
        }
        Ok(())
    }

    async fn update_workflow_run_step(
        &mut self,
        instance_name: &str,
        current_step: &str,
        step_index: i64,
        completed_peers: &[CantonId],
        updated_at: i64,
    ) -> Result {
        let completed_json =
            serde_json::to_string(completed_peers).context("encode completed_peers")?;

        sqlx::query(
            r"
            UPDATE workflow_runs
            SET current_step = ?,
                step_index = ?,
                completed_peers_json = ?,
                updated_at = ?
            WHERE instance_name = ?
            ",
        )
        .bind(current_step)
        .bind(step_index)
        .bind(&completed_json)
        .bind(updated_at)
        .bind(instance_name)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn set_workflow_run_status(
        &mut self,
        instance_name: &str,
        status: WorkflowProgress,
        error: Option<&str>,
        updated_at: i64,
    ) -> Result {
        let status_str = match status {
            WorkflowProgress::Idle => "idle",
            WorkflowProgress::InProgress => "inprogress",
            WorkflowProgress::Completed => "completed",
            WorkflowProgress::Failed => "failed",
            WorkflowProgress::Cancelled => "cancelled",
        };

        let result = sqlx::query(&format!(
            r"
            UPDATE workflow_runs
            SET status = ?,
                error = ?,
                updated_at = ?
            WHERE instance_name = ?
              AND (? != 'inprogress'
                   OR (NOT {PURGE_RUNNING_SQL}
                       AND NOT EXISTS (SELECT 1 FROM tenant_import_window)))
            ",
        ))
        .bind(status_str)
        .bind(error)
        .bind(updated_at)
        .bind(instance_name)
        .bind(status_str)
        .execute(&mut **self)
        .await?;
        if result.rows_affected() == 0 && status == WorkflowProgress::InProgress {
            // No row changed: either the run is missing, which stays a no-op,
            // or a purge refused it.
            let (purging,): (bool,) = sqlx::query_as(&format!("SELECT {PURGE_RUNNING_SQL}"))
                .fetch_one(&mut **self)
                .await?;
            anyhow::ensure!(!purging, WORKFLOW_BLOCKED_BY_PURGE);
            let (importing,): (bool,) =
                sqlx::query_as("SELECT EXISTS (SELECT 1 FROM tenant_import_window)")
                    .fetch_one(&mut **self)
                    .await?;
            anyhow::ensure!(!importing, WORKFLOW_BLOCKED_BY_IMPORT);
        }

        // Clean up `workflow_artifacts` rows when the run reaches a clean
        // terminal state — they're transient working data, the long-lived
        // identity material lives in `dec_party_identity`. Failed runs keep
        // their artefacts so the operator can post-mortem before dismissing.
        if matches!(
            status,
            WorkflowProgress::Completed | WorkflowProgress::Cancelled
        ) {
            sqlx::query("DELETE FROM workflow_artifacts WHERE instance_name = ?")
                .bind(instance_name)
                .execute(&mut **self)
                .await?;
        }

        Ok(())
    }

    async fn reopen_failed_workflow_run(
        &mut self,
        instance_name: &str,
        updated_at: i64,
    ) -> Result<bool> {
        let (purging,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM former_dec_party WHERE purge_status = 'running')",
        )
        .fetch_one(&mut **self)
        .await?;
        anyhow::ensure!(!purging, WORKFLOW_BLOCKED_BY_PURGE);
        let (importing,): (bool,) =
            sqlx::query_as("SELECT EXISTS (SELECT 1 FROM tenant_import_window)")
                .fetch_one(&mut **self)
                .await?;
        anyhow::ensure!(!importing, WORKFLOW_BLOCKED_BY_IMPORT);

        let moved = sqlx::query(
            r"
            UPDATE workflow_runs
            SET status = 'inprogress',
                error = NULL,
                updated_at = ?
            WHERE instance_name = ?
              AND status = 'failed'
            ",
        )
        .bind(updated_at)
        .bind(instance_name)
        .execute(&mut **self)
        .await?
        .rows_affected()
            == 1;
        Ok(moved)
    }

    async fn finish_workflow_run(
        &mut self,
        instance_name: &str,
        status: WorkflowProgress,
        error: Option<&str>,
        updated_at: i64,
    ) -> Result<bool> {
        // Failed keeps its artefacts for a post-mortem, as in `set_workflow_run_status`.
        let clears_artifacts = match status {
            WorkflowProgress::Completed | WorkflowProgress::Cancelled => true,
            WorkflowProgress::Failed => false,
            WorkflowProgress::Idle | WorkflowProgress::InProgress => {
                anyhow::bail!("{status} is not a terminal workflow status")
            }
        };

        let moved = sqlx::query(
            r"
            UPDATE workflow_runs
            SET status = ?,
                error = ?,
                updated_at = ?
            WHERE instance_name = ?
              AND status IN ('idle', 'inprogress')
            ",
        )
        .bind(status.as_str())
        .bind(error)
        .bind(updated_at)
        .bind(instance_name)
        .execute(&mut **self)
        .await?
        .rows_affected()
            == 1;

        if moved && clears_artifacts {
            sqlx::query("DELETE FROM workflow_artifacts WHERE instance_name = ?")
                .bind(instance_name)
                .execute(&mut **self)
                .await?;
        }

        Ok(moved)
    }

    async fn set_workflow_run_dec_party_id(
        &mut self,
        instance_name: &str,
        dec_party_id: &CantonId,
    ) -> Result {
        sqlx::query("UPDATE workflow_runs SET dec_party_id = ? WHERE instance_name = ?")
            .bind(dec_party_id.to_string())
            .bind(instance_name)
            .execute(&mut **self)
            .await?;
        Ok(())
    }

    async fn set_workflow_run_config(&mut self, instance_name: &str, config_json: &str) -> Result {
        sqlx::query("UPDATE workflow_runs SET config_json = ? WHERE instance_name = ?")
            .bind(config_json)
            .bind(instance_name)
            .execute(&mut **self)
            .await?;
        Ok(())
    }

    async fn dismiss_workflow_run(&mut self, instance_name: &str) -> Result {
        sqlx::query(
            r"
            UPDATE workflow_runs
            SET dismissed = 1
            WHERE instance_name = ? AND status != 'inprogress'
            ",
        )
        .bind(instance_name)
        .execute(&mut **self)
        .await?;

        // Drop any leftover artefacts. Completed/Cancelled runs already had
        // their artefacts cleared at terminal time; Failed runs kept theirs
        // for post-mortem and now release them on dismiss.
        sqlx::query("DELETE FROM workflow_artifacts WHERE instance_name = ?")
            .bind(instance_name)
            .execute(&mut **self)
            .await?;

        Ok(())
    }

    async fn write_workflow_artifact(
        &mut self,
        instance_name: &str,
        artifact_kind: &str,
        peer: Option<&str>,
        payload: &[u8],
    ) -> Result {
        let encrypted = crypto::encrypt_bytes(payload)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        sqlx::query(
            r"
            INSERT OR REPLACE INTO workflow_artifacts
                (instance_name, artifact_kind, peer_id, payload, created_at)
            VALUES (?, ?, ?, ?, ?)
            ",
        )
        .bind(instance_name)
        .bind(artifact_kind)
        .bind(peer.unwrap_or(""))
        .bind(&encrypted)
        .bind(now)
        .execute(&mut **self)
        .await?;

        Ok(())
    }

    async fn write_dec_party_identity(
        &mut self,
        dec_party_id: &CantonId,
        artifact_kind: &str,
        peer_id: &str,
        payload: &[u8],
    ) -> Result {
        let encrypted = crypto::encrypt_bytes(payload)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        sqlx::query(
            r"
            INSERT OR REPLACE INTO dec_party_identity
                (dec_party_id, artifact_kind, peer_id, payload, created_at)
            VALUES (?, ?, ?, ?, ?)
            ",
        )
        .bind(dec_party_id.to_string())
        .bind(artifact_kind)
        .bind(peer_id)
        .bind(&encrypted)
        .bind(now)
        .execute(&mut **self)
        .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use crate::{
        canton_id::{CantonId, Fingerprint},
        config::{Auth0M2MConfig, KeycloakConfig, PackageConfig, PartyCredentials, Peer},
        db::{
            rows::{
                DecPartyContractRow, DecPartyOwnerRow, DecPartyParticipantRow, DecPartyRow,
                OwnerKeyRefusal,
            },
            schema::{Commitable, SchemaRead, SchemaWrite},
        },
        error::Result,
        server::{
            InvitationOutcome, InvitationType, PendingInvitation, WorkflowKind, WorkflowProgress,
            WorkflowRole, WorkflowRun,
        },
        workflow::storage::WorkflowStorage,
    };

    use super::{
        MIGRATION_CHECKSUM_REPAIRS, MIGRATOR, RECENT_GOVERNANCE_AUDIT_SQL,
        repair_migration_checksums,
    };

    const TEST_NS: &str = "1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn test_peer(index: u8) -> Peer {
        let ns = format!("1220{:0>64}", format!("{index:02x}"));
        Peer {
            participant_id: CantonId::parse(&format!("node{index}::{ns}")).unwrap(),
            name: format!("Node {index}"),
            address: format!("10.0.0.{index}"),
            port: 9000 + index as u16,
            public_key: format!("03{index:02x}abcdef"),
            party: None,
        }
    }

    fn test_creds(prefix: &str) -> PartyCredentials {
        PartyCredentials {
            dec_party_id: CantonId::parse(&format!("{prefix}::{TEST_NS}")).unwrap(),
            member_party_id: CantonId::parse(&format!("member::{TEST_NS}")).unwrap(),
            user_id: "test-user".to_string(),
            keycloak: KeycloakConfig {
                url: "https://kc.example.com".to_string(),
                internal_url: None,
                realm: "test".to_string(),
                client_id: "client-1".to_string(),
                client_secret: Some("secret".to_string()),
                username: None,
                password: None,
            },
            auth0: None,
            packages: PackageConfig {
                governance_action: Some("#gov-action".to_string()),
                governance_core: Some("#gov-core".to_string()),
                governance_rewards: Some("#gov-rewards".to_string()),
                governance_token_custody: None,
                governance_utility_credential: None,
                governance_utility_onboarding: None,
                utility_credential: None,
                utility_credential_app: None,
                utility_registry: None,
            },
        }
    }

    fn test_dec_party(prefix: &str) -> DecPartyRow {
        DecPartyRow {
            party_id: format!("{prefix}::{TEST_NS}"),
            prefix: prefix.to_string(),
            threshold: 2,
            updated_at: 1000,
            my_owner_key: None,
            confirmation_threshold: None,
        }
    }

    // ====================================================================
    // Peers
    // ====================================================================

    /// A valid Canton id for tests. The namespace must be exactly
    /// `NAMESPACE_LENGTH` bytes, so build it the way `test_peer` does rather
    /// than writing short hex.
    fn qid(prefix: &str, tag: u8) -> Result<CantonId> {
        let ns = format!("1220{:0>64}", format!("{tag:02x}"));
        CantonId::parse(&format!("{prefix}::{ns}"))
            .map_err(|e| anyhow::anyhow!("bad test id {prefix}: {e}"))
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn mediator_timeouts_keep_one_observation_per_confirmation(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        pool.record_mediator_timeout(&party, "00conf", &["offline-a".to_string()])
            .await?;
        pool.record_mediator_timeout(&party, "00conf", &["offline-b".to_string()])
            .await?;
        pool.record_mediator_timeout(&party, "00other", &[]).await?;

        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].contract_id, "00conf");
        assert_eq!(rows[0].party_id, party.to_string());
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&rows[0].unresponsive)?,
            vec!["offline-b"]
        );
        assert!(rows[0].observed_at > 0);
        assert_eq!(rows[1].unresponsive, "[]");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn mediator_timeouts_are_scoped_to_party_and_confirmation(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        let other = qid("dec", 2)?;
        pool.record_mediator_timeout(&party, "shared-cid", &[])
            .await?;
        pool.record_mediator_timeout(&other, "shared-cid", &["offline".to_string()])
            .await?;
        pool.record_mediator_timeout(&party, "different-cid", &[])
            .await?;

        pool.clear_mediator_timeout(&party, "shared-cid").await?;

        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].contract_id, "different-cid");
        assert_eq!(pool.get_mediator_timeouts(&other).await?.len(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn clearing_a_mediator_timeout_removes_it_idempotently(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        pool.record_mediator_timeout(&party, "00conf", &[]).await?;

        pool.clear_mediator_timeout(&party, "00conf").await?;
        pool.clear_mediator_timeout(&party, "00conf").await?;

        assert!(pool.get_mediator_timeouts(&party).await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_second_hide_keeps_the_first_record(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        let first = vec!["00a".to_string(), "00b".to_string()];
        pool.hide_confirmations(&party, &first, "first@example.com")
            .await?;
        let before = pool.get_hidden_confirmations(&party).await?;

        let again = vec!["00b".to_string(), "00c".to_string()];
        pool.hide_confirmations(&party, &again, "second@example.com")
            .await?;

        let rows = pool.get_hidden_confirmations(&party).await?;
        let ids: Vec<_> = rows.iter().map(|r| r.contract_id.as_str()).collect();
        assert_eq!(ids, ["00a", "00b", "00c"]);
        assert_eq!(rows[1].hidden_by, "first@example.com");
        assert_eq!(rows[1].hidden_at, before[1].hidden_at);
        assert_eq!(rows[2].hidden_by, "second@example.com");
        assert!(rows.iter().all(|r| r.hidden_at > 0));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn unhiding_removes_only_the_named_confirmations(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        let ids = vec!["00a".to_string(), "00b".to_string()];
        pool.hide_confirmations(&party, &ids, "admin").await?;

        let unhidden = pool
            .unhide_confirmations(&party, &["00a".to_string(), "00never".to_string()])
            .await?;

        assert_eq!(unhidden, 1);
        let rows = pool.get_hidden_confirmations(&party).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].contract_id, "00b");
        assert_eq!(
            pool.unhide_confirmations(&party, &["00a".to_string()])
                .await?,
            0
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn hidden_confirmations_are_scoped_to_their_party(pool: SqlitePool) -> Result {
        let party = qid("dec", 1)?;
        let other = qid("dec", 2)?;
        let shared = vec!["shared-cid".to_string()];
        pool.hide_confirmations(&party, &shared, "admin").await?;
        pool.hide_confirmations(&other, &shared, "admin").await?;

        assert_eq!(pool.unhide_confirmations(&party, &shared).await?, 1);

        assert!(pool.get_hidden_confirmations(&party).await?.is_empty());
        let rows = pool.get_hidden_confirmations(&other).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].party_id, other.to_string());
        Ok(())
    }

    /// The quarantine records a fact about a *participant*, so it must outlive
    /// the workflow run that discovered it. This is the bypass the review
    /// found: a marker in `workflow_artifacts` is keyed by instance_name and
    /// cascades away with its run, so a fresh add-party would not see it and
    /// would import onto a partially populated participant.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn acs_quarantine_outlives_the_run_that_set_it(pool: SqlitePool) -> Result {
        let party = qid("cbtc-network", 0xaa)?;
        let target = qid("participant-3", 0xbb)?;

        assert!(
            pool.get_acs_import_quarantine(&party, &target)
                .await?
                .is_none(),
            "a clean participant must not be quarantined"
        );

        pool.quarantine_acs_import(&party, &target, "failed after 500 blocks", 2_097_152)
            .await?;

        // No workflow run exists at all here, which is the point: nothing about
        // this row is tied to one.
        let reason = pool.get_acs_import_quarantine(&party, &target).await?;
        assert_eq!(reason.as_deref(), Some("failed after 500 blocks"));

        Ok(())
    }

    /// Scoped to the pair. Quarantining one participant must not block
    /// replicating the same party onto a different one, or the same
    /// participant for an unrelated party.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn acs_quarantine_is_scoped_to_party_and_participant(pool: SqlitePool) -> Result {
        let party = qid("cbtc-network", 0xaa)?;
        let other_party = qid("other-network", 0xcc)?;
        let target = qid("participant-3", 0xbb)?;
        let other_target = qid("participant-4", 0xdd)?;

        pool.quarantine_acs_import(&party, &target, "partial import", 1)
            .await?;

        assert!(
            pool.get_acs_import_quarantine(&party, &target)
                .await?
                .is_some()
        );
        assert!(
            pool.get_acs_import_quarantine(&party, &other_target)
                .await?
                .is_none(),
            "a different participant is unaffected"
        );
        assert!(
            pool.get_acs_import_quarantine(&other_party, &target)
                .await?
                .is_none(),
            "the same participant is unaffected for a different party"
        );
        Ok(())
    }

    /// Re-tripping the guard keeps the first reason, which describes the
    /// failure that actually reached Canton. Lifting is idempotent so an
    /// operator can run it without checking first.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn acs_quarantine_keeps_the_first_reason_and_lifts_once(pool: SqlitePool) -> Result {
        let party = qid("cbtc-network", 0xaa)?;
        let target = qid("participant-3", 0xbb)?;

        pool.quarantine_acs_import(&party, &target, "first failure", 100)
            .await?;
        pool.quarantine_acs_import(&party, &target, "second failure", 200)
            .await?;
        assert_eq!(
            pool.get_acs_import_quarantine(&party, &target)
                .await?
                .as_deref(),
            Some("first failure"),
            "the original failure is the one that describes what Canton received"
        );

        assert!(pool.clear_acs_import_quarantine(&party, &target).await?);
        assert!(
            pool.get_acs_import_quarantine(&party, &target)
                .await?
                .is_none()
        );
        assert!(
            !pool.clear_acs_import_quarantine(&party, &target).await?,
            "lifting an absent quarantine reports no row removed rather than failing"
        );
        Ok(())
    }

    fn former(prefix: &str) -> CantonId {
        CantonId::parse(&format!("{prefix}::{TEST_NS}")).unwrap()
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn former_party_keeps_its_first_detection(pool: SqlitePool) -> Result {
        let party = former("left");
        assert!(pool.record_former_dec_party(&party, 100).await?);
        let detected_at = pool
            .get_former_dec_party(&party)
            .await?
            .unwrap()
            .detected_at;
        assert!(
            !pool.record_former_dec_party(&party, 100).await?,
            "a later refresh of the same removal changes nothing"
        );
        assert!(!pool.record_former_dec_party(&party, 50).await?);

        let rows = pool.get_former_dec_parties().await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].party_id, party.to_string());
        assert_eq!(rows[0].removed_at, 100);
        assert_eq!(rows[0].detected_at, detected_at);
        assert_eq!(rows[0].purge_status, "none");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_newer_removal_starts_the_party_over(pool: SqlitePool) -> Result {
        let party = former("left");
        pool.record_former_dec_party(&party, 100).await?;
        pool.claim_former_party_purge(&party).await?;
        pool.complete_former_party_purge(&party, 7, 3).await?;
        pool.dismiss_former_dec_party(&party).await?;

        // A rehost and a second removal between two refreshes.
        assert!(pool.record_former_dec_party(&party, 200).await?);
        let row = pool.get_former_dec_party(&party).await?.unwrap();
        assert_eq!(row.removed_at, 200);
        assert_eq!(row.purge_status, "none");
        assert_eq!(
            (row.purged_count, row.kept_count, row.purge_finished_at),
            (None, None, None)
        );
        assert_eq!(
            row.dismissed_at, None,
            "the new leftovers must show again, so the party needs a new purge"
        );

        pool.claim_former_party_purge(&party).await?;
        assert!(
            !pool.record_former_dec_party(&party, 300).await?,
            "a running purge keeps its row until it records its outcome"
        );
        let row = pool.get_former_dec_party(&party).await?.unwrap();
        assert_eq!(
            (row.removed_at, row.purge_status.as_str()),
            (200, "running")
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn only_one_purge_runs_at_a_time(pool: SqlitePool) -> Result {
        let (a, b) = (former("a"), former("b"));
        pool.record_former_dec_party(&a, 1).await?;
        pool.record_former_dec_party(&b, 1).await?;

        assert!(pool.claim_former_party_purge(&a).await?);
        assert!(
            !pool.claim_former_party_purge(&a).await?,
            "a running purge cannot be claimed twice"
        );
        assert!(
            !pool.claim_former_party_purge(&b).await?,
            "a purge disconnects the participant, so a second party must wait"
        );

        pool.complete_former_party_purge(&a, 7, 3).await?;
        assert!(pool.claim_former_party_purge(&b).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_purge_waits_for_running_workflows(pool: SqlitePool) -> Result {
        let party = former("left");
        pool.record_former_dec_party(&party, 1).await?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&test_run("kick-1", "Kick", "Peer"))
            .await?;
        Commitable::commit(tx).await?;

        assert!(
            !pool.claim_former_party_purge(&party).await?,
            "the purge would take the participant off the synchronizer under the run"
        );

        let mut tx = pool.begin_transaction().await?;
        tx.set_workflow_run_status("kick-1", WorkflowProgress::Completed, None, 2)
            .await?;
        Commitable::commit(tx).await?;
        assert!(pool.claim_former_party_purge(&party).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn no_workflow_run_starts_during_a_purge(pool: SqlitePool) -> Result {
        let mut failed = test_run("kick-1", "Kick", "Peer");
        failed.status = WorkflowProgress::Failed;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&failed).await?;
        Commitable::commit(tx).await?;
        let party = former("left");
        pool.record_former_dec_party(&party, 1).await?;
        assert!(pool.claim_former_party_purge(&party).await?);

        let mut tx = pool.begin_transaction().await?;
        let start = tx
            .upsert_workflow_run(&test_run("add-1", "AddParty", "Coordinator"))
            .await;
        assert!(start.is_err(), "a new run must not start during the purge");
        let retry = tx
            .set_workflow_run_status("kick-1", WorkflowProgress::InProgress, None, 2)
            .await;
        assert!(
            retry.is_err(),
            "a failed run must not be retried during the purge"
        );
        // Runs that do not become in progress are still recorded.
        tx.set_workflow_run_status("kick-1", WorkflowProgress::Cancelled, None, 3)
            .await?;
        Commitable::commit(tx).await?;
        assert!(pool.get_workflow_run("add-1").await?.is_none());
        assert_eq!(
            pool.get_workflow_run("kick-1").await?.unwrap().status,
            WorkflowProgress::Cancelled
        );

        pool.complete_former_party_purge(&party, 1, 0).await?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&test_run("add-1", "AddParty", "Coordinator"))
            .await?;
        tx.set_workflow_run_status("kick-1", WorkflowProgress::InProgress, None, 4)
            .await?;
        // Flipping a missing run stays a no-op.
        tx.set_workflow_run_status("missing", WorkflowProgress::InProgress, None, 4)
            .await?;
        Commitable::commit(tx).await?;
        Ok(())
    }

    /// A retry reopens only a Failed run. A run that a cancel or another retry
    /// moved on keeps its status, so a cancelled run is never revived.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_retry_reopens_only_a_failed_run(pool: SqlitePool) -> Result {
        for status in [
            WorkflowProgress::Cancelled,
            WorkflowProgress::InProgress,
            WorkflowProgress::Completed,
            WorkflowProgress::Idle,
        ] {
            let mut run = test_run("kick-1", "Kick", "Coordinator");
            run.status = status;
            let mut tx = pool.begin_transaction().await?;
            tx.upsert_workflow_run(&run).await?;
            let moved = tx.reopen_failed_workflow_run("kick-1", 5).await?;
            Commitable::commit(tx).await?;
            assert!(!moved, "a {status} run was reopened");
            assert_eq!(
                pool.get_workflow_run("kick-1").await?.unwrap().status,
                status
            );
        }

        let mut failed = test_run("kick-1", "Kick", "Coordinator");
        failed.status = WorkflowProgress::Failed;
        failed.error = Some("boom".to_string());
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&failed).await?;
        assert!(tx.reopen_failed_workflow_run("kick-1", 6).await?);
        // The second of two racing retries finds the run in progress.
        assert!(!tx.reopen_failed_workflow_run("kick-1", 7).await?);
        assert!(!tx.reopen_failed_workflow_run("missing", 7).await?);
        Commitable::commit(tx).await?;
        let reopened = pool.get_workflow_run("kick-1").await?.unwrap();
        assert_eq!(reopened.status, WorkflowProgress::InProgress);
        assert_eq!(reopened.error, None);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn unknown_party_cannot_be_claimed(pool: SqlitePool) -> Result {
        assert!(!pool.claim_former_party_purge(&former("never")).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn purge_outcomes_are_recorded(pool: SqlitePool) -> Result {
        let party = former("left");
        pool.record_former_dec_party(&party, 1).await?;

        pool.claim_former_party_purge(&party).await?;
        pool.fail_former_party_purge(&party, "participant unhealthy")
            .await?;
        let row = pool.get_former_dec_party(&party).await?.unwrap();
        assert_eq!(row.purge_status, "failed");
        assert_eq!(row.purge_error.as_deref(), Some("participant unhealthy"));

        // A retry clears the previous failure.
        pool.claim_former_party_purge(&party).await?;
        let row = pool.get_former_dec_party(&party).await?.unwrap();
        assert_eq!(row.purge_status, "running");
        assert_eq!(row.purge_error, None);

        pool.complete_former_party_purge(&party, 3028, 11438)
            .await?;
        let row = pool.get_former_dec_party(&party).await?.unwrap();
        assert_eq!(row.purge_status, "succeeded");
        assert_eq!(
            (row.purged_count, row.kept_count, row.purge_error),
            (Some(3028), Some(11438), None)
        );
        assert!(row.purge_finished_at.is_some());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn restart_fails_only_running_purges(pool: SqlitePool) -> Result {
        let (running, done) = (former("running"), former("done"));
        pool.record_former_dec_party(&done, 1).await?;
        pool.claim_former_party_purge(&done).await?;
        pool.complete_former_party_purge(&done, 1, 0).await?;
        pool.record_former_dec_party(&running, 1).await?;
        pool.claim_former_party_purge(&running).await?;

        assert_eq!(
            pool.fail_interrupted_purges("restarted").await?,
            vec![running.to_string()]
        );
        let row = pool.get_former_dec_party(&running).await?.unwrap();
        assert_eq!(row.purge_status, "failed");
        assert_eq!(row.purge_error.as_deref(), Some("restarted"));
        let row = pool.get_former_dec_party(&done).await?.unwrap();
        assert_eq!(row.purge_status, "succeeded");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn only_a_purged_party_can_be_dismissed(pool: SqlitePool) -> Result {
        let party = former("left");
        pool.record_former_dec_party(&party, 1).await?;
        assert!(
            !pool.dismiss_former_dec_party(&party).await?,
            "dismissing before the purge would hide stale contracts"
        );

        pool.claim_former_party_purge(&party).await?;
        pool.complete_former_party_purge(&party, 1, 0).await?;
        assert!(pool.dismiss_former_dec_party(&party).await?);
        assert!(pool.get_former_dec_parties().await?.is_empty());
        assert!(
            !pool.record_former_dec_party(&party, 1).await?,
            "a refresh that sees the same removal leaves the party dismissed"
        );
        assert!(pool.get_former_dec_parties().await?.is_empty());
        assert!(
            !pool.claim_former_party_purge(&party).await?,
            "a dismissed party is not purged again"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn rehosted_party_is_forgotten_unless_purging(pool: SqlitePool) -> Result {
        let (back, purging, other) = (former("back"), former("purging"), former("other"));
        for party in [&back, &purging, &other] {
            pool.record_former_dec_party(party, 1).await?;
        }
        pool.claim_former_party_purge(&purging).await?;

        let removed = pool
            .forget_former_dec_parties(&[back.to_string(), purging.to_string()])
            .await?;
        assert_eq!(removed, 1);
        assert!(pool.get_former_dec_party(&back).await?.is_none());
        assert!(pool.get_former_dec_party(&purging).await?.is_some());
        assert!(pool.get_former_dec_party(&other).await?.is_some());
        assert_eq!(pool.forget_former_dec_parties(&[]).await?, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_insert_and_get_peers(pool: SqlitePool) -> Result {
        assert_eq!(pool.get_all_peers().await?.len(), 0);

        let mut tx = pool.begin_transaction().await?;
        tx.insert_peer(&test_peer(1)).await?;
        tx.insert_peer(&test_peer(2)).await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_all_peers().await?.len(), 2);

        let peers = pool.get_all_peers().await?;
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].name, "Node 1");
        assert_eq!(peers[1].port, 9002);

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_get_peer_by_public_key(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.insert_peer(&test_peer(1)).await?;
        tx.insert_peer(&test_peer(2)).await?;
        Commitable::commit(tx).await?;

        let found = pool.get_peer_by_public_key("0301abcdef").await?;
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "Node 1");

        assert!(pool.get_peer_by_public_key("nonexistent").await?.is_none());

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_delete_all_peers(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.insert_peer(&test_peer(1)).await?;
        tx.insert_peer(&test_peer(2)).await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_all_peers().await?.len(), 2);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_all_peers().await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_all_peers().await?.len(), 0);

        Ok(())
    }

    // ====================================================================
    // Party Credentials
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_upsert_and_get_party_credentials(pool: SqlitePool) -> Result {
        let creds = test_creds("party-a");

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_party_credentials(&creds).await?;
        Commitable::commit(tx).await?;

        let all = pool.get_all_party_credentials().await?;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].user_id, "test-user");
        assert_eq!(all[0].keycloak.client_secret, Some("secret".to_string()));

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_upsert_party_credentials_updates(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_party_credentials(&test_creds("party-a")).await?;
        Commitable::commit(tx).await?;

        let mut updated = test_creds("party-a");
        updated.user_id = "updated-user".to_string();
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_party_credentials(&updated).await?;
        Commitable::commit(tx).await?;

        let all = pool.get_all_party_credentials().await?;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].user_id, "updated-user");

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_get_party_credentials_by_id(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_party_credentials(&test_creds("party-a")).await?;
        tx.upsert_party_credentials(&test_creds("party-b")).await?;
        Commitable::commit(tx).await?;

        let dec_id = CantonId::parse(&format!("party-a::{TEST_NS}")).unwrap();
        assert!(pool.get_party_credentials(&dec_id).await?.is_some());
        let nonexistent = CantonId::parse(&format!("nonexistent::{TEST_NS}")).unwrap();
        assert!(pool.get_party_credentials(&nonexistent).await?.is_none());

        Ok(())
    }

    // ====================================================================
    // Decentralized Parties
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_insert_and_get_dec_parties(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            confirmation_threshold: Some(3),
            ..test_dec_party("net-a")
        })
        .await?;
        tx.upsert_dec_party(&test_dec_party("net-b")).await?;
        Commitable::commit(tx).await?;

        let all = pool.get_dec_parties_by_prefix("").await?;
        assert_eq!(all.len(), 2);

        let filtered = pool.get_dec_parties_by_prefix("net-a").await?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].threshold, 2);
        assert_eq!(filtered[0].confirmation_threshold, Some(3));
        assert_eq!(
            pool.get_dec_parties_by_prefix("net-b").await?[0].confirmation_threshold,
            None
        );

        assert!(
            pool.get_dec_parties_by_prefix("nonexistent")
                .await?
                .is_empty()
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn add_record_rejects_a_snapshot_older_in_either_component(pool: SqlitePool) -> Result {
        let party = test_dec_party("net-a");
        let party_id = CantonId::parse(&party.party_id)?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&party).await?;
        assert!(
            tx.advance_dec_party_topology_version(
                &party_id,
                super::DecPartyTopologyVersion {
                    namespace_serial: 4,
                    p2p_serial: 4
                }
            )
            .await?
        );
        Commitable::commit(tx).await?;
        let participants = vec![DecPartyParticipantRow {
            dec_party_id: party.party_id.clone(),
            participant_uid: "member".into(),
            permission: "submission".into(),
            owner_key: None,
            signing_key: None,
        }];
        for (namespace_serial, p2p_serial) in [(3, 5), (5, 3)] {
            let mut tx = pool.begin_transaction().await?;
            assert!(
                !tx.record_dec_party_owner_after_add(
                    &party,
                    super::DecPartyTopologyVersion {
                        namespace_serial,
                        p2p_serial
                    },
                    &["owner".into()],
                    &participants,
                    "member",
                    "owner"
                )
                .await?
            );
            Commitable::commit(tx).await?;
            assert!(pool.get_dec_party_participants(&party_id).await?.is_empty());
            assert!(pool.get_dec_party_owners(&party_id).await?.is_empty());
        }
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn older_discovery_cannot_delete_proven_add_record(pool: SqlitePool) -> Result {
        let party = test_dec_party("net-a");
        let party_id = CantonId::parse(&party.party_id)?;
        let participants = vec![DecPartyParticipantRow {
            dec_party_id: party.party_id.clone(),
            participant_uid: "new-member".to_string(),
            permission: "submission".to_string(),
            owner_key: None,
            signing_key: None,
        }];
        let owners = vec!["new-owner".to_string()];
        let mut tx = pool.begin_transaction().await?;
        assert!(
            tx.record_dec_party_owner_after_add(
                &party,
                super::DecPartyTopologyVersion {
                    namespace_serial: 2,
                    p2p_serial: 3
                },
                &owners,
                &participants,
                "new-member",
                "new-owner",
            )
            .await?
        );
        Commitable::commit(tx).await?;
        let mut discovery = pool.begin_transaction().await?;
        assert!(
            !discovery
                .advance_dec_party_topology_version(
                    &party_id,
                    super::DecPartyTopologyVersion {
                        namespace_serial: 1,
                        p2p_serial: 2
                    },
                )
                .await?
        );
        Commitable::commit(discovery).await?;
        let mut incomparable = pool.begin_transaction().await?;
        assert!(
            !incomparable
                .advance_dec_party_topology_version(
                    &party_id,
                    super::DecPartyTopologyVersion {
                        namespace_serial: 1,
                        p2p_serial: 4
                    },
                )
                .await?
        );
        assert!(
            !incomparable
                .advance_dec_party_topology_version(
                    &party_id,
                    super::DecPartyTopologyVersion {
                        namespace_serial: 3,
                        p2p_serial: 2
                    },
                )
                .await?
        );
        Commitable::commit(incomparable).await?;
        assert_eq!(
            pool.get_dec_party_participant_owner_key(&party_id, "new-member")
                .await?,
            Some("new-owner".to_string())
        );
        assert_eq!(
            pool.get_dec_party_owners(&party_id).await?[0]
                .participant_uid
                .as_deref(),
            Some("new-member")
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn rehost_records_an_existing_owner_without_an_owner_add(pool: SqlitePool) -> Result {
        let party = test_dec_party("net-a");
        let party_id = CantonId::parse(&party.party_id)?;
        let owners = vec!["existing-owner".to_string()];
        let mut tx = pool.begin_transaction().await?;
        let mut cached = test_dec_party("net-a");
        cached.my_owner_key = Some("local-owner".to_string());
        tx.upsert_dec_party(&cached).await?;
        tx.replace_dec_party_owners(&party_id, &owners).await?;
        assert!(
            tx.advance_dec_party_topology_version(
                &party_id,
                super::DecPartyTopologyVersion {
                    namespace_serial: 2,
                    p2p_serial: 2
                }
            )
            .await?
        );
        Commitable::commit(tx).await?;
        let participants = vec![DecPartyParticipantRow {
            dec_party_id: party.party_id.clone(),
            participant_uid: "returning-member".to_string(),
            permission: "submission".to_string(),
            owner_key: None,
            signing_key: None,
        }];
        let mut tx = pool.begin_transaction().await?;
        assert!(
            tx.record_dec_party_owner_after_add(
                &party,
                super::DecPartyTopologyVersion {
                    namespace_serial: 2,
                    p2p_serial: 3
                },
                &owners,
                &participants,
                "returning-member",
                "existing-owner"
            )
            .await?
        );
        Commitable::commit(tx).await?;
        let local_owner: Option<String> =
            sqlx::query_scalar("SELECT my_owner_key FROM dec_party WHERE party_id = ?")
                .bind(&party.party_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(local_owner.as_deref(), Some("local-owner"));
        assert_eq!(
            pool.get_dec_party_participant_owner_key(&party_id, "returning-member")
                .await?,
            Some("existing-owner".to_string())
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn late_add_record_cannot_restore_a_kicked_member(pool: SqlitePool) -> Result {
        let party = test_dec_party("net-a");
        let party_id = CantonId::parse(&party.party_id)?;
        let participants = vec![DecPartyParticipantRow {
            dec_party_id: party.party_id.clone(),
            participant_uid: "new-member".to_string(),
            permission: "submission".to_string(),
            owner_key: None,
            signing_key: None,
        }];
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&party).await?;
        assert!(
            tx.update_dec_party_thresholds_after_kick(
                &party_id,
                super::DecPartyTopologyVersion {
                    namespace_serial: 3,
                    p2p_serial: 4
                },
                1,
                None,
            )
            .await?
        );
        tx.delete_dec_party_participant(&party_id, "new-member")
            .await?;
        tx.delete_dec_party_owner(&party_id, "new-owner").await?;
        Commitable::commit(tx).await?;
        let mut late_add = pool.begin_transaction().await?;
        assert!(
            !late_add
                .record_dec_party_owner_after_add(
                    &party,
                    super::DecPartyTopologyVersion {
                        namespace_serial: 2,
                        p2p_serial: 3
                    },
                    &["new-owner".to_string()],
                    &participants,
                    "new-member",
                    "new-owner",
                )
                .await?
        );
        Commitable::commit(late_add).await?;
        assert!(pool.get_dec_party_participants(&party_id).await?.is_empty());
        assert!(pool.get_dec_party_owners(&party_id).await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_dec_party_owners(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        let owners = vec!["owner-key-1".to_string(), "owner-key-2".to_string()];
        tx.replace_dec_party_owners(&party_id, &owners).await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_owners(&party_id).await?;
        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|o| o.owner_key == "owner-key-1"));
        assert!(result.iter().any(|o| o.owner_key == "owner-key-2"));

        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_owners(&party_id, &["only-owner".to_string()])
            .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_owners(&party_id).await?;
        assert_eq!(result.len(), 1);

        Ok(())
    }

    /// A party refresh rewrites the owner set from Canton, which knows
    /// nothing of claims. An owner that stays must keep the participant that
    /// claimed it, or every owner that does not host the party drops out of
    /// the list until the next OwnerKeys round.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_owner_keeps_its_claim_across_a_refresh(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id = CantonId::parse(&format!("net-a::{TEST_NS}"))?;
        tx.replace_dec_party_owners(&party_id, &["kept".to_string(), "dropped".to_string()])
            .await?;
        tx.update_owner_claim(&party_id, "kept", "p2::1220ab")
            .await?;
        tx.update_owner_claim(&party_id, "not-an-owner", "p3::1220cd")
            .await?;
        Commitable::commit(tx).await?;

        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_owners(&party_id, &["kept".to_string(), "new".to_string()])
            .await?;
        Commitable::commit(tx).await?;

        let mut owners = pool.get_dec_party_owners(&party_id).await?;
        owners.sort_by(|a, b| a.owner_key.cmp(&b.owner_key));
        let claims: Vec<(&str, Option<&str>)> = owners
            .iter()
            .map(|o| (o.owner_key.as_str(), o.participant_uid.as_deref()))
            .collect();
        assert_eq!(claims, vec![("kept", Some("p2::1220ab")), ("new", None)]);
        Ok(())
    }

    /// A party with owners k1 to k3, hosted by p1 and p2 with no keys known.
    async fn party_with_unkeyed_hosts(pool: &SqlitePool) -> Result<CantonId> {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id = CantonId::parse(&format!("net-a::{TEST_NS}"))?;
        let owners = ["k1", "k2", "k3"].map(str::to_string);
        tx.replace_dec_party_owners(&party_id, &owners).await?;
        let host = |uid: &str| DecPartyParticipantRow {
            dec_party_id: party_id.to_string(),
            participant_uid: uid.to_string(),
            permission: "confirmation".to_string(),
            owner_key: None,
            signing_key: None,
        };
        tx.replace_dec_party_participants(&party_id, &[host("p1::1220aa"), host("p2::1220bb")])
            .await?;
        Commitable::commit(tx).await?;
        Ok(party_id)
    }

    async fn host_key(pool: &SqlitePool, party_id: &CantonId, uid: &str) -> Result<Option<String>> {
        Ok(pool
            .get_dec_party_participants(party_id)
            .await?
            .into_iter()
            .find(|row| row.participant_uid == uid)
            .and_then(|row| row.owner_key))
    }

    async fn claimant(pool: &SqlitePool, party_id: &CantonId, key: &str) -> Result<Option<String>> {
        Ok(pool
            .get_dec_party_owners(party_id)
            .await?
            .into_iter()
            .find(|row| row.owner_key == key)
            .and_then(|row| row.participant_uid))
    }

    /// Any peer can report any key, so the first holder on record keeps it,
    /// whether a host's key or a claim holds it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_owner_key_has_one_holder_on_record(pool: SqlitePool) -> Result {
        let party_id = party_with_unkeyed_hosts(&pool).await?;
        let held_by = |uid: &str| Some(OwnerKeyRefusal::HeldBy(uid.to_string()));
        let mut tx = pool.begin_transaction().await?;
        assert_eq!(
            tx.update_participant_owner_key(&party_id, "p1::1220aa", "k1")
                .await?,
            None
        );
        assert_eq!(
            tx.update_participant_owner_key(&party_id, "p2::1220bb", "k1")
                .await?,
            held_by("p1::1220aa")
        );
        assert_eq!(
            tx.update_owner_claim(&party_id, "k1", "p3::1220cc").await?,
            held_by("p1::1220aa")
        );
        assert_eq!(
            tx.update_owner_claim(&party_id, "k3", "p3::1220cc").await?,
            None
        );
        assert_eq!(
            tx.update_owner_claim(&party_id, "k3", "p4::1220dd").await?,
            held_by("p3::1220cc")
        );
        assert_eq!(
            tx.update_participant_owner_key(&party_id, "p2::1220bb", "k3")
                .await?,
            held_by("p3::1220cc")
        );
        Commitable::commit(tx).await?;

        assert_eq!(host_key(&pool, &party_id, "p2::1220bb").await?, None);
        assert_eq!(claimant(&pool, &party_id, "k1").await?, None);
        assert_eq!(
            claimant(&pool, &party_id, "k3").await?.as_deref(),
            Some("p3::1220cc")
        );
        Ok(())
    }

    /// A holder's recorded key changes only once it is no longer an owner.
    /// Until then a second key would let a peer swap its record for another
    /// participant's key.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_recorded_owner_key_changes_once_it_leaves_the_owners(pool: SqlitePool) -> Result {
        let party_id = party_with_unkeyed_hosts(&pool).await?;
        let keeps = |key: &str| Some(OwnerKeyRefusal::KeepsKey(key.to_string()));
        let mut tx = pool.begin_transaction().await?;
        tx.update_participant_owner_key(&party_id, "p1::1220aa", "k1")
            .await?;
        tx.update_owner_claim(&party_id, "k3", "p3::1220cc").await?;
        assert_eq!(
            tx.update_participant_owner_key(&party_id, "p1::1220aa", "k2")
                .await?,
            keeps("k1")
        );
        assert_eq!(
            tx.update_owner_claim(&party_id, "k2", "p1::1220aa").await?,
            keeps("k1")
        );
        assert_eq!(
            tx.update_owner_claim(&party_id, "k2", "p3::1220cc").await?,
            keeps("k3")
        );
        tx.replace_dec_party_owners(&party_id, &["k2".to_string(), "k3".to_string()])
            .await?;
        assert_eq!(
            tx.update_participant_owner_key(&party_id, "p1::1220aa", "k2")
                .await?,
            None
        );
        Commitable::commit(tx).await?;

        assert_eq!(
            host_key(&pool, &party_id, "p1::1220aa").await?.as_deref(),
            Some("k2")
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn deleting_an_owner_leaves_the_others(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id = CantonId::parse(&format!("net-a::{TEST_NS}"))?;
        tx.replace_dec_party_owners(&party_id, &["a".to_string(), "b".to_string()])
            .await?;
        tx.delete_dec_party_owner(&party_id, "b").await?;
        Commitable::commit(tx).await?;

        let owners = pool.get_dec_party_owners(&party_id).await?;
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].owner_key, "a");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_dec_party_participants(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        let participants = vec![
            DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: Some("fingerprint-1".to_string()),
                signing_key: None,
            },
            DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node2::1220bb".to_string(),
                permission: "confirmation".to_string(),
                owner_key: None,
                signing_key: None,
            },
        ];
        tx.replace_dec_party_participants(&party_id, &participants)
            .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(result.len(), 2);
        // Assert by participant_uid, not positional index: the backing query
        // has no ORDER BY, so row order is not contractual and must not be
        // relied on.
        let node1 = result.iter().find(|p| p.participant_uid == "node1::1220aa");
        let node2 = result.iter().find(|p| p.participant_uid == "node2::1220bb");
        assert!(
            matches!(node1, Some(p) if p.permission == "submission"
                && p.owner_key.as_deref() == Some("fingerprint-1")),
            "node1 row missing or has wrong permission/owner_key"
        );
        assert!(
            matches!(node2, Some(p) if p.permission == "confirmation" && p.owner_key.is_none()),
            "node2 row missing or has wrong permission/owner_key"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_replace_preserves_owner_key_when_incoming_is_null(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();

        // First write — owner_key is known.
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: Some("fingerprint-1".to_string()),
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        // Second write — same row, owner_key NULL (simulates a cache refresh
        // that hasn't yet been followed by `resolve_owner_keys_from_peers`).
        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].owner_key,
            Some("fingerprint-1".to_string()),
            "owner_key should be preserved across a refresh that brings a NULL value"
        );

        Ok(())
    }

    /// The party's `party_signing_keys` record no owner per key, so the only
    /// place the mapping from member to Daml key lives is what each member
    /// reports about itself. A refresh that brings a NULL must not throw it
    /// away, or a kick loses the record it needs to drop the right key (#428).
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_participant_signing_key_survives_a_refresh(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str)?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        // What `resolve_owner_keys_from_peers` writes once the peer answers.
        let signing_key: Fingerprint = TEST_NS.parse()?;
        tx.update_participant_signing_key(&party_id, "node1::1220aa", &signing_key)
            .await?;
        Commitable::commit(tx).await?;

        let seeded = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(
            seeded.first().and_then(|p| p.signing_key.clone()),
            Some(TEST_NS.to_string())
        );

        // A live Canton fetch never carries the fingerprint, so every refresh
        // brings a NULL for it.
        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str,
                participant_uid: "node1::1220aa".to_string(),
                permission: "confirmation".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].permission, "confirmation");
        assert_eq!(
            result[0].signing_key,
            Some(TEST_NS.to_string()),
            "signing_key should be preserved across a refresh that brings a NULL value"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_upsert_dec_party_preserves_participant_rows(pool: SqlitePool) -> Result {
        // Regression for the cascading-delete bug: INSERT OR REPLACE on the
        // parent `dec_party` row would fire ON DELETE CASCADE on
        // dec_party_participant, wiping owner_key rows before the participant
        // UPSERT could COALESCE them back.
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: Some("fingerprint-1".to_string()),
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        // Re-upsert the parent dec_party row. With ON CONFLICT DO UPDATE
        // (not INSERT OR REPLACE), this must NOT cascade-delete the
        // participant row.
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(
            result.len(),
            1,
            "participant row was wiped by cascading delete on parent upsert — \
             INSERT OR REPLACE regression"
        );
        assert_eq!(
            result[0].owner_key,
            Some("fingerprint-1".to_string()),
            "owner_key was wiped despite participant row surviving"
        );

        // Now run the full sequence: upsert dec_party + replace participants
        // with NULL owner_key. End-to-end this is what `store_parties_to_db`
        // does on every cache refresh.
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].owner_key,
            Some("fingerprint-1".to_string()),
            "owner_key not preserved through the full upsert-party + \
             replace-participants sequence"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_replace_dec_party_participants_removes_stale(pool: SqlitePool) -> Result {
        // Covers the `NOT IN` delete branch and the empty-list branch of
        // `replace_dec_party_participants` — i.e. participants that have left
        // the party must be removed from the cache.
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        let p1 = "node1::1220aa";
        let p2 = "node2::1220bb";
        tx.replace_dec_party_participants(
            &party_id,
            &[
                DecPartyParticipantRow {
                    dec_party_id: party_id_str.clone(),
                    participant_uid: p1.to_string(),
                    permission: "submission".to_string(),
                    owner_key: Some("fp-1".to_string()),
                    signing_key: None,
                },
                DecPartyParticipantRow {
                    dec_party_id: party_id_str.clone(),
                    participant_uid: p2.to_string(),
                    permission: "submission".to_string(),
                    owner_key: Some("fp-2".to_string()),
                    signing_key: None,
                },
            ],
        )
        .await?;
        Commitable::commit(tx).await?;
        assert_eq!(pool.get_dec_party_participants(&party_id).await?.len(), 2);

        // Replace with only p1 — p2 must be removed by the NOT IN branch.
        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: p1.to_string(),
                permission: "submission".to_string(),
                owner_key: Some("fp-1".to_string()),
                signing_key: None,
            }],
        )
        .await?;
        Commitable::commit(tx).await?;
        let remaining = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].participant_uid, p1);

        // Replace with empty list — p1 must be removed by the empty-list branch.
        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_participants(&party_id, &[]).await?;
        Commitable::commit(tx).await?;
        assert!(pool.get_dec_party_participants(&party_id).await?.is_empty());

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_get_dec_party_participant_owner_key(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        tx.replace_dec_party_participants(
            &party_id,
            &[
                DecPartyParticipantRow {
                    dec_party_id: party_id_str.clone(),
                    participant_uid: "node1::1220aa".to_string(),
                    permission: "submission".to_string(),
                    owner_key: Some("fingerprint-1".to_string()),
                    signing_key: None,
                },
                DecPartyParticipantRow {
                    dec_party_id: party_id_str.clone(),
                    participant_uid: "node2::1220bb".to_string(),
                    permission: "confirmation".to_string(),
                    owner_key: None,
                    signing_key: None,
                },
            ],
        )
        .await?;
        Commitable::commit(tx).await?;

        assert_eq!(
            pool.get_dec_party_participant_owner_key(&party_id, "node1::1220aa")
                .await?,
            Some("fingerprint-1".to_string())
        );
        assert_eq!(
            pool.get_dec_party_participant_owner_key(&party_id, "node2::1220bb")
                .await?,
            None
        );
        assert_eq!(
            pool.get_dec_party_participant_owner_key(&party_id, "missing::1220cc")
                .await?,
            None
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_dec_party_contracts(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();
        let contracts = vec![
            DecPartyContractRow {
                dec_party_id: party_id_str.clone(),
                contract_id: "contract-1".to_string(),
                template_id: "Governance:GovernanceRules".to_string(),
                package_id: "#gov-core".to_string(),
                package_name: "governance-core-v0-rc3".to_string(),
                package_version: "0.1.0".to_string(),
                created_at: "2026-04-28T11:07:59.073177Z".to_string(),
            },
            DecPartyContractRow {
                dec_party_id: party_id_str.clone(),
                contract_id: "contract-2".to_string(),
                template_id: "CBTC.Governance:CBTCGovernanceRules".to_string(),
                package_id: "#cbtc-governance".to_string(),
                package_name: "cbtc-governance".to_string(),
                package_version: "0.1.0".to_string(),
                created_at: "2026-04-28T11:08:00.000000Z".to_string(),
            },
        ];
        tx.replace_dec_party_contracts(&party_id, &contracts)
            .await?;
        Commitable::commit(tx).await?;

        let result = pool.get_all_dec_party_contracts("net-a").await?;
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].template_id, "Governance:GovernanceRules");

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_delete_dec_parties_cascades(pool: SqlitePool) -> Result {
        let party_id_str = format!("net-a::{TEST_NS}");
        let party_id = CantonId::parse(&party_id_str).unwrap();

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        tx.replace_dec_party_owners(&party_id, &["owner-1".to_string()])
            .await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id_str.clone(),
                participant_uid: "node1".to_string(),
                permission: "submission".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        tx.replace_dec_party_contracts(
            &party_id,
            &[DecPartyContractRow {
                dec_party_id: party_id_str.clone(),
                contract_id: "c1".to_string(),
                template_id: "t1".to_string(),
                package_id: "p1".to_string(),
                package_name: String::new(),
                package_version: String::new(),
                created_at: String::new(),
            }],
        )
        .await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_dec_party_owners(&party_id).await?.len(), 1);
        assert_eq!(pool.get_dec_party_participants(&party_id).await?.len(), 1);
        assert_eq!(pool.get_all_dec_party_contracts("net-a").await?.len(), 1);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_dec_parties_by_prefix("net-a").await?;
        Commitable::commit(tx).await?;

        assert!(pool.get_dec_parties_by_prefix("net-a").await?.is_empty());
        assert!(pool.get_dec_party_owners(&party_id).await?.is_empty());
        assert!(pool.get_dec_party_participants(&party_id).await?.is_empty());
        // Count the child rows directly: the bulk getter joins `dec_party`,
        // so it would read empty even if the contract rows stayed behind.
        let (contracts,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM dec_party_contract WHERE dec_party_id = ?")
                .bind(&party_id_str)
                .fetch_one(&pool)
                .await?;
        assert_eq!(contracts, 0);

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_delete_all_dec_parties(pool: SqlitePool) -> Result {
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        tx.upsert_dec_party(&test_dec_party("net-b")).await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_dec_parties_by_prefix("").await?.len(), 2);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_dec_parties_by_prefix("").await?;
        Commitable::commit(tx).await?;

        assert!(pool.get_dec_parties_by_prefix("").await?.is_empty());

        Ok(())
    }

    // ====================================================================
    // Governance Audit
    // ====================================================================

    async fn insert_audit_entry(
        pool: &SqlitePool,
        party_id: &str,
        event_type: &str,
        status: &str,
        created_at: i64,
    ) -> Result {
        sqlx::query(
            r"
            INSERT INTO governance_audit (
                timestamp, event_type, party_id, member_party_id,
                governance_type, action_summary, details, status,
                error_message, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(created_at)
        .bind(event_type)
        .bind(party_id)
        .bind("member::1220aa")
        .bind("core_self")
        .bind("governance_add_member")
        .bind(r#"{"type":"governance_add_member"}"#)
        .bind(status)
        .bind(None::<String>)
        .bind(created_at)
        .execute(pool)
        .await?;

        Ok(())
    }

    fn test_party_id(prefix: &str) -> CantonId {
        CantonId::parse(&format!("{prefix}::{TEST_NS}")).unwrap()
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_governance_audit_insert_and_query(pool: SqlitePool) -> Result {
        let party_id = test_party_id("party-a");
        let party_id_str = party_id.to_string();

        // Empty initially
        let entries = pool.get_governance_audit(&party_id, 50, 0).await?;
        assert!(entries.is_empty());

        // Insert entries
        insert_audit_entry(&pool, &party_id_str, "propose", "success", 1000).await?;
        insert_audit_entry(&pool, &party_id_str, "confirm", "success", 2000).await?;
        insert_audit_entry(&pool, &party_id_str, "execute", "failed", 3000).await?;

        // Query all
        let entries = pool.get_governance_audit(&party_id, 50, 0).await?;
        assert_eq!(entries.len(), 3);
        // Newest first
        assert_eq!(entries[0].event_type, "execute");
        assert_eq!(entries[1].event_type, "confirm");
        assert_eq!(entries[2].event_type, "propose");

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_governance_audit_pagination(pool: SqlitePool) -> Result {
        let party_id = test_party_id("party-a");
        let party_id_str = party_id.to_string();

        for i in 0..5 {
            insert_audit_entry(&pool, &party_id_str, "confirm", "success", 1000 + i).await?;
        }

        // Limit
        let entries = pool.get_governance_audit(&party_id, 2, 0).await?;
        assert_eq!(entries.len(), 2);

        // Offset
        let entries = pool.get_governance_audit(&party_id, 2, 3).await?;
        assert_eq!(entries.len(), 2);

        // Beyond end
        let entries = pool.get_governance_audit(&party_id, 50, 5).await?;
        assert!(entries.is_empty());

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_recent_governance_audit_spans_parties_newest_first(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a").to_string();
        let party_b = test_party_id("party-b").to_string();
        let party_c = test_party_id("party-c").to_string();

        assert!(pool.get_recent_governance_audit(50, 0).await?.is_empty());

        // Inserted out of time order, so the result order comes from the query.
        insert_audit_entry(&pool, &party_b, "confirm", "success", 2000).await?;
        insert_audit_entry(&pool, &party_a, "propose", "success", 1000).await?;
        insert_audit_entry(&pool, &party_c, "execute", "failed", 3000).await?;
        insert_audit_entry(&pool, &party_a, "execute", "success", 4000).await?;

        let entries = pool.get_recent_governance_audit(50, 0).await?;
        let seen: Vec<(&str, &str, i64)> = entries
            .iter()
            .map(|e| (e.party_id.as_str(), e.event_type.as_str(), e.created_at))
            .collect();
        assert_eq!(
            seen,
            vec![
                (party_a.as_str(), "execute", 4000),
                (party_c.as_str(), "execute", 3000),
                (party_b.as_str(), "confirm", 2000),
                (party_a.as_str(), "propose", 1000),
            ]
        );

        Ok(())
    }

    /// Rows logged in the same second must still come back in a fixed order,
    /// or a page boundary could repeat one row and skip another.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_recent_governance_audit_breaks_ties_by_insertion(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a").to_string();
        let party_b = test_party_id("party-b").to_string();

        insert_audit_entry(&pool, &party_a, "propose", "success", 1000).await?;
        insert_audit_entry(&pool, &party_b, "confirm", "success", 1000).await?;
        insert_audit_entry(&pool, &party_a, "execute", "success", 1000).await?;

        let entries = pool.get_recent_governance_audit(50, 0).await?;
        let events: Vec<&str> = entries.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(events, vec!["execute", "confirm", "propose"]);
        assert!(entries.windows(2).all(|w| w[0].id > w[1].id));

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_recent_governance_audit_pagination(pool: SqlitePool) -> Result {
        for i in 0..5 {
            let party = test_party_id(&format!("party-{i}")).to_string();
            insert_audit_entry(&pool, &party, "confirm", "success", 1000 + i).await?;
        }

        let first = pool.get_recent_governance_audit(2, 0).await?;
        let created: Vec<i64> = first.iter().map(|e| e.created_at).collect();
        assert_eq!(created, vec![1004, 1003]);

        let middle = pool.get_recent_governance_audit(2, 2).await?;
        let created: Vec<i64> = middle.iter().map(|e| e.created_at).collect();
        assert_eq!(created, vec![1002, 1001]);

        let last = pool.get_recent_governance_audit(2, 4).await?;
        let created: Vec<i64> = last.iter().map(|e| e.created_at).collect();
        assert_eq!(created, vec![1000]);

        assert!(pool.get_recent_governance_audit(2, 5).await?.is_empty());

        Ok(())
    }

    /// The cross-party read runs on every feed poll, so it must walk the
    /// `created_at` index rather than sort the whole table.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_recent_governance_audit_reads_the_created_index(pool: SqlitePool) -> Result {
        let rows = sqlx::query_as::<_, (i64, i64, i64, String)>(&format!(
            "EXPLAIN QUERY PLAN {RECENT_GOVERNANCE_AUDIT_SQL}"
        ))
        .bind(50_i64)
        .bind(0_i64)
        .fetch_all(&pool)
        .await?;
        let plan: Vec<String> = rows.into_iter().map(|(_, _, _, detail)| detail).collect();
        let plan = plan.join("\n");

        assert!(plan.contains("idx_governance_audit_created"), "{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");

        Ok(())
    }

    // ====================================================================
    // Chain audit cache
    // ====================================================================

    /// One cached chain-audit row. `contract_id` is part of the primary key, so
    /// it is what lets several rows share an offset — the case the paging query
    /// has to keep together.
    async fn insert_chain_audit_row(
        pool: &SqlitePool,
        party_id: &str,
        offset: i64,
        contract_id: &str,
    ) -> Result {
        sqlx::query(
            r"
            INSERT INTO chain_audit_cache (
                party_id, offset, timestamp, event_type, contract_id,
                template_id, package_id, governance_type, action_summary,
                choice, acting_parties, update_id, details
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
        )
        .bind(party_id)
        .bind(offset)
        .bind(offset)
        .bind("propose")
        .bind(contract_id)
        .bind("Governance:Action")
        .bind("pkg-1")
        .bind("core_domain")
        .bind("propose_add_member")
        .bind(None::<String>)
        .bind("[]")
        .bind(format!("update-{offset}"))
        .bind("null")
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Party A holds a trail whose middle offset carries three entries, plus a
    /// second party's row at an interleaving offset to prove the party filter.
    async fn seed_chain_audit_trail(pool: &SqlitePool, party_a: &str, party_b: &str) -> Result {
        for (offset, contract_id) in [
            (30, "c-30"),
            (20, "c-20-a"),
            (20, "c-20-b"),
            (20, "c-20-c"),
            (10, "c-10"),
        ] {
            insert_chain_audit_row(pool, party_a, offset, contract_id).await?;
        }
        insert_chain_audit_row(pool, party_b, 25, "other-25").await?;

        Ok(())
    }

    fn cached_offsets(rows: &[crate::db::rows::ChainAuditCacheRow]) -> Vec<i64> {
        rows.iter().map(|r| r.offset).collect()
    }

    /// The page is cut on whole offsets, not on rows: `limit = 2` reaches
    /// offset 20 and then keeps all three of its entries. Cutting at two rows
    /// would strand the rest of offset 20 — the next page asks for
    /// `offset < 20` and would never return them.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_chain_audit_cache_keeps_offset_groups_whole(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a");
        let party_b = test_party_id("party-b");
        seed_chain_audit_trail(&pool, &party_a.to_string(), &party_b.to_string()).await?;

        let rows = pool.get_chain_audit_cache(&party_a, 2, None).await?;
        assert_eq!(cached_offsets(&rows), vec![30, 20, 20, 20]);

        Ok(())
    }

    /// The cursor is exclusive, so paging from offset 20 returns what is
    /// strictly older and never repeats that offset's group.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_chain_audit_cache_pages_before_a_cursor(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a");
        let party_b = test_party_id("party-b");
        seed_chain_audit_trail(&pool, &party_a.to_string(), &party_b.to_string()).await?;

        let rows = pool.get_chain_audit_cache(&party_a, 2, Some(20)).await?;
        assert_eq!(cached_offsets(&rows), vec![10]);

        // Past the oldest cached offset there is nothing left to hand back —
        // the handler treats this empty result as a miss and reads Canton.
        let rows = pool.get_chain_audit_cache(&party_a, 2, Some(10)).await?;
        assert!(rows.is_empty());

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_chain_audit_cache_returns_all_rows_for_an_oversized_limit(
        pool: SqlitePool,
    ) -> Result {
        let party_a = test_party_id("party-a");
        let party_b = test_party_id("party-b");
        seed_chain_audit_trail(&pool, &party_a.to_string(), &party_b.to_string()).await?;

        let rows = pool.get_chain_audit_cache(&party_a, 500, None).await?;
        assert_eq!(cached_offsets(&rows), vec![30, 20, 20, 20, 10]);

        Ok(())
    }

    /// A single offset bigger than the page still comes back whole, since the
    /// cursor cannot address part of an offset group.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_chain_audit_cache_keeps_an_oversized_group_intact(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a");
        let party_a_str = party_a.to_string();
        for contract_id in ["c-a", "c-b", "c-c"] {
            insert_chain_audit_row(&pool, &party_a_str, 20, contract_id).await?;
        }

        let rows = pool.get_chain_audit_cache(&party_a, 1, None).await?;
        assert_eq!(cached_offsets(&rows), vec![20, 20, 20]);

        Ok(())
    }

    /// Another party's rows never leak into a page, even at an offset that
    /// interleaves with the queried party's trail.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_chain_audit_cache_filters_by_party(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a");
        let party_b = test_party_id("party-b");
        seed_chain_audit_trail(&pool, &party_a.to_string(), &party_b.to_string()).await?;

        let rows = pool.get_chain_audit_cache(&party_b, 50, None).await?;
        assert_eq!(cached_offsets(&rows), vec![25]);

        let rows = pool.get_chain_audit_cache(&party_a, 50, None).await?;
        assert!(rows.iter().all(|r| r.offset != 25));

        Ok(())
    }

    // ====================================================================
    // Pending invitations
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_pending_invitations_roundtrip(pool: SqlitePool) -> Result {
        assert!(pool.get_all_pending_invitations().await?.is_empty());

        let inv_a = PendingInvitation {
            id: "onboarding-aaaaaaaaaaaaaaaa".to_string(),
            invitation_type: InvitationType::Onboarding,
            coordinator_pubkey: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            coordinator_name: None,
            received_at: 1000,
            prefix: Some("my-party".to_string()),
            participants: vec![
                CantonId::parse(&format!("node1::{TEST_NS}")).unwrap(),
                CantonId::parse(&format!("node2::{TEST_NS}")).unwrap(),
            ],
            dar_filenames: Vec::new(),
            dar_hashes: Vec::new(),
            kicked_participant: None,
            kicked_owner_key: None,
            rotated_key: None,
            new_participant: None,
            new_threshold: None,
            previous_threshold: None,
            confirmation_threshold: None,
            dec_party_id: None,
            package_names: Vec::new(),
            contract_intents: Vec::new(),
            workflow_instance: Some("my-party-creation".to_string()),
        };
        let inv_b = PendingInvitation {
            id: "kick-bbbbbbbbbbbbbbbb".to_string(),
            invitation_type: InvitationType::Kick,
            coordinator_pubkey: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            coordinator_name: None,
            received_at: 2000,
            prefix: None,
            participants: Vec::new(),
            dar_filenames: Vec::new(),
            dar_hashes: Vec::new(),
            kicked_participant: Some(CantonId::parse(&format!("kicked::{TEST_NS}")).unwrap()),
            kicked_owner_key: Some("1220kicked".to_string()),
            rotated_key: None,
            new_participant: None,
            new_threshold: Some(2),
            previous_threshold: Some(3),
            confirmation_threshold: Some(1),
            dec_party_id: Some(CantonId::parse(&format!("dec::{TEST_NS}")).unwrap()),
            package_names: Vec::new(),
            contract_intents: Vec::new(),
            workflow_instance: None,
        };

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_pending_invitation(&inv_a).await?;
        tx.upsert_pending_invitation(&inv_b).await?;
        Commitable::commit(tx).await?;

        let inv_c = PendingInvitation {
            id: "dars-cccccccccccccccc".to_string(),
            invitation_type: InvitationType::Dars,
            coordinator_pubkey: "cccccccccccccccccccccccccccccccc".to_string(),
            coordinator_name: None,
            received_at: 3000,
            prefix: None,
            participants: Vec::new(),
            dar_filenames: vec!["app.dar".to_string(), "lib.dar".to_string()],
            dar_hashes: Vec::new(),
            kicked_participant: None,
            kicked_owner_key: None,
            rotated_key: None,
            new_participant: None,
            new_threshold: None,
            previous_threshold: None,
            confirmation_threshold: None,
            dec_party_id: None,
            package_names: Vec::new(),
            contract_intents: Vec::new(),
            workflow_instance: None,
        };
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_pending_invitation(&inv_c).await?;
        Commitable::commit(tx).await?;

        let loaded = pool.get_all_pending_invitations().await?;
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].id, inv_a.id);
        assert_eq!(loaded[0].prefix.as_deref(), Some("my-party"));
        assert_eq!(loaded[0].participants.len(), 2);
        assert_eq!(loaded[0].confirmation_threshold, None);
        assert_eq!(loaded[1].invitation_type, InvitationType::Kick);
        assert_eq!(loaded[1].confirmation_threshold, Some(1));
        assert_eq!(loaded[1].kicked_owner_key.as_deref(), Some("1220kicked"));
        assert!(loaded[1].prefix.is_none());
        assert!(loaded[1].participants.is_empty());
        assert_eq!(loaded[2].invitation_type, InvitationType::Dars);
        assert_eq!(loaded[2].dar_filenames, vec!["app.dar", "lib.dar"]);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_pending_invitation(&inv_a.id).await?;
        Commitable::commit(tx).await?;
        assert_eq!(pool.get_all_pending_invitations().await?.len(), 2);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_pending_invitations_by_coordinator(&inv_b.coordinator_pubkey)
            .await?;
        Commitable::commit(tx).await?;
        assert_eq!(pool.get_all_pending_invitations().await?.len(), 1);

        let mut tx = pool.begin_transaction().await?;
        tx.delete_pending_invitations_by_coordinator(&inv_c.coordinator_pubkey)
            .await?;
        Commitable::commit(tx).await?;
        assert!(pool.get_all_pending_invitations().await?.is_empty());

        Ok(())
    }

    /// A minimal onboarding invitation from `coordinator`.
    fn test_invitation(id: &str, coordinator: &str, received_at: i64) -> PendingInvitation {
        PendingInvitation {
            id: id.to_string(),
            invitation_type: InvitationType::Onboarding,
            coordinator_pubkey: coordinator.to_string(),
            coordinator_name: None,
            received_at,
            prefix: Some(format!("party-{id}")),
            participants: Vec::new(),
            dar_filenames: Vec::new(),
            dar_hashes: Vec::new(),
            kicked_participant: None,
            kicked_owner_key: None,
            rotated_key: None,
            new_participant: None,
            new_threshold: None,
            previous_threshold: None,
            confirmation_threshold: None,
            dec_party_id: None,
            package_names: Vec::new(),
            contract_intents: Vec::new(),
            workflow_instance: Some(format!("run-{id}")),
        }
    }

    async fn save_invitations(pool: &SqlitePool, invitations: &[PendingInvitation]) -> Result {
        let mut tx = pool.begin_transaction().await?;
        for invitation in invitations {
            tx.upsert_pending_invitation(invitation).await?;
        }
        Commitable::commit(tx).await?;
        Ok(())
    }

    async fn mark_handled(
        pool: &SqlitePool,
        id: &str,
        outcome: InvitationOutcome,
        handled_at: i64,
    ) -> Result<bool> {
        let mut tx = pool.begin_transaction().await?;
        let marked = tx.mark_invitation_handled(id, outcome, handled_at).await?;
        Commitable::commit(tx).await?;
        Ok(marked)
    }

    fn ids<'a>(invitations: impl IntoIterator<Item = &'a PendingInvitation>) -> Vec<&'a str> {
        invitations.into_iter().map(|i| i.id.as_str()).collect()
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_handled_invitation_leaves_the_pending_list_as_history(
        pool: SqlitePool,
    ) -> Result {
        let accepted = test_invitation("a", "coord-1", 1000);
        let pending = test_invitation("b", "coord-1", 2000);
        save_invitations(&pool, &[accepted.clone(), pending.clone()]).await?;

        assert!(mark_handled(&pool, "a", InvitationOutcome::Accepted, 5000).await?);

        let still_pending = pool.get_all_pending_invitations().await?;
        assert_eq!(ids(&still_pending), vec!["b"]);
        let handled = pool.get_handled_invitations(50).await?;
        assert_eq!(handled.len(), 1);
        assert_eq!(handled[0].outcome, InvitationOutcome::Accepted);
        assert_eq!(handled[0].handled_at, 5000);
        assert_eq!(handled[0].invitation.id, "a");
        assert_eq!(handled[0].invitation.prefix, accepted.prefix);
        assert_eq!(handled[0].invitation.received_at, 1000);
        assert_eq!(
            handled[0].invitation.workflow_instance,
            accepted.workflow_instance
        );

        Ok(())
    }

    /// Accept and decline consume the pending row. A second attempt must
    /// change nothing, as it did when the row was deleted.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_handled_invitation_cannot_be_handled_again(pool: SqlitePool) -> Result {
        save_invitations(&pool, &[test_invitation("a", "coord-1", 1000)]).await?;

        assert!(mark_handled(&pool, "a", InvitationOutcome::Declined, 5000).await?);
        assert!(!mark_handled(&pool, "a", InvitationOutcome::Accepted, 6000).await?);
        assert!(!mark_handled(&pool, "a", InvitationOutcome::Declined, 7000).await?);
        assert!(!mark_handled(&pool, "missing", InvitationOutcome::Accepted, 8000).await?);

        let handled = pool.get_handled_invitations(50).await?;
        assert_eq!(handled.len(), 1);
        assert_eq!(handled[0].outcome, InvitationOutcome::Declined);
        assert_eq!(handled[0].handled_at, 5000);
        assert!(pool.get_all_pending_invitations().await?.is_empty());

        Ok(())
    }

    /// A coordinator that sends the same invitation again (same run, so same
    /// id) after a decline gets a fresh pending card, as before history.
    /// The fallback for a card that was never persisted: the answered
    /// invitation is written in full, replacing any older row with its id.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_insert_handled_invitation_writes_the_answer(pool: SqlitePool) -> Result {
        save_invitations(&pool, &[test_invitation("old", "coord-1", 1000)]).await?;
        mark_handled(&pool, "old", InvitationOutcome::Declined, 2000).await?;

        let mut tx = pool.begin_transaction().await?;
        tx.insert_handled_invitation(
            &test_invitation("new", "coord-1", 3000),
            InvitationOutcome::Accepted,
            3500,
        )
        .await?;
        tx.insert_handled_invitation(
            &test_invitation("old", "coord-1", 4000),
            InvitationOutcome::Accepted,
            4500,
        )
        .await?;
        Commitable::commit(tx).await?;

        let handled = pool.get_handled_invitations(50).await?;
        let summary: Vec<(&str, InvitationOutcome, i64, i64)> = handled
            .iter()
            .map(|h| {
                (
                    h.invitation.id.as_str(),
                    h.outcome,
                    h.invitation.received_at,
                    h.handled_at,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("old", InvitationOutcome::Accepted, 4000, 4500),
                ("new", InvitationOutcome::Accepted, 3000, 3500),
            ]
        );
        assert_eq!(handled[1].invitation.prefix.as_deref(), Some("party-new"));
        assert!(pool.get_all_pending_invitations().await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_reinvite_after_decline_is_pending_again(pool: SqlitePool) -> Result {
        save_invitations(&pool, &[test_invitation("a", "coord-1", 1000)]).await?;
        mark_handled(&pool, "a", InvitationOutcome::Declined, 5000).await?;

        save_invitations(&pool, &[test_invitation("a", "coord-1", 9000)]).await?;

        let pending = pool.get_all_pending_invitations().await?;
        assert_eq!(ids(&pending), vec!["a"]);
        assert_eq!(pending[0].received_at, 9000);
        assert!(pool.get_handled_invitations(50).await?.is_empty());
        // And it can be answered again.
        assert!(mark_handled(&pool, "a", InvitationOutcome::Accepted, 9500).await?);

        Ok(())
    }

    /// Cancel and cap eviction delete pending invitations only: a coordinator
    /// cancelling its run must not erase what this operator already decided.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_pending_deletes_keep_handled_history(pool: SqlitePool) -> Result {
        save_invitations(
            &pool,
            &[
                test_invitation("a", "coord-1", 1000),
                test_invitation("b", "coord-1", 2000),
            ],
        )
        .await?;
        mark_handled(&pool, "a", InvitationOutcome::Declined, 5000).await?;

        let mut tx = pool.begin_transaction().await?;
        tx.delete_pending_invitation("a").await?;
        tx.delete_pending_invitations_by_coordinator("coord-1")
            .await?;
        Commitable::commit(tx).await?;

        assert!(pool.get_all_pending_invitations().await?.is_empty());
        let handled = pool.get_handled_invitations(50).await?;
        assert_eq!(ids(handled.iter().map(|h| &h.invitation)), vec!["a"]);

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_handled_invitations_list_newest_first_up_to_the_limit(
        pool: SqlitePool,
    ) -> Result {
        let invitations: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|id| test_invitation(id, "coord-1", 1000))
            .collect();
        save_invitations(&pool, &invitations).await?;
        mark_handled(&pool, "b", InvitationOutcome::Accepted, 5001).await?;
        mark_handled(&pool, "a", InvitationOutcome::Declined, 5003).await?;
        mark_handled(&pool, "c", InvitationOutcome::Accepted, 5002).await?;

        let handled = pool.get_handled_invitations(2).await?;

        assert_eq!(ids(handled.iter().map(|h| &h.invitation)), vec!["a", "c"]);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_prune_keeps_the_newest_handled_and_every_pending(pool: SqlitePool) -> Result {
        let invitations: Vec<_> = (0..6)
            .map(|i| test_invitation(&format!("inv-{i}"), "coord-1", 1000))
            .collect();
        save_invitations(&pool, &invitations).await?;
        for i in 0..5 {
            mark_handled(
                &pool,
                &format!("inv-{i}"),
                InvitationOutcome::Declined,
                5000 + i,
            )
            .await?;
        }

        let mut tx = pool.begin_transaction().await?;
        let pruned = tx.prune_handled_invitations(3).await?;
        Commitable::commit(tx).await?;

        assert_eq!(pruned, 2);
        let handled = pool.get_handled_invitations(50).await?;
        assert_eq!(
            ids(handled.iter().map(|h| &h.invitation)),
            vec!["inv-4", "inv-3", "inv-2"]
        );
        assert_eq!(
            ids(&pool.get_all_pending_invitations().await?),
            vec!["inv-5"]
        );
        Ok(())
    }

    async fn history_floor(pool: &SqlitePool) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT complete_after FROM invitation_history_floor")
                .fetch_one(pool)
                .await?,
        )
    }

    async fn set_history_floor(pool: &SqlitePool, value: i64) -> Result {
        sqlx::query("UPDATE invitation_history_floor SET complete_after = ?")
            .bind(value)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// A prune records the newest answer that it deletes.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_prune_records_the_newest_lost_answer(pool: SqlitePool) -> Result {
        set_history_floor(&pool, 0).await?;
        let invitations: Vec<_> = (0..4)
            .map(|i| test_invitation(&format!("inv-{i}"), "coord-1", 1000))
            .collect();
        save_invitations(&pool, &invitations).await?;
        for (i, handled_at) in [(0, 5003), (1, 5001), (2, 5002)] {
            mark_handled(
                &pool,
                &format!("inv-{i}"),
                InvitationOutcome::Declined,
                handled_at,
            )
            .await?;
        }

        let mut tx = pool.begin_transaction().await?;
        assert_eq!(tx.prune_handled_invitations(3).await?, 0);
        assert_eq!(tx.prune_handled_invitations(1).await?, 2);
        Commitable::commit(tx).await?;

        assert_eq!(history_floor(&pool).await?, 5002);
        Ok(())
    }

    /// A write that replaces an answered invitation loses the answer, so the
    /// floor moves to the answer's time. A write over a pending one does not.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_replacing_an_answer_moves_the_history_floor(pool: SqlitePool) -> Result {
        set_history_floor(&pool, 0).await?;
        let invitation = test_invitation("inv-1", "coord-1", 1000);
        save_invitations(&pool, std::slice::from_ref(&invitation)).await?;
        save_invitations(&pool, std::slice::from_ref(&invitation)).await?;
        assert_eq!(history_floor(&pool).await?, 0);

        mark_handled(&pool, "inv-1", InvitationOutcome::Declined, 5000).await?;
        save_invitations(&pool, &[invitation]).await?;

        assert_eq!(history_floor(&pool).await?, 5000);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_contracts_pending_invitation_roundtrip(pool: SqlitePool) -> Result {
        // A Contracts invite carries dec party + member set + package names so
        // the peer card is as rich as the coordinator's. Confirm all three
        // round-trip through the DB (validates migration 000011).
        let inv = PendingInvitation {
            id: "contracts-dddddddddddddddd".to_string(),
            invitation_type: InvitationType::Contracts,
            coordinator_pubkey: "dddddddddddddddddddddddddddddddd".to_string(),
            coordinator_name: None,
            received_at: 4000,
            prefix: None,
            participants: vec![
                CantonId::parse(&format!("node1::{TEST_NS}")).unwrap(),
                CantonId::parse(&format!("node2::{TEST_NS}")).unwrap(),
            ],
            dar_filenames: Vec::new(),
            dar_hashes: Vec::new(),
            kicked_participant: None,
            kicked_owner_key: None,
            rotated_key: None,
            new_participant: None,
            new_threshold: None,
            previous_threshold: None,
            confirmation_threshold: None,
            dec_party_id: Some(CantonId::parse(&format!("dec::{TEST_NS}")).unwrap()),
            package_names: vec!["Governance Core".to_string(), "Token Custody".to_string()],
            contract_intents: vec![common::api::ContractDeploymentIntent {
                package_id: "ab".repeat(32),
                module_name: "Governance".to_string(),
                entity_name: "Settings".to_string(),
                argument_hash: "cd".repeat(32),
            }],
            workflow_instance: Some("dec-contracts-4000".to_string()),
        };

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_pending_invitation(&inv).await?;
        Commitable::commit(tx).await?;

        let loaded = pool.get_all_pending_invitations().await?;
        assert_eq!(loaded.len(), 1);
        let got = &loaded[0];
        assert_eq!(got.invitation_type, InvitationType::Contracts);
        assert_eq!(got.participants.len(), 2);
        assert_eq!(
            got.dec_party_id.as_ref().map(CantonId::to_string),
            Some(format!("dec::{TEST_NS}"))
        );
        assert_eq!(got.package_names, vec!["Governance Core", "Token Custody"]);
        assert_eq!(got.contract_intents, inv.contract_intents);
        assert_eq!(got.workflow_instance.as_deref(), Some("dec-contracts-4000"));

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_governance_audit_filters_by_party(pool: SqlitePool) -> Result {
        let party_a = test_party_id("party-a");
        let party_b = test_party_id("party-b");

        insert_audit_entry(&pool, &party_a.to_string(), "propose", "success", 1000).await?;
        insert_audit_entry(&pool, &party_b.to_string(), "confirm", "success", 2000).await?;

        let entries = pool.get_governance_audit(&party_a, 50, 0).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "propose");

        let entries = pool.get_governance_audit(&party_b, 50, 0).await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event_type, "confirm");

        Ok(())
    }

    // ====================================================================
    // Workflow runs + artefacts
    // ====================================================================

    fn test_run(instance: &str, kind: &str, role: &str) -> WorkflowRun {
        WorkflowRun {
            instance_name: instance.to_string(),
            kind: kind.parse().unwrap(),
            role: role.parse().unwrap(),
            status: WorkflowProgress::InProgress,
            current_step: "WaitingForPeers".to_string(),
            step_index: 0,
            step_total: 7,
            config_json: r#"{"foo":"bar"}"#.to_string(),
            coordinator_pubkey: Some("aaaa".to_string()),
            coordinator_instance: None,
            coordinator_name: None,
            expected_peers: vec![
                CantonId::parse(&format!("a::{TEST_NS}")).unwrap(),
                CantonId::parse(&format!("b::{TEST_NS}")).unwrap(),
            ],
            completed_peers: Vec::new(),
            connected_peers: Vec::new(),
            acs_progress: None,
            invitation_recipients: Vec::new(),
            dec_party_id: None,
            prefix: None,
            participants: Vec::new(),
            previous_threshold: None,
            new_threshold: None,
            kicked_participant: None,
            kicked_owner_key: None,
            added_participant: None,
            package_names: Vec::new(),
            dar_filenames: Vec::new(),
            error: None,
            dismissed: false,
            created_at: 1000,
            updated_at: 1000,
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn tenant_import_window_blocks_workflow_start_and_purge(pool: SqlitePool) -> Result {
        let party = qid("former", 9)?;
        pool.record_former_dec_party(&party, 1000).await?;
        let mut idle = test_run("waiting", "AddParty", "Coordinator");
        idle.status = WorkflowProgress::Idle;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&idle).await?;
        tx.commit().await?;
        sqlx::query("INSERT INTO tenant_import_window VALUES ('participant', 'import', 'party')")
            .execute(&pool)
            .await?;

        assert!(!pool.claim_former_party_purge(&party).await?);
        let mut tx = pool.begin_transaction().await?;
        let error = tx
            .upsert_workflow_run(&test_run("new", "AddParty", "Coordinator"))
            .await
            .expect_err("an import prevents a new workflow");
        assert!(
            error
                .to_string()
                .contains(super::WORKFLOW_BLOCKED_BY_IMPORT)
        );
        let error = tx
            .set_workflow_run_status("waiting", WorkflowProgress::InProgress, None, 2000)
            .await
            .expect_err("an import prevents a resumed workflow");
        assert!(
            error
                .to_string()
                .contains(super::WORKFLOW_BLOCKED_BY_IMPORT)
        );
        tx.commit().await?;
        assert!(pool.get_workflow_run("new").await?.is_none());
        assert_eq!(
            pool.get_workflow_run("waiting").await?.unwrap().status,
            WorkflowProgress::Idle
        );

        sqlx::query("DELETE FROM tenant_import_window")
            .execute(&pool)
            .await?;
        let mut tx = pool.begin_transaction().await?;
        tx.set_workflow_run_status("waiting", WorkflowProgress::InProgress, None, 2001)
            .await?;
        tx.commit().await?;
        assert_eq!(
            pool.get_workflow_run("waiting").await?.unwrap().status,
            WorkflowProgress::InProgress
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_workflow_run_coordinator_instance_roundtrip(pool: SqlitePool) -> Result {
        // Migration 000014: a peer row's `coordinator_instance` (the
        // coordinator run it belongs to) must survive a persist/load
        // round-trip — instance-scoped CancelInvite/RetryWorkflow and
        // peer-resume routing key off it.
        let mut run = test_run("peer-onboarding-abc-1", "Onboarding", "Peer");
        run.coordinator_instance = Some("test32-creation".to_string());

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&run).await?;
        Commitable::commit(tx).await?;

        let loaded = pool.get_workflow_run(&run.instance_name).await?.unwrap();
        assert_eq!(
            loaded.coordinator_instance.as_deref(),
            Some("test32-creation")
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_workflow_runs_lifecycle(pool: SqlitePool) -> Result {
        let run = test_run("party-a-creation", "Onboarding", "Coordinator");
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&run).await?;
        Commitable::commit(tx).await?;

        let active = pool
            .get_active_workflow_run(WorkflowKind::Onboarding, WorkflowRole::Coordinator)
            .await?;
        assert!(active.is_some());

        // Advance step
        let mut tx = pool.begin_transaction().await?;
        let completed = vec![CantonId::parse(&format!("a::{TEST_NS}")).unwrap()];
        tx.update_workflow_run_step(&run.instance_name, "SignDns", 3, &completed, 2000)
            .await?;
        Commitable::commit(tx).await?;

        let loaded = pool.get_workflow_run(&run.instance_name).await?.unwrap();
        assert_eq!(loaded.current_step, "SignDns");
        assert_eq!(loaded.step_index, 3);
        assert_eq!(loaded.completed_peers, completed);

        // Onboarding resolves its party ID during the workflow. Persisting it
        // on the run must survive the terminal cleanup below so exact topology
        // discovery can still include the newly-created party.
        let dec_party_id = CantonId::parse(&format!("party-a::{TEST_NS}")).unwrap();
        pool.write_run_party_id(&run.instance_name, &dec_party_id)
            .await?;

        // Seed an artefact so we can verify the terminal-state cleanup wipes it.
        let mut tx = pool.begin_transaction().await?;
        tx.write_workflow_artifact(&run.instance_name, "dns_proto", None, b"some-bytes")
            .await?;
        Commitable::commit(tx).await?;

        // Mark completed → workflow_artifacts for this instance should drop.
        let mut tx = pool.begin_transaction().await?;
        tx.set_workflow_run_status(&run.instance_name, WorkflowProgress::Completed, None, 3000)
            .await?;
        Commitable::commit(tx).await?;

        let leftover = pool
            .read_workflow_artifact(&run.instance_name, "dns_proto", None)
            .await?;
        assert!(
            leftover.is_none(),
            "workflow_artifacts should be cleaned up on terminal status"
        );

        // Visible feed: still here because not dismissed.
        let visible = pool.get_visible_workflow_runs().await?;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].status, WorkflowProgress::Completed);
        assert_eq!(visible[0].dec_party_id.as_ref(), Some(&dec_party_id));

        // Dismiss → vanishes from feed.
        let mut tx = pool.begin_transaction().await?;
        tx.dismiss_workflow_run(&run.instance_name).await?;
        Commitable::commit(tx).await?;

        let visible = pool.get_visible_workflow_runs().await?;
        assert!(visible.is_empty());

        // A Failed run KEEPS its artefacts for post-mortem (unlike the
        // Completed path above); only `dismiss` releases them.
        let failed = test_run("party-b-failed", "Onboarding", "Coordinator");
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&failed).await?;
        tx.write_workflow_artifact(&failed.instance_name, "dns_proto", None, b"keep-me")
            .await?;
        Commitable::commit(tx).await?;

        let mut tx = pool.begin_transaction().await?;
        tx.set_workflow_run_status(
            &failed.instance_name,
            WorkflowProgress::Failed,
            Some("boom"),
            4000,
        )
        .await?;
        Commitable::commit(tx).await?;

        let kept = pool
            .read_workflow_artifact(&failed.instance_name, "dns_proto", None)
            .await?;
        assert!(
            kept.is_some(),
            "Failed runs must keep artefacts for post-mortem"
        );

        // Dismissing the Failed run finally releases the artefacts.
        let mut tx = pool.begin_transaction().await?;
        tx.dismiss_workflow_run(&failed.instance_name).await?;
        Commitable::commit(tx).await?;
        let after_dismiss = pool
            .read_workflow_artifact(&failed.instance_name, "dns_proto", None)
            .await?;
        assert!(
            after_dismiss.is_none(),
            "dismiss must drop a Failed run's artefacts"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_workflow_runs_concurrent_inprogress_same_kind(pool: SqlitePool) -> Result {
        // Migration 000013 dropped the partial unique index that previously
        // forbade two InProgress runs of the same (kind, role). The DB now
        // accepts them; runtime concurrency is governed by the in-memory
        // `WorkflowRegistry`, each run addressed by its own `instance_name`.
        let a = test_run("alpha", "Onboarding", "Coordinator");
        let b = test_run("beta", "Onboarding", "Coordinator");

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&a).await?;
        Commitable::commit(tx).await?;

        // A second InProgress run of the same (kind, role) must now succeed.
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&b).await?;
        Commitable::commit(tx).await?;

        let visible = pool.get_visible_workflow_runs().await?;
        let inprogress = visible
            .iter()
            .filter(|r| {
                r.kind == WorkflowKind::Onboarding
                    && r.role == WorkflowRole::Coordinator
                    && r.status == WorkflowProgress::InProgress
            })
            .count();
        assert_eq!(
            inprogress, 2,
            "both concurrent InProgress onboarding coordinator runs must persist"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_workflow_artifacts_roundtrip_and_cascade(pool: SqlitePool) -> Result {
        let run = test_run("art-test", "Onboarding", "Coordinator");
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&run).await?;
        // Shared artefact (no peer).
        tx.write_workflow_artifact(&run.instance_name, "dns_proto", None, b"shared-proto-bytes")
            .await?;
        // Per-peer artefacts.
        tx.write_workflow_artifact(
            &run.instance_name,
            "signed_dns_proposal",
            Some("a::1220aa"),
            b"sig-from-a",
        )
        .await?;
        tx.write_workflow_artifact(
            &run.instance_name,
            "signed_dns_proposal",
            Some("b::1220bb"),
            b"sig-from-b",
        )
        .await?;
        Commitable::commit(tx).await?;

        let proto = pool
            .read_workflow_artifact(&run.instance_name, "dns_proto", None)
            .await?
            .unwrap();
        assert_eq!(proto, b"shared-proto-bytes");

        let listed = pool
            .list_workflow_artifacts(&run.instance_name, "signed_dns_proposal")
            .await?;
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].0, "a::1220aa");
        assert_eq!(listed[0].1, b"sig-from-a");

        // CASCADE: deleting the run drops the artefacts.
        sqlx::query("DELETE FROM workflow_runs WHERE instance_name = ?")
            .bind(&run.instance_name)
            .execute(&pool)
            .await?;
        let listed = pool
            .list_workflow_artifacts(&run.instance_name, "signed_dns_proposal")
            .await?;
        assert!(listed.is_empty());

        Ok(())
    }

    // ====================================================================
    // delete_stale_dec_parties
    // ====================================================================

    /// Build a `DecPartyRow` with a caller-chosen `party_id` while keeping a
    /// fixed `prefix`. `test_dec_party` ties the party_id to the prefix, so it
    /// cannot produce several distinct parties under the same prefix — which is
    /// exactly what the stale-delete prefix-scoping test needs.
    fn dec_party_row(prefix: &str, party_id: &str) -> DecPartyRow {
        DecPartyRow {
            party_id: party_id.to_string(),
            prefix: prefix.to_string(),
            threshold: 2,
            updated_at: 1000,
            my_owner_key: None,
            confirmation_threshold: None,
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_delete_stale_dec_parties_prefix_scoped(pool: SqlitePool) -> Result {
        // Three parties under `net-a`, one under `net-b`.
        let a1 = format!("a1::{TEST_NS}");
        let a2 = format!("a2::{TEST_NS}");
        let a3 = format!("a3::{TEST_NS}");
        let b1 = format!("b1::{TEST_NS}");

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&dec_party_row("net-a", &a1)).await?;
        tx.upsert_dec_party(&dec_party_row("net-a", &a2)).await?;
        tx.upsert_dec_party(&dec_party_row("net-a", &a3)).await?;
        tx.upsert_dec_party(&dec_party_row("net-b", &b1)).await?;
        Commitable::commit(tx).await?;

        assert_eq!(pool.get_dec_parties_by_prefix("net-a").await?.len(), 3);
        assert_eq!(pool.get_dec_parties_by_prefix("net-b").await?.len(), 1);

        // Keep only a1 fresh under net-a → a2/a3 must go, a1 stays, and the
        // net-b party must be untouched (proves the `prefix = ?` scoping).
        let mut tx = pool.begin_transaction().await?;
        tx.delete_stale_dec_parties("net-a", std::slice::from_ref(&a1))
            .await?;
        Commitable::commit(tx).await?;

        let net_a = pool.get_dec_parties_by_prefix("net-a").await?;
        assert_eq!(net_a.len(), 1);
        assert_eq!(net_a[0].party_id, a1);
        let net_b = pool.get_dec_parties_by_prefix("net-b").await?;
        assert_eq!(net_b.len(), 1);
        assert_eq!(net_b[0].party_id, b1);

        // Empty fresh set for net-a → the early-return prefix-wide delete fires;
        // every net-a party goes while net-b still survives.
        let mut tx = pool.begin_transaction().await?;
        tx.delete_stale_dec_parties("net-a", &[]).await?;
        Commitable::commit(tx).await?;

        assert!(pool.get_dec_parties_by_prefix("net-a").await?.is_empty());
        let net_b = pool.get_dec_parties_by_prefix("net-b").await?;
        assert_eq!(net_b.len(), 1);
        assert_eq!(net_b[0].party_id, b1);

        Ok(())
    }

    // ====================================================================
    // dec_party_identity
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_dec_party_identity_roundtrip(pool: SqlitePool) -> Result {
        let party_id = test_party_id("net-a");
        let kind = "peer_public_keys";

        // Peers deliberately written out of order; ids sort as a, b, c.
        let mut tx = pool.begin_transaction().await?;
        tx.write_dec_party_identity(&party_id, kind, "c::1220cc", b"payload-c")
            .await?;
        tx.write_dec_party_identity(&party_id, kind, "a::1220aa", b"payload-a")
            .await?;
        tx.write_dec_party_identity(&party_id, kind, "b::1220bb", b"payload-b")
            .await?;
        Commitable::commit(tx).await?;

        // read returns each peer's exact bytes.
        assert_eq!(
            pool.read_dec_party_identity(&party_id, kind, "a::1220aa")
                .await?,
            Some(b"payload-a".to_vec())
        );
        assert_eq!(
            pool.read_dec_party_identity(&party_id, kind, "b::1220bb")
                .await?,
            Some(b"payload-b".to_vec())
        );
        assert_eq!(
            pool.read_dec_party_identity(&party_id, kind, "c::1220cc")
                .await?,
            Some(b"payload-c".to_vec())
        );

        // A missing peer → None.
        assert_eq!(
            pool.read_dec_party_identity(&party_id, kind, "missing::1220dd")
                .await?,
            None
        );
        // A different artifact_kind on a known peer → None.
        assert_eq!(
            pool.read_dec_party_identity(&party_id, "other_kind", "a::1220aa")
                .await?,
            None
        );

        // list returns rows ordered a, b, c with payloads paired correctly.
        let listed = pool.list_dec_party_identity(&party_id, kind).await?;
        assert_eq!(
            listed,
            vec![
                ("a::1220aa".to_string(), b"payload-a".to_vec()),
                ("b::1220bb".to_string(), b"payload-b".to_vec()),
                ("c::1220cc".to_string(), b"payload-c".to_vec()),
            ]
        );

        // INSERT OR REPLACE: re-writing the same (party, kind, peer) replaces
        // the payload rather than inserting a duplicate row.
        let mut tx = pool.begin_transaction().await?;
        tx.write_dec_party_identity(&party_id, kind, "a::1220aa", b"payload-a-v2")
            .await?;
        Commitable::commit(tx).await?;

        assert_eq!(
            pool.read_dec_party_identity(&party_id, kind, "a::1220aa")
                .await?,
            Some(b"payload-a-v2".to_vec())
        );
        let listed = pool.list_dec_party_identity(&party_id, kind).await?;
        assert_eq!(listed.len(), 3);
        assert_eq!(
            listed[0],
            ("a::1220aa".to_string(), b"payload-a-v2".to_vec())
        );

        Ok(())
    }

    // ====================================================================
    // Party credentials — Auth0 round-trip
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_party_credentials_auth0_roundtrip(pool: SqlitePool) -> Result {
        let mut creds = test_creds("party-a");
        creds.auth0 = Some(Auth0M2MConfig {
            domain: "tenant.us.auth0.com".to_string(),
            audience: "https://api.example.com".to_string(),
            client_id: "auth0-client-id".to_string(),
            client_secret: "auth0-client-secret".to_string(),
        });

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_party_credentials(&creds).await?;
        Commitable::commit(tx).await?;

        let assert_auth0 = |c: &PartyCredentials| {
            let Some(a) = c.auth0.as_ref() else {
                panic!("auth0 config did not round-trip");
            };
            assert_eq!(a.domain, "tenant.us.auth0.com");
            assert_eq!(a.audience, "https://api.example.com");
            assert_eq!(a.client_id, "auth0-client-id");
            assert_eq!(a.client_secret, "auth0-client-secret");
        };

        let all = pool.get_all_party_credentials().await?;
        assert_eq!(all.len(), 1);
        assert_auth0(&all[0]);

        let Some(by_id) = pool.get_party_credentials(&creds.dec_party_id).await? else {
            panic!("credentials not found by dec_party_id");
        };
        assert_auth0(&by_id);

        Ok(())
    }

    // ====================================================================
    // get_all_dec_party_* — INNER JOIN + prefix scoping
    // ====================================================================

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn test_get_all_dec_party_joins_and_prefix(pool: SqlitePool) -> Result {
        let party_a = test_party_id("net-a");
        let party_a_str = party_a.to_string();
        let party_b = test_party_id("net-b");
        let party_b_str = party_b.to_string();

        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&test_dec_party("net-a")).await?;
        tx.upsert_dec_party(&test_dec_party("net-b")).await?;

        // net-a: 2 owners, 1 participant, 1 contract. net-b: 1 owner,
        // 2 participants, 2 contracts.
        tx.replace_dec_party_owners(
            &party_a,
            &["a-owner-1".to_string(), "a-owner-2".to_string()],
        )
        .await?;
        tx.replace_dec_party_owners(&party_b, &["b-owner-1".to_string()])
            .await?;

        tx.replace_dec_party_participants(
            &party_a,
            &[DecPartyParticipantRow {
                dec_party_id: party_a_str.clone(),
                participant_uid: "a-node1::1220aa".to_string(),
                permission: "submission".to_string(),
                owner_key: None,
                signing_key: None,
            }],
        )
        .await?;
        tx.replace_dec_party_participants(
            &party_b,
            &[
                DecPartyParticipantRow {
                    dec_party_id: party_b_str.clone(),
                    participant_uid: "b-node1::1220bb".to_string(),
                    permission: "submission".to_string(),
                    owner_key: None,
                    signing_key: None,
                },
                DecPartyParticipantRow {
                    dec_party_id: party_b_str.clone(),
                    participant_uid: "b-node2::1220cc".to_string(),
                    permission: "confirmation".to_string(),
                    owner_key: None,
                    signing_key: None,
                },
            ],
        )
        .await?;

        let contract = |party: &str, contract_id: &str| DecPartyContractRow {
            dec_party_id: party.to_string(),
            contract_id: contract_id.to_string(),
            template_id: "Governance.Rules:GovernanceRules".to_string(),
            package_id: "#gov-core".to_string(),
            package_name: "governance-core".to_string(),
            package_version: "0.1.0".to_string(),
            created_at: "2026-04-28T11:07:59.073177Z".to_string(),
        };
        tx.replace_dec_party_contracts(&party_a, &[contract(&party_a_str, "a-c1")])
            .await?;
        tx.replace_dec_party_contracts(
            &party_b,
            &[
                contract(&party_b_str, "b-c1"),
                contract(&party_b_str, "b-c2"),
            ],
        )
        .await?;
        Commitable::commit(tx).await?;

        // Empty prefix → every JOIN-matched row across both parties.
        let all_owners = pool.get_all_dec_party_owners("").await?;
        assert_eq!(all_owners.len(), 3);
        let all_participants = pool.get_all_dec_party_participants("").await?;
        assert_eq!(all_participants.len(), 3);

        // Specific prefix → only that party's rows.
        let a_owners = pool.get_all_dec_party_owners("net-a").await?;
        assert_eq!(a_owners.len(), 2);
        assert!(a_owners.iter().all(|o| o.dec_party_id == party_a_str));
        let b_owners = pool.get_all_dec_party_owners("net-b").await?;
        assert_eq!(b_owners.len(), 1);
        assert_eq!(
            b_owners[0],
            DecPartyOwnerRow {
                dec_party_id: party_b_str.clone(),
                owner_key: "b-owner-1".to_string(),
                participant_uid: None,
            }
        );

        let a_participants = pool.get_all_dec_party_participants("net-a").await?;
        assert_eq!(a_participants.len(), 1);
        assert_eq!(a_participants[0].participant_uid, "a-node1::1220aa");
        let b_participants = pool.get_all_dec_party_participants("net-b").await?;
        assert_eq!(b_participants.len(), 2);
        assert!(b_participants.iter().all(|p| p.dec_party_id == party_b_str));

        // The party list reads contracts only through this bulk getter.
        let contract_ids = |rows: &[DecPartyContractRow]| {
            let mut ids: Vec<_> = rows
                .iter()
                .map(|c| (c.dec_party_id.clone(), c.contract_id.clone()))
                .collect();
            ids.sort();
            ids
        };
        let all_contracts = pool.get_all_dec_party_contracts("").await?;
        assert_eq!(all_contracts.len(), 3);
        assert_eq!(
            contract_ids(&pool.get_all_dec_party_contracts("net-a").await?),
            vec![(party_a_str.clone(), "a-c1".to_string())]
        );
        assert_eq!(
            contract_ids(&pool.get_all_dec_party_contracts("net-b").await?),
            vec![
                (party_b_str.clone(), "b-c1".to_string()),
                (party_b_str.clone(), "b-c2".to_string()),
            ]
        );
        assert!(pool.get_all_dec_party_contracts("net-c").await?.is_empty());

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn repair_migration_checksums_unblocks_pre_edit_database(pool: SqlitePool) -> Result {
        let (version, old_checksum, _) = MIGRATION_CHECKSUM_REPAIRS[0];

        // Simulate a database whose migration was applied from the pre-edit
        // file: record the old checksum, as operator databases have it.
        sqlx::query(&format!(
            "UPDATE _sqlx_migrations SET checksum = X'{old_checksum}' WHERE version = ?"
        ))
        .bind(version)
        .execute(&pool)
        .await?;

        // Without the repair, the migrator refuses to start — this is the
        // operator-reported crash.
        let err = MIGRATOR
            .run(&pool)
            .await
            .expect_err("checksum must mismatch");
        assert!(
            err.to_string()
                .contains("previously applied but has been modified"),
            "unexpected error: {err}"
        );

        repair_migration_checksums(&pool).await?;
        MIGRATOR.run(&pool).await?;

        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn repair_migration_checksums_is_a_noop_on_current_database(pool: SqlitePool) -> Result {
        let (version, _, new_checksum) = MIGRATION_CHECKSUM_REPAIRS[0];

        repair_migration_checksums(&pool).await?;

        let recorded: (String,) =
            sqlx::query_as("SELECT lower(hex(checksum)) FROM _sqlx_migrations WHERE version = ?")
                .bind(version)
                .fetch_one(&pool)
                .await?;
        assert_eq!(recorded.0, new_checksum);
        MIGRATOR.run(&pool).await?;

        Ok(())
    }

    #[sqlx::test]
    async fn repair_migration_checksums_tolerates_missing_table(pool: SqlitePool) -> Result {
        // A database that has never run migrations has no `_sqlx_migrations`
        // table; the repair must not fail on it.
        repair_migration_checksums(&pool).await?;
        Ok(())
    }
}
