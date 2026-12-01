//! Opening the database the way the binary does at boot.
//!
//! The other store tests get their pool from `sqlx::test`, which never calls
//! `connect`. These tests open a real file through the public `crate::db`
//! path, so they cover the options the binary runs with.

use sqlx::{Row, Sqlite, SqlitePool, pool::PoolConnection};

use crate::{
    db::{MIGRATOR, connect, repair_migration_checksums},
    error::Result,
    workflow::storage::{WorkflowStorage, artifact_kinds},
};

/// The pragmas one pooled connection runs with.
async fn pragmas(connection: &mut PoolConnection<Sqlite>) -> Result<(i64, String, i64)> {
    let foreign_keys: i64 = sqlx::query("PRAGMA foreign_keys")
        .fetch_one(&mut **connection)
        .await?
        .try_get(0)?;
    let journal_mode: String = sqlx::query("PRAGMA journal_mode")
        .fetch_one(&mut **connection)
        .await?
        .try_get(0)?;
    let busy_timeout: i64 = sqlx::query("PRAGMA busy_timeout")
        .fetch_one(&mut **connection)
        .await?
        .try_get(0)?;
    Ok((foreign_keys, journal_mode, busy_timeout))
}

/// A first boot creates the data directory and the file. Every pooled
/// connection enforces foreign keys, writes through the WAL and waits 30
/// seconds for a lock, because the schema's cascades and the concurrent
/// workflow writers rely on those settings.
#[tokio::test]
async fn connect_creates_the_database_with_cascades_wal_and_a_busy_timeout() -> Result {
    let root = tempfile::tempdir()?;
    let db_path = root.path().join("not-yet").join("decman.db");

    let pool = connect(&db_path).await?;

    assert!(
        db_path.is_file(),
        "connect did not create the database file"
    );
    // Two connections at once, so the check covers more than the first one.
    let mut first = pool.acquire().await?;
    let mut second = pool.acquire().await?;
    for connection in [&mut first, &mut second] {
        assert_eq!(pragmas(connection).await?, (1, "wal".to_string(), 30_000));
    }
    drop((first, second));
    pool.close().await;
    Ok(())
}

/// Boot repairs checksums and then migrates a fresh file. Every migration
/// must apply, and a deleted run must take its artifacts with it.
#[tokio::test]
async fn a_fresh_database_migrates_fully_and_cascades_deletes() -> Result {
    let root = tempfile::tempdir()?;
    let pool: SqlitePool = connect(&root.path().join("decman.db")).await?;

    repair_migration_checksums(&pool).await?;
    MIGRATOR.run(&pool).await?;

    let expected = MIGRATOR
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
        .count();
    let (applied,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(&pool)
        .await?;
    assert_eq!(usize::try_from(applied)?, expected);

    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
         VALUES ('run', 'Kick', 'Coordinator', 'inprogress', 'SubmitKick', 4, 7,
                 '{}', '[]', '[]', 0, 0)",
    )
    .execute(&pool)
    .await?;
    pool.write_artifact("run", artifact_kinds::ADD_PARTY_ACS_PROGRESS, None, b"{}")
        .await?;

    sqlx::query("DELETE FROM workflow_runs WHERE instance_name = 'run'")
        .execute(&pool)
        .await?;

    let (left,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM workflow_artifacts")
        .fetch_one(&pool)
        .await?;
    assert_eq!(left, 0, "a deleted run left its artifacts behind");
    pool.close().await;
    Ok(())
}
