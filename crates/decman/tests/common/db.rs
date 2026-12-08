//! SQLite helpers for integration tests that need to inspect
//! `workflow_runs`, `workflow_artifacts`, and `dec_party_identity` directly.
//!
//! Mirrors the bash tests' `sqlite3 "$DEV_DIR/participant-N/data/decpm.db"`
//! invocations. All helpers open a fresh connection per call so tests don't
//! have to share a pool across phases (the queries are infrequent). Everything
//! is read-only except the `inject_*` helpers, which chaos phases use to
//! fabricate state while the owning process is down.

use std::path::{Path, PathBuf};

use anyhow::Context;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};

use super::Fixture;

impl Fixture {
    pub fn db_path(&self, participant: u8) -> PathBuf {
        self.dev_dir
            .join(format!("participant-{participant}"))
            .join("data")
            .join("decpm.db")
    }
}

async fn open(path: &Path) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    SqlitePool::connect_with(opts)
        .await
        .with_context(|| format!("opening sqlite at {}", path.display()))
}

/// Writable connection for chaos-phase failure injection. Only safe while the
/// owning dec-party-manager process is down — the app assumes it is the sole
/// writer of its database.
async fn open_rw(path: &Path) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(false)
        .create_if_missing(false)
        // Tolerate brief contention if the owning process happens to write
        // (`inject_inprogress_coordinator_run` runs against a live node).
        .busy_timeout(std::time::Duration::from_secs(10));
    SqlitePool::connect_with(opts)
        .await
        .with_context(|| format!("opening sqlite (rw) at {}", path.display()))
}

/// Chaos/test-only: insert a synthetic `inprogress` coordinator `workflow_runs`
/// row directly, reproducing the divergence a restart / failed startup-recovery
/// leaves behind — the persisted row says InProgress (so `GET /workflows` and
/// the UI list it) while the in-memory `<Kind>WorkflowState` is Idle (the app
/// never started this run). That is exactly the state in which the per-kind
/// cancel must fall back to the persisted row instead of reporting "no workflow
/// in progress". The row is intentionally minimal (no peers, no dec party, `{}`
/// config) — cancel doesn't parse the config and treats the invitee broadcast
/// as best-effort. Safe against a live node because the test runs it when no
/// workflow is active, so the app isn't writing `workflow_runs`.
pub async fn inject_inprogress_coordinator_run(
    db_path: &Path,
    kind: &str,
    instance_name: &str,
    current_step: &str,
) -> anyhow::Result<()> {
    let pool = open_rw(db_path).await?;
    let result = sqlx::query(
        "INSERT INTO workflow_runs (
            instance_name, kind, role, status, current_step, step_index, step_total,
            config_json, coordinator_pubkey, expected_peers_json, completed_peers_json,
            dec_party_id, error, dismissed, created_at, updated_at
         ) VALUES (?1, ?2, 'Coordinator', 'inprogress', ?3, 2, 5,
                   '{}', NULL, '[]', '[]', NULL, NULL, 0,
                   strftime('%s','now'), strftime('%s','now'))",
    )
    .bind(instance_name)
    .bind(kind)
    .bind(current_step)
    .execute(&pool)
    .await
    .context("inject_inprogress_coordinator_run")?;
    pool.close().await;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "expected to insert exactly 1 inprogress row for {instance_name}, affected {}",
        result.rows_affected()
    );
    Ok(())
}

/// Chaos-only failure injection: flip a `workflow_runs` row to `failed`,
/// mirroring the columns the server's `set_workflow_run_status` touches
/// (status, error, updated_at). Call only while the owning process is killed;
/// startup recovery respawns `inprogress` rows only, so on restart the row
/// stays Failed and becomes retryable via POST /workflows/{instance}/retry.
pub async fn inject_workflow_run_failure(
    db_path: &Path,
    instance_name: &str,
    role: &str,
    error: &str,
) -> anyhow::Result<()> {
    let pool = open_rw(db_path).await?;
    let result = sqlx::query(
        "UPDATE workflow_runs \
         SET status = 'failed', error = ?1, updated_at = strftime('%s', 'now') \
         WHERE instance_name = ?2 AND role = ?3",
    )
    .bind(error)
    .bind(instance_name)
    .bind(role)
    .execute(&pool)
    .await
    .context("inject_workflow_run_failure")?;
    pool.close().await;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "expected to flip exactly 1 row to failed for {instance_name} ({role}), affected {}",
        result.rows_affected()
    );
    Ok(())
}

/// Mark `party_id`'s former-party row as purging, the state a purge leaves
/// behind when DecMan dies during it. Call only while the owning process is
/// killed; the restart then marks the purge as failed.
pub async fn inject_running_purge(db_path: &Path, party_id: &str) -> anyhow::Result<()> {
    let pool = open_rw(db_path).await?;
    let result = sqlx::query(
        "UPDATE former_dec_party \
         SET purge_status = 'running', purge_started_at = strftime('%s', 'now'), \
             purge_finished_at = NULL, purge_error = NULL \
         WHERE party_id = ?1 AND dismissed_at IS NULL",
    )
    .bind(party_id)
    .execute(&pool)
    .await
    .context("inject_running_purge")?;
    pool.close().await;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "expected to mark exactly 1 former party as purging, affected {}",
        result.rows_affected()
    );
    Ok(())
}

pub async fn count_workflow_runs_inprogress(
    db_path: &Path,
    kind: &str,
    role: &str,
) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workflow_runs WHERE kind = ?1 AND role = ?2 AND status = 'inprogress'",
    )
    .bind(kind)
    .bind(role)
    .fetch_one(&pool)
    .await
    .context("count_workflow_runs_inprogress")?;
    pool.close().await;
    Ok(n)
}

/// Resolve the peer-side instance_name for the current inprogress run
/// of `kind`. Peers mint their own synthetic instance_name on accept
/// (e.g. `peer-onboarding-<pubkey>-<epoch>`), so chaos phases can't
/// guess it from the coordinator's prefix. The partial unique index
/// `(kind, role) WHERE status='inprogress'` guarantees at most one match.
pub async fn current_inprogress_peer_instance(
    db_path: &Path,
    kind: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let v: Option<String> = sqlx::query_scalar(
        "SELECT instance_name FROM workflow_runs \
         WHERE kind = ?1 AND role = 'Peer' AND status = 'inprogress' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(&pool)
    .await
    .context("current_inprogress_peer_instance")?;
    pool.close().await;
    Ok(v)
}

/// The peer-side instance_name of the inprogress row that joined the
/// coordinator run `coordinator_instance`.
pub async fn inprogress_peer_instance_for(
    db_path: &Path,
    coordinator_instance: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let v: Option<String> = sqlx::query_scalar(
        "SELECT instance_name FROM workflow_runs \
         WHERE role = 'Peer' AND status = 'inprogress' AND coordinator_instance = ?1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(coordinator_instance)
    .fetch_optional(&pool)
    .await
    .context("inprogress_peer_instance_for")?;
    pool.close().await;
    Ok(v)
}

/// The peer-side `(instance_name, status)` of the row that joined the
/// coordinator run `coordinator_instance`, whatever its status.
pub async fn peer_run_for(
    db_path: &Path,
    coordinator_instance: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let pool = open(db_path).await?;
    let v: Option<(String, String)> = sqlx::query_as(
        "SELECT instance_name, status FROM workflow_runs \
         WHERE role = 'Peer' AND coordinator_instance = ?1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(coordinator_instance)
    .fetch_optional(&pool)
    .await
    .context("peer_run_for")?;
    pool.close().await;
    Ok(v)
}

/// Most recent peer-side instance_name of `kind` regardless of status.
/// Used by chaos phases that need the row identity *after* it's flipped to a
/// terminal state (failed/cancelled), where the inprogress lookup can no
/// longer find it.
pub async fn latest_peer_instance(db_path: &Path, kind: &str) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let v: Option<String> = sqlx::query_scalar(
        "SELECT instance_name FROM workflow_runs \
         WHERE kind = ?1 AND role = 'Peer' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(&pool)
    .await
    .context("latest_peer_instance")?;
    pool.close().await;
    Ok(v)
}

/// Most recent coordinator-side instance_name of `kind`, whatever its status.
pub async fn latest_coordinator_instance(
    db_path: &Path,
    kind: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let v: Option<String> = sqlx::query_scalar(
        "SELECT instance_name FROM workflow_runs \
         WHERE kind = ?1 AND role = 'Coordinator' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(&pool)
    .await
    .context("latest_coordinator_instance")?;
    pool.close().await;
    Ok(v)
}

/// The `current_step` a run stopped on.
pub async fn workflow_run_step(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let s: Option<String> = sqlx::query_scalar(
        "SELECT current_step FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .context("workflow_run_step")?;
    pool.close().await;
    Ok(s)
}

pub async fn workflow_run_status(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let s: Option<String> = sqlx::query_scalar(
        "SELECT status FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .context("workflow_run_status")?;
    pool.close().await;
    Ok(s)
}

/// The `error` recorded on a workflow run (the message a failed run stored).
/// `None` if there's no row or the column is NULL.
pub async fn workflow_run_error(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let s: Option<Option<String>> = sqlx::query_scalar(
        "SELECT error FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .context("workflow_run_error")?;
    pool.close().await;
    Ok(s.flatten())
}

/// The error the peer-side run of a coordinator run recorded, matched as
/// [`peer_run_status_by_coordinator_instance`] matches it.
pub async fn peer_run_error_by_coordinator_instance(
    db_path: &Path,
    coordinator_instance: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let s: Option<Option<String>> = sqlx::query_scalar(
        "SELECT error FROM workflow_runs \
         WHERE role = 'Peer' AND coordinator_instance = ?1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(coordinator_instance)
    .fetch_optional(&pool)
    .await
    .context("peer_run_error_by_coordinator_instance")?;
    pool.close().await;
    Ok(s.flatten())
}

/// Status of the (single) peer-side run that belongs to the given coordinator
/// run, matched via the `coordinator_instance` column persisted at accept
/// time. Returns `None` while the peer hasn't accepted (no row yet).
pub async fn peer_run_status_by_coordinator_instance(
    db_path: &Path,
    coordinator_instance: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let s: Option<String> = sqlx::query_scalar(
        "SELECT status FROM workflow_runs \
         WHERE role = 'Peer' AND coordinator_instance = ?1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(coordinator_instance)
    .fetch_optional(&pool)
    .await
    .context("peer_run_status_by_coordinator_instance")?;
    pool.close().await;
    Ok(s)
}

pub async fn workflow_run_dismissed(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<Option<bool>> {
    let pool = open(db_path).await?;
    let v: Option<i64> = sqlx::query_scalar(
        "SELECT dismissed FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .context("workflow_run_dismissed")?;
    pool.close().await;
    Ok(v.map(|n| n != 0))
}

pub async fn workflow_run_created_at(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<Option<i64>> {
    let pool = open(db_path).await?;
    let v: Option<i64> = sqlx::query_scalar(
        "SELECT created_at FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_optional(&pool)
    .await
    .context("workflow_run_created_at")?;
    pool.close().await;
    Ok(v)
}

pub async fn count_workflow_run_rows(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workflow_runs WHERE instance_name = ?1 AND role = ?2",
    )
    .bind(instance_name)
    .bind(role)
    .fetch_one(&pool)
    .await
    .context("count_workflow_run_rows")?;
    pool.close().await;
    Ok(n)
}

pub async fn count_completed_runs(db_path: &Path, kind: &str, role: &str) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workflow_runs WHERE kind = ?1 AND role = ?2 AND status = 'completed'",
    )
    .bind(kind)
    .bind(role)
    .fetch_one(&pool)
    .await
    .context("count_completed_runs")?;
    pool.close().await;
    Ok(n)
}

/// How many Daml keys DecMan's key store holds for `party_id`.
pub async fn count_stored_party_keys(db_path: &Path, party_id: &str) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM party_key_store WHERE party_id = ?1")
        .bind(party_id)
        .fetch_one(&pool)
        .await
        .context("count_stored_party_keys")?;
    pool.close().await;
    Ok(n)
}

/// The fingerprints of the Daml keys DecMan's key store holds for `party_id`.
pub async fn stored_party_key_fingerprints(
    db_path: &Path,
    party_id: &str,
) -> anyhow::Result<Vec<String>> {
    let pool = open(db_path).await?;
    let fingerprints =
        sqlx::query_scalar("SELECT fingerprint FROM party_key_store WHERE party_id = ?1")
            .bind(party_id)
            .fetch_all(&pool)
            .await
            .context("stored_party_key_fingerprints")?;
    pool.close().await;
    Ok(fingerprints)
}

/// The Daml key fingerprint this node has on record for `participant_uid`
/// in `dec_party_id`'s cached membership.
pub async fn cached_signing_key(
    db_path: &Path,
    dec_party_id: &str,
    participant_uid: &str,
) -> anyhow::Result<Option<String>> {
    let pool = open(db_path).await?;
    let key: Option<Option<String>> = sqlx::query_scalar(
        "SELECT signing_key FROM dec_party_participant \
         WHERE dec_party_id = ?1 AND participant_uid = ?2",
    )
    .bind(dec_party_id)
    .bind(participant_uid)
    .fetch_optional(&pool)
    .await
    .context("cached_signing_key")?;
    pool.close().await;
    Ok(key.flatten())
}

pub async fn count_artifacts(db_path: &Path, instance_name: &str) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM workflow_artifacts WHERE instance_name = ?1")
            .bind(instance_name)
            .fetch_one(&pool)
            .await
            .context("count_artifacts")?;
    pool.close().await;
    Ok(n)
}

/// `kind instance_name` of every workflow run the node has in progress, in
/// any role.
pub async fn in_progress_runs(db_path: &Path) -> anyhow::Result<Vec<String>> {
    let pool = open(db_path).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, instance_name FROM workflow_runs WHERE status = 'inprogress' \
         ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .context("in_progress_runs")?;
    pool.close().await;
    Ok(rows
        .into_iter()
        .map(|(kind, instance)| format!("{kind} {instance}"))
        .collect())
}

/// Whether the node's dec-party membership CACHE lists `participant_uid` as
/// a member of `dec_party_id`. Start handlers (kick, add-party) consult this
/// cache — not live Canton — so phases asserting on their member guards must
/// gate on the cache itself: `refresh=true` responses are served from the
/// fresh fetch while the cache write happens in a spawned task, so the
/// response converging does NOT mean the cache has.
pub async fn dec_party_cache_has_participant(
    db_path: &Path,
    dec_party_id: &str,
    participant_uid: &str,
) -> anyhow::Result<bool> {
    let pool = open(db_path).await?;
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM dec_party_participant \
         WHERE dec_party_id = ?1 AND participant_uid = ?2",
    )
    .bind(dec_party_id)
    .bind(participant_uid)
    .fetch_one(&pool)
    .await
    .context("dec_party_cache_has_participant")?;
    pool.close().await;
    Ok(n > 0)
}

/// Test-only: age the `/decentralized-parties` cache for `prefix` so the next
/// GET crosses the server's staleness threshold and spawns
/// `refresh_and_cache_parties`.
///
/// The handler compares `now - max(dec_party.updated_at)` for the prefix
/// against a 60s window. Backdating the rows is the same trigger as sleeping
/// out that window, and it avoids lowering the threshold globally — a shorter
/// window would make every parties GET in the suite spawn a peer fan-out
/// refresh (see #415).
///
/// Returns the number of cache rows aged. Safe against a live node: it writes
/// only `updated_at`, and a spurious refresh is what the caller wants anyway.
pub async fn backdate_dec_party_cache(
    db_path: &Path,
    prefix: &str,
    by: std::time::Duration,
) -> anyhow::Result<u64> {
    let pool = open_rw(db_path).await?;
    let secs = i64::try_from(by.as_secs()).context("backdate offset overflows i64")?;
    let res = sqlx::query(
        "UPDATE dec_party SET updated_at = CAST(strftime('%s', 'now') AS INTEGER) - ?1 \
         WHERE prefix = ?2",
    )
    .bind(secs)
    .bind(prefix)
    .execute(&pool)
    .await
    .context("backdate_dec_party_cache")?;
    pool.close().await;
    Ok(res.rows_affected())
}

/// Newest `updated_at` across the prefix's `dec_party` cache rows — the same
/// value the handler's staleness check reads. Paired with
/// [`backdate_dec_party_cache`] it proves a refresh actually ran and wrote,
/// which observing the `refreshing` flag cannot: the spawned task can start
/// and finish between two polls.
pub async fn dec_party_cache_updated_at(
    db_path: &Path,
    prefix: &str,
) -> anyhow::Result<Option<i64>> {
    let pool = open(db_path).await?;
    let v: Option<i64> =
        sqlx::query_scalar("SELECT MAX(updated_at) FROM dec_party WHERE prefix = ?1")
            .bind(prefix)
            .fetch_one(&pool)
            .await
            .context("dec_party_cache_updated_at")?;
    pool.close().await;
    Ok(v)
}

pub async fn count_dec_party_identity(db_path: &Path, dec_party_id: &str) -> anyhow::Result<i64> {
    let pool = open(db_path).await?;
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM dec_party_identity WHERE dec_party_id = ?1")
            .bind(dec_party_id)
            .fetch_one(&pool)
            .await
            .context("count_dec_party_identity")?;
    pool.close().await;
    Ok(n)
}

/// Then-style probe over the persisted workflow_runs row. Returns
///  - `None`            when the row hasn't reached a terminal state yet,
///  - `Some(Ok(()))`    when it's `completed`,
///  - `Some(Err(_))`    when it's `failed` or `cancelled`.
///
/// Useful in chaos tests where the in-memory `<Kind>WorkflowState` can lag
/// behind the DB after a restart, but the persisted row is the durable signal.
pub async fn probe_db_run_status(
    db_path: &Path,
    instance_name: &str,
    role: &str,
) -> Option<anyhow::Result<()>> {
    let s = workflow_run_status(db_path, instance_name, role)
        .await
        .ok()
        .flatten()?;
    match s.as_str() {
        "completed" => Some(Ok(())),
        "failed" | "cancelled" => Some(Err(anyhow::anyhow!(
            "{instance_name} ({role}) reached terminal status: {s}"
        ))),
        _ => None,
    }
}

pub async fn list_undismissed_terminal_runs(
    db_path: &Path,
    kinds: &[&str],
    role: &str,
) -> anyhow::Result<Vec<String>> {
    let pool = open(db_path).await?;
    let placeholders = (1..=kinds.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let role_idx = kinds.len() + 1;
    let sql = format!(
        "SELECT instance_name FROM workflow_runs \
         WHERE kind IN ({placeholders}) AND role = ?{role_idx} \
         AND status IN ('cancelled', 'failed') AND dismissed = 0",
    );
    let mut q = sqlx::query_scalar::<_, String>(&sql);
    for k in kinds {
        q = q.bind(*k);
    }
    q = q.bind(role);
    let rows = q
        .fetch_all(&pool)
        .await
        .context("list_undismissed_terminal_runs")?;
    pool.close().await;
    Ok(rows)
}

/// Observe the transient upload before completion removes its artifact.
pub async fn assert_add_party_owner_upload(f: &Fixture, run: &str) -> anyhow::Result<()> {
    let coordinator = open(&f.db_path(1)).await?;
    let payload: Vec<u8> = sqlx::query_scalar(
        "SELECT payload FROM workflow_artifacts WHERE instance_name = ? AND artifact_kind = 'add_party_signature_upload' AND peer_id = ?",
    )
    .bind(run)
    .bind(&f.p3.participant_id)
    .fetch_one(&coordinator)
    .await?;
    let upload: serde_json::Value = serde_json::from_slice(&payload)?;
    anyhow::ensure!(
        upload["version"] == 1,
        "member must upload a versioned proof"
    );
    let participant = upload["proof"]["participant_id"]
        .as_str()
        .context("upload has no proven participant")?;
    anyhow::ensure!(participant == f.p3.participant_id, "proof must identify P3");
    Ok(())
}

/// Inspect the real upload and cache writes before any refresh request.
pub async fn assert_add_party_owner_wiring(f: &Fixture) -> anyhow::Result<()> {
    let participant = &f.p3.participant_id;
    let mut keys = Vec::new();
    for node in [1, 2] {
        let pool = open(&f.db_path(node)).await?;
        let key: Option<String> = sqlx::query_scalar(
            "SELECT owner_key FROM dec_party_participant WHERE dec_party_id = ? AND participant_uid = ?",
        )
        .bind(f.party_id()?.to_string())
        .bind(participant)
        .fetch_one(&pool)
        .await?;
        keys.push(key.context(format!("P{node} does not record the uploaded owner"))?);
    }
    anyhow::ensure!(
        keys[0] == keys[1],
        "coordinator and peer must record the same owner"
    );
    Ok(())
}

/// Require the kick to remove the association before the real AddParty run.
pub async fn assert_no_added_owner(f: &Fixture) -> anyhow::Result<()> {
    for node in [1, 2] {
        let pool = open(&f.db_path(node)).await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM dec_party_participant WHERE dec_party_id = ? AND participant_uid = ? AND owner_key IS NOT NULL",
        )
        .bind(f.party_id()?.to_string())
        .bind(&f.p3.participant_id)
        .fetch_one(&pool)
        .await?;
        anyhow::ensure!(
            count == 0,
            "P{node} already has the added owner before dispatch"
        );
    }
    Ok(())
}
