//! Governance mediator timeouts and hidden confirmations.

use sqlx::SqlitePool;

use super::fixtures::qid;
use crate::{
    db::{
        schema::{SchemaRead, SchemaWrite},
        sqlite::connect::MIGRATOR,
    },
    error::Result,
};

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
