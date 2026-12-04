use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use actix_web::{HttpRequest, HttpResponse, Responder, delete, get, web};
use canton_proto_rs::com::digitalasset::canton::{
    admin::participant::v30::{ListPackagesRequest, package_service_client::PackageServiceClient},
    crypto::{
        admin::v30::{
            ListMyKeysRequest, private_key_metadata, vault_service_client::VaultServiceClient,
        },
        v30::public_key,
    },
    protocol::v30::{DecentralizedNamespaceDefinition, PartyToParticipant},
    topology::admin::v30::{
        BaseQuery, ListDecentralizedNamespaceDefinitionRequest, ListNamespaceDelegationRequest,
        ListPartiesRequest, ListPartyToParticipantRequest, StoreId, Synchronizer, base_query,
        list_namespace_delegation_response::result::Item as NsDelegationItem, store_id,
        synchronizer, topology_aggregation_service_client::TopologyAggregationServiceClient,
        topology_manager_read_service_client::TopologyManagerReadServiceClient,
    },
};
use chrono::Utc;
use serde::Deserialize;
use sqlx::SqlitePool;

use super::token_standard::fetch_dso_info;

use crate::{
    auth::WorkflowAuth,
    canton_id::{CantonId, Fingerprint},
    config::{NetworkConfig, NodeConfig, PartyCredentials, Peer, default_package_config},
    db::{
        rows::{
            DecPartyContractRow, DecPartyOwnerRow, DecPartyParticipantRow, DecPartyRow,
            DecPartyTopologyVersion, OwnerKeyRefusal,
        },
        schema::{Commitable, SchemaRead, SchemaWrite},
    },
    error::Result,
    noise::{
        Message, MessageType, NoiseError, NoiseKeypair, WIRE_VERSION, parse_public_key,
        send_noise_message, send_noise_message_with_retry,
    },
    server::{
        AppState, former_parties,
        health::classify_health_reply,
        middleware::require_admin,
        package_inventory::{TopologyReader, expected_splice_versions, fetch_vetted_packages},
        queries::{
            contract_templates_all, fetch_package_versions, get_contracts, get_party_metadata,
            rules_templates, sort_contracts,
        },
        types::{
            ConnectionStatus, ContractInfo, DecentralizedPartiesResponse, DecentralizedParty,
            ErrorResponse, ExpectedVersionsResponse, NonHostingOwner, PackageInfo, ParticipantInfo,
            ParticipantStatus, ParticipantsStatusResponse, PeerErrorKind, PeerPackageComparison,
            PeerPackageResult, Permission, ResponseSource, VettedPackageInfo,
            permission_from_proto,
        },
    },
    utils,
    workflow::topology,
};

/// How many parties [`fetch_decentralized_parties`] reads at once.
///
/// The read used to await one future per hosted party together, so peak memory
/// scaled with the number of parties: each in-flight future holds an ACS read's
/// results and its gRPC buffers. A node hosting 213 parties ran 213 of those
/// concurrently and was OOMKilled at a 2Gi limit (#415). Bounding the
/// concurrency makes the peak track this number instead.
///
/// Small on purpose: the work is dominated by waiting on the participant, and
/// the node shares a 500m CPU limit with everything else it serves.
const PARTY_READ_CONCURRENCY: usize = 8;

/// How long a completed party discovery answers requests before another one
/// runs, whether it found parties or not.
const PARTIES_CACHE_TTL_SECS: i64 = 60;

/// How long a request waits on another request's in-flight discovery before it
/// answers without data.
const SINGLE_FLIGHT_WAIT: Duration = Duration::from_secs(3);

/// How many Canton discoveries may run at once, across every prefix.
///
/// Per-prefix single-flight does not bound this on its own: `prefix` comes from
/// the request, so a burst of distinct values would each start their own
/// discovery and put the concurrent load back on the participant.
pub(crate) const MAX_CONCURRENT_DISCOVERIES: usize = 4;

/// Deadline for a single topology read.
///
/// Canton applies no deadline of its own, so a read the participant cannot
/// answer quickly holds the request open indefinitely, well past any gateway
/// timeout in front of it, and every retry stacks another one on the
/// participant.
const TOPOLOGY_READ_TIMEOUT: Duration = Duration::from_secs(60);

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// Longest accepted `prefix`.
///
/// Wide enough for a whole party ID, identifier plus delimiter plus namespace,
/// so no legal filter is refused: a Canton identifier alone runs to 185
/// characters. It is a bound because the value keys an in-memory map.
const MAX_PREFIX_LEN: usize = 255;

/// Cap on distinct prefixes tracked in `AppState::discovery_completed`.
const MAX_TRACKED_PREFIXES: usize = 1024;

/// Whether something recorded at `at` is still within the cache TTL.
///
/// `None` is never fresh. Neither is a timestamp ahead of `now`: the clock
/// moved backwards after it was written, and treating a negative age as fresh
/// would pin the answer until the clock caught up.
fn is_within_ttl(at: Option<i64>, now: i64) -> bool {
    at.is_some_and(|at| (0..=PARTIES_CACHE_TTL_SECS).contains(&(now - at)))
}

/// Total wall clock one guarded discovery may take.
///
/// The permit is held for the whole of it, and the per-party contract and
/// metadata reads carry no deadline of their own, so without this a handful of
/// stalled Ledger API calls would hold every permit and turn each later
/// discovery into a 503. Generous on purpose: a cold fetch of 213 parties
/// measured 2m54s, almost all of it those reads.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(300);

/// Drop expired entries, then the oldest, until `map` is under its cap.
///
/// Both prefix-keyed maps need this: `prefix` comes from the request, so an
/// unbounded one grows on demand. Eviction takes the oldest rather than
/// clearing, so a stream of unique prefixes cannot flush the entries real ones
/// depend on.
fn prune_and_cap<V: Copy>(map: &mut HashMap<String, V>, now: i64, at: impl Fn(&V) -> i64) {
    map.retain(|_, value| is_within_ttl(Some(at(value)), now));

    while map.len() >= MAX_TRACKED_PREFIXES {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, value)| at(value))
            .map(|(prefix, _)| prefix.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
}

/// Whether a discovery completed for a prefix while a waiter was waiting.
///
/// Only a present, higher count counts. An entry that has gone missing means
/// eviction, not completion, and must never read as success: a waiter would
/// otherwise take the eviction as proof that fresh rows had been written.
fn discovery_completed_since(entry: Option<u64>, current: Option<u64>) -> bool {
    match (entry, current) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(entry), Some(current)) => current > entry,
    }
}

/// Record that a discovery completed for `prefix`.
///
/// Only an empty result is marked. That is the one case the `dec_parties` cache
/// cannot represent, and marking a non-empty result would let a request
/// arriving before the cache write answer empty for the whole TTL.
///
/// A non-empty result clears any standing mark instead of leaving it: the
/// cached rows are the answer from that point, and if their write fails the
/// next request has to retry rather than read a stale mark as an empty result.
///
/// Expired entries go on the way in and the map is capped, because `prefix`
/// comes from the request.
async fn record_discovery(
    completed: &Arc<tokio::sync::RwLock<HashMap<String, i64>>>,
    prefix: &str,
    parties: &[DecentralizedParty],
) {
    let now = now_secs();
    let mut completed = completed.write().await;

    if !parties.is_empty() {
        completed.remove(prefix);
        return;
    }

    // Re-stamping a prefix already tracked replaces its entry rather than
    // growing the map, so it must not cost another prefix its place.
    if !completed.contains_key(prefix) {
        prune_and_cap(&mut completed, now, |at| *at);
    }

    completed.insert(prefix.to_string(), now);
}

/// The shared bound every discovery runs under.
///
/// Cloned out of [`AppState`] so a background task can carry it without the
/// whole state. Calling [`fetch_decentralized_parties`] directly skips the
/// bound: two discoveries for one prefix then write the cache in an undefined
/// order, and the advertised concurrency cap stops meaning anything.
#[derive(Clone)]
pub(crate) struct DiscoveryGate {
    claims: Arc<tokio::sync::RwLock<HashSet<String>>>,
    permits: Arc<tokio::sync::Semaphore>,
    completed: Arc<tokio::sync::RwLock<HashMap<String, i64>>>,
    generations: Arc<tokio::sync::RwLock<HashMap<String, (u64, i64)>>>,
}

impl DiscoveryGate {
    /// The gate the HTTP paths and every background task share.
    pub(crate) fn of(state: &AppState) -> Self {
        Self {
            claims: state.refreshing_prefixes.clone(),
            permits: state.discovery_permits.clone(),
            completed: state.discovery_completed.clone(),
            generations: state.discovery_generations.clone(),
        }
    }
}

/// What a guarded discovery did.
pub(crate) enum Discovery {
    /// It ran, and the cache now holds this.
    Done(DecentralizedPartiesResponse),
    /// Another discovery for this prefix was already running.
    InFlight,
    /// Another discovery for this prefix finished while this one queued for
    /// capacity, so the cache already holds a fresh answer.
    Superseded,
    /// Every discovery permit was taken.
    AtCapacity,
    /// Canton refused or timed out.
    Failed(anyhow::Error),
}

/// Run one discovery for `prefix`, under the per-prefix claim and the global
/// bound, and leave the result recorded and cached.
///
/// Every entry point goes through here: the request path, the stale-cache
/// refresh, the startup sync and the post-workflow refreshes.
///
/// Three steps, in this order for a reason. Reading the claim first keeps a
/// duplicate from ever holding a permit while it waits. Taking the permit
/// before claiming keeps the claim set bounded by the permit count, since
/// `prefix` can come from a request and a burst of distinct values would
/// otherwise each add an entry and sit there. Recording and caching before the
/// release closes the window where a request that had seen neither could claim
/// the prefix and repeat the read.
pub(crate) async fn discover_and_cache(
    gate: &DiscoveryGate,
    config: &NodeConfig,
    db: &SqlitePool,
    prefix: &str,
    auth: Option<WorkflowAuth>,
    party_credentials: &[PartyCredentials],
    opts: PartyReadOpts,
) -> Discovery {
    // A targeted read answers a different question from the cached snapshot,
    // so it neither claims the prefix nor writes the cache: single-flighting
    // the two together would hand a windowed request the whole cached list.
    // It still takes a permit, because it is a Canton read, and a heavier one
    // when it pulls contracts.
    if !opts.is_cacheable() {
        let Ok(Ok(_permit)) = tokio::time::timeout(
            SINGLE_FLIGHT_WAIT,
            Arc::clone(&gate.permits).acquire_owned(),
        )
        .await
        else {
            return Discovery::AtCapacity;
        };

        return match budgeted_fetch(config, db, prefix, auth, party_credentials, opts).await {
            Ok(discovered) => {
                let response = discovered.response;
                // A window that came back with parties proves the whole list is
                // not empty, so it clears a standing mark even though it writes
                // no cache and signals no completion. Otherwise the plain call
                // keeps answering empty for the rest of the TTL while this very
                // read held the evidence that the mark was stale.
                //
                // Guarded on non-empty because an offset past the end says
                // nothing about the whole list, and `record_discovery` would
                // read it as an empty result and mark the prefix.
                if !response.parties.is_empty() {
                    record_discovery(&gate.completed, prefix, &response.parties).await;
                }
                Discovery::Done(response)
            }
            Err(e) => Discovery::Failed(e),
        };
    }

    if gate.claims.read().await.contains(prefix) {
        return Discovery::InFlight;
    }

    // Noted before queuing for capacity. A discovery that runs and finishes
    // while this one waits leaves no claim behind, so the claim check alone
    // would let the second caller repeat the whole read.
    let generation_at_entry = gate
        .generations
        .read()
        .await
        .get(prefix)
        .map(|(generation, _)| *generation);

    let Ok(Ok(permit)) = tokio::time::timeout(
        SINGLE_FLIGHT_WAIT,
        Arc::clone(&gate.permits).acquire_owned(),
    )
    .await
    else {
        return Discovery::AtCapacity;
    };

    let generation_now = gate
        .generations
        .read()
        .await
        .get(prefix)
        .map(|(generation, _)| *generation);
    if discovery_completed_since(generation_at_entry, generation_now) {
        drop(permit);
        return Discovery::Superseded;
    }

    // The read above was not a claim, so settle it under the write lock.
    if !gate.claims.write().await.insert(prefix.to_string()) {
        drop(permit);
        return Discovery::InFlight;
    }
    let _permit = permit;

    let fetched = budgeted_fetch(config, db, prefix, auth, party_credentials, opts).await;

    let outcome = match fetched {
        Ok(discovered) => {
            let response = discovered.response;
            record_discovery(&gate.completed, prefix, &response.parties).await;

            // Read before the store below deletes the parties this discovery
            // did not return from the cache.
            let returned: Vec<String> = response
                .parties
                .iter()
                .map(|party| party.party_id.to_string())
                .collect();
            let unreturned = unreturned_parties(
                db,
                party_credentials,
                config.validator_operator_party.as_ref(),
                prefix,
                &returned,
            )
            .await;

            match store_parties_to_db(db, prefix, &response.parties, &discovered.topology_versions)
                .await
            {
                Ok(()) => {
                    // Signalled last, while the claim still stands, so a
                    // waiter that sees the count move knows the mark and the
                    // rows are both in place. A count, not a timestamp:
                    // `updated_at` has one-second resolution, so a discovery
                    // finishing inside the same second was indistinguishable
                    // from one that never ran.
                    let now = now_secs();
                    let mut generations = gate.generations.write().await;
                    if !generations.contains_key(prefix) {
                        prune_and_cap(&mut generations, now, |(_, at)| *at);
                    }
                    let entry = generations.entry(prefix.to_string()).or_default();
                    *entry = (entry.0 + 1, now);
                    drop(generations);
                }
                // The rows a waiter would read are still the ones from before
                // this discovery, so completion must not be signalled. This
                // caller keeps its own live result.
                Err(e) => {
                    tracing::warn!("Failed to cache parties for prefix '{prefix}': {e}");
                }
            }

            former_parties::reconcile(config, db, &unreturned, &returned).await;

            Discovery::Done(response)
        }
        Err(e) => Discovery::Failed(e),
    };

    gate.claims.write().await.remove(prefix);
    outcome
}

/// The parties this node knew under `prefix` that a discovery did not return.
///
/// Best effort: a failed read only delays noticing a removal until the next
/// discovery.
async fn unreturned_parties(
    db: &SqlitePool,
    party_credentials: &[PartyCredentials],
    validator_operator_party: Option<&CantonId>,
    prefix: &str,
    returned: &[String],
) -> Vec<String> {
    let (runs, cached) = match (
        db.get_visible_workflow_runs().await,
        db.get_dec_parties_by_prefix("").await,
    ) {
        (Ok(runs), Ok(cached)) => (runs, cached),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!("Could not list the known parties to check for removals: {e}");
            return Vec::new();
        }
    };
    let returned: HashSet<&String> = returned.iter().collect();
    known_party_filters(
        party_credentials,
        validator_operator_party,
        runs.into_iter()
            .filter_map(|run| run.dec_party_id.map(|party_id| party_id.to_string())),
        cached.into_iter().map(|party| party.party_id),
        Some(prefix).filter(|prefix| !prefix.is_empty()),
    )
    .into_iter()
    .filter(|party_id| !returned.contains(party_id))
    .collect()
}

/// Topology serials travel beside the response, never through HTTP DTOs.
struct DiscoveredParties {
    response: DecentralizedPartiesResponse,
    topology_versions: HashMap<String, DecPartyTopologyVersion>,
}

/// One discovery under [`DISCOVERY_BUDGET`].
async fn budgeted_fetch(
    config: &NodeConfig,
    db: &SqlitePool,
    prefix: &str,
    auth: Option<WorkflowAuth>,
    party_credentials: &[PartyCredentials],
    opts: PartyReadOpts,
) -> Result<DiscoveredParties> {
    match tokio::time::timeout(
        DISCOVERY_BUDGET,
        fetch_decentralized_parties(
            config,
            db,
            Some(prefix).filter(|prefix| !prefix.is_empty()),
            auth,
            party_credentials,
            opts,
        ),
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(_) => anyhow::bail!(
            "discovery for prefix '{prefix}' exceeded {secs}s",
            secs = DISCOVERY_BUDGET.as_secs()
        ),
    }
}

/// Run one fallible call under [`TOPOLOGY_READ_TIMEOUT`].
async fn bounded_call<T>(
    what: &str,
    call: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(TOPOLOGY_READ_TIMEOUT, call).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "{what} did not answer within {secs}s",
            secs = TOPOLOGY_READ_TIMEOUT.as_secs()
        ),
    }
}

/// Run one topology read under [`TOPOLOGY_READ_TIMEOUT`].
async fn bounded_read<T>(
    what: &str,
    read: impl std::future::Future<Output = std::result::Result<T, tonic::Status>>,
) -> Result<T> {
    match tokio::time::timeout(TOPOLOGY_READ_TIMEOUT, read).await {
        Ok(result) => Ok(result?),
        Err(_) => anyhow::bail!(
            "{what} did not answer within {secs}s",
            secs = TOPOLOGY_READ_TIMEOUT.as_secs()
        ),
    }
}

/// Query parameters for decentralized parties endpoint
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PartiesQuery {
    /// Filter parties by prefix (e.g., "cbtc-network").
    ///
    /// Parties this node already knows locally (credentials, workflow runs,
    /// cache) that match the prefix suppress discovery. A node that knows
    /// `cbtc::A` and also hosts an unknown `cbtc-v2::B` answers `cb` with A
    /// only. The unfiltered list behaves the same way.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Force a synchronous Canton fetch, bypassing the cache. Used right after
    /// mutating workflows (kick / contracts / dars) so the UI sees fresh data
    /// instead of the up-to-60s-stale cached snapshot.
    #[serde(default)]
    pub refresh: Option<bool>,
    /// Read each party's contracts. Off by default: the read is nine template
    /// ACS page-scans per party, so a whole-deployment list costs memory
    /// proportional to party count (#424). The approvals proposals view asks
    /// for it, one page at a time.
    #[serde(default)]
    pub include_contracts: Option<bool>,
    /// Window into the party list, after a stable sort by party id.
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// How much of each party a read should pull back.
#[derive(Clone, Copy, Default)]
pub struct PartyReadOpts {
    pub include_contracts: bool,
    /// `(offset, limit)`. `None` reads every party this participant hosts.
    pub page: Option<(usize, usize)>,
}

impl PartyReadOpts {
    /// Whether a read of this shape belongs in the cache.
    ///
    /// `dec_parties` holds the whole list without contracts, so only that
    /// shape may be written to it, marked as a completed discovery, or counted
    /// as one. A window or a contract-bearing read would otherwise be served
    /// back later as if it were everything.
    fn is_cacheable(&self) -> bool {
        !self.include_contracts && self.page.is_none()
    }
}

/// Get decentralized parties the current participant is a member of
#[utoipa::path(
    tag = "Parties",
    params(PartiesQuery),
    responses(
        (status = 200, description = "Decentralized parties", body = DecentralizedPartiesResponse),
        (status = 400, description = "Prefix too long", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (
            status = 503,
            description = "Too many discoveries in flight; retry",
            body = ErrorResponse
        )
    )
)]
#[get("/decentralized-parties")]
pub async fn get_decentralized_parties(
    data: web::Data<AppState>,
    query: web::Query<PartiesQuery>,
) -> impl Responder {
    let prefix = query.prefix.clone().unwrap_or_default();
    let opts = PartyReadOpts {
        include_contracts: query.include_contracts.unwrap_or(false),
        page: query.limit.map(|limit| (query.offset.unwrap_or(0), limit)),
    };
    // The cache holds the whole-list, contract-free snapshot. A targeted read
    // is neither, so it goes straight to Canton — bounded by its own window.
    let force_refresh =
        query.refresh.unwrap_or(false) || opts.include_contracts || opts.page.is_some();

    if prefix.len() > MAX_PREFIX_LEN {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: format!("prefix must be at most {MAX_PREFIX_LEN} characters"),
        });
    }

    // Try to load from DB cache first (unless caller explicitly demanded fresh)
    let cached = if force_refresh {
        Ok(None)
    } else {
        load_cached_parties(&data.db, &prefix).await
    };
    if let Ok(Some((mut response, updated_at))) = cached {
        response.source = ResponseSource::Cache;

        // Only refresh if the cache is stale. A row stamped ahead of the clock
        // counts as stale too, so a backwards correction cannot pin old rows.
        let is_stale = !is_within_ttl(Some(updated_at), now_secs());

        if is_stale {
            // `discover_and_cache` owns the claim, so a second spawn for the
            // same prefix finds it in flight and does nothing.
            let data = data.clone();
            let prefix = prefix.clone();
            tokio::spawn(async move {
                refresh_and_cache_parties(&data, &prefix).await;
            });
        }

        // A refresh was started above, so say so. Reading the claim set here
        // raced the task that takes it and reported false while a refresh was
        // getting under way.
        response.refreshing = is_stale;

        // Resolve my_owner_key for parties where it's missing (e.g. old cache)
        if response.parties.iter().any(|p| p.my_owner_key.is_none())
            && let Ok(fingerprints) = get_local_namespace_fingerprints(&data.config).await
        {
            for party in &mut response.parties {
                if party.my_owner_key.is_none() {
                    party.my_owner_key = party
                        .owners
                        .iter()
                        .find(|o| fingerprints.contains(o.as_str()))
                        .cloned();
                }
            }
        }

        return HttpResponse::Ok().json(response);
    }

    // No cached rows. A party this node is not a member of and a party that
    // does not exist leave the same empty table, so the cache alone cannot
    // tell "never fetched" from "fetched, found nothing". Answering from a
    // recent completed discovery is what stops a node with no party from
    // re-running that query on every single request.
    let completed_at = data.discovery_completed.read().await.get(&prefix).copied();
    if !force_refresh && is_within_ttl(completed_at, now_secs()) {
        return HttpResponse::Ok().json(DecentralizedPartiesResponse {
            parties: Vec::new(),
            total: 0,
            source: ResponseSource::Cache,
            refreshing: data.refreshing_prefixes.read().await.contains(&prefix),
        });
    }

    let auth = data.auth.read().await.clone();
    let party_creds = data.party_credentials.read().await.clone();
    let discovered = discover_and_cache(
        &DiscoveryGate::of(&data),
        &data.config,
        &data.db,
        &prefix,
        auth,
        &party_creds,
        opts,
    )
    .await;

    match discovered {
        Discovery::Done(response) => {
            // Serialise first, then hand the parties themselves to the task.
            // Cloning them instead meant a second full copy of every party and
            // its contracts alive at once, on top of the response body (#415).
            let body = HttpResponse::Ok().json(&response);

            // Owner-key resolution fans out to every peer over Noise, so it
            // stays off the request path. Only for a cacheable read: it writes
            // into the rows that read just cached, and a windowed or
            // contract-bearing request caches nothing, so resolving for it
            // would put a peer fan-out behind every page of the approvals
            // view (#424).
            if opts.is_cacheable() && !response.parties.is_empty() {
                let data = data.clone();
                let parties = response.parties;
                tokio::spawn(async move {
                    resolve_owner_keys_from_peers(&data.config, &data.db, &parties).await;
                });
            }
            body
        }
        Discovery::InFlight => await_in_flight_discovery(&data, &prefix, !force_refresh).await,
        // A discovery finished while this request queued, so the cache holds a
        // fresh answer and even a bypass caller can be served from it.
        Discovery::Superseded => await_in_flight_discovery(&data, &prefix, true).await,
        // Capacity says nothing about this prefix, and an empty list would
        // read as "no parties", so report the overload.
        Discovery::AtCapacity => HttpResponse::ServiceUnavailable().json(ErrorResponse {
            error: "party discovery is at capacity, retry shortly".to_string(),
        }),
        Discovery::Failed(e) => {
            tracing::error!("Failed to fetch decentralized parties: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch decentralized parties: {e}"),
            })
        }
    }
}

/// Answer a request that cannot run its own discovery, because another request
/// holds the prefix or because the concurrency bound is spent.
///
/// Waits [`SINGLE_FLIGHT_WAIT`] for the running discovery to land. The winner
/// records and caches before it releases the prefix, so a prefix that is no
/// longer claimed means its result is already visible here.
///
/// `accept_cached` is false for a caller that asked to bypass the cache. Such a
/// caller may only be served rows the running discovery rewrote, which a moved
/// `updated_at` is the evidence for. Waiting is not evidence on its own: the
/// claim also clears when the discovery fails. When freshness cannot be
/// established it gets a retryable 503, never the rows from before its
/// refresh. A caller that did not ask to bypass takes cached rows gladly, and
/// an empty list only as the last answer, since that reads as "no parties" in a
/// client that does not act on `refreshing`.
async fn await_in_flight_discovery(
    data: &web::Data<AppState>,
    prefix: &str,
    accept_cached: bool,
) -> HttpResponse {
    // A caller that will take cached rows gets them without waiting.
    if accept_cached
        && let Ok(Some((mut response, _))) = load_cached_parties(&data.db, prefix).await
    {
        response.source = ResponseSource::Cache;
        response.refreshing = true;
        return HttpResponse::Ok().json(response);
    }

    // Wait on the in-memory completion count, not on the cache: the running
    // discovery bumps it once, after both the mark and the rows are in place.
    // Re-reading SQLite every tick cost up to thirty queries per waiter.
    let generation_at_entry = data
        .discovery_generations
        .read()
        .await
        .get(prefix)
        .map(|(generation, _)| *generation);
    let deadline = tokio::time::Instant::now() + SINGLE_FLIGHT_WAIT;
    let mut completed = false;

    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let generation_now = data
            .discovery_generations
            .read()
            .await
            .get(prefix)
            .map(|(generation, _)| *generation);
        if discovery_completed_since(generation_at_entry, generation_now) {
            completed = true;
            break;
        }

        // The claim clears on failure too, so this is the end of the wait
        // rather than evidence of a result.
        if !data.refreshing_prefixes.read().await.contains(prefix) {
            break;
        }
    }

    if !accept_cached && !completed {
        // The caller asked to bypass the cache and nothing completed, so the
        // rows here are the ones from before its refresh. Say so instead.
        return HttpResponse::ServiceUnavailable().json(ErrorResponse {
            error: "a refresh for this prefix is still in flight, retry shortly".to_string(),
        });
    }

    let refreshing = data.refreshing_prefixes.read().await.contains(prefix);
    match load_cached_parties(&data.db, prefix).await {
        Ok(Some((mut response, _))) => {
            response.source = ResponseSource::Cache;
            response.refreshing = refreshing;
            HttpResponse::Ok().json(response)
        }
        _ => HttpResponse::Ok().json(DecentralizedPartiesResponse {
            parties: Vec::new(),
            total: 0,
            source: ResponseSource::Cache,
            refreshing,
        }),
    }
}

/// Background task: discover, cache, then resolve owner keys from peers.
async fn refresh_and_cache_parties(data: &web::Data<AppState>, prefix: &str) {
    let auth = data.auth.read().await.clone();
    let party_creds = data.party_credentials.read().await.clone();

    match discover_and_cache(
        &DiscoveryGate::of(data),
        &data.config,
        &data.db,
        prefix,
        auth,
        &party_creds,
        PartyReadOpts::default(),
    )
    .await
    {
        Discovery::Done(response) => {
            resolve_owner_keys_from_peers(&data.config, &data.db, &response.parties).await;
        }
        Discovery::InFlight | Discovery::AtCapacity | Discovery::Superseded => {
            tracing::debug!("Skipped background refresh for prefix '{prefix}'");
        }
        Discovery::Failed(e) => {
            tracing::warn!("Background refresh failed for prefix '{prefix}': {e}");
        }
    }
}

/// Refresh one party's cached hosts and member keys before this node checks a
/// kick or a key rotation of it.
///
/// A peer refuses a kick unless it has every host's owner key on record, and
/// a rotation unless it has the coordinator's Daml key on record. Its cache
/// fills only at startup and on a party read, so a party that changed since
/// then would have no keys to check. A discovery already running for the
/// prefix is left to finish, and the keys are resolved for the hosts the
/// cache holds now. Failures are logged: the check that follows refuses the
/// run if a key is still missing.
pub(crate) async fn refresh_party_members(data: &web::Data<AppState>, party: &CantonId) {
    let auth = data.auth.read().await.clone();
    let party_creds = data.party_credentials.read().await.clone();
    let parties = match discover_and_cache(
        &DiscoveryGate::of(data),
        &data.config,
        &data.db,
        &party.prefix,
        auth,
        &party_creds,
        PartyReadOpts::default(),
    )
    .await
    {
        Discovery::Done(response) => response.parties,
        Discovery::Failed(e) => {
            tracing::warn!("Invitation accept: refreshing {party} failed: {e:#}; using the cache");
            cached_parties(&data.db, &party.prefix).await
        }
        Discovery::InFlight | Discovery::Superseded | Discovery::AtCapacity => {
            cached_parties(&data.db, &party.prefix).await
        }
    };
    let parties: Vec<DecentralizedParty> = parties
        .into_iter()
        .filter(|cached| cached.party_id == *party)
        .collect();
    if parties.is_empty() {
        tracing::warn!("Invitation accept: {party} is not in this node's party cache");
        return;
    }
    resolve_owner_keys_from_peers(&data.config, &data.db, &parties).await;
}

/// Ask the peers again for the owner keys of one party this node has
/// cached, without a new discovery.
///
/// A peer run has no app state to run a discovery with, and the accept of
/// its invitation already ran one through [`refresh_party_members`]. A peer
/// that answers now fills in a key that was missing then. Failures are
/// logged: the check that follows refuses the run if a key is still missing.
pub(crate) async fn refresh_cached_owner_keys(
    config: &NodeConfig,
    db: &SqlitePool,
    party: &CantonId,
) {
    let parties: Vec<DecentralizedParty> = cached_parties(db, &party.prefix)
        .await
        .into_iter()
        .filter(|cached| cached.party_id == *party)
        .collect();
    if parties.is_empty() {
        tracing::warn!(
            "{party} is not in this node's party cache, so no owner keys were asked for"
        );
        return;
    }
    resolve_owner_keys_from_peers(config, db, &parties).await;
}

async fn cached_parties(db: &SqlitePool, prefix: &str) -> Vec<DecentralizedParty> {
    match load_cached_parties(db, prefix).await {
        Ok(Some((response, _))) => response.parties,
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!("Reading the party cache for prefix '{prefix}' failed: {e:#}");
            Vec::new()
        }
    }
}

/// A peer reported an owner key that this node kept off its records. Either
/// a peer reports a key that is not its own, or a host changed its key while
/// the old one is still an owner. Both need an operator to look.
fn warn_owner_key_refusal(peer: &str, party_id: &str, owner_key: &str, refusal: &OwnerKeyRefusal) {
    match refusal {
        OwnerKeyRefusal::HeldBy(holder) => tracing::warn!(
            "{peer} reports owner key {owner_key} of {party_id}, which this node has on record \
             for {holder}; the record stays with {holder}"
        ),
        OwnerKeyRefusal::KeepsKey(kept) => tracing::warn!(
            "{peer} reports owner key {owner_key} of {party_id}, but this node has {kept} on \
             record for {peer} and {kept} is still an owner; the record stays {kept}"
        ),
    }
}

/// Query each peer via Noise for their owner keys, then update the DB
pub async fn resolve_owner_keys_from_peers(
    config: &NodeConfig,
    db: &SqlitePool,
    parties: &[DecentralizedParty],
) {
    tracing::debug!("Resolving owner keys from peers...");

    let peers = match db.get_all_peers().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Failed to load peers for owner key resolution: {e}");
            return;
        }
    };

    let keypair = match NoiseKeypair::from_file(&config.key_file_path()).await {
        Ok(kp) => kp,
        Err(e) => {
            tracing::warn!("Failed to load keypair for owner key resolution: {e}");
            return;
        }
    };

    let current_participant_id = config.participant_id().to_string();
    let known_party_ids: HashSet<String> = parties.iter().map(|p| p.party_id.to_string()).collect();

    forget_removed_peers(&peers);

    for peer in &peers {
        let peer_uid = peer.participant_id.to_string();
        if peer_uid == current_participant_id || peer.public_key.is_empty() {
            continue;
        }

        // Tell the peer which parties we want owner_keys for. See #149: peer
        // used to enumerate the whole synchronizer to build a namespace→party
        // map; we now pass the namespaces (via the full party_ids) directly so
        // the peer can skip that scan.
        let request_payload = match serde_json::to_vec(
            &parties
                .iter()
                .map(|p| p.party_id.to_string())
                .collect::<Vec<_>>(),
        ) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("Failed to serialise RequestOwnerKeys payload: {e}");
                continue;
            }
        };

        let outcome =
            request_owner_keys(peer, &keypair, &current_participant_id, request_payload).await;
        report_owner_keys_outcome(
            &peer_uid,
            &format!("{}:{}", peer.address, peer.port),
            outcome.as_ref().err(),
        );
        let Ok(entries) = outcome else {
            continue;
        };

        tracing::debug!(
            "Received {} owner key entries from {peer_uid}",
            entries.len()
        );

        // Update DB with the owner keys
        if let Ok(mut tx) = db.begin_transaction().await {
            for entry in &entries {
                let Some(party_id) = entry["party_id"].as_str() else {
                    continue;
                };
                let Some(owner_key) = entry["owner_key"].as_str() else {
                    continue;
                };

                if !known_party_ids.contains(party_id) {
                    continue;
                }
                let Ok(party_id_canton) = CantonId::parse(party_id) else {
                    tracing::debug!(
                        "Skipping owner-key update from {peer_uid}: bad party_id {party_id}"
                    );
                    continue;
                };
                let mut refusal = match tx
                    .update_participant_owner_key(&party_id_canton, &peer_uid, owner_key)
                    .await
                {
                    Ok(refusal) => refusal,
                    Err(e) => {
                        tracing::debug!("Failed to update owner key for {peer_uid}: {e}");
                        None
                    }
                };
                // A peer that owns the namespace without hosting the party has
                // no participant row, so the claim also goes on the owner.
                match tx
                    .update_owner_claim(&party_id_canton, owner_key, &peer_uid)
                    .await
                {
                    Ok(claim_refusal) => refusal = refusal.or(claim_refusal),
                    Err(e) => {
                        tracing::debug!("Failed to record the owner claim of {peer_uid}: {e}");
                    }
                }
                if let Some(refusal) = &refusal {
                    warn_owner_key_refusal(&peer_uid, party_id, owner_key, refusal);
                }

                // Absent from peers that predate the field. Nothing else can
                // supply it, because the party's signing keys carry no owner.
                // A kick coordinated here refuses to start while a remaining
                // host's key is unknown. Only the kicked member's key may be
                // found by elimination.
                let Some(signing_key) = entry["signing_key"].as_str() else {
                    continue;
                };
                let signing_key = match signing_key.parse::<Fingerprint>() {
                    Ok(fingerprint) => fingerprint,
                    Err(e) => {
                        tracing::warn!(
                            "Ignoring signing key from {peer_uid} for {party_id}: {e:#}"
                        );
                        continue;
                    }
                };
                if let Err(e) = tx
                    .update_participant_signing_key(&party_id_canton, &peer_uid, &signing_key)
                    .await
                {
                    tracing::debug!("Failed to update signing key for {peer_uid}: {e}");
                }
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::debug!("Failed to commit owner key updates: {e}");
            }
        }
    }

    // Topology fallback for a peer that does not answer over Noise. It reads
    // the namespace delegations that each participant publishes. See
    // `supplement_owner_keys_from_topology` for the owners it can resolve.
    if let Err(e) = supplement_owner_keys_from_topology(config, db, parties).await {
        tracing::debug!("Topology-based owner-key fallback skipped: {e:#}");
    }
}

/// Why one peer did not supply its owner keys. A change of kind is reported
/// again; the same kind on the next refresh is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerKeysFailureKind {
    BadPublicKey,
    Unreachable,
    TimedOut,
    HandshakeFailed,
    WireVersionMismatch,
    Denied,
    ConnectionBroken,
    BadPeerConfig,
    EmptyReply,
    Refused,
    UnexpectedReply,
    UnparsableReply,
    BadPayload,
}

#[derive(Debug)]
struct OwnerKeysFailure {
    kind: OwnerKeysFailureKind,
    message: String,
}

impl OwnerKeysFailure {
    fn new(kind: OwnerKeysFailureKind, message: String) -> Self {
        Self { kind, message }
    }
}

/// Asks one peer for the owner keys of the parties in `request_payload`.
async fn request_owner_keys(
    peer: &Peer,
    keypair: &NoiseKeypair,
    current_participant_id: &str,
    request_payload: Vec<u8>,
) -> std::result::Result<Vec<serde_json::Value>, OwnerKeysFailure> {
    use OwnerKeysFailureKind as Kind;

    let peer_uid = peer.participant_id.to_string();
    let peer_pub_key = parse_public_key(&peer.public_key).map_err(|e| {
        OwnerKeysFailure::new(
            Kind::BadPublicKey,
            format!("Failed to parse public key for {peer_uid}: {e}"),
        )
    })?;

    let psk = keypair.derive_psk(&peer_pub_key);
    let msg = Message::new(MessageType::RequestOwnerKeys, request_payload);

    tracing::debug!("Requesting owner keys from {peer_uid}");
    let response = match tokio::time::timeout(
        Duration::from_secs(10),
        send_noise_message(
            &peer.address,
            peer.port,
            &psk,
            current_participant_id.as_bytes(),
            &msg,
        ),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => {
            return Err(OwnerKeysFailure::new(
                request_failure_kind(&e),
                format!(
                    "RequestOwnerKeys failed: {e} — {hint}",
                    hint = peer_failure_hint(&e)
                ),
            ));
        }
        Err(_) => {
            return Err(OwnerKeysFailure::new(
                Kind::TimedOut,
                format!(
                    "RequestOwnerKeys timed out after 10s — {hint}",
                    hint = peer_failure_hint(&NoiseError::RequestTimeout)
                ),
            ));
        }
    };

    // A 200 with an empty body. The peer accepted the request and then
    // said nothing, which used to surface as "message too short: got 0" and
    // read like a protocol bug in the peer.
    //
    // A denied request is NOT this case: it arrives as a 503, so
    // `send_noise_message` returns `BadStatusCode` above and never reaches
    // here. This arm is a peer that answered 200 with no frame at all, or a
    // proxy that terminated the request and returned an empty 200.
    if response.is_empty() {
        return Err(OwnerKeysFailure::new(
            Kind::EmptyReply,
            format!(
                "RequestOwnerKeys got an empty reply — {hint}",
                hint = peer_failure_hint(&NoiseError::InvalidMessage)
            ),
        ));
    }

    let response_msg = match Message::from_bytes(&response) {
        Ok(m) if m.msg_type == MessageType::OwnerKeys => m,
        Ok(m) if m.msg_type == MessageType::Error => {
            // An Error frame under 200 OK. The listener's own deny paths
            // send that frame with a 503, so those surface as
            // `BadStatusCode(_, Some(reason))` above rather than here. This
            // arm catches a peer that reports the error in the body while
            // still answering 200. Either way, prefer its words to a guess.
            return Err(OwnerKeysFailure::new(
                Kind::Refused,
                format!(
                    "RequestOwnerKeys refused by the peer: {reason}",
                    reason = String::from_utf8_lossy(&m.payload)
                ),
            ));
        }
        Ok(m) => {
            return Err(OwnerKeysFailure::new(
                Kind::UnexpectedReply,
                format!(
                    "RequestOwnerKeys got an unexpected response type {:?} — the peer may be on \
                     a different wire format",
                    m.msg_type
                ),
            ));
        }
        Err(e) => {
            return Err(OwnerKeysFailure::new(
                Kind::UnparsableReply,
                format!(
                    "RequestOwnerKeys reply did not parse: {e} — {hint}",
                    hint = peer_failure_hint(&NoiseError::InvalidMessage)
                ),
            ));
        }
    };

    serde_json::from_slice(&response_msg.payload).map_err(|e| {
        OwnerKeysFailure::new(
            Kind::BadPayload,
            format!("Failed to deserialize owner keys from {peer_uid}: {e}"),
        )
    })
}

/// Groups transport errors the way [`peer_failure_hint`] does, so a change
/// of cause, such as a peer that comes back but denies the request, warns
/// again.
fn request_failure_kind(err: &NoiseError) -> OwnerKeysFailureKind {
    use OwnerKeysFailureKind as Kind;

    match err {
        NoiseError::TcpConnectionTimeout(_) | NoiseError::TcpConnectionFailed(_) => {
            Kind::Unreachable
        }
        NoiseError::RequestTimeout => Kind::TimedOut,
        NoiseError::Noise(_) | NoiseError::HandshakeFailed | NoiseError::DecryptionError => {
            Kind::HandshakeFailed
        }
        NoiseError::WireVersionMismatch { .. } => Kind::WireVersionMismatch,
        NoiseError::BadStatusCode(..) => Kind::Denied,
        NoiseError::InvalidMessage | NoiseError::PayloadTooLarge { .. } => Kind::UnparsableReply,
        NoiseError::JsonSerialization(_) => Kind::BadPayload,
        NoiseError::Io(_) | NoiseError::Hyper(_) => Kind::ConnectionBroken,
        NoiseError::Http(_)
        | NoiseError::InvalidUri(_)
        | NoiseError::UriParsingError(_)
        | NoiseError::UnknownPeer(_)
        | NoiseError::Anyhow(_) => Kind::BadPeerConfig,
    }
}

/// The last failure kind of each peer whose owner-keys request is failing.
///
/// The parties view refreshes about once a minute while it is open, and each
/// refresh asks every peer again. Without this record, an unreachable peer
/// logged the same warning on every refresh (#332).
static OWNER_KEYS_FAILURES: LazyLock<Mutex<HashMap<String, OwnerKeysFailureKind>>> =
    LazyLock::new(Default::default);

/// How to log one peer's owner-keys outcome.
#[derive(Debug, PartialEq, Eq)]
enum OwnerKeysLog {
    Warn,
    Debug,
    Recovered,
    Quiet,
}

/// Records one peer's outcome in `failures` and decides how to log it. A new
/// or changed failure warns, a repeated one logs at debug, and the first
/// success after a failure logs at info.
fn record_owner_keys_outcome(
    failures: &mut HashMap<String, OwnerKeysFailureKind>,
    peer: &str,
    now: Option<OwnerKeysFailureKind>,
) -> OwnerKeysLog {
    let previous = match now {
        Some(kind) => failures.insert(peer.to_string(), kind),
        None => failures.remove(peer),
    };
    match (previous, now) {
        (previous, Some(kind)) if previous == Some(kind) => OwnerKeysLog::Debug,
        (_, Some(_)) => OwnerKeysLog::Warn,
        (Some(_), None) => OwnerKeysLog::Recovered,
        (None, None) => OwnerKeysLog::Quiet,
    }
}

fn report_owner_keys_outcome(peer: &str, endpoint: &str, failure: Option<&OwnerKeysFailure>) {
    let log = record_owner_keys_outcome(
        &mut OWNER_KEYS_FAILURES
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        peer,
        failure.map(|f| f.kind),
    );
    match (log, failure) {
        (OwnerKeysLog::Warn, Some(f)) => tracing::warn!(peer, endpoint, "{}", f.message),
        (OwnerKeysLog::Debug, Some(f)) => tracing::debug!(peer, endpoint, "{}", f.message),
        (OwnerKeysLog::Recovered, _) => {
            tracing::info!(peer, endpoint, "RequestOwnerKeys answered again")
        }
        _ => {}
    }
}

/// Drops the record of peers that are no longer configured.
fn forget_removed_peers(peers: &[Peer]) {
    let listed: HashSet<String> = peers.iter().map(|p| p.participant_id.to_string()).collect();
    OWNER_KEYS_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|peer, _| listed.contains(peer));
}

/// Fills in owner keys that this node lacks from public Canton topology. For
/// each participant without a known owner key, it lists the
/// `NamespaceDelegation` entries in the participant's namespace. It then
/// matches their target keys against the party's owners.
///
/// The match succeeds only when an owner is the participant's namespace key
/// or a key delegated under it. decman creates each owner key as the root of
/// its own namespace, so this resolves nothing for a party that decman
/// created. It covers a party whose owners are the members' participant
/// namespaces, such as one set up with the Canton console.
async fn supplement_owner_keys_from_topology(
    config: &NodeConfig,
    db: &SqlitePool,
    parties: &[DecentralizedParty],
) -> Result {
    let channel = config.admin_channel().await?;
    let mut topology_client = TopologyManagerReadServiceClient::new(channel)
        .max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);
    let synchronizer_id = utils::get_synchronizer_id(config).await?;

    let base_query = || BaseQuery {
        store: Some(StoreId {
            store: Some(store_id::Store::Synchronizer(Synchronizer {
                kind: Some(synchronizer::Kind::PhysicalId(synchronizer_id.clone())),
            })),
        }),
        proposals: false,
        operation: 0,
        time_query: Some(base_query::TimeQuery::HeadState(())),
        filter_signed_key: String::new(),
        protocol_version: None,
        client_version: None,
    };

    // Cache per-namespace fingerprints so a participant who appears in many
    // parties is only queried once.
    let mut delegated_fingerprints: HashMap<String, HashSet<String>> = HashMap::new();
    let mut delegated = async |namespace: &str| -> HashSet<String> {
        if let Some(known) = delegated_fingerprints.get(namespace) {
            return known.clone();
        }
        let mut fingerprints: HashSet<String> = HashSet::new();
        match topology_client
            .list_namespace_delegation(tonic::Request::new(ListNamespaceDelegationRequest {
                base_query: Some(base_query()),
                filter_namespace: namespace.to_string(),
                filter_target_key_fingerprint: String::new(),
            }))
            .await
        {
            Ok(resp) => {
                for result in resp.into_inner().results {
                    if let Some(NsDelegationItem::V30(item)) = result.item
                        && let Some(target_key) = item.target_key
                    {
                        fingerprints.insert(utils::compute_fingerprint(&target_key).into());
                    }
                }
            }
            // Cached empty so we don't retry on every party.
            Err(e) => tracing::debug!("ListNamespaceDelegation for {namespace} failed: {e}"),
        }
        delegated_fingerprints.insert(namespace.to_string(), fingerprints.clone());
        fingerprints
    };

    for party in parties {
        for participant in &party.participants {
            // Already known — nothing to derive.
            if participant.owner_key.is_some() {
                continue;
            }
            let uid = participant.participant_uid.to_string();
            let fingerprints = delegated(&participant.participant_uid.namespace.to_hex()).await;
            let Some(owner_key) = party.owners.iter().find(|o| fingerprints.contains(*o)) else {
                continue;
            };

            let mut tx = match db.begin_transaction().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::debug!("Topology fallback: begin_transaction failed: {e}");
                    continue;
                }
            };
            match tx
                .update_participant_owner_key(&party.party_id, &uid, owner_key)
                .await
            {
                Ok(None) => {}
                Ok(Some(refusal)) => {
                    tracing::debug!(
                        "Topology fallback: {uid} keeps no key {owner_key}: {refusal:?}"
                    );
                }
                Err(e) => {
                    tracing::debug!(
                        "Topology fallback: update_participant_owner_key for {uid}: {e}"
                    );
                    continue;
                }
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::debug!("Topology fallback: commit failed: {e}");
            }
        }
    }

    // An owner that hosts nothing has no participant row to fill, so its
    // claim goes on the owner instead. Only configured peers are looked up:
    // they are the participants this node can name.
    let peers = db.get_all_peers().await?;
    let mut claims: Vec<(&CantonId, &String, String)> = Vec::new();
    for party in parties {
        if party.owners.len() <= party.participants.len() {
            continue;
        }
        let hosts: HashSet<&CantonId> = party
            .participants
            .iter()
            .map(|p| &p.participant_uid)
            .collect();
        for peer in peers.iter().filter(|p| !hosts.contains(&p.participant_id)) {
            let fingerprints = delegated(&peer.participant_id.namespace.to_hex()).await;
            for owner in party.owners.iter().filter(|o| fingerprints.contains(*o)) {
                claims.push((&party.party_id, owner, peer.participant_id.to_string()));
            }
        }
    }
    if !claims.is_empty() {
        let mut tx = db.begin_transaction().await?;
        for (party_id, owner_key, uid) in claims {
            if let Some(refusal) = tx.update_owner_claim(party_id, owner_key, &uid).await? {
                tracing::debug!("Topology fallback: {uid} claims no key {owner_key}: {refusal:?}");
            }
        }
        Commitable::commit(tx).await?;
    }
    Ok(())
}

/// The participant that claimed each owner key, by key.
fn owner_claims(rows: Vec<DecPartyOwnerRow>) -> HashMap<String, CantonId> {
    rows.into_iter()
        .filter_map(|row| {
            let uid = CantonId::parse(row.participant_uid.as_deref()?).ok()?;
            Some((row.owner_key, uid))
        })
        .collect()
}

/// The party's owners that host nothing, as far as this node can tell.
///
/// An owner claimed by a participant that does not host is one. An unclaimed
/// owner is one only once every host's own key is known and listed, because
/// until then it may belong to a host whose answer has not arrived.
fn non_hosting_owners(
    owners: &[String],
    participants: &[ParticipantInfo],
    claims: &HashMap<String, CantonId>,
) -> Vec<NonHostingOwner> {
    let host_keys: HashSet<&str> = participants
        .iter()
        .filter_map(|p| p.owner_key.as_deref())
        .collect();
    let hosts: HashSet<&CantonId> = participants.iter().map(|p| &p.participant_uid).collect();
    let every_host_known = participants
        .iter()
        .all(|p| p.owner_key.as_ref().is_some_and(|key| owners.contains(key)));
    owners
        .iter()
        .filter(|owner| !host_keys.contains(owner.as_str()))
        .filter_map(|owner| match claims.get(owner) {
            Some(claimant) if hosts.contains(claimant) => None,
            Some(claimant) => Some(NonHostingOwner {
                owner_key: owner.clone(),
                participant_uid: Some(claimant.clone()),
            }),
            None if every_host_known => Some(NonHostingOwner {
                owner_key: owner.clone(),
                participant_uid: None,
            }),
            None => None,
        })
        .collect()
}

/// Fill in from the cache what a live Canton read cannot know: the owner key
/// each other host reported, and the participant that claimed each owner.
///
/// A cached key that is no longer an owner stays out. The host may have
/// rotated its key, and a filled-in key stops the topology fallback from
/// looking up the new one.
async fn with_cached_owner_claims(
    db: &SqlitePool,
    party_id: &CantonId,
    owners: &[String],
    mut participants: Vec<ParticipantInfo>,
) -> (Vec<ParticipantInfo>, Vec<NonHostingOwner>) {
    let cached_keys: HashMap<String, String> = match db.get_dec_party_participants(party_id).await {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|row| Some((row.participant_uid, row.owner_key?)))
            .collect(),
        Err(e) => {
            tracing::debug!("Failed to read the cached owner keys of {party_id}: {e}");
            HashMap::new()
        }
    };
    for participant in &mut participants {
        if participant.owner_key.is_none() {
            participant.owner_key = cached_keys
                .get(&participant.participant_uid.to_string())
                .filter(|key| owners.contains(*key))
                .cloned();
        }
    }
    let claims = match db.get_dec_party_owners(party_id).await {
        Ok(rows) => owner_claims(rows),
        Err(e) => {
            tracing::debug!("Failed to read the cached owner claims of {party_id}: {e}");
            HashMap::new()
        }
    };
    let non_hosting = non_hosting_owners(owners, &participants, &claims);
    (participants, non_hosting)
}

/// Load cached parties from the dec_party tables.
/// Returns the response and the newest `updated_at` timestamp (unix seconds).
async fn load_cached_parties(
    db: &SqlitePool,
    prefix: &str,
) -> Result<Option<(DecentralizedPartiesResponse, i64)>> {
    let rows = db.get_dec_parties_by_prefix(prefix).await?;
    if rows.is_empty() {
        return Ok(None);
    }

    // Bulk-fetch all related data in 3 queries instead of 3*N
    let all_owners = db.get_all_dec_party_owners(prefix).await?;
    let all_participants = db.get_all_dec_party_participants(prefix).await?;
    let all_contracts = db.get_all_dec_party_contracts(prefix).await?;

    // Group by party_id
    let mut owners_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut claims_map: HashMap<String, Vec<DecPartyOwnerRow>> = HashMap::new();
    for row in all_owners {
        owners_map
            .entry(row.dec_party_id.clone())
            .or_default()
            .push(row.owner_key.clone());
        claims_map
            .entry(row.dec_party_id.clone())
            .or_default()
            .push(row);
    }

    let mut participants_map: HashMap<String, Vec<ParticipantInfo>> = HashMap::new();
    for p in all_participants {
        if let Ok(uid) = CantonId::parse(&p.participant_uid) {
            participants_map
                .entry(p.dec_party_id.clone())
                .or_default()
                .push(ParticipantInfo {
                    participant_uid: uid,
                    permission: match p.permission.as_str() {
                        "submission" => Permission::Submission,
                        "confirmation" => Permission::Confirmation,
                        "observation" => Permission::Observation,
                        _ => Permission::Unknown,
                    },
                    owner_key: p.owner_key,
                });
        }
    }

    let mut contracts_map: HashMap<String, Vec<ContractInfo>> = HashMap::new();
    for c in all_contracts {
        contracts_map
            .entry(c.dec_party_id.clone())
            .or_default()
            .push(ContractInfo {
                contract_id: c.contract_id,
                template_id: c.template_id,
                package_id: c.package_id,
                package_name: c.package_name,
                package_version: c.package_version,
                created_at: c.created_at,
            });
    }
    for list in contracts_map.values_mut() {
        sort_contracts(list);
    }

    let max_updated_at = rows.iter().map(|r| r.updated_at).max().unwrap_or(0);

    let mut parties = Vec::with_capacity(rows.len());
    for row in rows {
        let owners = owners_map.remove(&row.party_id).unwrap_or_default();
        let participants = participants_map.remove(&row.party_id).unwrap_or_default();
        let claims = owner_claims(claims_map.remove(&row.party_id).unwrap_or_default());
        parties.push(DecentralizedParty {
            party_id: CantonId::parse(&row.party_id)?,
            threshold: row.threshold as i32,
            confirmation_threshold: row.confirmation_threshold.map(|t| t as i32),
            non_hosting_owners: non_hosting_owners(&owners, &participants, &claims),
            owners,
            my_owner_key: row.my_owner_key,
            participants,
            contracts: contracts_map.remove(&row.party_id).unwrap_or_default(),
            local_metadata: None,
        });
    }

    Ok(Some((
        DecentralizedPartiesResponse {
            total: parties.len(),
            parties,
            source: ResponseSource::Cache,
            refreshing: false,
        },
        max_updated_at,
    )))
}

/// Store parties into the dec_party tables
async fn store_parties_to_db(
    db: &SqlitePool,
    prefix: &str,
    parties: &[DecentralizedParty],
    topology_versions: &HashMap<String, DecPartyTopologyVersion>,
) -> Result {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let mut tx = db.begin_transaction().await?;
    let fresh_party_ids: Vec<String> = parties.iter().map(|p| p.party_id.to_string()).collect();

    for party in parties {
        // Extract the real prefix from party_id (everything before "::")
        let party_id_str = party.party_id.to_string();
        let real_prefix = party_id_str
            .split_once("::")
            .map(|(p, _)| p)
            .unwrap_or(&party_id_str);

        // Without both serials a stale read cannot be told from a fresh one.
        // The party keeps its cached rows until a later refresh reads them.
        let Some(version) = topology_versions.get(&party_id_str).copied() else {
            tracing::warn!(
                "Not caching {party_id_str}: the read returned no DNS or P2P serial for it"
            );
            continue;
        };
        if !tx
            .advance_dec_party_topology_version(&party.party_id, version)
            .await?
        {
            continue;
        }
        let row = DecPartyRow {
            party_id: party_id_str.clone(),
            prefix: real_prefix.to_string(),
            threshold: party.threshold as i64,
            updated_at: now,
            my_owner_key: party.my_owner_key.clone(),
            confirmation_threshold: party.confirmation_threshold.map(i64::from),
        };
        tx.upsert_dec_party(&row).await?;

        tx.replace_dec_party_owners(&party.party_id, &party.owners)
            .await?;

        let participants: Vec<DecPartyParticipantRow> = party
            .participants
            .iter()
            .map(|p| DecPartyParticipantRow {
                dec_party_id: row.party_id.clone(),
                participant_uid: p.participant_uid.to_string(),
                permission: match p.permission {
                    Permission::Submission => "submission",
                    Permission::Confirmation => "confirmation",
                    Permission::Observation => "observation",
                    Permission::Unknown => "unknown",
                }
                .to_string(),
                owner_key: p.owner_key.clone(),
                // Reported by the participant itself over the OwnerKeys
                // exchange, never carried on the live Canton fetch — the
                // upsert COALESCEs a cached value rather than clearing it.
                signing_key: None,
            })
            .collect();
        tx.replace_dec_party_participants(&party.party_id, &participants)
            .await?;

        let contracts: Vec<DecPartyContractRow> = party
            .contracts
            .iter()
            .map(|c| DecPartyContractRow {
                dec_party_id: row.party_id.clone(),
                contract_id: c.contract_id.clone(),
                template_id: c.template_id.clone(),
                package_id: c.package_id.clone(),
                package_name: c.package_name.clone(),
                package_version: c.package_version.clone(),
                created_at: c.created_at.clone(),
            })
            .collect();
        tx.replace_dec_party_contracts(&party.party_id, &contracts)
            .await?;
    }

    // Remove stale parties no longer returned by Canton
    tx.delete_stale_dec_parties(prefix, &fresh_party_ids)
        .await?;

    Commitable::commit(tx).await
}

/// Most parties `ListParties` returns for one participant.
///
/// The RPC takes a limit and offers no cursor, so this truncates rather than
/// pages. It sits far above any realistic number of parties on one
/// participant; a node holding more would discover the first
/// `MAX_HOSTED_PARTIES` of them, and the exact-ID path covers the rest as soon
/// as one is known locally.
const MAX_HOSTED_PARTIES: i32 = 5_000;

/// The full IDs of the decentralized parties this node hosts, found without
/// reading every party on the synchronizer.
///
/// There is no way to ask Canton for a party by namespace.
/// `listPartyToParticipant` re-filters its own result with
/// `partyId.startsWith(filter_party)` against the unsplit string, and a party
/// ID can never begin with the `::` delimiter, so a namespace-only filter
/// matches nothing however the store reads it. `ListParties` takes a
/// participant filter, which is the question discovery actually asks, and
/// answers with full party IDs the exact-filter path can use.
async fn discover_hosted_party_ids(
    aggregation_client: &mut TopologyAggregationServiceClient<tonic::transport::Channel>,
    synchronizer_id: &str,
    participant_id: &str,
    prefix_filter: Option<&str>,
    owned_namespaces: &HashSet<String>,
) -> Result<Vec<String>> {
    if owned_namespaces.is_empty() {
        return Ok(Vec::new());
    }

    // Unscoped, this asks across every synchronizer the participant is
    // connected to, and those parties eat the result budget while the reads
    // around it are scoped to this one.
    let synchronizer_ids = match logical_synchronizer_id(synchronizer_id) {
        Some(id) => vec![id.to_string()],
        None => {
            tracing::warn!(
                "Cannot read a logical synchronizer ID out of '{synchronizer_id}', so party \
                 discovery asks across every connected synchronizer. Parties from the others \
                 count against the {MAX_HOSTED_PARTIES} result budget."
            );
            Vec::new()
        }
    };

    let response = bounded_read(
        "list_parties",
        aggregation_client.list_parties(tonic::Request::new(build_list_parties_request(
            synchronizer_ids,
            prefix_filter,
            participant_id,
        ))),
    )
    .await?
    .into_inner();

    // The RPC truncates at the limit and says nothing, so a full page is the
    // only signal that parties were left behind. It has no cursor, so there is
    // nothing to page with: a participant hosting more parties than this needs
    // the query narrowed instead.
    if response.results.len() == MAX_HOSTED_PARTIES as usize {
        tracing::warn!(
            "ListParties returned the full {MAX_HOSTED_PARTIES}-party limit for this \
             participant{scope}, so discovery may have missed a decentralized party. Ask for \
             a party-name prefix to narrow it, which Canton applies in the store query. Any \
             party already known locally is unaffected, since those are queried by exact ID.",
            scope = match prefix_filter {
                Some(prefix) => format!(" under prefix '{prefix}'"),
                None => String::new(),
            }
        );
    }

    Ok(parties_in_namespaces(
        response.results.into_iter().map(|result| result.party),
        owned_namespaces,
    ))
}

/// Build the `ListParties` request that discovers this participant's parties.
fn build_list_parties_request(
    synchronizer_ids: Vec<String>,
    prefix_filter: Option<&str>,
    participant_id: &str,
) -> ListPartiesRequest {
    ListPartiesRequest {
        as_of: None,
        limit: MAX_HOSTED_PARTIES,
        synchronizer_ids,
        // A bare prefix, with no `::`, narrows by party identifier on both
        // sides of Canton's filtering: `identifier LIKE 'prefix%'` in the
        // store query and `identifier.startsWith` in the post-filter. That
        // is what keeps this bounded on a participant hosting a very large
        // number of parties, where the result limit would otherwise truncate
        // before reaching any decentralized party.
        filter_party: prefix_filter.unwrap_or_default().to_string(),
        filter_participant: participant_id.to_string(),
    }
}

/// The logical synchronizer ID inside a physical one.
///
/// `ListParties` parses this field as a `SynchronizerId`, so the physical form
/// `<name>::<fingerprint>::<protocol version>` is rejected outright. Returns
/// `None` for anything that is not in that shape, and the caller then sends no
/// synchronizer filter rather than a request Canton will refuse.
fn logical_synchronizer_id(physical: &str) -> Option<&str> {
    let (logical, _protocol_version) = physical.rsplit_once("::")?;
    logical.contains("::").then_some(logical)
}

/// Keep the party IDs whose namespace is one of `namespaces`.
///
/// `ListParties` answers with every party the participant hosts, decentralized
/// or not, so the namespace is what separates the ones this node is a member of
/// from the ordinary parties it also hosts.
fn parties_in_namespaces(
    parties: impl IntoIterator<Item = String>,
    namespaces: &HashSet<String>,
) -> Vec<String> {
    let mut party_ids: Vec<String> = parties
        .into_iter()
        .filter(|party| {
            party
                .rsplit_once("::")
                .is_some_and(|(hint, namespace)| !hint.is_empty() && namespaces.contains(namespace))
        })
        .collect();
    party_ids.sort();
    party_ids.dedup();

    party_ids
}

/// This node's namespace signing-key fingerprints, from the local vault.
async fn my_namespace_fingerprints(
    vault_client: &mut VaultServiceClient<tonic::transport::Channel>,
) -> Result<HashSet<String>> {
    let response = bounded_read(
        "list_my_keys",
        vault_client.list_my_keys(tonic::Request::new(ListMyKeysRequest {
            filters: None,
            base_request: None,
        })),
    )
    .await?
    .into_inner();

    let mut fingerprints = HashSet::new();
    for key_meta in response.private_keys_metadata {
        if let Some(private_key_metadata::PublicKeyWithName::V30(pub_key_with_name)) =
            &key_meta.public_key_with_name
            && let Some(pub_key) = &pub_key_with_name.public_key
            && let Some(public_key::Key::SigningPublicKey(signing_key)) = &pub_key.key
            && signing_key.usage.contains(&1)
        {
            // SigningKeyUsage::Namespace = 1
            fingerprints.insert(utils::compute_fingerprint(signing_key).into());
        }
    }

    Ok(fingerprints)
}

/// The decentralized namespaces this node owns a namespace key in.
///
/// This is the discovery step for a node that holds no local record of its
/// parties. It goes through the namespaces rather than the parties because a
/// party is only selectable by an in-memory participant filter, while a
/// namespace is a store-level predicate.
async fn owned_decentralized_namespaces(
    topology_client: &mut TopologyManagerReadServiceClient<tonic::transport::Channel>,
    synchronizer_id: &str,
    my_fingerprints: &HashSet<String>,
    namespace_serials: &mut HashMap<String, i64>,
) -> Result<Vec<DecentralizedNamespaceDefinition>> {
    let response = bounded_read(
        "list_decentralized_namespace_definition",
        topology_client.list_decentralized_namespace_definition(tonic::Request::new(
            build_decentralized_namespace_request(synchronizer_id, ""),
        )),
    )
    .await?
    .into_inner();

    let mut owned: Vec<_> = response
        .results
        .into_iter()
        .filter_map(|result| {
            let item = result.item?;
            if !item
                .owners
                .iter()
                .any(|owner| my_fingerprints.contains(owner))
            {
                return None;
            }
            if let Some(context) = result.context.filter(|context| context.serial > 0) {
                namespace_serials.insert(
                    item.decentralized_namespace.clone(),
                    i64::from(context.serial),
                );
            }
            Some(item)
        })
        .collect();
    owned.sort_by(|a, b| a.decentralized_namespace.cmp(&b.decentralized_namespace));
    owned.dedup_by(|a, b| a.decentralized_namespace == b.decentralized_namespace);

    Ok(owned)
}

/// Pair each decentralized namespace this node owns a key in with every party
/// in it, dropping any party the requested prefix excludes.
///
/// A namespace is derived from its owner set alone, so two parties with the
/// same owners share one and a namespace-scoped query returns both. Keeping one
/// party per namespace silently dropped the other, and left a prefix query
/// answering empty depending on which of them arrived last.
fn pair_namespaces_with_parties(
    namespace_definitions: Vec<DecentralizedNamespaceDefinition>,
    parties_by_namespace: &HashMap<String, Vec<PartyToParticipant>>,
    my_fingerprints: &HashSet<String>,
    prefix_filter: Option<&str>,
) -> Vec<(DecentralizedNamespaceDefinition, String, PartyToParticipant)> {
    let mut paired = Vec::new();

    for definition in namespace_definitions {
        let Some(my_owner_key) = definition
            .owners
            .iter()
            .find(|owner| my_fingerprints.contains(*owner))
            .cloned()
        else {
            continue;
        };
        let Some(parties) = parties_by_namespace.get(&definition.decentralized_namespace) else {
            continue;
        };

        for party in parties {
            // Namespace-scoped discovery does not know about the requested
            // prefix, so apply it to each party the namespace resolved to.
            if !prefix_filter.is_none_or(|prefix| party.party.starts_with(prefix)) {
                continue;
            }
            paired.push((definition.clone(), my_owner_key.clone(), party.clone()));
        }
    }

    paired
}

/// Build the `list_party_to_participant` request used to discover this node's
/// decentralized parties.
///
/// `filter_party` is the only scalable filter here. Canton splits it on `::`
/// and compiles both halves into the store query, while `filter_participant`
/// and `filter_signed_key` are applied in memory after every party has been
/// loaded. So every caller must pass a party filter: an exact id, or
/// [`namespace_party_filter`] for a whole namespace.
fn build_party_to_participant_request(
    synchronizer_id: &str,
    party_filter: Option<&str>,
    participant_id: &str,
) -> ListPartyToParticipantRequest {
    ListPartyToParticipantRequest {
        base_query: Some(BaseQuery {
            store: Some(StoreId {
                store: Some(store_id::Store::Synchronizer(Synchronizer {
                    kind: Some(synchronizer::Kind::PhysicalId(synchronizer_id.to_string())),
                })),
            }),
            proposals: false,
            operation: 0,
            time_query: Some(base_query::TimeQuery::HeadState(())),
            filter_signed_key: String::new(),
            protocol_version: None,
            client_version: None,
        }),
        filter_party: party_filter.unwrap_or_default().to_string(),
        filter_participant: participant_id.to_string(),
    }
}

/// Build a decentralized-namespace query, for one namespace or for all of them.
///
/// An empty namespace enumerates every decentralized namespace on the
/// synchronizer. Canton pushes the mapping type into the store query, so that
/// reads one small slice of the topology store rather than all of it: a
/// synchronizer holds a handful of decentralized namespaces against a
/// `PartyToParticipant` mapping for every party on it.
fn build_decentralized_namespace_request(
    synchronizer_id: &str,
    namespace: &str,
) -> ListDecentralizedNamespaceDefinitionRequest {
    ListDecentralizedNamespaceDefinitionRequest {
        base_query: Some(BaseQuery {
            store: Some(StoreId {
                store: Some(store_id::Store::Synchronizer(Synchronizer {
                    kind: Some(synchronizer::Kind::PhysicalId(synchronizer_id.to_string())),
                })),
            }),
            proposals: false,
            operation: 0,
            time_query: Some(base_query::TimeQuery::HeadState(())),
            filter_signed_key: String::new(),
            protocol_version: None,
            client_version: None,
        }),
        filter_namespace: namespace.to_string(),
    }
}

/// Union every decentralized party ID the node already knows locally.
///
/// Credentials cover configured parties, workflow runs cover a party while it
/// is being onboarded (before credentials exist), and cached rows preserve
/// discovery after the originating workflow has been dismissed. Keeping all
/// three sources prevents exact-filter discovery from hiding a newly added
/// party on a node that already has credentials for another party.
///
/// The validator operator party's credential is skipped. It exists for the
/// Splice cleanup of an unhost, the party is not decentralized, and as the only
/// exact filter it would stop the discovery of the parties this node hosts.
fn known_party_filters(
    party_credentials: &[PartyCredentials],
    validator_operator_party: Option<&CantonId>,
    workflow_party_ids: impl IntoIterator<Item = String>,
    cached_party_ids: impl IntoIterator<Item = String>,
    prefix_filter: Option<&str>,
) -> Vec<String> {
    let mut parties: Vec<_> = party_credentials
        .iter()
        .filter(|credentials| Some(&credentials.dec_party_id) != validator_operator_party)
        .map(|credentials| credentials.dec_party_id.to_string())
        .chain(workflow_party_ids)
        .chain(cached_party_ids)
        .filter(|party_id| prefix_filter.is_none_or(|prefix| party_id.starts_with(prefix)))
        .collect();
    parties.sort();
    parties.dedup();
    parties
}

/// Fetch decentralized parties from Canton topology and ledger APIs.
///
/// Private on purpose: [`discover_and_cache`] is the only way in, so no caller
/// can start a discovery outside the per-prefix claim and the global bound.
async fn fetch_decentralized_parties(
    config: &NodeConfig,
    db: &SqlitePool,
    prefix_filter: Option<&str>,
    auth: Option<WorkflowAuth>,
    party_credentials: &[PartyCredentials],
    opts: PartyReadOpts,
) -> Result<DiscoveredParties> {
    let workflow_runs = db.get_visible_workflow_runs().await?;
    let cached_parties = db.get_dec_parties_by_prefix("").await?;
    let known_party_ids = known_party_filters(
        party_credentials,
        config.validator_operator_party.as_ref(),
        workflow_runs
            .into_iter()
            .filter_map(|run| run.dec_party_id.map(|party_id| party_id.to_string())),
        cached_parties.into_iter().map(|party| party.party_id),
        None,
    );
    let exact_party_filters: Vec<_> = known_party_ids
        .into_iter()
        .filter(|party_id| prefix_filter.is_none_or(|prefix| party_id.starts_with(prefix)))
        .collect();

    let channel = config.admin_channel().await?;

    let mut topology_client = TopologyManagerReadServiceClient::new(channel.clone())
        .max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);
    let mut aggregation_client = TopologyAggregationServiceClient::new(channel.clone())
        .max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);
    let mut vault_client =
        VaultServiceClient::new(channel).max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);

    // Its own Admin API call on a cold process-wide cache, so it carries the
    // same deadline as the reads that follow it.
    let synchronizer_id =
        bounded_call("get_synchronizer_id", utils::get_synchronizer_id(config)).await?;
    let participant_id = config.participant_id().to_string();

    // Wanted twice: to discover which namespaces this node owns a key in, and
    // to pick each party's `my_owner_key` below.
    let namespace_key_fingerprints = my_namespace_fingerprints(&mut vault_client).await?;

    // Prefer exact IDs from every local source. A node with no exact ID for
    // what was asked has to discover: the decentralized namespaces it owns a
    // key in, then the parties its own participant hosts. Both are narrow
    // reads, unlike a participant-scoped party query, which Canton filters in
    // memory only after loading every party on the synchronizer.
    //
    // Keying this on the filters rather than on "knows any party at all"
    // matters for a node that holds one party and is asked about another
    // prefix: it has to discover instead of issuing no query and reporting
    // nothing.
    let mut discovered_definitions = Vec::new();
    let mut namespace_serials = HashMap::new();
    let mut p2p_serials = HashMap::new();
    let party_filters: Vec<String> = if !exact_party_filters.is_empty() {
        exact_party_filters
    } else {
        discovered_definitions = owned_decentralized_namespaces(
            &mut topology_client,
            &synchronizer_id,
            &namespace_key_fingerprints,
            &mut namespace_serials,
        )
        .await?;

        let owned_namespaces: HashSet<String> = discovered_definitions
            .iter()
            .map(|definition| definition.decentralized_namespace.clone())
            .collect();

        discover_hosted_party_ids(
            &mut aggregation_client,
            &synchronizer_id,
            &participant_id,
            prefix_filter,
            &owned_namespaces,
        )
        .await?
    };
    // Keyed to a list: a decentralized namespace is derived from its owner set
    // alone (`compute_decentralized_namespace`), so two parties with the same
    // owners share one, and a namespace-wide filter returns both.
    let mut p2p_by_namespace: HashMap<String, Vec<_>> = HashMap::new();
    // An exact party filter is an identifier *prefix* once Canton has split off
    // the namespace, so two filters can return the same party.
    let mut seen_parties: HashSet<String> = HashSet::new();
    for party_filter in party_filters {
        let response = bounded_read(
            "list_party_to_participant",
            topology_client.list_party_to_participant(tonic::Request::new(
                build_party_to_participant_request(
                    &synchronizer_id,
                    Some(party_filter.as_str()),
                    &participant_id,
                ),
            )),
        )
        .await?
        .into_inner();

        for (context, party_mapping) in topology::p2p_rows(response.results)? {
            let Some((_, namespace)) = party_mapping.party.rsplit_once("::") else {
                continue;
            };
            if namespace.is_empty() {
                continue;
            }
            if !seen_parties.insert(party_mapping.party.clone()) {
                continue;
            }
            if let Some(context) = context.filter(|context| context.serial > 0) {
                p2p_serials.insert(party_mapping.party.clone(), i64::from(context.serial));
            }
            p2p_by_namespace
                .entry(namespace.to_string())
                .or_default()
                .push(party_mapping);
        }
    }

    // Discovery already read these, so only the exact-ID path pays for them.
    let mut definitions = discovered_definitions;
    let already_known: HashSet<String> = definitions
        .iter()
        .map(|definition| definition.decentralized_namespace.clone())
        .collect();

    let mut namespaces: Vec<_> = p2p_by_namespace
        .keys()
        .filter(|namespace| !already_known.contains(*namespace))
        .cloned()
        .collect();
    namespaces.sort();
    for namespace in namespaces {
        let response = bounded_read(
            "list_decentralized_namespace_definition",
            topology_client.list_decentralized_namespace_definition(tonic::Request::new(
                build_decentralized_namespace_request(&synchronizer_id, &namespace),
            )),
        )
        .await?
        .into_inner();
        definitions.extend(response.results.into_iter().filter_map(|result| {
            let item = result.item?;
            if let Some(context) = result.context.filter(|context| context.serial > 0) {
                namespace_serials.insert(
                    item.decentralized_namespace.clone(),
                    i64::from(context.serial),
                );
            }
            Some(item)
        }));
    }

    // Filter to parties where this participant is a member.
    let my_parties = pair_namespaces_with_parties(
        definitions,
        &p2p_by_namespace,
        &namespace_key_fingerprints,
        prefix_filter,
    );

    // Stable order, so a paged caller sees each party once across requests.
    let mut my_parties = my_parties;
    my_parties.sort_by(|a, b| a.2.party.cmp(&b.2.party));
    let total = my_parties.len();
    if let Some((offset, limit)) = opts.page {
        my_parties = my_parties.into_iter().skip(offset).take(limit).collect();
    }

    // Check if we're in test mode (mock auth)
    let test_mode = matches!(auth, Some(WorkflowAuth::Mock(_)));

    // Hoisted out of the per-party futures: both are the same for every party,
    // and `list_packages` is a whole-participant Admin API read. Building them
    // per party meant one full package inventory in flight per hosted party.
    let packages = default_package_config();
    // One rules contract per party is all the parties list has a consumer for.
    let templates = if opts.include_contracts {
        contract_templates_all(&packages)
    } else {
        rules_templates(&packages)
    };
    // Only when some party can use it. With no auth and no test mode every
    // per-party read below is skipped, so fetching a whole-participant
    // inventory would be pure waste — and it was never fetched on that path
    // before, when `get_contracts` fetched it for itself. A node that holds no
    // party reads nothing either, which is the ordinary state of one that has
    // not been onboarded yet.
    let package_versions = if !my_parties.is_empty() && (auth.is_some() || test_mode) {
        match fetch_package_versions(config).await {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!("Failed to load package versions from Admin API: {e}");
                HashMap::new()
            }
        }
    } else {
        HashMap::new()
    };

    // Fetch contracts and metadata for all parties, at most
    // `PARTY_READ_CONCURRENCY` at a time.
    let parties = utils::bounded_ordered(
        PARTY_READ_CONCURRENCY,
        my_parties.into_iter().map(|(item, my_owner_key, p2p)| {
            let config = config.clone();
            let auth = auth.clone();
            let packages = &packages;
            let package_versions = &package_versions;
            let templates = templates.as_slice();
            let party_id_str = p2p.party.clone();
            async move {
                let party_id = CantonId::parse(&p2p.party)?;
                // Get token for this party from auth (real or mock).
                // Registry uses raw string keys (`_by_str`) so we still
                // need party_id_str for lookup.
                let token = match &auth {
                    Some(WorkflowAuth::Keycloak(registry)) => {
                        match registry.get_by_str(&party_id_str) {
                            Some(tm) => tm.get_token().await.ok(),
                            None => None,
                        }
                    }
                    Some(WorkflowAuth::Mock(mock_registry)) => {
                        Some(mock_registry.get_by_str(&party_id_str).await.get_token())
                    }
                    None => None,
                };

                let token_clone = token.clone();
                let (contracts, local_metadata) = if token.is_some() || test_mode {
                    tokio::join!(
                        async {
                            get_contracts(
                                &config,
                                &party_id,
                                token,
                                packages,
                                package_versions,
                                templates,
                            )
                            .await
                            .unwrap_or_else(|e| {
                                tracing::warn!("Failed to get contracts for {party_id_str}: {e}");
                                Vec::new()
                            })
                        },
                        async {
                            get_party_metadata(&config, &party_id, token_clone)
                                .await
                                .ok()
                                .flatten()
                        }
                    )
                } else {
                    (Vec::new(), None)
                };

                let self_uid = config.participant_id().to_string();
                let participants: Vec<ParticipantInfo> = p2p
                    .participants
                    .iter()
                    .filter_map(|p| {
                        let participant_uid = CantonId::parse(&p.participant_uid).ok()?;
                        let owner_key = if participant_uid.to_string() == self_uid {
                            Some(my_owner_key.clone())
                        } else {
                            None // resolved later via Noise polling of peers
                        };
                        Some(ParticipantInfo {
                            participant_uid,
                            permission: permission_from_proto(p.permission),
                            owner_key,
                        })
                    })
                    .collect();

                let (participants, non_hosting_owners) =
                    with_cached_owner_claims(db, &party_id, &item.owners, participants).await;

                Ok::<_, anyhow::Error>(DecentralizedParty {
                    party_id,
                    threshold: item.threshold,
                    confirmation_threshold: i32::try_from(p2p.threshold).ok(),
                    owners: item.owners,
                    my_owner_key: Some(my_owner_key),
                    participants,
                    non_hosting_owners,
                    contracts,
                    local_metadata,
                })
            }
        }),
    )
    .await;

    let topology_versions = parties
        .iter()
        .filter_map(|party| {
            Some((
                party.party_id.to_string(),
                DecPartyTopologyVersion {
                    namespace_serial: *namespace_serials.get(&party.party_id.namespace.to_hex())?,
                    p2p_serial: *p2p_serials.get(&party.party_id.to_string())?,
                },
            ))
        })
        .collect();
    Ok(DiscoveredParties {
        response: DecentralizedPartiesResponse {
            parties,
            total,
            source: ResponseSource::Live,
            refreshing: false,
        },
        topology_versions,
    })
}

/// Which participant is quarantined for which party.
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct QuarantineQuery {
    /// The decentralized party the failed replication was for.
    pub party_id: String,
    /// The participant that may hold part of its ACS.
    pub participant_id: String,
}

/// Lift an ACS-import quarantine.
///
/// A transfer that failed after bytes had reached Canton leaves the
/// participant holding an unknown fraction of the party's ACS, and Canton
/// offers no way to ask how much. Replication onto it is refused until an
/// operator confirms it has been repaired or restored, which is what this
/// records. It does not repair anything.
#[utoipa::path(
    tag = "Parties",
    params(QuarantineQuery),
    responses(
        (status = 200, description = "Quarantine lifted, or none was set"),
        (status = 400, description = "Malformed party or participant id", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[delete("/acs-import-quarantine")]
pub async fn clear_acs_import_quarantine(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    query: web::Query<QuarantineQuery>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let (Ok(party_id), Ok(participant_id)) = (
        CantonId::parse(&query.party_id),
        CantonId::parse(&query.participant_id),
    ) else {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "party_id and participant_id must be valid Canton ids".to_string(),
        });
    };

    match data
        .db
        .clear_acs_import_quarantine(&party_id, &participant_id)
        .await
    {
        Ok(lifted) => {
            if lifted {
                tracing::warn!(
                    "ACS-import quarantine lifted for {participant_id} on {party_id} — \
                     an operator has declared the participant repaired"
                );
            }
            HttpResponse::Ok().json(serde_json::json!({ "lifted": lifted }))
        }
        Err(e) => HttpResponse::InternalServerError().json(ErrorResponse {
            error: format!("Failed to lift the quarantine: {e}"),
        }),
    }
}

#[utoipa::path(
    tag = "Packages",
    responses(
        (status = 200, description = "Vetted packages", body = Vec<VettedPackageInfo>),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
/// Get vetted packages for this participant
#[get("/packages/vetted")]
pub async fn get_vetted_packages(data: web::Data<AppState>) -> impl Responder {
    // Reads topology vetting state. Neither list contains the other: a DAR can
    // be uploaded without being vetted, and a vetting can outlive its DAR
    // (e.g. after a restore from backup).
    match fetch_vetted_packages(&data.config).await {
        Ok(packages) => HttpResponse::Ok().json(packages),
        Err(e) => {
            tracing::error!("Failed to list vetted packages: {e:#}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to list vetted packages: {e}"),
            })
        }
    }
}

/// Expected versions for the package families that have a trusted source
///
/// Only Splice packages have one: the DSO's AmuletRules pins the version of
/// each Splice package the network runs. Every other package has no expected
/// version, and the caller compares observed versions only.
#[utoipa::path(
    tag = "Packages",
    responses(
        (status = 200, description = "Expected package versions", body = ExpectedVersionsResponse),
        (status = 502, description = "The DSO API could not be read", body = ErrorResponse)
    )
)]
#[get("/packages/expected-versions")]
pub async fn get_expected_versions(data: web::Data<AppState>) -> impl Responder {
    let now = Utc::now();
    let packages = match fetch_dso_info(&data.http_client, &data.config).await {
        Ok(dso) => expected_splice_versions(&dso, now),
        Err(e) => Err(e),
    };
    match packages {
        Ok(packages) => HttpResponse::Ok().json(ExpectedVersionsResponse {
            source: "DSO AmuletRules".to_string(),
            fetched_at: now.timestamp(),
            packages,
        }),
        Err(e) => {
            tracing::warn!("Failed to read expected package versions: {e:#}");
            HttpResponse::BadGateway().json(ErrorResponse {
                error: format!("Failed to read expected package versions: {e}"),
            })
        }
    }
}

/// Check connectivity status of all participants
#[utoipa::path(
    tag = "Parties",
    responses(
        (status = 200, description = "Participants connection status", body = ParticipantsStatusResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/participants-status")]
pub async fn get_participants_status(data: web::Data<AppState>) -> impl Responder {
    match check_participants_status(&data.config, &data.db).await {
        Ok(response) => HttpResponse::Ok().json(response),
        Err(e) => {
            tracing::error!("Failed to check participants status: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to check participants status: {e}"),
            })
        }
    }
}

async fn check_participants_status(
    config: &NodeConfig,
    db: &SqlitePool,
) -> Result<ParticipantsStatusResponse> {
    let network_config = NetworkConfig::from_peers(db.get_all_peers().await?);
    let current_participant_id = config.participant_id();
    let keypair = NoiseKeypair::from_file(&config.key_file_path()).await?;

    let mut status_futures = Vec::new();

    for peer in network_config.peers.iter() {
        let peer_id = peer.participant_id.to_string();
        let is_self = peer.participant_id == *current_participant_id;

        if is_self {
            status_futures.push(tokio::spawn(async move {
                ParticipantStatus {
                    id: peer_id,
                    status: ConnectionStatus::CurrentNode,
                    latency_ms: None,
                    workflow: None,
                    version: Some(crate::build_info::SEMVER.to_string()),
                    build_version: Some(crate::build_info::build_version().to_string()),
                    wire_version: Some(WIRE_VERSION),
                }
            }));
            continue;
        }

        let peer_pub_key = parse_public_key(&peer.public_key).ok();
        let psk = peer_pub_key.map(|pk| keypair.derive_psk(&pk));
        let identity = current_participant_id.to_string();
        let address = peer.address.clone();
        let port = peer.port;
        let noise_retry_cfg = config.noise_retry.clone();

        status_futures.push(tokio::spawn(async move {
            let (Some(psk), Some(_)) = (psk, peer_pub_key) else {
                // Public key parse failed — no PSK available; classify as handshake-side.
                return ParticipantStatus {
                    id: peer_id,
                    status: ConnectionStatus::HandshakeFailed,
                    latency_ms: None,
                    workflow: None,
                    version: None,
                    build_version: None,
                    wire_version: None,
                };
            };

            let started = std::time::Instant::now();
            match send_noise_message_with_retry(
                &address,
                port,
                &psk,
                identity.as_bytes(),
                &Message::new_empty(MessageType::Health),
                &noise_retry_cfg,
            )
            .await
            {
                Ok(response) => {
                    // A successful Noise round-trip means the peer is reachable;
                    // classify_health_reply extracts its workflow state (or None
                    // if the peer is on older code that doesn't answer Health).
                    let latency_ms = u64::try_from(started.elapsed().as_millis()).ok();
                    let reply = classify_health_reply(&response);
                    ParticipantStatus {
                        id: peer_id,
                        status: reply.status,
                        latency_ms,
                        workflow: reply.workflow,
                        version: reply.version,
                        build_version: reply.build_version,
                        wire_version: Some(WIRE_VERSION),
                    }
                }
                Err(e) => {
                    // Map NoiseError -> ConnectionStatus (binary semantics — Unreachable
                    // covers transport-side failures; HandshakeFailed covers everything
                    // else). A version mismatch stays HandshakeFailed so older clients
                    // still read it; `wire_version` tells it apart.
                    let (status, wire_version) = match &e {
                        NoiseError::TcpConnectionTimeout(_)
                        | NoiseError::TcpConnectionFailed(_)
                        | NoiseError::Io(_)
                        | NoiseError::Hyper(_)
                        | NoiseError::RequestTimeout => (ConnectionStatus::Unreachable, None),
                        NoiseError::WireVersionMismatch { peer } => {
                            (ConnectionStatus::HandshakeFailed, Some(*peer))
                        }
                        _ => (ConnectionStatus::HandshakeFailed, None),
                    };
                    ParticipantStatus {
                        id: peer_id,
                        status,
                        latency_ms: None,
                        workflow: None,
                        version: None,
                        build_version: None,
                        wire_version,
                    }
                }
            }
        }));
    }

    let results = futures::future::join_all(status_futures).await;
    let statuses: Vec<ParticipantStatus> = results.into_iter().filter_map(|r| r.ok()).collect();

    Ok(ParticipantsStatusResponse {
        statuses,
        wire_version: Some(WIRE_VERSION),
    })
}

/// Query parameters for the peer package comparison
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ComparePeersQuery {
    /// Comma-separated participant ids to compare against. Omitted means every
    /// configured peer. A participant need not be a configured peer: its
    /// vetting is read from the synchronizer, which holds every participant's.
    #[serde(default)]
    pub participants: Option<String>,
}

/// Compare this node's packages with each peer's, read from the synchronizer
#[utoipa::path(
    tag = "Packages",
    params(ComparePeersQuery),
    responses(
        (status = 200, description = "Peer package comparison", body = PeerPackageComparison),
        (status = 400, description = "A participant id does not parse", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/packages/compare-peers")]
pub async fn compare_peer_packages(
    data: web::Data<AppState>,
    query: web::Query<ComparePeersQuery>,
) -> impl Responder {
    let selection = match query.participants.as_deref().map(parse_participant_list) {
        None => None,
        Some(Ok(ids)) => Some(ids),
        Some(Err(e)) => {
            return HttpResponse::BadRequest().json(ErrorResponse {
                error: format!("Invalid participants: {e}"),
            });
        }
    };
    match fetch_peer_packages(&data.config, &data.db, selection).await {
        Ok(comparison) => HttpResponse::Ok().json(comparison),
        Err(e) => {
            tracing::error!("Failed to compare peer packages: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to compare peer packages: {e}"),
            })
        }
    }
}

/// What an operator should check, for a Noise request to a peer that failed.
///
/// The raw error names a symptom — `snow error: input error`,
/// `Message too short: got 0` — and an operator reading it has no way to get
/// from there to an action. Each arm below names the thing to go and look at.
///
/// The match is exhaustive (no wildcard), so a new `NoiseError` variant must
/// be given a hint rather than silently inheriting a vague one.
fn peer_failure_hint(err: &NoiseError) -> &'static str {
    match err {
        NoiseError::TcpConnectionTimeout(_) | NoiseError::TcpConnectionFailed(_) => {
            "nothing is accepting connections on that address — check the peer is up and that \
             its advertised host/port reach it from here"
        }
        NoiseError::RequestTimeout => {
            "connected, but the peer never answered — it may be overloaded, or wedged mid-request"
        }
        NoiseError::Noise(_) | NoiseError::HandshakeFailed | NoiseError::DecryptionError => {
            "the Noise handshake failed — this node's key or the derived PSK does not match what \
             the peer expects, so check each side has the other's current public key"
        }
        NoiseError::WireVersionMismatch { .. } => {
            "the peer speaks a different decman wire protocol, so the key is not the problem — \
             the error names both versions; upgrade whichever side is older"
        }
        NoiseError::BadStatusCode(..) => {
            "the peer answered but refused the request — it may not have this node registered as \
             a peer, or a load balancer in front of it has no healthy backend"
        }
        NoiseError::InvalidMessage => {
            "the peer answered with something this build cannot parse — most often an empty body \
             from a denied request or an unhealthy proxy, or a peer on an older wire format"
        }
        NoiseError::PayloadTooLarge { .. } => {
            "the peer's reply is larger than this node accepts — the error states its size and \
             the limit"
        }
        NoiseError::JsonSerialization(_) => {
            "the peer's payload did not deserialize — likely a version skew between the two builds"
        }
        NoiseError::Io(_) | NoiseError::Hyper(_) => {
            "the connection broke mid-request — check for a proxy or firewall closing idle \
             connections between the two nodes"
        }
        NoiseError::Http(_)
        | NoiseError::InvalidUri(_)
        | NoiseError::UriParsingError(_)
        | NoiseError::UnknownPeer(_)
        | NoiseError::Anyhow(_) => {
            "check this peer's address, port and public key in the peers table"
        }
    }
}

/// The local package list, and each peer's, for the comparison table.
///
/// The two sides do not measure the same thing. `local_packages` comes from
/// this participant's `PackageService`, so it is what this node has UPLOADED.
/// Each peer's list comes from the topology store, so it is what that peer has
/// VETTED. A package uploaded here but not yet vetted here therefore renders as
/// a mismatch against every peer, because no peer can have vetted it either.
///
/// Reading the local side through `fetch_vetted_packages` would remove that
/// asymmetry, at the cost of dropping uploaded-but-unvetted packages from the
/// operator's table entirely. That is a UI decision, so it is left out of the
/// change that moved the peer side onto the topology store.
/// The distinct participant ids in a comma-separated list, in list order.
fn parse_participant_list(raw: &str) -> Result<Vec<CantonId>> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let id = CantonId::parse(part)?;
        if seen.insert(id.to_string()) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Who to compare against: the `selection` when given, else every configured
/// peer. This node is left out, as its own list is the reference. A selected
/// participant that is not a configured peer has no name to show.
fn comparison_targets(
    peers: &[Peer],
    selection: Option<Vec<CantonId>>,
    current: &CantonId,
) -> Vec<(CantonId, String)> {
    let targets: Vec<(CantonId, String)> = match selection {
        None => peers
            .iter()
            .map(|p| (p.participant_id.clone(), p.name.clone()))
            .collect(),
        Some(ids) => ids
            .into_iter()
            .map(|id| {
                let name = peers
                    .iter()
                    .find(|p| p.participant_id == id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                (id, name)
            })
            .collect(),
    };
    targets
        .into_iter()
        .filter(|(id, _)| id != current)
        .collect()
}

async fn fetch_peer_packages(
    config: &NodeConfig,
    db: &SqlitePool,
    selection: Option<Vec<CantonId>>,
) -> Result<PeerPackageComparison> {
    let mut client = PackageServiceClient::new(config.admin_channel().await?);
    let local_response = client
        .list_packages(tonic::Request::new(ListPackagesRequest {
            limit: 0,
            filter_name: String::new(),
        }))
        .await?
        .into_inner();

    let local_packages: Vec<PackageInfo> = local_response
        .package_descriptions
        .into_iter()
        .map(|p| PackageInfo {
            package_id: p.package_id,
            name: p.name,
            version: p.version,
        })
        .collect();

    let local_index: HashMap<&str, &PackageInfo> = local_packages
        .iter()
        .map(|p| (p.package_id.as_str(), p))
        .collect();

    let peers = db.get_all_peers().await?;
    let targets = comparison_targets(&peers, selection, config.participant_id());

    // One reader for the whole set: the synchronizer id and the admin channel
    // are resolved once, not once per peer. The reads stay sequential on
    // purpose — this endpoint is an operator's button click over a handful of
    // peers, and each read is local.
    let mut reader = TopologyReader::connect(config).await?;
    let mut results = Vec::with_capacity(targets.len());
    for (participant_id, name) in targets {
        let read = reader.vetted_package_ids(&participant_id).await;
        results.push(peer_package_result(
            &participant_id,
            name,
            read,
            &local_index,
        ));
    }

    Ok(PeerPackageComparison {
        local_packages,
        peers: results,
    })
}

/// One comparison row, from this node's topology read of `participant_id`.
///
/// `reachable` keeps its wire meaning — "this node has that peer's package
/// list" — but nothing is reached any more. A peer whose read succeeds and
/// names nothing is reported as `NoVettedPackages`: an empty vetting set means
/// the peer cannot run any Daml, which an operator must act on, so it is not
/// reported as a healthy peer holding zero packages.
fn peer_package_result(
    participant_id: &CantonId,
    name: String,
    read: Result<Vec<String>>,
    local_index: &HashMap<&str, &PackageInfo>,
) -> PeerPackageResult {
    let participant_id = participant_id.to_string();
    match read {
        Ok(ids) if ids.is_empty() => PeerPackageResult {
            participant_id,
            name,
            reachable: false,
            error_kind: Some(PeerErrorKind::NoVettedPackages),
            packages: vec![],
        },
        Ok(ids) => {
            // A package this node does not hold has no description to join, so
            // it shows with its id and empty name/version.
            let mut packages: Vec<PackageInfo> = ids
                .into_iter()
                .map(|id| match local_index.get(id.as_str()) {
                    Some(local) => (*local).clone(),
                    None => PackageInfo {
                        package_id: id,
                        name: String::new(),
                        version: String::new(),
                    },
                })
                .collect();
            packages.sort_by(|a, b| {
                (&a.name, &a.version, &a.package_id).cmp(&(&b.name, &b.version, &b.package_id))
            });
            PeerPackageResult {
                participant_id,
                name,
                reachable: true,
                error_kind: None,
                packages,
            }
        }
        Err(e) => {
            tracing::warn!(
                peer = %participant_id,
                error = %format!("{e:#}"),
                "vetted-package read failed"
            );
            PeerPackageResult {
                participant_id,
                name,
                reachable: false,
                error_kind: Some(PeerErrorKind::TopologyReadFailed),
                packages: vec![],
            }
        }
    }
}

/// Query the local participant's vault for namespace key fingerprints.
/// Returns a set of fingerprints that identify this node as an owner.
async fn get_local_namespace_fingerprints(config: &NodeConfig) -> Result<HashSet<String>> {
    let mut vault_client = VaultServiceClient::new(config.admin_channel().await?)
        .max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);

    my_namespace_fingerprints(&mut vault_client).await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http::StatusCode;
    use tokio::net::TcpListener;
    use tokio_noise::handshakes::nn_psk2::Responder as NoiseResponder;

    use super::*;
    use crate::{
        config::{Network, NoiseRetryConfig},
        db::MIGRATOR,
    };

    fn test_peer(name: &str) -> anyhow::Result<Peer> {
        Ok(Peer {
            participant_id: CantonId::parse(
                "participant::12200ad4539c269a7b13af6806fb2ee326e7c0d7233fa6144004c416502a2c73fb0b",
            )?,
            name: name.to_string(),
            address: "unused".to_string(),
            port: 0,
            public_key: String::new(),
            party: None,
        })
    }

    fn uid(tag: u8) -> anyhow::Result<CantonId> {
        let ns = format!("1220{:0>64}", format!("{tag:02x}"));
        CantonId::parse(&format!("p{tag}::{ns}"))
    }

    fn host(tag: u8, owner_key: Option<&str>) -> anyhow::Result<ParticipantInfo> {
        Ok(ParticipantInfo {
            participant_uid: uid(tag)?,
            permission: Permission::Confirmation,
            owner_key: owner_key.map(str::to_string),
        })
    }

    fn keys(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// An owner nobody hosts with shows up, named by whoever claimed it.
    #[test]
    fn an_owner_no_host_holds_is_listed() -> anyhow::Result<()> {
        let hosts = [host(1, Some("k1"))?, host(2, Some("k2"))?];
        let claims: HashMap<String, CantonId> = [("k3".to_string(), uid(3)?)].into();

        let listed = non_hosting_owners(&keys(&["k1", "k2", "k3", "k4"]), &hosts, &claims);

        assert_eq!(
            listed,
            vec![
                NonHostingOwner {
                    owner_key: "k3".to_string(),
                    participant_uid: Some(uid(3)?),
                },
                NonHostingOwner {
                    owner_key: "k4".to_string(),
                    participant_uid: None,
                },
            ]
        );
        Ok(())
    }

    /// While a host's key is unknown, an unclaimed owner may be that host's,
    /// so only owners that a non-host claimed are listed.
    #[test]
    fn an_unclaimed_owner_waits_for_every_host_key() -> anyhow::Result<()> {
        let hosts = [host(1, Some("k1"))?, host(2, None)?];
        let claims: HashMap<String, CantonId> = [("k3".to_string(), uid(3)?)].into();

        let listed = non_hosting_owners(&keys(&["k1", "k2", "k3"]), &hosts, &claims);

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].owner_key, "k3");
        Ok(())
    }

    /// A cached key that is no longer an owner says nothing about the host's
    /// current key, so it does not count as known.
    #[test]
    fn a_stale_host_key_does_not_count_as_known() -> anyhow::Result<()> {
        let hosts = [host(1, Some("k1"))?, host(2, Some("old"))?];

        let listed = non_hosting_owners(&keys(&["k1", "k2"]), &hosts, &HashMap::new());

        assert!(listed.is_empty(), "listed {listed:?}");
        Ok(())
    }

    /// A claim by a host is that host's key, even when the host row has not
    /// learned it yet.
    #[test]
    fn a_key_a_host_claimed_is_not_listed() -> anyhow::Result<()> {
        let hosts = [host(1, Some("k1"))?, host(2, None)?];
        let claims: HashMap<String, CantonId> = [("k2".to_string(), uid(2)?)].into();

        let listed = non_hosting_owners(&keys(&["k1", "k2"]), &hosts, &claims);

        assert!(listed.is_empty(), "listed {listed:?}");
        Ok(())
    }

    /// The live read knows only this node's key. The cache fills in the other
    /// hosts' keys and the claims, so the live answer lists the same owners
    /// as a cached one.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_live_read_lists_owners_from_the_cache(pool: SqlitePool) -> anyhow::Result<()> {
        let party_id = CantonId::parse(&format!("net-a::1220{}", "ab".repeat(32)))?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            party_id: party_id.to_string(),
            prefix: "net-a".to_string(),
            threshold: 2,
            updated_at: 0,
            my_owner_key: Some("k1".to_string()),
            confirmation_threshold: None,
        })
        .await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id.to_string(),
                participant_uid: uid(2)?.to_string(),
                permission: "confirmation".to_string(),
                owner_key: Some("k2".to_string()),
                signing_key: None,
            }],
        )
        .await?;
        tx.replace_dec_party_owners(&party_id, &keys(&["k1", "k2", "k3"]))
            .await?;
        tx.update_owner_claim(&party_id, "k3", &uid(3)?.to_string())
            .await?;
        Commitable::commit(tx).await?;

        let live = vec![host(1, Some("k1"))?, host(2, None)?];
        let (participants, listed) =
            with_cached_owner_claims(&pool, &party_id, &keys(&["k1", "k2", "k3"]), live).await;

        assert_eq!(participants[1].owner_key.as_deref(), Some("k2"));
        assert_eq!(
            listed,
            vec![NonHostingOwner {
                owner_key: "k3".to_string(),
                participant_uid: Some(uid(3)?),
            }]
        );
        Ok(())
    }

    /// Host 2 rotated its owner key from k2 to k4, and the cache still holds
    /// k2. The live read leaves host 2's key unknown, so the topology fallback
    /// looks it up, and the unclaimed k4 is not listed as hosting nothing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_live_read_drops_a_cached_key_that_is_no_longer_an_owner(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let party_id = CantonId::parse(&format!("net-a::1220{}", "ab".repeat(32)))?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            party_id: party_id.to_string(),
            prefix: "net-a".to_string(),
            threshold: 2,
            updated_at: 0,
            my_owner_key: Some("k1".to_string()),
            confirmation_threshold: None,
        })
        .await?;
        tx.replace_dec_party_participants(
            &party_id,
            &[DecPartyParticipantRow {
                dec_party_id: party_id.to_string(),
                participant_uid: uid(2)?.to_string(),
                permission: "confirmation".to_string(),
                owner_key: Some("k2".to_string()),
                signing_key: None,
            }],
        )
        .await?;
        tx.replace_dec_party_owners(&party_id, &keys(&["k1", "k4"]))
            .await?;
        Commitable::commit(tx).await?;

        let live = vec![host(1, Some("k1"))?, host(2, None)?];
        let (participants, listed) =
            with_cached_owner_claims(&pool, &party_id, &keys(&["k1", "k4"]), live).await;

        assert_eq!(participants[1].owner_key, None);
        assert_eq!(listed, Vec::new());
        Ok(())
    }

    #[test]
    fn a_peers_vetted_ids_join_the_local_names() -> anyhow::Result<()> {
        let local = PackageInfo {
            package_id: "pkg-a".to_string(),
            name: "governance-core".to_string(),
            version: "1.0.0".to_string(),
        };
        let index: HashMap<&str, &PackageInfo> = [("pkg-a", &local)].into_iter().collect();

        let got = peer_package_result(
            &test_peer("p2")?.participant_id,
            "p2".to_string(),
            Ok(vec!["pkg-a".to_string(), "pkg-unknown".to_string()]),
            &index,
        );

        assert!(got.reachable);
        assert_eq!(got.error_kind, None);
        // A package this node holds carries its name; one it does not hold
        // still appears, by id, so the operator sees the difference.
        assert_eq!(got.packages.len(), 2);
        let named: Vec<&str> = got.packages.iter().map(|p| p.name.as_str()).collect();
        assert!(named.contains(&"governance-core"), "{named:?}");
        let ids: Vec<&str> = got.packages.iter().map(|p| p.package_id.as_str()).collect();
        assert!(ids.contains(&"pkg-unknown"), "{ids:?}");
        Ok(())
    }

    #[test]
    fn a_peer_that_has_vetted_nothing_is_not_reported_healthy() -> anyhow::Result<()> {
        // An empty vetting set means the peer can run no Daml at all. That is
        // an operator problem, not a peer holding zero packages.
        let index: HashMap<&str, &PackageInfo> = HashMap::new();
        let got = peer_package_result(
            &test_peer("p2")?.participant_id,
            "p2".to_string(),
            Ok(vec![]),
            &index,
        );

        assert!(!got.reachable);
        assert_eq!(got.error_kind, Some(PeerErrorKind::NoVettedPackages));
        assert!(got.packages.is_empty());
        Ok(())
    }

    #[test]
    fn a_failed_topology_read_names_itself() -> anyhow::Result<()> {
        let index: HashMap<&str, &PackageInfo> = HashMap::new();
        let got = peer_package_result(
            &test_peer("p2")?.participant_id,
            "p2".to_string(),
            Err(anyhow::anyhow!("synchronizer unreachable")),
            &index,
        );

        assert!(!got.reachable);
        assert_eq!(got.error_kind, Some(PeerErrorKind::TopologyReadFailed));
        assert!(got.packages.is_empty());
        Ok(())
    }

    const OTHER_PARTICIPANT: &str =
        "participant-9::12200ad4539c269a7b13af6806fb2ee326e7c0d7233fa6144004c416502a2c73fb0b";
    const SELF_PARTICIPANT: &str =
        "self::12200ad4539c269a7b13af6806fb2ee326e7c0d7233fa6144004c416502a2c73fb0b";

    #[test]
    fn a_participant_list_parses_trims_and_dedups() -> anyhow::Result<()> {
        let peer = test_peer("p2")?.participant_id.to_string();
        let raw = format!(" {peer}, {OTHER_PARTICIPANT},,{peer} ");

        let ids = parse_participant_list(&raw)?;

        let got: Vec<String> = ids.iter().map(ToString::to_string).collect();
        assert_eq!(got, vec![peer, OTHER_PARTICIPANT.to_string()]);
        Ok(())
    }

    #[test]
    fn a_malformed_participant_is_rejected() {
        assert!(parse_participant_list("not-a-participant").is_err());
    }

    #[test]
    fn no_selection_compares_every_peer_but_this_node() -> anyhow::Result<()> {
        let peer = test_peer("p2")?;
        let mut self_row = test_peer("me")?;
        self_row.participant_id = CantonId::parse(SELF_PARTICIPANT)?;
        let current = self_row.participant_id.clone();

        let targets = comparison_targets(&[peer.clone(), self_row], None, &current);

        assert_eq!(targets, vec![(peer.participant_id, "p2".to_string())]);
        Ok(())
    }

    #[test]
    fn a_selection_names_known_peers_and_keeps_unknown_participants() -> anyhow::Result<()> {
        // A party can be hosted on a participant this node has no peer row
        // for. Its vetting is still on the synchronizer, so it stays in the
        // comparison, without a name.
        let peer = test_peer("p2")?;
        let other = CantonId::parse(OTHER_PARTICIPANT)?;
        let current = CantonId::parse(SELF_PARTICIPANT)?;
        let peer_id = peer.participant_id.clone();
        let selection = vec![other.clone(), current.clone(), peer_id.clone()];

        let targets = comparison_targets(&[peer], Some(selection), &current);

        assert_eq!(
            targets,
            vec![(other, String::new()), (peer_id, "p2".to_string())]
        );
        Ok(())
    }

    #[test]
    fn peer_packages_sort_stably() -> anyhow::Result<()> {
        // The UI renders this list directly, so two reads of an unchanged
        // peer must not reorder it. Topology order is not stable.
        let index: HashMap<&str, &PackageInfo> = HashMap::new();
        let ids = vec![
            "pkg-c".to_string(),
            "pkg-a".to_string(),
            "pkg-b".to_string(),
        ];
        let got = peer_package_result(
            &test_peer("p2")?.participant_id,
            "p2".to_string(),
            Ok(ids),
            &index,
        );

        let order: Vec<&str> = got.packages.iter().map(|p| p.package_id.as_str()).collect();
        assert_eq!(order, vec!["pkg-a", "pkg-b", "pkg-c"]);
        Ok(())
    }

    /// Discovery is the same query on every network, because it reads the
    /// decentralized-namespace mappings rather than every party. MainNet used
    /// to be the size problem, so it must not be treated as a special case
    /// again: with nothing listening, every network has to fail rather than
    /// quietly answer empty.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn every_network_discovers_the_same_way(pool: SqlitePool) {
        for network in [Network::Devnet, Network::Testnet, Network::Mainnet] {
            let config = closed_admin_api(network);

            let result = fetch_decentralized_parties(
                &config,
                &pool,
                None,
                None,
                &[],
                PartyReadOpts::default(),
            )
            .await;

            assert!(result.is_err(), "{network:?} must attempt discovery");
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_older_discovery_cannot_reintroduce_a_completed_kicks_intermediate_state(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let mut confirmed = a_party()?;
        confirmed.threshold = 2;
        confirmed.confirmation_threshold = Some(2);
        confirmed.owners = vec!["surviving-owner".to_string()];
        let versions = HashMap::from([(
            confirmed.party_id.to_string(),
            DecPartyTopologyVersion {
                namespace_serial: 2,
                p2p_serial: 2,
            },
        )]);
        store_parties_to_db(&pool, "cbtc", &[confirmed.clone()], &versions).await?;
        let mut intermediate = confirmed.clone();
        intermediate.confirmation_threshold = Some(3);
        intermediate.owners.push("old-owner".to_string());
        let old = HashMap::from([(
            confirmed.party_id.to_string(),
            DecPartyTopologyVersion {
                namespace_serial: 2,
                p2p_serial: 1,
            },
        )]);

        store_parties_to_db(&pool, "cbtc", &[intermediate], &old).await?;

        let cached = pool.get_dec_parties_by_prefix("cbtc").await?;
        assert_eq!(cached[0].confirmation_threshold, Some(2));
        let owners = pool.get_dec_party_owners(&confirmed.party_id).await?;
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].owner_key, "surviving-owner");
        Ok(())
    }

    /// The read returned one party without its serials. That party is
    /// skipped and keeps the rows it had. Every other party is still cached.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_party_without_serials_does_not_block_the_others(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let unversioned = a_party()?;
        let mut versioned = a_party()?;
        versioned.party_id = CantonId::parse(&format!("cbtc::1220{}", "ab".repeat(32)))?;
        let serials = |party: &DecentralizedParty, serial: i64| {
            (
                party.party_id.to_string(),
                DecPartyTopologyVersion {
                    namespace_serial: serial,
                    p2p_serial: serial,
                },
            )
        };
        store_parties_to_db(
            &pool,
            "cbtc",
            std::slice::from_ref(&unversioned),
            &HashMap::from([serials(&unversioned, 1)]),
        )
        .await?;

        let mut changed = unversioned.clone();
        changed.threshold = 2;
        versioned.threshold = 3;
        store_parties_to_db(
            &pool,
            "cbtc",
            &[changed, versioned.clone()],
            &HashMap::from([serials(&versioned, 1)]),
        )
        .await?;

        let cached: HashMap<String, i64> = pool
            .get_dec_parties_by_prefix("cbtc")
            .await?
            .into_iter()
            .map(|row| (row.party_id, row.threshold))
            .collect();
        assert_eq!(
            cached,
            HashMap::from([
                (unversioned.party_id.to_string(), 1),
                (versioned.party_id.to_string(), 3),
            ])
        );
        Ok(())
    }

    /// A node that holds one party and is asked about a different prefix has
    /// no exact ID to use, so it must discover under that prefix rather than
    /// issue no query at all and report nothing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_known_party_does_not_mask_another_prefix(pool: SqlitePool) -> anyhow::Result<()> {
        let config = closed_admin_api(Network::Mainnet);
        store_parties_to_db(
            &pool,
            "cbtc",
            &[a_party()?],
            &HashMap::from([(
                a_party()?.party_id.to_string(),
                DecPartyTopologyVersion {
                    namespace_serial: 1,
                    p2p_serial: 1,
                },
            )]),
        )
        .await?;

        let result = fetch_decentralized_parties(
            &config,
            &pool,
            Some("other"),
            None,
            &[],
            PartyReadOpts::default(),
        )
        .await;

        assert!(
            result.is_err(),
            "an unmatched prefix must still be queried against Canton"
        );
        Ok(())
    }

    /// `ListParties` answers with every party the participant hosts, so the
    /// namespace is the only thing separating a decentralized party this node
    /// is a member of from an ordinary party it happens to host.
    #[test]
    fn only_parties_in_an_owned_namespace_are_discovered() {
        let mine = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let theirs = "1220d5010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5893";
        let owned = HashSet::from([mine.to_string()]);

        let found = parties_in_namespaces(
            [
                format!("beta::{mine}"),
                format!("alpha::{mine}"),
                // Same namespace twice: `ListParties` reports a party once per
                // participant that hosts it.
                format!("alpha::{mine}"),
                // Someone else's decentralized party, and an ordinary party on
                // this participant's own namespace.
                format!("outsider::{theirs}"),
                format!("plain::{theirs}"),
                // Malformed, and a namespace with no identifier half, which
                // Canton would never mint.
                "no-delimiter".to_string(),
                format!("::{mine}"),
            ],
            &owned,
        );

        assert_eq!(
            found,
            vec![format!("alpha::{mine}"), format!("beta::{mine}")],
            "expected the owned namespace's parties, sorted and deduplicated"
        );
    }

    /// Nothing can listen on port 1, so any attempt to reach Canton fails
    /// instead of finding a participant a developer happens to be running.
    fn closed_admin_api(network: Network) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.canton.network = network;
        config.canton.admin_api_host = "127.0.0.1".to_string();
        config.canton.admin_api_port = 1;
        config
    }

    /// A party this node does not belong to leaves no cached rows, so without
    /// a record of the completed discovery every request re-ran it. The
    /// boundary matters: the TTL second itself still answers from the record.
    #[test]
    fn a_completed_discovery_answers_until_the_ttl_passes() {
        let now = 1_000_000;

        assert!(!is_within_ttl(None, now));
        assert!(is_within_ttl(Some(now), now));
        assert!(is_within_ttl(Some(now - PARTIES_CACHE_TTL_SECS), now));
        assert!(!is_within_ttl(Some(now - PARTIES_CACHE_TTL_SECS - 1), now));
    }

    /// A backwards clock jump must not pin the answer. A negative age would
    /// satisfy a plain `<= TTL` and hold the record forever.
    #[test]
    fn a_timestamp_from_the_future_is_not_fresh() {
        let now = 1_000_000;

        assert!(!is_within_ttl(Some(now + 1), now));
        assert!(!is_within_ttl(Some(now + 86_400), now));
    }

    /// Only an empty result is recorded. A non-empty one is served from
    /// `dec_parties`, and recording it would make a request that arrives
    /// before that write answer empty for the whole TTL.
    #[tokio::test]
    async fn only_an_empty_discovery_is_recorded() -> anyhow::Result<()> {
        let completed = Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        record_discovery(&completed, "cbtc", &[a_party()?]).await;
        assert!(
            completed.read().await.is_empty(),
            "a non-empty discovery must not be recorded"
        );

        record_discovery(&completed, "cbtc", &[]).await;
        assert!(completed.read().await.contains_key("cbtc"));
        Ok(())
    }

    /// Two parties with the same owners share one decentralized namespace, so
    /// a namespace-scoped query returns both. Reporting one of them silently
    /// loses a party the node is a member of.
    #[test]
    fn a_shared_namespace_reports_every_party_in_it() {
        let namespace = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let mine = "1220aaaa";
        let definition = DecentralizedNamespaceDefinition {
            decentralized_namespace: namespace.to_string(),
            threshold: 1,
            owners: vec![mine.to_string(), "1220bbbb".to_string()],
        };
        let parties_by_namespace = HashMap::from([(
            namespace.to_string(),
            vec![
                a_mapping(&format!("alpha::{namespace}")),
                a_mapping(&format!("beta::{namespace}")),
            ],
        )]);
        let mut fingerprints = HashSet::new();
        fingerprints.insert(mine.to_string());

        let paired = pair_namespaces_with_parties(
            vec![definition.clone()],
            &parties_by_namespace,
            &fingerprints,
            None,
        );

        let found: Vec<_> = paired.iter().map(|(_, _, p2p)| p2p.party.clone()).collect();
        assert_eq!(
            found,
            vec![format!("alpha::{namespace}"), format!("beta::{namespace}")]
        );
        assert!(paired.iter().all(|(_, key, _)| key == mine));

        // The prefix narrows within the namespace, and picks the party by name
        // rather than by whichever mapping arrived last.
        let filtered = pair_namespaces_with_parties(
            vec![definition.clone()],
            &parties_by_namespace,
            &fingerprints,
            Some("beta"),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].2.party, format!("beta::{namespace}"));

        let partial = pair_namespaces_with_parties(
            vec![definition],
            &parties_by_namespace,
            &fingerprints,
            Some("b"),
        );
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].2.party, format!("beta::{namespace}"));
    }

    /// A namespace this node owns no key in is somebody else's party.
    #[test]
    fn a_namespace_without_my_key_is_skipped() {
        let namespace = "1220dddd";
        let definition = DecentralizedNamespaceDefinition {
            decentralized_namespace: namespace.to_string(),
            threshold: 1,
            owners: vec!["1220bbbb".to_string()],
        };
        let parties_by_namespace = HashMap::from([(
            namespace.to_string(),
            vec![a_mapping(&format!("theirs::{namespace}"))],
        )]);

        let paired = pair_namespaces_with_parties(
            vec![definition],
            &parties_by_namespace,
            &HashSet::from(["1220aaaa".to_string()]),
            None,
        );

        assert!(paired.is_empty());
    }

    /// Canton's `ListParties` matches a bare identifier by prefix on a DB
    /// store, so a partial prefix goes to it as is. This pins the request
    /// only; the `create_dec_party` integration phase pins Canton's behavior.
    #[test]
    fn list_parties_request_sends_a_partial_prefix_unchanged() {
        let request = build_list_parties_request(
            vec!["sync::1220abcd".to_string()],
            Some("cb"),
            "participant::abc123",
        );

        assert_eq!(request.filter_party, "cb");
        assert_eq!(request.filter_participant, "participant::abc123");
        assert_eq!(request.synchronizer_ids, vec!["sync::1220abcd".to_string()]);
        assert_eq!(request.limit, MAX_HOSTED_PARTIES);

        let unfiltered = build_list_parties_request(Vec::new(), None, "participant::abc123");
        assert_eq!(unfiltered.filter_party, "");
    }

    fn a_mapping(party: &str) -> PartyToParticipant {
        PartyToParticipant {
            party: party.to_string(),
            threshold: 1,
            participants: Vec::new(),
            party_signing_keys: None,
        }
    }

    /// Eviction must never read as completion. A waiter holding a count for a
    /// prefix that has since been evicted would otherwise take the missing
    /// entry as proof that fresh rows had been written.
    #[test]
    fn an_evicted_count_is_not_a_completed_discovery() {
        assert!(discovery_completed_since(None, Some(1)));
        assert!(discovery_completed_since(Some(4), Some(5)));

        assert!(!discovery_completed_since(None, None));
        assert!(!discovery_completed_since(Some(4), None), "eviction");
        assert!(!discovery_completed_since(Some(4), Some(4)));
        assert!(
            !discovery_completed_since(Some(9), Some(1)),
            "a lower count means the prefix was evicted and started over"
        );
    }

    /// The physical form carries the protocol version and `ListParties` parses
    /// the field as a logical `SynchronizerId`, so sending the physical one
    /// would be refused outright.
    #[test]
    fn the_logical_synchronizer_id_drops_the_protocol_version() {
        let logical = "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7";

        assert_eq!(
            logical_synchronizer_id(&format!("{logical}::35-5")),
            Some(logical)
        );
        // Already logical, or otherwise not the shape we expect: send no
        // filter rather than a request Canton will reject.
        assert_eq!(logical_synchronizer_id(logical), None);
        assert_eq!(logical_synchronizer_id("nonsense"), None);
    }

    /// A discovery that finds parties has to clear a standing empty mark. If
    /// the cache write then fails, the next request must retry rather than
    /// read the old mark as "this prefix has no parties".
    #[tokio::test]
    async fn a_non_empty_discovery_clears_a_standing_mark() -> anyhow::Result<()> {
        let completed = Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        record_discovery(&completed, "cbtc", &[]).await;
        assert!(completed.read().await.contains_key("cbtc"));

        record_discovery(&completed, "cbtc", &[a_party()?]).await;
        assert!(
            !completed.read().await.contains_key("cbtc"),
            "a found party must invalidate the empty mark"
        );
        Ok(())
    }

    /// Eviction has to take the oldest entry, not the whole map: `prefix` is
    /// request-controlled, so clearing would let a stream of unique prefixes
    /// flush the entry a real prefix depends on.
    #[tokio::test]
    async fn a_full_map_evicts_the_oldest_entry() {
        let completed = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let now = now_secs();

        // All fresh, so nothing is dropped for age. The oldest is the one
        // eviction must choose.
        for index in 0..MAX_TRACKED_PREFIXES {
            completed
                .write()
                .await
                .insert(format!("prefix-{index}"), now - (index as i64 % 5));
        }
        completed
            .write()
            .await
            .insert("oldest".to_string(), now - 6);

        record_discovery(&completed, "newcomer", &[]).await;

        let seen = completed.read().await;
        assert!(!seen.contains_key("oldest"), "the oldest entry survived");
        assert!(seen.contains_key("newcomer"));
        assert!(seen.len() > 1, "the map was cleared instead of trimmed");
        drop(seen);

        // Re-stamping a tracked prefix does not grow the map, so it must not
        // evict anyone. Repeated refreshes of one prefix would drain the rest.
        let before: Vec<String> = completed.read().await.keys().cloned().collect();
        record_discovery(&completed, "newcomer", &[]).await;
        let after: Vec<String> = completed.read().await.keys().cloned().collect();
        assert_eq!(
            before.len(),
            after.len(),
            "re-stamping an existing prefix evicted another"
        );
    }

    /// `prefix` comes from the request, so the map has to stay bounded whoever
    /// is asking.
    #[tokio::test]
    async fn recording_drops_expired_entries_and_stays_bounded() {
        let completed = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let stale = now_secs() - PARTIES_CACHE_TTL_SECS - 1;
        completed.write().await.insert("expired".to_string(), stale);

        record_discovery(&completed, "fresh", &[]).await;

        let seen = completed.read().await;
        assert!(!seen.contains_key("expired"), "expired entry survived");
        assert!(seen.contains_key("fresh"));
        drop(seen);

        for index in 0..MAX_TRACKED_PREFIXES + 1 {
            record_discovery(&completed, &format!("prefix-{index}"), &[]).await;
        }
        assert!(
            completed.read().await.len() <= MAX_TRACKED_PREFIXES,
            "the map grew past its cap"
        );
    }

    fn a_party() -> anyhow::Result<DecentralizedParty> {
        Ok(DecentralizedParty {
            party_id: CantonId::parse(
                "cbtc::1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892",
            )?,
            threshold: 1,
            confirmation_threshold: None,
            owners: Vec::new(),
            my_owner_key: None,
            participants: Vec::new(),
            non_hosting_owners: Vec::new(),
            contracts: Vec::new(),
            local_metadata: None,
        })
    }

    #[test]
    fn party_to_participant_fallback_scopes_to_local_participant() {
        // The no-local-knowledge onboarding fallback has to use an empty party
        // filter, but still post-filters the result to this participant.
        let request =
            build_party_to_participant_request("sync::physical", None, "participant::abc123");

        assert_eq!(request.filter_participant, "participant::abc123");
        assert_eq!(request.filter_party, "");
    }

    #[test]
    fn party_to_participant_request_uses_exact_party_and_participant() {
        let request = build_party_to_participant_request(
            "sync::physical",
            Some("alice::namespace"),
            "participant::abc123",
        );

        assert_eq!(request.filter_participant, "participant::abc123");
        assert_eq!(request.filter_party, "alice::namespace");
    }

    #[test]
    fn decentralized_namespace_request_uses_exact_namespace_filter() {
        let namespace = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let request = build_decentralized_namespace_request("sync::physical", namespace);

        assert_eq!(request.filter_namespace, namespace);
    }

    #[test]
    fn known_party_filters_union_all_sources_deduplicate_and_scope() -> anyhow::Result<()> {
        let namespace_a = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let namespace_b = "1220d5010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5893";
        let namespace_c = "1220e6010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5894";
        let credentials = |party: &str, namespace: &str| -> anyhow::Result<PartyCredentials> {
            Ok(PartyCredentials {
                dec_party_id: CantonId::parse(&format!("{party}::{namespace}"))?,
                member_party_id: CantonId::parse(&format!("member::{namespace}"))?,
                user_id: "user".to_string(),
                keycloak: Default::default(),
                auth0: None,
                packages: Default::default(),
            })
        };
        let configured = credentials("cbtc-configured", namespace_a)?;
        let parties = vec![configured.clone(), configured];
        let workflow_ids = vec![
            format!("cbtc-workflow::{namespace_b}"),
            format!("cbtc-configured::{namespace_a}"),
        ];
        let cached_ids = vec![
            format!("cbtc-cached::{namespace_c}"),
            format!("other-network::{namespace_b}"),
        ];

        assert_eq!(
            known_party_filters(
                &parties,
                None,
                workflow_ids.clone(),
                cached_ids.clone(),
                Some("cbtc-")
            ),
            vec![
                format!("cbtc-cached::{namespace_c}"),
                format!("cbtc-configured::{namespace_a}"),
                format!("cbtc-workflow::{namespace_b}"),
            ]
        );
        assert_eq!(
            known_party_filters(&parties, None, workflow_ids, cached_ids, Some("missing")),
            Vec::<String>::new()
        );
        Ok(())
    }

    /// A node whose only credential is its validator operator's must still
    /// discover the parties it hosts. As an exact filter, that party would make
    /// discovery look for it alone and find nothing decentralized.
    #[test]
    fn the_validator_operator_party_is_not_a_discovery_filter() -> anyhow::Result<()> {
        let namespace = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let operator = CantonId::parse(&format!("validator::{namespace}"))?;
        let parties = vec![PartyCredentials {
            dec_party_id: operator.clone(),
            member_party_id: operator.clone(),
            user_id: "validator-user".to_string(),
            keycloak: Default::default(),
            auth0: None,
            packages: Default::default(),
        }];

        assert!(
            known_party_filters(&parties, Some(&operator), Vec::new(), Vec::new(), None).is_empty()
        );
        assert_eq!(
            known_party_filters(&parties, None, Vec::new(), Vec::new(), None),
            vec![operator.to_string()]
        );
        Ok(())
    }

    /// Every hint must name something to go and look at. The failure this
    /// guards is a new `NoiseError` variant being handed a vague catch-all,
    /// which is how the logs got unactionable in the first place (#332).
    #[test]
    fn every_peer_failure_hint_is_actionable() {
        let cases = [
            NoiseError::TcpConnectionFailed("x".into()),
            NoiseError::TcpConnectionTimeout("x".into()),
            NoiseError::RequestTimeout,
            NoiseError::HandshakeFailed,
            NoiseError::DecryptionError,
            NoiseError::BadStatusCode(StatusCode::SERVICE_UNAVAILABLE, None),
            NoiseError::WireVersionMismatch { peer: 0xD2 },
            NoiseError::InvalidMessage,
            NoiseError::UnknownPeer("x".into()),
        ];
        for e in &cases {
            let hint = peer_failure_hint(e);
            assert!(!hint.is_empty(), "no hint for {e:?}");
            // "check", "the peer", an instruction of some kind — not a restatement.
            assert!(
                hint.len() > 30,
                "hint for {e:?} is too terse to act on: {hint}"
            );
        }

        // The two that used to be indistinguishable must not read alike.
        assert_ne!(
            peer_failure_hint(&NoiseError::InvalidMessage),
            peer_failure_hint(&NoiseError::TcpConnectionFailed("x".into())),
        );
        // A version mismatch must not send the operator to check the key.
        let mismatch = peer_failure_hint(&NoiseError::WireVersionMismatch { peer: 0xD2 });
        assert_ne!(mismatch, peer_failure_hint(&NoiseError::HandshakeFailed));
        assert!(
            mismatch.contains("protocol") && mismatch.contains("upgrade"),
            "the mismatch hint does not name the fix: {mismatch}"
        );
        assert!(
            !mismatch.contains("public key"),
            "the mismatch hint points at the key: {mismatch}"
        );
    }

    /// The parties view asks every peer again about once a minute. A peer
    /// that keeps failing must warn once, not on every refresh (#332).
    #[test]
    fn a_failing_peer_warns_once_until_it_recovers() {
        use OwnerKeysFailureKind::{Refused, TimedOut};

        let mut failures = HashMap::new();
        let mut next = |now| record_owner_keys_outcome(&mut failures, "p2", now);

        assert_eq!(next(None), OwnerKeysLog::Quiet);
        assert_eq!(next(Some(TimedOut)), OwnerKeysLog::Warn);
        assert_eq!(next(Some(TimedOut)), OwnerKeysLog::Debug);
        assert_eq!(next(Some(TimedOut)), OwnerKeysLog::Debug);
        assert_eq!(next(None), OwnerKeysLog::Recovered);
        assert_eq!(next(None), OwnerKeysLog::Quiet);
        assert_eq!(next(Some(TimedOut)), OwnerKeysLog::Warn);
        // A new cause is news, even while the peer is still failing.
        assert_eq!(next(Some(Refused)), OwnerKeysLog::Warn);
        assert_eq!(next(Some(Refused)), OwnerKeysLog::Debug);
    }

    /// A peer that comes back but refuses the request has a new problem, and
    /// its reason must reach the operator at warn.
    #[test]
    fn a_new_transport_cause_warns_again() {
        let mut failures = HashMap::new();
        let mut next = |e: &NoiseError| {
            record_owner_keys_outcome(&mut failures, "p2", Some(request_failure_kind(e)))
        };

        let down = NoiseError::TcpConnectionFailed("refused".into());
        let denied = NoiseError::BadStatusCode(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("not a registered peer".into()),
        );
        let mismatch = NoiseError::WireVersionMismatch { peer: 0xD2 };
        assert_eq!(next(&down), OwnerKeysLog::Warn);
        assert_eq!(next(&down), OwnerKeysLog::Debug);
        assert_eq!(next(&denied), OwnerKeysLog::Warn);
        assert_eq!(next(&mismatch), OwnerKeysLog::Warn);
        assert_eq!(next(&mismatch), OwnerKeysLog::Debug);
        assert_eq!(next(&NoiseError::HandshakeFailed), OwnerKeysLog::Warn);
        assert_eq!(next(&NoiseError::DecryptionError), OwnerKeysLog::Debug);
    }

    #[test]
    fn each_peer_keeps_its_own_failure_record() {
        let mut failures = HashMap::new();
        let failed = Some(OwnerKeysFailureKind::EmptyReply);

        assert_eq!(
            record_owner_keys_outcome(&mut failures, "p2", failed),
            OwnerKeysLog::Warn
        );
        assert_eq!(
            record_owner_keys_outcome(&mut failures, "p3", failed),
            OwnerKeysLog::Warn
        );
        assert_eq!(
            record_owner_keys_outcome(&mut failures, "p2", None),
            OwnerKeysLog::Recovered
        );
        assert_eq!(
            record_owner_keys_outcome(&mut failures, "p3", failed),
            OwnerKeysLog::Debug
        );
    }

    /// The peer's own reason reaches the operator through Display, which is
    /// what `{e}` in the fan-out warnings renders.
    #[test]
    fn bad_status_code_surfaces_the_peers_reason() {
        let bare = NoiseError::BadStatusCode(StatusCode::SERVICE_UNAVAILABLE, None);
        let bare_rendered = format!("{bare}");
        assert!(
            bare_rendered.starts_with("Bad status code: 503"),
            "unexpected Display: {bare_rendered}"
        );
        assert!(!bare_rendered.contains("peer said"));

        let with_reason = NoiseError::BadStatusCode(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("request rejected: unknown sender".to_string()),
        );
        let rendered = format!("{with_reason}");
        assert!(
            rendered.contains("unknown sender"),
            "reason missing from Display: {rendered}"
        );
    }

    /// A peer listener that answers every request with `status` and `body`
    /// over a real Noise session. Returns its port and how many requests it
    /// served.
    async fn stub_peer(
        psk: [u8; 32],
        status: StatusCode,
        body: Vec<u8>,
    ) -> anyhow::Result<(u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = served.clone();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let counter = counter.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    let respond = move |_: &[u8], _: hyper::Request<hyper::Body>| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let mut response = hyper::Response::new(hyper::Body::from(body.clone()));
                        *response.status_mut() = status;
                        async move { Ok::<_, hyper::Error>(response) }
                    };
                    let responder = NoiseResponder::new(move |_: &[u8]| Some(psk));
                    if let Err(e) =
                        hyper_noise::server::serve_http(socket, responder, respond, None).await
                    {
                        tracing::warn!("stub peer connection failed: {e}");
                    }
                });
            }
        });
        Ok((port, served, server))
    }

    /// A refusing peer stays `HandshakeFailed` either way. Only a refusal on
    /// another wire version carries a byte, so the hover can tell the two
    /// apart, and only that refusal is not retried.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_status_probe_reports_only_a_mismatched_peers_wire_version(
        db: SqlitePool,
    ) -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = NodeConfig::default().with_root_dir(root.path());
        let self_id = CantonId::parse(&format!("self::1220{}", "a".repeat(64)))?;
        config.node.participant_id = Some(self_id.clone());
        config.noise_retry = NoiseRetryConfig {
            per_attempt_timeout_secs: 5,
            max_attempts: 2,
            backoff_ms: 0,
        };
        let keys = NoiseKeypair::generate();
        tokio::fs::create_dir_all(config.data_dir()).await?;
        keys.save_to_file(config.key_file_path()).await?;

        let older = WIRE_VERSION - 1;
        let mut mismatch = Message::new(
            MessageType::Error,
            b"request rejected: Noise protocol version mismatch".to_vec(),
        )
        .to_bytes();
        mismatch[0] = older;
        let denied = Message::new(
            MessageType::Error,
            b"request rejected: unknown sender".to_vec(),
        )
        .to_bytes();
        let pong = Message::new_empty(MessageType::Pong).to_bytes();

        let mut peers = vec![Peer {
            participant_id: self_id,
            name: "self".into(),
            address: "127.0.0.1".into(),
            port: 1,
            public_key: keys.public_key_hex(),
            party: None,
        }];
        let mut stubs = HashMap::new();
        for (name, fill, status, body) in [
            ("older", 'b', StatusCode::SERVICE_UNAVAILABLE, mismatch),
            ("denying", 'c', StatusCode::SERVICE_UNAVAILABLE, denied),
            ("healthy", 'd', StatusCode::OK, pong),
        ] {
            let peer_keys = NoiseKeypair::generate();
            let psk = *peer_keys.derive_psk(&keys.public_key);
            let (port, served, server) = stub_peer(psk, status, body).await?;
            peers.push(Peer {
                participant_id: CantonId::parse(&format!(
                    "{name}::1220{}",
                    fill.to_string().repeat(64)
                ))?,
                name: name.into(),
                address: "127.0.0.1".into(),
                port,
                public_key: peer_keys.public_key_hex(),
                party: None,
            });
            stubs.insert(name, (served, server));
        }
        let mut tx = db.begin_transaction().await?;
        for peer in &peers {
            tx.insert_peer(peer).await?;
        }
        Commitable::commit(tx).await?;

        let response = check_participants_status(&config, &db).await?;
        for (_, server) in stubs.values() {
            server.abort();
        }

        let row = |name: &str| {
            response
                .statuses
                .iter()
                .find(|s| s.id.starts_with(&format!("{name}::")))
                .map(|s| (s.status, s.wire_version))
                .ok_or_else(|| anyhow::anyhow!("no status row for {name}"))
        };
        let served = |name: &str| stubs.get(name).map(|(n, _)| n.load(Ordering::SeqCst));
        assert_eq!(response.wire_version, Some(WIRE_VERSION));
        assert_eq!(
            row("self")?,
            (ConnectionStatus::CurrentNode, Some(WIRE_VERSION))
        );
        assert_eq!(
            row("older")?,
            (ConnectionStatus::HandshakeFailed, Some(older))
        );
        assert_eq!(row("denying")?, (ConnectionStatus::HandshakeFailed, None));
        assert_eq!(
            row("healthy")?,
            (ConnectionStatus::Connected, Some(WIRE_VERSION))
        );
        assert_eq!(served("older"), Some(1));
        assert_eq!(served("denying"), Some(config.noise_retry.max_attempts));
        Ok(())
    }

    /// The party of [`a_party`] at the given serials, hosted by `hosts`.
    async fn cache_party(
        pool: &SqlitePool,
        owners: &[&str],
        hosts: Vec<ParticipantInfo>,
        serial: i64,
    ) -> anyhow::Result<DecentralizedParty> {
        let mut party = a_party()?;
        party.owners = keys(owners);
        party.participants = hosts;
        let versions = HashMap::from([(
            party.party_id.to_string(),
            DecPartyTopologyVersion {
                namespace_serial: serial,
                p2p_serial: serial,
            },
        )]);
        store_parties_to_db(pool, "cbtc", std::slice::from_ref(&party), &versions).await?;
        Ok(party)
    }

    /// A completed add-party records the new member's key. A later
    /// `/decentralized-parties` refresh reads the topology, which carries no
    /// key for that member. The refresh keeps the key and the claim, and the
    /// cached answer shows the key.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_later_refresh_keeps_an_added_members_recorded_key(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let party = cache_party(
            &pool,
            &["k1", "k2"],
            vec![host(1, Some("k1"))?, host(2, Some("k2"))?],
            1,
        )
        .await?;
        let mut tx = pool.begin_transaction().await?;
        let recorded = tx
            .record_added_member(&party.party_id, &uid(3)?.to_string(), "confirmation", "k3")
            .await?;
        Commitable::commit(tx).await?;
        assert_eq!(recorded, crate::db::rows::AddedMemberRecord::Recorded);

        cache_party(
            &pool,
            &["k1", "k2", "k3"],
            vec![host(1, None)?, host(2, None)?, host(3, None)?],
            2,
        )
        .await?;

        let p3 = uid(3)?;
        let (cached, _) = load_cached_parties(&pool, "cbtc")
            .await?
            .ok_or_else(|| anyhow::anyhow!("the party left the cache"))?;
        let new_member = cached.parties[0]
            .participants
            .iter()
            .find(|p| p.participant_uid == p3)
            .ok_or_else(|| anyhow::anyhow!("no row for the new member"))?;
        assert_eq!(new_member.owner_key.as_deref(), Some("k3"));
        let claim = pool
            .get_dec_party_owners(&party.party_id)
            .await?
            .into_iter()
            .find(|owner| owner.owner_key == "k3")
            .and_then(|owner| owner.participant_uid);
        assert_eq!(claim, Some(p3.to_string()));
        Ok(())
    }

    /// The peer's refresh before a second kick check. It asks the peers for
    /// the owner keys of the one cached party and records the answer. A party
    /// this node has not cached asks no peer.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cached_owner_key_refresh_fills_a_missing_key(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = closed_admin_api(Network::Devnet).with_root_dir(root.path());
        config.node.participant_id = Some(uid(1)?);
        let keys_here = NoiseKeypair::generate();
        tokio::fs::create_dir_all(config.data_dir()).await?;
        keys_here.save_to_file(config.key_file_path()).await?;

        let party = cache_party(
            &pool,
            &["k1", "k2", "k3"],
            vec![host(1, Some("k1"))?, host(2, Some("k2"))?, host(3, None)?],
            1,
        )
        .await?;
        let answer = serde_json::to_vec(&serde_json::json!([
            { "party_id": party.party_id.to_string(), "owner_key": "k3" },
        ]))?;
        let peer_keys = NoiseKeypair::generate();
        let psk = *peer_keys.derive_psk(&keys_here.public_key);
        let (port, served, server) = stub_peer(
            psk,
            StatusCode::OK,
            Message::new(MessageType::OwnerKeys, answer).to_bytes(),
        )
        .await?;
        let mut tx = pool.begin_transaction().await?;
        tx.insert_peer(&Peer {
            participant_id: uid(3)?,
            name: "p3".into(),
            address: "127.0.0.1".into(),
            port,
            public_key: peer_keys.public_key_hex(),
            party: None,
        })
        .await?;
        Commitable::commit(tx).await?;

        let uncached = CantonId::parse(&format!("other::1220{}", "ef".repeat(32)))?;
        refresh_cached_owner_keys(&config, &pool, &uncached).await;
        assert_eq!(served.load(Ordering::SeqCst), 0);

        refresh_cached_owner_keys(&config, &pool, &party.party_id).await;
        server.abort();

        assert_eq!(served.load(Ordering::SeqCst), 1);
        let p3 = uid(3)?.to_string();
        let new_member = pool
            .get_dec_party_participants(&party.party_id)
            .await?
            .into_iter()
            .find(|row| row.participant_uid == p3)
            .ok_or_else(|| anyhow::anyhow!("no row for p3"))?;
        assert_eq!(new_member.owner_key.as_deref(), Some("k3"));
        Ok(())
    }
}

#[cfg(test)]
mod clear_acs_import_quarantine_gate_tests {
    use actix_web::{
        App,
        http::StatusCode,
        test::{self, TestRequest},
    };

    use super::*;
    use crate::server::middleware::AuthMiddleware;

    fn clear_request() -> TestRequest {
        let namespace = "0".repeat(68);
        TestRequest::delete().uri(&format!(
            "/acs-import-quarantine?party_id=dec-party::{namespace}\
             &participant_id=participant::{namespace}"
        ))
    }

    /// The gate fires before the handler touches the quarantine table.
    #[actix_web::test]
    async fn a_request_without_a_principal_is_unauthorized() -> anyhow::Result<()> {
        let data = AppState::for_test(None).await?;
        let app = test::init_service(
            App::new()
                .app_data(data)
                .service(clear_acs_import_quarantine),
        )
        .await;

        let resp = test::call_service(&app, clear_request().to_request()).await;

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    /// A valid token without the admin role must not lift the interlock that
    /// keeps replication off a participant holding a partial ACS.
    #[actix_web::test]
    async fn a_non_admin_cannot_lift_the_quarantine() -> anyhow::Result<()> {
        let data = AppState::for_test_as_non_admin().await?;
        let app = test::init_service(
            App::new()
                .app_data(data)
                .wrap(AuthMiddleware)
                .service(clear_acs_import_quarantine),
        )
        .await;

        let req = clear_request()
            .insert_header(("Authorization", "Bearer spa.user.token"))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        Ok(())
    }
}
