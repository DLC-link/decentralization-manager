//! The coordinator's record of each recipient's invitation for a DAR run.
//!
//! Delivery and acceptance are kept apart: a delivery acknowledgement says the
//! recipient stored the invitation, not that it accepted. A final acceptance
//! (accepted, declined, cancelled) is never replaced, so a resend or a later
//! status query cannot undo it.

use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    error::Result,
    server::{InvitationAcceptance, InvitationDelivery, InvitationRecipient},
};

/// The final acceptance values, as stored. Every update guards on these.
const FINAL: &str = "('accepted', 'declined', 'cancelled')";

/// Add a record for each of `peers` that has none yet. A recipient that has a
/// record keeps it.
///
/// # Errors
///
/// Returns an error if the transaction cannot start or commit. Returns an
/// error if an insert fails, such as when `instance_name` names no run.
pub async fn seed(
    db: &SqlitePool,
    instance_name: &str,
    peers: &[CantonId],
    delivery: InvitationDelivery,
    now: i64,
) -> Result {
    let mut tx = db.begin().await?;
    for peer in peers {
        sqlx::query(
            "INSERT OR IGNORE INTO workflow_invitation_recipients
             (instance_name, participant_id, delivery, acceptance, updated_at)
             VALUES (?, ?, ?, 'unknown', ?)",
        )
        .bind(instance_name)
        .bind(peer.to_string())
        .bind(delivery.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Record one send attempt to `peer`.
///
/// A delivery clears the previous error and marks the invitation pending,
/// unless the recipient already answered for good. A failure keeps an earlier
/// confirmed delivery, because the recipient still holds that invitation, but
/// records the error.
///
/// # Errors
///
/// Returns an error if the write fails, such as when `instance_name` names no
/// run.
pub async fn record_attempt(
    db: &SqlitePool,
    instance_name: &str,
    peer: &CantonId,
    outcome: std::result::Result<(), &str>,
    now: i64,
) -> Result {
    let delivered_sql = format!(
        "INSERT INTO workflow_invitation_recipients
             (instance_name, participant_id, delivery, acceptance, attempts,
              last_attempt_at, delivered_at, last_error, updated_at)
             VALUES (?1, ?2, 'delivered', 'pending', 1, ?3, ?3, NULL, ?3)
             ON CONFLICT (instance_name, participant_id) DO UPDATE SET
                 delivery = 'delivered',
                 acceptance = CASE WHEN acceptance IN {FINAL} THEN acceptance
                                   ELSE 'pending' END,
                 attempts = attempts + 1,
                 last_attempt_at = ?3,
                 delivered_at = ?3,
                 last_error = NULL,
                 updated_at = ?3"
    );
    let query = match outcome {
        Ok(()) => sqlx::query(&delivered_sql)
            .bind(instance_name)
            .bind(peer.to_string())
            .bind(now),
        Err(error) => sqlx::query(
            "INSERT INTO workflow_invitation_recipients
             (instance_name, participant_id, delivery, acceptance, attempts,
              last_attempt_at, last_error, updated_at)
             VALUES (?1, ?2, 'failed', 'unknown', 1, ?3, ?4, ?3)
             ON CONFLICT (instance_name, participant_id) DO UPDATE SET
                 delivery = CASE WHEN delivery = 'delivered' THEN delivery
                                 ELSE 'failed' END,
                 attempts = attempts + 1,
                 last_attempt_at = ?3,
                 last_error = ?4,
                 updated_at = ?3",
        )
        .bind(instance_name)
        .bind(peer.to_string())
        .bind(now)
        .bind(error.to_string()),
    };
    query.execute(db).await?;
    Ok(())
}

/// Record what is now known of `peer`'s answer. A final answer already on
/// record stays.
///
/// A pending or final answer proves that the recipient received the
/// invitation, so it also confirms delivery. An absent answer says the
/// recipient holds nothing now, so an earlier delivery no longer counts.
///
/// # Errors
///
/// Returns an error if the write fails, such as when `instance_name` names no
/// run.
pub async fn record_acceptance(
    db: &SqlitePool,
    instance_name: &str,
    peer: &CantonId,
    acceptance: InvitationAcceptance,
    now: i64,
) -> Result {
    let delivery = match acceptance {
        InvitationAcceptance::Pending
        | InvitationAcceptance::Accepted
        | InvitationAcceptance::Declined
        | InvitationAcceptance::Cancelled => Some(InvitationDelivery::Delivered),
        InvitationAcceptance::Absent => Some(InvitationDelivery::NotSent),
        InvitationAcceptance::Unknown => None,
    };
    let sql = format!(
        "INSERT INTO workflow_invitation_recipients
         (instance_name, participant_id, delivery, acceptance, delivered_at, updated_at)
         VALUES (?1, ?2, COALESCE(?4, 'unknown'), ?3,
                 CASE WHEN ?4 = 'delivered' THEN ?5 END, ?5)
         ON CONFLICT (instance_name, participant_id) DO UPDATE SET
             acceptance = ?3,
             delivery = COALESCE(?4, delivery),
             delivered_at = CASE WHEN ?4 = 'delivered' THEN COALESCE(delivered_at, ?5)
                                 ELSE delivered_at END,
             updated_at = ?5
         WHERE acceptance NOT IN {FINAL}"
    );
    sqlx::query(&sql)
        .bind(instance_name)
        .bind(peer.to_string())
        .bind(acceptance.as_str())
        .bind(delivery.map(InvitationDelivery::as_str))
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

/// Forget what is known of each open invitation when a failed run is
/// retried. After a decline, the coordinator tells other peers to drop their
/// invitations. After other failures, this reset is a precaution.
/// Their records no longer say what they hold, so the run card warns until a
/// resend or a status query confirms each invitation again. A final answer
/// stays, so a declined recipient still shows that the run cannot finish.
///
/// # Errors
///
/// Returns an error if the update fails.
pub async fn reopen(db: &SqlitePool, instance_name: &str, now: i64) -> Result {
    sqlx::query(&format!(
        "UPDATE workflow_invitation_recipients
         SET delivery = 'unknown', acceptance = 'unknown', updated_at = ?2
         WHERE instance_name = ?1 AND acceptance NOT IN {FINAL}"
    ))
    .bind(instance_name)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// The recipient records of a run, ordered by participant.
///
/// # Errors
///
/// Returns an error if the read fails. Returns an error if a stored
/// participant ID, delivery or acceptance value does not parse.
pub async fn list(db: &SqlitePool, instance_name: &str) -> Result<Vec<InvitationRecipient>> {
    let rows: Vec<RecipientRow> = sqlx::query_as(
        "SELECT participant_id, delivery, acceptance, attempts, last_attempt_at,
                delivered_at, last_error
         FROM workflow_invitation_recipients
         WHERE instance_name = ?
         ORDER BY participant_id",
    )
    .bind(instance_name)
    .fetch_all(db)
    .await?;
    rows.into_iter().map(RecipientRow::into_domain).collect()
}

#[derive(sqlx::FromRow)]
struct RecipientRow {
    participant_id: String,
    delivery: String,
    acceptance: String,
    attempts: i64,
    last_attempt_at: Option<i64>,
    delivered_at: Option<i64>,
    last_error: Option<String>,
}

impl RecipientRow {
    fn into_domain(self) -> Result<InvitationRecipient> {
        Ok(InvitationRecipient {
            participant_id: CantonId::parse(&self.participant_id)?,
            delivery: self.delivery.parse()?,
            acceptance: self.acceptance.parse()?,
            attempts: self.attempts,
            last_attempt_at: self.last_attempt_at,
            delivered_at: self.delivered_at,
            last_error: self.last_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(fill: char) -> CantonId {
        CantonId::parse(&format!(
            "peer::1220{digest}",
            digest = fill.to_string().repeat(64)
        ))
        .unwrap()
    }

    async fn insert_run(db: &SqlitePool, instance: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES (?, 'Dars', 'Coordinator', 'inprogress', 'WaitingForPeers', 0, 4,
                     '{}', '[]', '[]', 1, 1)",
        )
        .bind(instance)
        .execute(db)
        .await?;
        Ok(())
    }

    async fn only(db: &SqlitePool, instance: &str) -> Result<InvitationRecipient> {
        let mut all = list(db, instance).await?;
        assert_eq!(all.len(), 1, "{all:?}");
        Ok(all.remove(0))
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_delivery_keeps_its_error_until_a_retry_delivers(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let b = peer('b');
        seed(
            &db,
            "run",
            std::slice::from_ref(&b),
            InvitationDelivery::NotSent,
            10,
        )
        .await?;

        record_attempt(&db, "run", &b, Err("connection refused"), 11).await?;
        let failed = only(&db, "run").await?;
        assert_eq!(failed.delivery, InvitationDelivery::Failed);
        assert_eq!(failed.last_error.as_deref(), Some("connection refused"));
        assert_eq!(failed.attempts, 1);
        assert!(failed.needs_attention());

        record_attempt(&db, "run", &b, Ok(()), 12).await?;
        let delivered = only(&db, "run").await?;
        assert_eq!(delivered.delivery, InvitationDelivery::Delivered);
        assert_eq!(delivered.acceptance, InvitationAcceptance::Pending);
        assert_eq!(delivered.last_error, None);
        assert_eq!(delivered.attempts, 2);
        assert_eq!(delivered.delivered_at, Some(12));
        assert!(!delivered.needs_attention());
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_resend_keeps_an_earlier_delivery(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let b = peer('b');
        record_attempt(&db, "run", &b, Ok(()), 11).await?;
        record_attempt(&db, "run", &b, Err("timed out"), 12).await?;

        let recipient = only(&db, "run").await?;
        assert_eq!(recipient.delivery, InvitationDelivery::Delivered);
        assert_eq!(recipient.last_error.as_deref(), Some("timed out"));
        assert_eq!(recipient.delivered_at, Some(11));
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_final_answer_survives_resends_and_queries(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let b = peer('b');
        record_attempt(&db, "run", &b, Ok(()), 11).await?;
        record_acceptance(&db, "run", &b, InvitationAcceptance::Accepted, 12).await?;

        record_attempt(&db, "run", &b, Ok(()), 13).await?;
        record_acceptance(&db, "run", &b, InvitationAcceptance::Absent, 14).await?;
        record_acceptance(&db, "run", &b, InvitationAcceptance::Unknown, 15).await?;

        let recipient = only(&db, "run").await?;
        assert_eq!(recipient.acceptance, InvitationAcceptance::Accepted);
        assert_eq!(recipient.delivery, InvitationDelivery::Delivered);
        assert!(!recipient.needs_attention());
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_absent_answer_withdraws_an_earlier_delivery(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let b = peer('b');
        record_attempt(&db, "run", &b, Ok(()), 11).await?;
        record_acceptance(&db, "run", &b, InvitationAcceptance::Absent, 12).await?;

        let recipient = only(&db, "run").await?;
        assert_eq!(recipient.acceptance, InvitationAcceptance::Absent);
        assert_eq!(recipient.delivery, InvitationDelivery::NotSent);
        assert!(recipient.needs_attention());
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unknown_answer_needs_the_operator(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let b = peer('b');
        seed(
            &db,
            "run",
            std::slice::from_ref(&b),
            InvitationDelivery::Unknown,
            10,
        )
        .await?;
        record_acceptance(&db, "run", &b, InvitationAcceptance::Unknown, 11).await?;

        let recipient = only(&db, "run").await?;
        assert_eq!(recipient.delivery, InvitationDelivery::Unknown);
        assert_eq!(recipient.acceptance, InvitationAcceptance::Unknown);
        assert!(recipient.needs_attention());
        Ok(())
    }

    /// A retried run forgets what is known of each open invitation, so the
    /// card warns. A decline stays, so the card shows the blocker.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_retry_reopens_open_invitations_and_keeps_answers(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        let (declined, pending, accepted) = (peer('b'), peer('c'), peer('d'));
        for p in [&declined, &pending, &accepted] {
            record_attempt(&db, "run", p, Ok(()), 11).await?;
        }
        record_acceptance(&db, "run", &declined, InvitationAcceptance::Declined, 12).await?;
        record_acceptance(&db, "run", &accepted, InvitationAcceptance::Accepted, 12).await?;
        assert!(list(&db, "run").await?.iter().all(|r| !r.needs_attention()));

        reopen(&db, "run", 13).await?;

        let records = list(&db, "run").await?;
        let by_peer = |p: &CantonId| records.iter().find(|r| &r.participant_id == p).unwrap();
        assert_eq!(
            by_peer(&declined).acceptance,
            InvitationAcceptance::Declined
        );
        assert_eq!(
            by_peer(&accepted).acceptance,
            InvitationAcceptance::Accepted
        );
        let reopened = by_peer(&pending);
        assert_eq!(reopened.delivery, InvitationDelivery::Unknown);
        assert_eq!(reopened.acceptance, InvitationAcceptance::Unknown);
        assert!(reopened.needs_attention());
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn records_go_with_their_run(db: SqlitePool) -> Result {
        insert_run(&db, "run").await?;
        record_attempt(&db, "run", &peer('b'), Ok(()), 11).await?;
        sqlx::query("DELETE FROM workflow_runs WHERE instance_name = 'run'")
            .execute(&db)
            .await?;
        assert!(list(&db, "run").await?.is_empty());
        Ok(())
    }
}
