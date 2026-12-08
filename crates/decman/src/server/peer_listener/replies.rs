//! DAR and chunked replies to peers.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, PoisonError},
    time::Instant,
};

use anyhow::{Context, bail};
use hyper::{Body, Response};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Semaphore};

use crate::{
    db::schema::SchemaRead,
    error::Result,
    noise::{CHUNK_SIZE, MAX_CHUNKED_TOTAL_SIZE, MAX_PAYLOAD_SIZE, Message, MessageType},
    server::{
        RequestDarPayload, WorkflowKind,
        state::{PEER_CHUNK_CACHE_TTL, PeerChunkCache},
    },
    utils, workflow,
};

/// Read one DAR of a Dars run for a peer that run invited, so its operator can
/// look at the DAR before accepting. Everything is checked against the run the
/// coordinator actually started: an uninvited peer, another kind of run, or a
/// name that no longer matches the offered index gets nothing.
pub(super) async fn dar_for_invited_peer(
    db: &SqlitePool,
    sender: Option<&str>,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let request: RequestDarPayload =
        serde_json::from_slice(payload).context("malformed RequestDar payload")?;
    let sender = sender.context("the caller is not a known peer")?;

    let run = db
        .get_workflow_run(&request.workflow_instance)
        .await?
        .with_context(|| format!("no run named {}", request.workflow_instance))?;
    if run.kind != WorkflowKind::Dars {
        bail!("run {} does not distribute DARs", request.workflow_instance);
    }
    if !run.expected_peers.iter().any(|p| p.to_string() == sender) {
        bail!("{sender} was not invited to {}", request.workflow_instance);
    }

    let config: workflow::DarsConfig = serde_json::from_str(&run.config_json)
        .with_context(|| format!("unreadable config for {}", request.workflow_instance))?;
    let file = config
        .dar_files
        .get(request.index)
        .with_context(|| format!("run has no DAR at index {}", request.index))?;
    if file.filename != request.filename {
        bail!(
            "DAR {} of this run is {}, not {}",
            request.index,
            file.filename,
            request.filename
        );
    }
    // The bundle is sorted by name, so the DAR is found by its name and hash
    // rather than by its index. The hash also tells apart two DARs with one
    // name.
    BUNDLE_READS
        .read(
            db,
            sender,
            &request.workflow_instance,
            &file.filename,
            &file.hash,
        )
        .await?
        .with_context(|| format!("the stored DARs of this run lack {}", file.filename))
}

/// The reads of stored DAR bundles that `RequestDar` answers make.
static BUNDLE_READS: LazyLock<BundleReads> = LazyLock::new(|| BundleReads::new(2));

/// Reads of stored DAR bundles, a few at a time and one per peer.
///
/// A bundle can take most of the request-body limit, so at most `permits`
/// reads hold one in memory at once. A further read waits until one of them
/// ends. This happens when several peers or invitation previews ask at once.
/// Each peer holds at most one place in that wait, so a peer that sends many
/// requests at once delays only itself.
struct BundleReads {
    permits: Semaphore,
    peers: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl BundleReads {
    fn new(permits: usize) -> Self {
        Self {
            permits: Semaphore::new(permits),
            peers: std::sync::Mutex::default(),
        }
    }

    /// The DAR named `filename` whose SHA-256 is `hash`, from the stored
    /// bundle of run `instance`, read for `peer`. Only that DAR is hashed and
    /// copied out of the bundle.
    async fn read(
        &self,
        db: &SqlitePool,
        peer: &str,
        instance: &str,
        filename: &str,
        hash: &str,
    ) -> Result<Option<Vec<u8>>> {
        let turn = {
            let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
            // Only the map holds an idle peer's entry, so the map stays as
            // small as the reads in progress.
            peers.retain(|_, turn| Arc::strong_count(turn) > 1);
            Arc::clone(peers.entry(peer.to_owned()).or_default())
        };
        let _turn = turn.lock().await;
        let _read = self
            .permits
            .acquire()
            .await
            .context("bundle reads are closed")?;
        let bundle = workflow::dars::load_bundle(db, instance).await?;
        Ok(utils::file_slices(&bundle)?
            .into_iter()
            .find(|(name, data)| *name == filename && workflow::validation::hash_dar(data) == hash)
            .map(|(_, data)| data.to_vec()))
    }
}

/// Answer a peer request with `payload`: inline while it fits one Noise frame,
/// otherwise cached per peer and announced as a chunked transfer the peer pulls
/// with `GetChunk`. `what` names the payload in the logs.
pub(super) async fn peer_payload_response(
    payload: Vec<u8>,
    peer_pubkey_hex: Option<&str>,
    cache: &PeerChunkCache,
    what: &str,
) -> Response<Body> {
    let inline = |payload: Vec<u8>| {
        Response::new(Body::from(
            Message::new(MessageType::Data, payload).to_bytes(),
        ))
    };

    if payload.len() <= MAX_PAYLOAD_SIZE {
        return inline(payload);
    }

    // Without a peer pubkey there is nowhere to key the cache. Send it whole
    // anyway: it will fail at the transport, but the log says why.
    let Some(pk) = peer_pubkey_hex else {
        tracing::warn!(
            "Cannot chunk {what} of {} bytes (> {} chunk threshold): the peer is \
             unidentified. Sending it unchunked anyway; it may fail at the transport.",
            payload.len(),
            MAX_PAYLOAD_SIZE,
        );
        return inline(payload);
    };

    // A size that does not fit the metadata is far above any limit.
    let total_size = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let chunk_count = u32::try_from(payload.len().div_ceil(CHUNK_SIZE)).unwrap_or(u32::MAX);
    // Above the client's `MAX_CHUNKED_TOTAL_SIZE`, the announcement alone
    // tells the client the size, and the client refuses it before it fetches
    // a chunk. Nothing is cached, so the per-peer cache stays bounded.
    if payload.len() > MAX_CHUNKED_TOTAL_SIZE {
        tracing::warn!(
            "Announcing only the size of {what} to peer {pk}: {} bytes, above the \
             chunked cap of {}",
            payload.len(),
            MAX_CHUNKED_TOTAL_SIZE,
        );
    } else {
        tracing::info!("Serving {what} to peer {pk} as {chunk_count} chunks ({total_size} bytes)");
        let mut cache = cache.lock().await;
        cache.retain(|_, (_, t)| t.elapsed() < PEER_CHUNK_CACHE_TTL);
        cache.insert(pk.to_owned(), (payload, Instant::now()));
    }

    // ChunkedCommand metadata: [Data:2][total_size:4][chunk_count:4]. The type
    // is what the client reconstitutes the assembled payload as.
    let mut meta = Vec::with_capacity(10);
    meta.extend_from_slice(&MessageType::Data.to_u16().to_be_bytes());
    meta.extend_from_slice(&total_size.to_be_bytes());
    meta.extend_from_slice(&chunk_count.to_be_bytes());

    Response::new(Body::from(
        Message::new(MessageType::ChunkedCommand, meta).to_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    mod serving_a_dar_to_a_peer {
        use std::{
            sync::{Arc, PoisonError},
            time::Duration,
        };

        use super::super::super::test_support::{DAR, dars_run, pid, save};
        use super::super::{
            BundleReads, PeerChunkCache, dar_for_invited_peer, peer_payload_response,
        };
        use crate::{
            db::MIGRATOR,
            noise::{
                CHUNK_SIZE, MAX_CHUNKED_TOTAL_SIZE, Message, MessageType, NoiseError,
                check_chunked_metadata, parse_chunked_command_metadata,
            },
            server::types::{RequestDarPayload, WorkflowRun},
            workflow::{
                DarListing, DarsConfig, bundle_of,
                storage::{WorkflowStorage, artifact_kinds},
                validation::hash_dar,
            },
        };
        use sqlx::SqlitePool;

        /// Save a DAR run from [`dars_run`] with the bundle its coordinator stores.
        async fn save_dars(pool: &SqlitePool, run: &WorkflowRun) -> anyhow::Result<()> {
            save(pool, run).await?;
            pool.write_artifact(
                &run.instance_name,
                artifact_kinds::DARS_BUNDLE,
                None,
                &bundle_of(vec![("app.dar".to_string(), DAR.to_vec())]),
            )
            .await?;
            Ok(())
        }

        fn ask(instance: &str, index: usize, filename: &str) -> anyhow::Result<Vec<u8>> {
            Ok(serde_json::to_vec(&RequestDarPayload {
                workflow_instance: instance.to_string(),
                index,
                filename: filename.to_string(),
            })?)
        }

        #[sqlx::test(migrator = "MIGRATOR")]
        async fn an_invited_peer_reads_the_dar(pool: SqlitePool) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            save_dars(&pool, &dars_run("dars-1", vec![invited.clone()])?).await?;

            let served = dar_for_invited_peer(
                &pool,
                Some(&invited.to_string()),
                &ask("dars-1", 0, "app.dar")?,
            )
            .await?;

            assert_eq!(served, DAR);
            Ok(())
        }

        /// The bundle is sorted by name, but the index follows the invitation.
        /// Each index must still serve the DAR the invitation named there.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn each_index_serves_its_own_dar_whatever_the_bundle_order(
            pool: SqlitePool,
        ) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            let files = vec![
                ("z.dar".to_string(), b"last by name".to_vec()),
                ("a.dar".to_string(), b"first by name".to_vec()),
            ];
            let mut run = dars_run("dars-2", vec![invited.clone()])?;
            run.config_json = serde_json::to_string(&DarsConfig {
                dar_files: files
                    .iter()
                    .map(|(name, data)| DarListing::of(name, data))
                    .collect(),
                peer_ids: vec![invited.clone()],
                instance_name: "dars-2".to_string(),
            })?;
            save(&pool, &run).await?;
            pool.write_artifact(
                "dars-2",
                artifact_kinds::DARS_BUNDLE,
                None,
                &bundle_of(files),
            )
            .await?;

            for (index, name, expected) in
                [(0, "z.dar", "last by name"), (1, "a.dar", "first by name")]
            {
                let served = dar_for_invited_peer(
                    &pool,
                    Some(&invited.to_string()),
                    &ask("dars-2", index, name)?,
                )
                .await?;
                assert_eq!(served, expected.as_bytes(), "index {index}");
            }
            Ok(())
        }

        /// The gate this endpoint exists for: the DAR is readable before the
        /// peer accepts, so nothing but the invite list says who may read it.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn an_uninvited_peer_gets_nothing(pool: SqlitePool) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            let stranger = pid("validator-9", 0xbb)?;
            save_dars(&pool, &dars_run("dars-1", vec![invited])?).await?;

            match dar_for_invited_peer(
                &pool,
                Some(&stranger.to_string()),
                &ask("dars-1", 0, "app.dar")?,
            )
            .await
            {
                Ok(_) => panic!("a stranger must not read the DAR"),
                Err(e) => assert!(e.to_string().contains("was not invited"), "{e}"),
            }
            Ok(())
        }

        #[sqlx::test(migrator = "MIGRATOR")]
        async fn an_unidentified_caller_gets_nothing(pool: SqlitePool) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            save_dars(&pool, &dars_run("dars-1", vec![invited])?).await?;

            let refused = dar_for_invited_peer(&pool, None, &ask("dars-1", 0, "app.dar")?).await;

            assert!(refused.is_err(), "an unidentified caller must not read it");
            Ok(())
        }

        /// The index picks the DAR and the name comes from the same invite, so
        /// a request where they disagree is stale or forged either way.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn a_name_that_does_not_match_the_index_is_refused(
            pool: SqlitePool,
        ) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            save_dars(&pool, &dars_run("dars-1", vec![invited.clone()])?).await?;

            match dar_for_invited_peer(
                &pool,
                Some(&invited.to_string()),
                &ask("dars-1", 0, "something-else.dar")?,
            )
            .await
            {
                Ok(_) => panic!("a name that does not match the index must be refused"),
                Err(e) => assert!(e.to_string().contains("something-else.dar"), "{e}"),
            }
            Ok(())
        }

        #[sqlx::test(migrator = "MIGRATOR")]
        async fn an_index_past_the_end_is_refused(pool: SqlitePool) -> anyhow::Result<()> {
            let invited = pid("validator-1", 0xaa)?;
            save_dars(&pool, &dars_run("dars-1", vec![invited.clone()])?).await?;

            let refused = dar_for_invited_peer(
                &pool,
                Some(&invited.to_string()),
                &ask("dars-1", 7, "app.dar")?,
            )
            .await;

            assert!(refused.is_err(), "there is no DAR at index 7");
            Ok(())
        }

        /// What `peer_payload_response` announces for `size` bytes, and how
        /// many payloads it left in the per-peer cache.
        async fn announce(size: usize) -> anyhow::Result<((MessageType, usize, usize), usize)> {
            let cache = PeerChunkCache::default();
            let response =
                peer_payload_response(vec![7; size], Some("peer-key"), &cache, "the requested DAR")
                    .await;
            assert_eq!(response.status(), hyper::StatusCode::OK);
            let body = hyper::body::to_bytes(response.into_body()).await?;
            let message = Message::from_bytes(&body)?;
            assert_eq!(message.msg_type, MessageType::ChunkedCommand);
            let announced = parse_chunked_command_metadata(&message.payload)?;
            let cached = cache.lock().await.len();
            Ok((announced, cached))
        }

        /// The peer reads the size from the announcement and names the DAR,
        /// its size and the limit. An empty 500 told it nothing.
        #[tokio::test]
        async fn a_dar_above_the_chunked_limit_is_announced_but_not_cached() -> anyhow::Result<()> {
            let size = MAX_CHUNKED_TOTAL_SIZE + 1;

            let ((kind, announced, chunks), cached) = announce(size).await?;

            assert_eq!(kind, MessageType::Data);
            assert_eq!(announced, size);
            assert_eq!(chunks, size.div_ceil(CHUNK_SIZE));
            assert!(
                matches!(
                    check_chunked_metadata(announced, chunks),
                    Err(NoiseError::PayloadTooLarge { size: s, limit })
                        if s == size && limit == MAX_CHUNKED_TOTAL_SIZE
                ),
                "the peer must refuse the announcement by its size"
            );
            assert_eq!(cached, 0, "a DAR no peer can fetch must not be cached");
            Ok(())
        }

        #[tokio::test]
        async fn a_dar_at_the_chunked_limit_is_cached_for_its_chunks() -> anyhow::Result<()> {
            let ((_, announced, chunks), cached) = announce(MAX_CHUNKED_TOTAL_SIZE).await?;

            assert_eq!(announced, MAX_CHUNKED_TOTAL_SIZE);
            assert!(check_chunked_metadata(announced, chunks).is_ok());
            assert_eq!(cached, 1);
            Ok(())
        }

        /// Each read holds a whole bundle in memory, so a read waits while
        /// every permit is taken.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn a_bundle_read_waits_for_a_free_permit(pool: SqlitePool) -> anyhow::Result<()> {
            save_dars(&pool, &dars_run("dars-1", Vec::new())?).await?;
            let hash = hash_dar(DAR);
            let reads = BundleReads::new(1);

            let taken = reads.permits.acquire().await?;
            let waiting = tokio::time::timeout(
                Duration::from_millis(200),
                reads.read(&pool, "peer-a", "dars-1", "app.dar", &hash),
            )
            .await;
            assert!(waiting.is_err(), "a read must wait while no permit is free");

            drop(taken);
            let read = reads
                .read(&pool, "peer-a", "dars-1", "app.dar", &hash)
                .await?;
            assert_eq!(read.as_deref(), Some(DAR));
            Ok(())
        }

        /// A peer that sends a second request before its first ends waits
        /// behind every other peer that already waits.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn a_peer_holds_one_place_in_the_read_queue(pool: SqlitePool) -> anyhow::Result<()> {
            save_dars(&pool, &dars_run("dars-1", Vec::new())?).await?;
            let hash = hash_dar(DAR);
            let reads = Arc::new(BundleReads::new(1));
            let done = Arc::new(std::sync::Mutex::new(Vec::new()));

            let taken = reads.permits.acquire().await?;
            let mut tasks = Vec::new();
            for (label, peer) in [("a1", "peer-a"), ("a2", "peer-a"), ("b1", "peer-b")] {
                let (reads, done, pool, hash) =
                    (reads.clone(), done.clone(), pool.clone(), hash.clone());
                tasks.push(tokio::spawn(async move {
                    let read = reads.read(&pool, peer, "dars-1", "app.dar", &hash).await;
                    done.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(label);
                    read
                }));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            drop(taken);
            for task in tasks {
                assert_eq!(task.await??.as_deref(), Some(DAR));
            }

            let order = done.lock().unwrap_or_else(PoisonError::into_inner).clone();
            assert_eq!(order, vec!["a1", "b1", "a2"]);
            Ok(())
        }

        /// A read returns the DAR with the asked name and hash, and nothing
        /// when either does not match a DAR of the bundle.
        #[sqlx::test(migrator = "MIGRATOR")]
        async fn a_bundle_read_returns_only_the_dar_with_the_name_and_hash(
            pool: SqlitePool,
        ) -> anyhow::Result<()> {
            save(&pool, &dars_run("dars-2", Vec::new())?).await?;
            let files = vec![
                ("a.dar".to_string(), b"first".to_vec()),
                ("b.dar".to_string(), b"second".to_vec()),
            ];
            pool.write_artifact(
                "dars-2",
                artifact_kinds::DARS_BUNDLE,
                None,
                &bundle_of(files),
            )
            .await?;
            let reads = BundleReads::new(1);
            let (second, third) = (hash_dar(b"second"), hash_dar(b"third"));

            let found = reads
                .read(&pool, "peer-a", "dars-2", "b.dar", &second)
                .await?;
            let absent = reads
                .read(&pool, "peer-a", "dars-2", "b.dar", &third)
                .await?;
            let misnamed = reads
                .read(&pool, "peer-a", "dars-2", "a.dar", &second)
                .await?;

            assert_eq!(found.as_deref(), Some(&b"second"[..]));
            assert_eq!(absent, None);
            assert_eq!(misnamed, None);
            Ok(())
        }
    }
}
