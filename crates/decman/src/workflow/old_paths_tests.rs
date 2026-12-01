//! Old module paths that the phase-2 split keeps as `pub use` re-exports.
//!
//! The split moved these items into smaller files. Callers outside a split
//! module already pin most old paths, because they would stop compiling.
//! This file pins the rest. Each test reaches its items by the old path, so a
//! lost re-export fails to compile here.

use sqlx::SqlitePool;

use crate::error::Result;

async fn insert_run(db: &SqlitePool, instance_name: &str) -> Result {
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
         VALUES (?, 'AddParty', 'Peer', 'inprogress', 'Active', 0, 1,
                 '{}', '[]', '[]', 0, 0)",
    )
    .bind(instance_name)
    .execute(db)
    .await?;
    Ok(())
}

/// An ACS transfer records its progress where the run card reads it back.
/// A later sample replaces the earlier one, and a counter too large for the
/// column is capped. The record is best effort: a run with no row cannot
/// hold a sample, and the call still returns.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn acs_progress_is_recorded_where_the_run_card_reads_it(db: SqlitePool) -> Result {
    use anyhow::Context;
    use common::types::{AcsTransferDirection, AcsTransferProgress};

    use crate::workflow::{
        party_replication::acs::record_acs_progress,
        storage::{WorkflowStorage, artifact_kinds::ADD_PARTY_ACS_PROGRESS},
    };

    let read = |instance_name: &'static str| {
        let db = db.clone();
        async move {
            db.read_artifact(instance_name, ADD_PARTY_ACS_PROGRESS, None)
                .await?
                .map(|raw| serde_json::from_slice::<AcsTransferProgress>(&raw))
                .transpose()
                .context("the progress sample does not decode")
        }
    };
    insert_run(&db, "run").await?;

    let before = chrono::Utc::now().timestamp_millis();
    record_acs_progress(&db, "run", AcsTransferDirection::Import, 3 << 20, 2, 1_000).await;
    let after = chrono::Utc::now().timestamp_millis();

    let sample = read("run").await?.context("no progress sample")?;
    assert_eq!(sample.direction, AcsTransferDirection::Import);
    assert_eq!((sample.bytes, sample.block), (3 << 20, 2));
    assert_eq!(sample.started_at_ms, 1_000);
    assert!(
        (before..=after).contains(&sample.updated_at_ms),
        "the sample time {} is not the time of the call",
        sample.updated_at_ms
    );

    record_acs_progress(
        &db,
        "run",
        AcsTransferDirection::Export,
        u64::MAX,
        u64::MAX,
        2_000,
    )
    .await;
    let sample = read("run").await?.context("no progress sample")?;
    assert_eq!(sample.direction, AcsTransferDirection::Export);
    assert_eq!((sample.bytes, sample.block), (i64::MAX, i64::MAX));
    assert_eq!(sample.started_at_ms, 2_000);

    record_acs_progress(&db, "gone", AcsTransferDirection::Import, 1, 1, 0).await;
    assert!(read("gone").await?.is_none());
    Ok(())
}
