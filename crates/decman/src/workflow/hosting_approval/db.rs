//! Storage for hosting approval: the settings row, one row per request, and
//! the append-only decision log.

use std::collections::HashSet;

use common::api::{
    HostingApprovalConfig, HostingApprovalMode, HostingRequestDetails, HostingRequestState,
    OnPolicyFail,
};
use sqlx::SqlitePool;

use crate::error::Result;

/// Seconds in the window of the daily approval limit.
pub const DAY_SECS: i64 = 24 * 60 * 60;

/// The states the background task re-checks on every pass.
const OPEN: [HostingRequestState; 3] = [
    HostingRequestState::Waiting,
    HostingRequestState::Queued,
    HostingRequestState::Ignored,
];

/// The states that count toward the party limit.
const APPROVED: [HostingRequestState; 2] =
    [HostingRequestState::Approved, HostingRequestState::Active];

pub fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The settings, and who last changed them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredSettings {
    pub config: HostingApprovalConfig,
    /// Unix seconds of the last change. `None` until an operator saves.
    pub updated_at: Option<i64>,
    pub updated_by: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SettingsRow {
    mode: String,
    on_policy_fail: String,
    allowed_owners: String,
    allowed_cohosts: String,
    min_hosts: Option<i64>,
    max_parties: Option<i64>,
    max_approvals_per_day: Option<i64>,
    updated_at: i64,
    updated_by: String,
}

fn limit_from_db(value: Option<i64>) -> Option<u32> {
    value.and_then(|value| u32::try_from(value).ok())
}

/// Read the settings. No row means the defaults, and mode off.
///
/// # Errors
/// Returns an error if the read fails, or a stored value does not parse.
pub async fn read_settings(db: &SqlitePool) -> Result<StoredSettings> {
    let row: Option<SettingsRow> =
        sqlx::query_as("SELECT * FROM hosting_approval_settings WHERE id = 1")
            .fetch_optional(db)
            .await?;
    let Some(row) = row else {
        return Ok(StoredSettings::default());
    };
    Ok(StoredSettings {
        config: HostingApprovalConfig {
            mode: HostingApprovalMode::parse(&row.mode)
                .ok_or_else(|| anyhow::anyhow!("unknown hosting approval mode {}", row.mode))?,
            on_policy_fail: OnPolicyFail::parse(&row.on_policy_fail).ok_or_else(|| {
                anyhow::anyhow!("unknown on_policy_fail setting {}", row.on_policy_fail)
            })?,
            allowed_owners: serde_json::from_str(&row.allowed_owners)?,
            allowed_cohosts: serde_json::from_str(&row.allowed_cohosts)?,
            min_hosts: limit_from_db(row.min_hosts),
            max_parties: limit_from_db(row.max_parties),
            max_approvals_per_day: limit_from_db(row.max_approvals_per_day),
        },
        updated_at: Some(row.updated_at),
        updated_by: Some(row.updated_by),
    })
}

/// Replace the settings.
///
/// # Errors
/// Returns an error if the write fails.
pub async fn write_settings(
    db: &SqlitePool,
    config: &HostingApprovalConfig,
    updated_by: &str,
) -> Result {
    sqlx::query(
        "INSERT INTO hosting_approval_settings \
         (id, mode, on_policy_fail, allowed_owners, allowed_cohosts, min_hosts, max_parties, \
          max_approvals_per_day, updated_at, updated_by) \
         VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (id) DO UPDATE SET \
         mode = excluded.mode, on_policy_fail = excluded.on_policy_fail, \
         allowed_owners = excluded.allowed_owners, allowed_cohosts = excluded.allowed_cohosts, \
         min_hosts = excluded.min_hosts, max_parties = excluded.max_parties, \
         max_approvals_per_day = excluded.max_approvals_per_day, \
         updated_at = excluded.updated_at, updated_by = excluded.updated_by",
    )
    .bind(config.mode.as_str())
    .bind(config.on_policy_fail.as_str())
    .bind(serde_json::to_string(&config.allowed_owners)?)
    .bind(serde_json::to_string(&config.allowed_cohosts)?)
    .bind(config.min_hosts.map(i64::from))
    .bind(config.max_parties.map(i64::from))
    .bind(config.max_approvals_per_day.map(i64::from))
    .bind(now_secs())
    .bind(updated_by)
    .execute(db)
    .await?;
    Ok(())
}

/// One hosting request, as stored.
#[derive(Clone, Debug)]
pub struct HostingRequestRow {
    /// The transaction hash, in hex.
    pub transaction_hash: String,
    pub party_id: String,
    pub serial: u32,
    pub first_seen_at: i64,
    pub details: HostingRequestDetails,
    pub check_result: String,
    pub state: HostingRequestState,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
struct RawRequestRow {
    transaction_hash: String,
    party_id: String,
    serial: i64,
    first_seen_at: i64,
    details: String,
    check_result: String,
    state: String,
    updated_at: i64,
}

impl TryFrom<RawRequestRow> for HostingRequestRow {
    type Error = anyhow::Error;

    fn try_from(row: RawRequestRow) -> Result<Self> {
        Ok(Self {
            state: HostingRequestState::parse(&row.state)
                .ok_or_else(|| anyhow::anyhow!("unknown hosting request state {}", row.state))?,
            details: serde_json::from_str(&row.details)?,
            transaction_hash: row.transaction_hash,
            party_id: row.party_id,
            serial: u32::try_from(row.serial)?,
            first_seen_at: row.first_seen_at,
            check_result: row.check_result,
            updated_at: row.updated_at,
        })
    }
}

/// A request seen for the first time.
pub struct NewRequest<'a> {
    pub transaction_hash: &'a str,
    pub details: &'a HostingRequestDetails,
    pub check_result: &'a str,
    pub state: HostingRequestState,
}

/// Insert a request unless its hash already has a row.
///
/// # Errors
/// Returns an error if the write fails.
pub async fn insert_request(db: &SqlitePool, request: &NewRequest<'_>) -> Result<bool> {
    let now = now_secs();
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO hosting_requests \
         (transaction_hash, party_id, serial, first_seen_at, details, check_result, state, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(request.transaction_hash)
    .bind(&request.details.party_id)
    .bind(i64::from(request.details.serial))
    .bind(now)
    .bind(serde_json::to_string(request.details)?)
    .bind(request.check_result)
    .bind(request.state.as_str())
    .bind(now)
    .execute(db)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// The request with this hash, if any.
///
/// # Errors
/// Returns an error if the read fails or the row does not parse.
pub async fn get_request(
    db: &SqlitePool,
    transaction_hash: &str,
) -> Result<Option<HostingRequestRow>> {
    let row: Option<RawRequestRow> =
        sqlx::query_as("SELECT * FROM hosting_requests WHERE transaction_hash = ?")
            .bind(transaction_hash)
            .fetch_optional(db)
            .await?;
    row.map(HostingRequestRow::try_from).transpose()
}

/// The requests, newest first, optionally in one state only.
///
/// # Errors
/// Returns an error if the read fails or a row does not parse.
pub async fn list_requests(
    db: &SqlitePool,
    state: Option<HostingRequestState>,
    limit: i64,
) -> Result<Vec<HostingRequestRow>> {
    let rows: Vec<RawRequestRow> = match state {
        Some(state) => {
            sqlx::query_as(
                "SELECT * FROM hosting_requests WHERE state = ? \
                 ORDER BY first_seen_at DESC, transaction_hash LIMIT ?",
            )
            .bind(state.as_str())
            .bind(limit)
            .fetch_all(db)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT * FROM hosting_requests \
                 ORDER BY first_seen_at DESC, transaction_hash LIMIT ?",
            )
            .bind(limit)
            .fetch_all(db)
            .await?
        }
    };
    rows.into_iter().map(HostingRequestRow::try_from).collect()
}

/// The requests in any of `states`.
///
/// # Errors
/// Returns an error if the read fails or a row does not parse.
pub async fn requests_in(
    db: &SqlitePool,
    states: &[HostingRequestState],
) -> Result<Vec<HostingRequestRow>> {
    let placeholders = vec!["?"; states.len()].join(", ");
    let sql = format!("SELECT * FROM hosting_requests WHERE state IN ({placeholders})");
    let mut query = sqlx::query_as::<_, RawRequestRow>(&sql);
    for state in states {
        query = query.bind(state.as_str());
    }
    let rows = query.fetch_all(db).await?;
    rows.into_iter().map(HostingRequestRow::try_from).collect()
}

/// Move a request to `to`, but only while it is in one of `from`. Returns
/// whether it moved, so two actors cannot both claim one request.
///
/// `details` replaces the stored details when given.
///
/// # Errors
/// Returns an error if the write fails.
pub async fn transition(
    db: &SqlitePool,
    transaction_hash: &str,
    from: &[HostingRequestState],
    to: HostingRequestState,
    check_result: &str,
    details: Option<&HostingRequestDetails>,
) -> Result<bool> {
    let placeholders = vec!["?"; from.len()].join(", ");
    let sql = format!(
        "UPDATE hosting_requests SET state = ?, check_result = ?, \
         details = COALESCE(?, details), updated_at = ? \
         WHERE transaction_hash = ? AND state IN ({placeholders})"
    );
    let mut query = sqlx::query(&sql)
        .bind(to.as_str())
        .bind(check_result)
        .bind(details.map(serde_json::to_string).transpose()?)
        .bind(now_secs())
        .bind(transaction_hash);
    for state in from {
        query = query.bind(state.as_str());
    }
    Ok(query.execute(db).await?.rows_affected() == 1)
}

/// How many requests are in each state.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn count_by_state(db: &SqlitePool) -> Result<Vec<(HostingRequestState, u64)>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT state, COUNT(*) FROM hosting_requests GROUP BY state")
            .fetch_all(db)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(state, count)| {
            Some((
                HostingRequestState::parse(&state)?,
                u64::try_from(count).ok()?,
            ))
        })
        .collect())
}

/// How many parties this node approved or hosts through hosting approval.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn approved_party_count(db: &SqlitePool) -> Result<u64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(DISTINCT party_id) FROM hosting_requests WHERE state IN (?, ?)",
    )
    .bind(APPROVED[0].as_str())
    .bind(APPROVED[1].as_str())
    .fetch_one(db)
    .await?;
    Ok(u64::try_from(count)?)
}

/// Whether this node approved or hosts `party_id` through hosting approval.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn hosts_through_approval(db: &SqlitePool, party_id: &str) -> Result<bool> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM hosting_requests WHERE party_id = ? AND state IN (?, ?) LIMIT 1",
    )
    .bind(party_id)
    .bind(APPROVED[0].as_str())
    .bind(APPROVED[1].as_str())
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// The parties this node approved or hosts through hosting approval.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn approved_party_ids(db: &SqlitePool) -> Result<HashSet<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT DISTINCT party_id FROM hosting_requests WHERE state IN (?, ?)")
            .bind(APPROVED[0].as_str())
            .bind(APPROVED[1].as_str())
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().map(|(party_id,)| party_id).collect())
}

/// Settle the open requests whose proposal left the store: they become
/// superseded. An invalid request whose proposal left is deleted, so a
/// participant that creates invalid proposals cannot grow the table.
///
/// # Errors
/// Returns an error if a write fails.
pub async fn settle_missing(db: &SqlitePool, present: &HashSet<String>) -> Result<u64> {
    let mut settled = 0;
    for row in requests_in(db, &OPEN).await? {
        if !present.contains(&row.transaction_hash)
            && transition(
                db,
                &row.transaction_hash,
                &OPEN,
                HostingRequestState::Superseded,
                "the proposal left the store before this node signed it",
                None,
            )
            .await?
        {
            settled += 1;
        }
    }
    for row in requests_in(db, &[HostingRequestState::Invalid]).await? {
        if !present.contains(&row.transaction_hash) {
            sqlx::query("DELETE FROM hosting_requests WHERE transaction_hash = ? AND state = ?")
                .bind(&row.transaction_hash)
                .bind(HostingRequestState::Invalid.as_str())
                .execute(db)
                .await?;
            settled += 1;
        }
    }
    Ok(settled)
}

/// What a decision did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// This node signed the proposal, or tried to.
    Approve,
    /// An operator declined it.
    Decline,
    /// It went to the manual queue.
    Queue,
    /// Automatic mode ignored it after it failed the policy.
    Ignore,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Decline => "decline",
            Self::Queue => "queue",
            Self::Ignore => "ignore",
        }
    }
}

/// Who decides for the background task.
pub const DECIDED_BY_POLICY: &str = "policy";

/// One decision, as recorded.
pub struct NewDecision<'a> {
    pub decided_at: i64,
    pub transaction_hash: &'a str,
    pub party_id: &'a str,
    pub mode: HostingApprovalMode,
    pub decision: Decision,
    pub rule: &'a str,
    /// [`DECIDED_BY_POLICY`], or the admin user.
    pub decided_by: &'a str,
    pub error: Option<&'a str>,
}

/// One decision row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct DecisionRow {
    pub id: i64,
    pub decided_at: i64,
    pub transaction_hash: String,
    pub party_id: String,
    pub mode: String,
    pub decision: String,
    pub rule: String,
    pub decided_by: String,
    pub error: Option<String>,
}

/// Append a decision to the log.
///
/// # Errors
/// Returns an error if the write fails.
pub async fn record_decision(db: &SqlitePool, decision: &NewDecision<'_>) -> Result<i64> {
    let id = sqlx::query(
        "INSERT INTO hosting_decisions \
         (decided_at, transaction_hash, party_id, mode, decision, rule, decided_by, error) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(decision.decided_at)
    .bind(decision.transaction_hash)
    .bind(decision.party_id)
    .bind(decision.mode.as_str())
    .bind(decision.decision.as_str())
    .bind(decision.rule)
    .bind(decision.decided_by)
    .bind(decision.error)
    .execute(db)
    .await?
    .last_insert_rowid();
    Ok(id)
}

/// The decisions on one request, newest first.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn decisions_for(db: &SqlitePool, transaction_hash: &str) -> Result<Vec<DecisionRow>> {
    Ok(sqlx::query_as(
        "SELECT * FROM hosting_decisions WHERE transaction_hash = ? ORDER BY id DESC",
    )
    .bind(transaction_hash)
    .fetch_all(db)
    .await?)
}

/// How many proposals the policy approved, and signed, since `since`.
///
/// # Errors
/// Returns an error if the read fails.
pub async fn automatic_approvals_since(db: &SqlitePool, since: i64) -> Result<u64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM hosting_decisions \
         WHERE decided_by = ? AND decision = ? AND error IS NULL AND decided_at > ?",
    )
    .bind(DECIDED_BY_POLICY)
    .bind(Decision::Approve.as_str())
    .bind(since)
    .fetch_one(db)
    .await?;
    Ok(u64::try_from(count)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MIGRATOR;

    fn details(party: &str) -> HostingRequestDetails {
        HostingRequestDetails {
            party_id: party.to_string(),
            serial: 1,
            ..Default::default()
        }
    }

    async fn seed(db: &SqlitePool, hash: &str, party: &str, state: HostingRequestState) -> Result {
        let details = details(party);
        insert_request(
            db,
            &NewRequest {
                transaction_hash: hash,
                details: &details,
                check_result: "seeded",
                state,
            },
        )
        .await?;
        Ok(())
    }

    async fn state_of(db: &SqlitePool, hash: &str) -> Result<Option<HostingRequestState>> {
        Ok(get_request(db, hash).await?.map(|row| row.state))
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn settings_default_to_off_until_saved(db: SqlitePool) -> Result {
        let stored = read_settings(&db).await?;
        assert_eq!(stored, StoredSettings::default());
        assert_eq!(stored.config.mode, HostingApprovalMode::Off);
        assert_eq!(stored.config.on_policy_fail, OnPolicyFail::Manual);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn settings_round_trip_and_record_who_saved(db: SqlitePool) -> Result {
        let config = HostingApprovalConfig {
            mode: HostingApprovalMode::Automatic,
            on_policy_fail: OnPolicyFail::Ignore,
            allowed_owners: vec!["1220e1".to_string()],
            allowed_cohosts: vec!["participant-2::1220bb".to_string()],
            min_hosts: Some(2),
            max_parties: Some(10),
            max_approvals_per_day: None,
        };
        write_settings(&db, &config, "admin@example.com").await?;
        let mut changed = config.clone();
        changed.mode = HostingApprovalMode::Manual;
        write_settings(&db, &changed, "other@example.com").await?;

        let stored = read_settings(&db).await?;
        assert_eq!(stored.config, changed);
        assert_eq!(stored.updated_by.as_deref(), Some("other@example.com"));
        assert!(stored.updated_at.is_some());
        Ok(())
    }

    /// The table refuses a mode the code does not know.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_settings_table_refuses_an_unknown_mode(db: SqlitePool) -> Result {
        let result = sqlx::query(
            "INSERT INTO hosting_approval_settings (id, mode, updated_at, updated_by) \
             VALUES (1, 'always', 0, 'x')",
        )
        .execute(&db)
        .await;
        assert!(result.is_err());
        Ok(())
    }

    /// A hash is seen once. A later pass must not reset the row.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_request_is_inserted_once_per_hash(db: SqlitePool) -> Result {
        let details = details("p::1220dd");
        let request = NewRequest {
            transaction_hash: "1220aa",
            details: &details,
            check_result: "passed",
            state: HostingRequestState::Queued,
        };
        assert!(insert_request(&db, &request).await?);
        transition(
            &db,
            "1220aa",
            &[HostingRequestState::Queued],
            HostingRequestState::Declined,
            "declined",
            None,
        )
        .await?;
        assert!(!insert_request(&db, &request).await?);
        assert_eq!(
            state_of(&db, "1220aa").await?,
            Some(HostingRequestState::Declined)
        );
        Ok(())
    }

    /// The claim that stops the task and an operator from both acting.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_transition_moves_only_from_the_expected_states(db: SqlitePool) -> Result {
        seed(&db, "1220aa", "p::1220dd", HostingRequestState::Queued).await?;

        let first = transition(
            &db,
            "1220aa",
            &[HostingRequestState::Queued],
            HostingRequestState::Approved,
            "approved",
            None,
        )
        .await?;
        let second = transition(
            &db,
            "1220aa",
            &[HostingRequestState::Queued],
            HostingRequestState::Declined,
            "declined",
            None,
        )
        .await?;

        assert!(first);
        assert!(!second);
        let row = get_request(&db, "1220aa").await?;
        assert_eq!(
            row.as_ref().map(|r| r.state),
            Some(HostingRequestState::Approved)
        );
        assert_eq!(row.map(|r| r.check_result), Some("approved".to_string()));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_transition_can_replace_the_details(db: SqlitePool) -> Result {
        seed(&db, "1220aa", "p::1220dd", HostingRequestState::Waiting).await?;
        let mut signed = details("p::1220dd");
        signed.owner_signatures = vec!["1220e1".to_string()];

        transition(
            &db,
            "1220aa",
            &[HostingRequestState::Waiting],
            HostingRequestState::Queued,
            "passed",
            Some(&signed),
        )
        .await?;

        let row = get_request(&db, "1220aa").await?;
        assert_eq!(
            row.map(|r| r.details.owner_signatures),
            Some(vec!["1220e1".to_string()])
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn requests_are_counted_by_state(db: SqlitePool) -> Result {
        seed(&db, "1220a1", "p::1220dd", HostingRequestState::Queued).await?;
        seed(&db, "1220a2", "q::1220dd", HostingRequestState::Queued).await?;
        seed(&db, "1220a3", "r::1220dd", HostingRequestState::Active).await?;

        let mut counts = count_by_state(&db).await?;
        counts.sort_by_key(|(state, _)| state.as_str());

        assert_eq!(
            counts,
            vec![
                (HostingRequestState::Active, 1),
                (HostingRequestState::Queued, 2)
            ]
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn lists_filter_by_state(db: SqlitePool) -> Result {
        seed(&db, "1220aa", "p::1220dd", HostingRequestState::Queued).await?;
        seed(&db, "1220bb", "q::1220dd", HostingRequestState::Invalid).await?;

        let queued = list_requests(&db, Some(HostingRequestState::Queued), 10).await?;
        let all = list_requests(&db, None, 10).await?;

        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].transaction_hash, "1220aa");
        assert_eq!(all.len(), 2);
        Ok(())
    }

    /// Only approved and active requests count toward the party limit, and a
    /// party counts once.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_party_count_counts_approved_and_active_parties(db: SqlitePool) -> Result {
        seed(&db, "1220a1", "p::1220dd", HostingRequestState::Approved).await?;
        seed(&db, "1220a2", "p::1220dd", HostingRequestState::Active).await?;
        seed(&db, "1220a3", "q::1220dd", HostingRequestState::Active).await?;
        seed(&db, "1220a4", "r::1220dd", HostingRequestState::Queued).await?;
        seed(&db, "1220a5", "s::1220dd", HostingRequestState::Declined).await?;

        assert_eq!(approved_party_count(&db).await?, 2);
        assert!(hosts_through_approval(&db, "p::1220dd").await?);
        assert!(!hosts_through_approval(&db, "r::1220dd").await?);
        assert!(!hosts_through_approval(&db, "s::1220dd").await?);
        assert_eq!(
            approved_party_ids(&db).await?,
            HashSet::from(["p::1220dd".to_string(), "q::1220dd".to_string()])
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_missing_proposal_settles_its_request(db: SqlitePool) -> Result {
        seed(&db, "1220a1", "p::1220dd", HostingRequestState::Waiting).await?;
        seed(&db, "1220a2", "q::1220dd", HostingRequestState::Queued).await?;
        seed(&db, "1220a3", "r::1220dd", HostingRequestState::Invalid).await?;
        seed(&db, "1220a4", "s::1220dd", HostingRequestState::Declined).await?;
        seed(&db, "1220a5", "t::1220dd", HostingRequestState::Approved).await?;
        seed(&db, "1220a6", "u::1220dd", HostingRequestState::Queued).await?;
        let present = HashSet::from(["1220a6".to_string()]);

        let settled = settle_missing(&db, &present).await?;

        assert_eq!(settled, 3);
        assert_eq!(
            state_of(&db, "1220a1").await?,
            Some(HostingRequestState::Superseded)
        );
        assert_eq!(
            state_of(&db, "1220a2").await?,
            Some(HostingRequestState::Superseded)
        );
        assert_eq!(state_of(&db, "1220a3").await?, None, "invalid rows go");
        assert_eq!(
            state_of(&db, "1220a4").await?,
            Some(HostingRequestState::Declined),
            "a decline is kept for its hash"
        );
        assert_eq!(
            state_of(&db, "1220a5").await?,
            Some(HostingRequestState::Approved),
            "the follow step settles approved requests"
        );
        assert_eq!(
            state_of(&db, "1220a6").await?,
            Some(HostingRequestState::Queued)
        );
        Ok(())
    }

    fn decision<'a>(
        decided_at: i64,
        decided_by: &'a str,
        error: Option<&'a str>,
    ) -> NewDecision<'a> {
        NewDecision {
            decided_at,
            transaction_hash: "1220aa",
            party_id: "p::1220dd",
            mode: HostingApprovalMode::Automatic,
            decision: Decision::Approve,
            rule: "no_rule_set",
            decided_by,
            error,
        }
    }

    /// The daily limit counts the policy's signed approvals in the window, and
    /// nothing else.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_daily_rate_counts_signed_automatic_approvals(db: SqlitePool) -> Result {
        let now = 1_800_000_000;
        record_decision(&db, &decision(now - 10, DECIDED_BY_POLICY, None)).await?;
        record_decision(&db, &decision(now - DAY_SECS - 10, DECIDED_BY_POLICY, None)).await?;
        record_decision(&db, &decision(now - 10, "admin@example.com", None)).await?;
        record_decision(&db, &decision(now - 10, DECIDED_BY_POLICY, Some("refused"))).await?;
        let mut queued = decision(now - 10, DECIDED_BY_POLICY, None);
        queued.decision = Decision::Queue;
        record_decision(&db, &queued).await?;

        assert_eq!(automatic_approvals_since(&db, now - DAY_SECS).await?, 1);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn decisions_are_listed_newest_first(db: SqlitePool) -> Result {
        record_decision(&db, &decision(1, DECIDED_BY_POLICY, None)).await?;
        let mut declined = decision(2, "admin@example.com", None);
        declined.decision = Decision::Decline;
        declined.mode = HostingApprovalMode::Manual;
        record_decision(&db, &declined).await?;

        let rows = decisions_for(&db, "1220aa").await?;

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].decision, "decline");
        assert_eq!(rows[0].mode, "manual");
        assert_eq!(rows[0].decided_by, "admin@example.com");
        assert_eq!(rows[1].decision, "approve");
        Ok(())
    }
}
