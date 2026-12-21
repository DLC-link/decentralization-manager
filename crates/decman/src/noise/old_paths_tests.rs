//! Old module paths that the phase-2 split of `noise/server.rs` keeps as
//! `pub use` re-exports. Each test reaches its item by the old path, so a
//! lost re-export fails to compile here.

use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    db::{
        rows::DecPartyRow,
        schema::{Commitable, SchemaWrite},
    },
    noise::server::lookup_party_threshold,
};

fn party(tag: &str) -> anyhow::Result<CantonId> {
    CantonId::parse(&format!("gov::1220{digest}", digest = tag.repeat(32)))
}

async fn cache_party(db: &SqlitePool, party: &CantonId, threshold: i64) -> anyhow::Result<()> {
    let mut tx = db.begin_transaction().await?;
    tx.upsert_dec_party(&DecPartyRow {
        party_id: party.to_string(),
        prefix: party.prefix.clone(),
        threshold,
        updated_at: 0,
        my_owner_key: None,
        confirmation_threshold: None,
    })
    .await?;
    Commitable::commit(tx).await?;
    Ok(())
}

/// The contracts coordinator reads a party's signing threshold by this path,
/// and skips the peer wait only when it is 1. The threshold is the cached row
/// of that exact party, not of another party with the same prefix. A party
/// the cache does not hold, a threshold below 1, or a failed read gives none,
/// so the caller waits for every peer.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_party_threshold_comes_from_that_partys_cached_row(
    db: SqlitePool,
) -> anyhow::Result<()> {
    let one_of_n = party("aa")?;
    let two_of_n = party("bb")?;
    let zero = party("cc")?;
    let negative = party("dd")?;
    let uncached = party("ee")?;
    cache_party(&db, &one_of_n, 1).await?;
    cache_party(&db, &two_of_n, 2).await?;
    cache_party(&db, &zero, 0).await?;
    cache_party(&db, &negative, -1).await?;

    assert_eq!(lookup_party_threshold(&db, &one_of_n).await, Some(1));
    assert_eq!(lookup_party_threshold(&db, &two_of_n).await, Some(2));
    assert_eq!(lookup_party_threshold(&db, &zero).await, None);
    assert_eq!(lookup_party_threshold(&db, &negative).await, None);
    assert_eq!(lookup_party_threshold(&db, &uncached).await, None);

    db.close().await;
    assert_eq!(lookup_party_threshold(&db, &one_of_n).await, None);
    Ok(())
}
