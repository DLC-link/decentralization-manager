//! HTTP server and always-on Noise listener.
//!
//! Builds the actix-web application (REST API + embedded React UI; a Swagger UI
//! is mounted only when the node runs in insecure mode, i.e. `--insecure`),
//! wires shared [`AppState`], and runs the long-lived Noise
//! listener that
//! handles inbound peer messages (invites, signing, health, cancellation)
//! independently of any coordinator-driven workflow.

mod assets;
mod audit;
mod chain_audit;
mod dar_invitations;
mod event_filters;
mod external_parties;
mod former_parties;
mod governance_poller;
mod handlers;
pub(crate) mod ledger_paging;
mod ledger_rejection;
mod middleware;
mod node_health;
mod package_inventory;
mod participant_repair;
mod queries;
mod record;
mod reward_automation;
mod scan;
pub(crate) mod tenant_call_audit;
mod tenant_rate_limit;
mod transfer_context;
mod types;
mod workflow_exclusion;
mod workflow_registry;

#[cfg(test)]
mod peer_failure_tests;
#[cfg(test)]
mod serde_snapshots;

pub(crate) mod health;
pub(crate) mod peer_status;

use crate::workflow::storage::WorkflowStorage;
pub(crate) use package_inventory::fetch_vetted_package_ids;
pub(crate) use queries::compare_versions;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, PoisonError},
    time::{Duration, Instant},
};

use actix_cors::Cors;
use actix_web::{App, HttpServer, error::JsonPayloadError, web};
use anyhow::{Context, bail};
use canton_proto_rs::com::digitalasset::canton::{
    crypto::{
        admin::v30::{
            ListMyKeysRequest, private_key_metadata, vault_service_client::VaultServiceClient,
        },
        v30::{SigningKeyUsage, public_key},
    },
    topology::admin::v30::{
        BaseQuery, ListDecentralizedNamespaceDefinitionRequest, StoreId, Synchronizer, base_query,
        store_id, synchronizer,
        topology_manager_read_service_client::TopologyManagerReadServiceClient,
    },
};
use hyper::{Body, Response, StatusCode};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc};
use tokio_noise::handshakes::nn_psk2::Responder;
use utoipa_actix_web::AppExt;
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    auth::{
        AuthRegistry, JwtValidator, MockAuthRegistry, MockValidator, TokenValidator, WorkflowAuth,
    },
    canton_id::{CantonId, Fingerprint},
    config::{Network, NodeConfig, PartyCredentials},
    db::schema::{Commitable, SchemaRead, SchemaWrite},
    error::Result,
    noise::{
        CHUNK_SIZE, MAX_CHUNKED_TOTAL_SIZE, MAX_PAYLOAD_SIZE, Message, MessageType,
        NOISE_HANDLER_TIMEOUT, NoiseKeypair, load_or_generate_keypair, parse_public_key,
    },
    server::middleware::AuthMiddleware,
    server::peer_status::LastSeen,
    utils::{self, compute_fingerprint},
    workflow::{self, WorkflowType},
};

// Reached externally as `dec_party_manager::server::NodeConfigResponse` by the
// `gen-types` binary (a separate crate from this lib), so it must stay `pub`.
pub use handlers::NodeConfigResponse;
#[cfg(test)]
pub(crate) use handlers::tenant_acs_import as test_tenant_acs_import;
pub(crate) use handlers::{mark_run_failed, refresh_cached_owner_keys};
#[cfg(test)]
pub(crate) use middleware::AuthMiddleware as TestAuthMiddleware;
pub(crate) use types::*;
// These wire DTOs are likewise reached externally as `dec_party_manager::server::…`,
// by `gen-types` (TS generation) and, for `GovernanceResponse`, by the integration
// tests under `tests/` — both are separate crates that can only see `pub` items.
pub(crate) use node_health::HealthCache;
pub use node_health::{
    ComponentHealth, ComponentState, LinkHealth, NodeHealthResponse, NodeHealthStatus,
    ParticipantHealth, SynchronizerHealth, TopologyQueues,
};
pub use types::{
    AcceptTransferDetails, ActionType, AppRewardBeneficiary, BillingParams, BurnRequestsResponse,
    ConfirmActionRequest, CredentialOfferInfo, CredentialOffersResponse, DomainConfirmation,
    DomainGovernanceAction, ExecuteActionRequest, GovernanceAction, GovernanceConfirmation,
    GovernanceResponse, HoldingInfo, HoldingsResponse, MintRequestsResponse, PendingAction,
    ProposalType, ProposeActionRequest, RewardStatusResponse, ServiceRequestDetails, StuckReason,
    TokenRequestInfo, TransferInstructionInfo, TransferInstructionStatus,
    TransferInstructionsResponse, TransferProposalDetails,
};

/// TTL for a cached chunked response (per peer): a DAR a peer asked to read
/// before accepting its invite.
const PEER_CHUNK_CACHE_TTL: Duration = Duration::from_secs(30);

/// The largest request body the API reads. DAR uploads set it: base64 makes
/// each DAR a third larger in the request.
pub(crate) const MAX_REQUEST_BODY: usize = 100 * 1024 * 1024;

/// The JSON settings of the API, for bodies of at most `limit` bytes.
///
/// A larger body gets a 413 with an [`ErrorResponse`] that states the sizes,
/// so a client that shows `error` can show it. On a DAR route it also gives
/// the next step. Every other JSON error keeps the actix response.
pub(crate) fn json_config(limit: usize) -> web::JsonConfig {
    web::JsonConfig::default()
        .limit(limit)
        .error_handler(move |err, req| {
            let size = match &err {
                JsonPayloadError::OverflowKnownLength { length, .. } => format!(
                    "The request takes {length} bytes ({} MiB).",
                    utils::mib(*length, utils::Round::Up)
                ),
                JsonPayloadError::Overflow { .. } => "The request is too large.".to_string(),
                _ => return err.into(),
            };
            let advice = if req.path().starts_with("/dars/") {
                " To send DARs, split them over several requests. Each DAR takes a third more \
                 room in the request than on disk."
            } else {
                ""
            };
            let error = format!(
                "{size} DecMan reads at most {limit} bytes ({} MiB) in one request.{advice}",
                utils::mib(limit, utils::Round::Down)
            );
            tracing::warn!("Refused a request to {}: {error}", req.path());
            let response = actix_web::HttpResponse::PayloadTooLarge().json(ErrorResponse { error });
            actix_web::error::InternalError::from_response(err, response).into()
        })
}

/// Per-peer entry in the chunk cache: `(payload bytes, last-access time)`.
/// The `Instant` is updated on every successful chunk read (see `MessageType::GetChunk`
/// handler), so a slow peer mid-reassembly extends its own TTL window.
type ChunkCacheEntry = (Vec<u8>, Instant);

/// Shared cache of large peer responses awaiting chunk retrieval by peers.
type PeerChunkCache = Arc<Mutex<HashMap<String, ChunkCacheEntry>>>;

/// Application state shared across all handlers
pub struct AppState {
    pub db: SqlitePool,
    pub config: NodeConfig,
    pub last_seen: LastSeen,
    /// Single peer-job queue. `accept_invitation` (and the `RetryWorkflow`
    /// listener arm) enqueue a [`PeerJob`] carrying the run's `kind`,
    /// `instance_name`, and `coordinator_pubkey`; the peer listener owns the
    /// receiver and spawns one `workflow::start_peer` per job, so a node can
    /// participate as a peer in many concurrent workflows at once without
    /// racing over a shared slot.
    pub peer_job_sender: mpsc::UnboundedSender<PeerJob>,
    /// Pending invitations awaiting user acceptance
    pub pending_invitations: Arc<RwLock<Vec<PendingInvitation>>>,
    /// Authentication registry (real Keycloak, or mock in insecure mode)
    pub auth: Arc<RwLock<Option<WorkflowAuth>>>,
    /// Inbound token validator — authenticates API callers.
    pub token_validator: TokenValidator,
    /// Role name that grants admin access to sensitive endpoints.
    pub admin_role: Option<String>,
    /// Party credentials (mutable, hot-reloadable)
    pub party_credentials: Arc<RwLock<Vec<PartyCredentials>>>,
    /// Serializes unauthenticated `PUT /party-config` bootstrap calls so two
    /// concurrent first-run requests cannot both pass the empty-table auth
    /// exemption and overwrite each other. Held by the auth middleware for
    /// the lifetime of a bootstrap request.
    pub bootstrap_mu: Arc<Mutex<()>>,
    /// Serializes admission to participant-wide tenant import windows.
    pub tenant_import_mu: Arc<Mutex<()>>,
    /// Wallet-relayed ACS transfers this node is part of, as source or joiner.
    ///
    /// Held here rather than per-request because both ends keep a Canton stream
    /// open across HTTP calls: the source an `ExportPartyAcs`, the joiner an
    /// `ImportPartyAcs` plus the synchronizer disconnect it requires.
    pub relay_sessions: Arc<crate::workflow::party_replication::relay::RelaySessions>,
    /// Every in-flight workflow this node owns, keyed by `instance_name`.
    /// Replaces the single-tenant per-kind `HttpWorkflowState` singletons, the
    /// global in-flight gate, and the single `active_workflow` routing slot:
    /// any number of runs (even of the same kind) run side-by-side. The
    /// always-on Noise listener routes a peer's command via
    /// `workflows.route(msg.instance)`, and `/workflows/{instance}/cancel`
    /// looks an entry up to abort its spawn.
    pub workflows: WorkflowRegistry,
    /// Whether the server is running in insecure/permissive mode (`--insecure`
    /// or tests): mock auth plus wildcard-token query filtering. Field name
    /// kept as `test_mode` for continuity.
    pub test_mode: bool,
    /// Prefixes currently being refreshed from Canton (deduplication)
    pub refreshing_prefixes: Arc<RwLock<HashSet<String>>>,
    /// Bounds how many Canton discoveries run at once, across every prefix.
    /// `refreshing_prefixes` deduplicates one prefix; this bounds the total,
    /// which matters because the prefix comes from the request.
    pub discovery_permits: Arc<Semaphore>,
    /// How many discoveries have completed for a prefix.
    ///
    /// The signal a waiting request watches. A count rather than a timestamp,
    /// because `dec_parties.updated_at` has one-second resolution and a
    /// discovery finishing inside the same second was indistinguishable from
    /// one that never ran.
    pub discovery_generations: Arc<RwLock<HashMap<String, (u64, i64)>>>,
    /// Unix seconds of the last completed Canton discovery, per prefix.
    ///
    /// A prefix with no parties leaves no rows in `dec_parties`, so the cached
    /// rows alone cannot tell "never fetched" from "fetched, found nothing".
    /// Without this a node with no party re-ran the whole discovery query on
    /// every request.
    pub discovery_completed: Arc<RwLock<HashMap<String, i64>>>,
    /// Shared `reqwest::Client` for the proxy-style handlers (`/network-info`,
    /// `/operator-info`, `/token-standard-contracts`). Constructed once at
    /// startup so its connection pool / keep-alives are reused across
    /// requests instead of paying TCP+TLS setup on every call.
    pub http_client: reqwest::Client,
    /// Cached per-hop health of this node and the participant it drives, with
    /// the warm gRPC channels the probes reuse. Shared so a Config tab open in
    /// many browsers costs one probe per TTL, not one per browser.
    pub health_cache: HealthCache,
    /// Topology snapshot of the external parties this node hosts. A request
    /// for a stale one starts a single background scan.
    pub external_parties: external_parties::ExternalPartiesCache,
    /// Request counts per tenant API key, for the per-minute limit on the
    /// `/v0/tenant/*` endpoints.
    pub tenant_rate_limiter: tenant_rate_limit::TenantRateLimiter,
}

#[cfg(test)]
impl AppState {
    /// An `AppState` on an in-memory database, for tests that need one to reach
    /// the code under test. Every field a test cares about is `auth`; the rest
    /// are the cheapest value that satisfies the type.
    pub(crate) async fn for_test(
        auth: Option<crate::auth::WorkflowAuth>,
    ) -> anyhow::Result<actix_web::web::Data<Self>> {
        Ok(Self::for_test_on(
            auth,
            SqlitePool::connect("sqlite::memory:").await?,
        ))
    }

    /// As [`Self::for_test`], on a database the test prepared, such as an
    /// `#[sqlx::test]` pool that already has the migrations applied. Nothing
    /// listens for peer jobs, so an accept fails at the enqueue.
    pub(crate) fn for_test_on(
        auth: Option<crate::auth::WorkflowAuth>,
        db: SqlitePool,
    ) -> actix_web::web::Data<Self> {
        Self::for_test_with_peer_jobs(auth, db).0
    }

    /// As [`Self::for_test_on`], also returning the peer-job queue, so an
    /// accept succeeds the way it does with the peer listener running.
    pub(crate) fn for_test_with_peer_jobs(
        auth: Option<crate::auth::WorkflowAuth>,
        db: SqlitePool,
    ) -> (actix_web::web::Data<Self>, mpsc::UnboundedReceiver<PeerJob>) {
        let (state, peer_jobs) = Self::test_state(auth, db);
        (actix_web::web::Data::new(state), peer_jobs)
    }

    /// An `AppState` whose admin gate is on while every accepted token carries
    /// only a non-admin role, for tests that prove a handler turns such a
    /// caller away.
    pub(crate) async fn for_test_as_non_admin() -> anyhow::Result<actix_web::web::Data<Self>> {
        let (state, _) = Self::test_state(None, SqlitePool::connect("sqlite::memory:").await?);
        Ok(actix_web::web::Data::new(Self {
            token_validator: crate::auth::TokenValidator::Mock(Arc::new(
                crate::auth::MockValidator::new("viewer".to_string()),
            )),
            admin_role: Some("decman-admin".to_string()),
            ..state
        }))
    }

    fn test_state(
        auth: Option<crate::auth::WorkflowAuth>,
        db: SqlitePool,
    ) -> (Self, mpsc::UnboundedReceiver<PeerJob>) {
        let (peer_job_sender, peer_jobs) = mpsc::unbounded_channel();
        let state = Self {
            db,
            config: NodeConfig::default(),
            last_seen: Arc::new(RwLock::new(HashMap::new())),
            peer_job_sender,
            workflows: WorkflowRegistry::new(),
            pending_invitations: Arc::new(RwLock::new(Vec::new())),
            auth: Arc::new(RwLock::new(auth)),
            token_validator: crate::auth::TokenValidator::Mock(Arc::new(
                crate::auth::MockValidator::new("decman-admin".to_string()),
            )),
            admin_role: None,
            party_credentials: Arc::new(RwLock::new(Vec::new())),
            bootstrap_mu: Arc::new(Mutex::new(())),
            tenant_import_mu: Arc::new(Mutex::new(())),
            relay_sessions: Arc::new(
                crate::workflow::party_replication::relay::RelaySessions::new(),
            ),
            test_mode: true,
            refreshing_prefixes: Arc::new(RwLock::new(HashSet::new())),
            discovery_permits: Arc::new(Semaphore::new(
                crate::server::handlers::MAX_CONCURRENT_DISCOVERIES,
            )),
            discovery_generations: Arc::new(RwLock::new(HashMap::new())),
            discovery_completed: Arc::new(RwLock::new(HashMap::new())),
            http_client: reqwest::Client::new(),
            health_cache: HealthCache::new(),
            external_parties: Default::default(),
            tenant_rate_limiter: Default::default(),
        };
        (state, peer_jobs)
    }
}

// The previous `ListenerControl` struct collapsed to a single `Arc<AtomicBool>`
// (see `noise_listener_pause_flag` below). Atomic so `ListenerPauseGuard::Drop`
// can reset it synchronously when a spawned workflow task is aborted or panics.

/// Workflow triggers shared across Noise server handlers
#[derive(Clone)]
struct WorkflowTriggers {
    pending_invitations: Arc<RwLock<Vec<PendingInvitation>>>,
    /// Full node config — read by handler arms that need the participant
    /// identity, admin URL, or synchronizer alias as a bundle (e.g.
    /// `list_my_owner_keys`'s P2P filter, see #149).
    config: NodeConfig,
    /// Cache for chunked `RequestDar` responses, keyed by the requesting
    /// peer's pubkey (hex). Populated when a requested DAR exceeds
    /// `MAX_PAYLOAD_SIZE`; consumed by subsequent GetChunk requests from the
    /// same peer. TTL: 30 seconds. One entry per peer; replaced on the next
    /// `RequestDar` from the same peer.
    peer_chunk_cache: PeerChunkCache,
    db: SqlitePool,
    /// Read by the `RequestMemberParty` listener arm.
    party_credentials: Arc<RwLock<Vec<PartyCredentials>>>,
    /// Every in-flight workflow this node owns, keyed by `instance_name`. The
    /// listener routes a peer's workflow-command (`Message::instance`) to the
    /// matching coordinator run via `workflows.route(..)`.
    workflows: WorkflowRegistry,
    /// Used by the `RetryWorkflow` listener arm to re-enqueue Failed peer runs
    /// as `PeerJob`s.
    peer_job_sender: mpsc::UnboundedSender<PeerJob>,
}

enum InvitationMeta {
    None,
    Onboarding(OnboardingInvitePayload),
    Dars(DarsInvitePayload),
    Kick(KickInvitePayload),
    Contracts(ContractsInvitePayload),
    AddParty(AddPartyInvitePayload),
    ChangeThreshold(ChangeThresholdInvitePayload),
    RotateKey(RotateKeyInvitePayload),
}

/// On boot, re-spawn any InProgress workflow runs that were interrupted by the
/// last shutdown. The previous task handle died with the process, but the
/// state machine + artefacts survived in SQLite, so we can pick the run back
/// up at its persisted `current_step`.
///
/// Coordinator-side: each run is rebuilt as its own [`WorkflowInstance`] in the
/// registry (keyed by `instance_name`) and its `start_coordinator` task is
/// re-spawned. Because every coordinator run is now routed independently by the
/// always-on listener via `Message::instance`, all of them resume concurrently
/// — not just the newest, as the former single-slot model required.
///
/// Peer-side: a [`PeerJob`] is re-enqueued so the peer listener re-spins
/// `start_peer`. Limitation (unchanged): the peer pulls its instance_name out
/// of the GenerateKeys / SignSubmissions / SignKick command payload — if the
/// coordinator is past those steps the peer cannot rebind and the run surfaces
/// as Failed for the operator to dismiss.
async fn recover_in_progress_workflows(
    db: SqlitePool,
    config: NodeConfig,
    workflows: WorkflowRegistry,
    peer_job_sender: mpsc::UnboundedSender<PeerJob>,
    auth: Arc<RwLock<Option<WorkflowAuth>>>,
    last_seen: LastSeen,
) {
    let runs = match SchemaRead::get_in_progress_workflow_runs(&db).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("recover_in_progress_workflows: load failed: {e}");
            return;
        }
    };
    if runs.is_empty() {
        return;
    }
    tracing::info!(
        "Recovering {} in-progress workflow run(s) interrupted by last shutdown",
        runs.len()
    );

    for run in &runs {
        match run.role {
            WorkflowRole::Coordinator => {
                respawn_coordinator(
                    db.clone(),
                    config.clone(),
                    run,
                    workflows.clone(),
                    auth.clone(),
                    last_seen.clone(),
                )
                .await;
            }
            WorkflowRole::Peer => refire_peer(run, &peer_job_sender),
        }
    }
}

/// Re-spawn a coordinator-side workflow that was running when the node stopped.
/// The original `workflow_runs` row stays in place; the spawned task uses
/// `WorkflowState::from_persisted` (via `NoiseServer::new`) to resume at
/// `current_step` instead of restarting from `WaitingForPeers`. A fresh
/// [`WorkflowInstance`] is registered so the always-on listener can route this
/// run's commands and `/workflows/{instance}/cancel` can abort it.
pub(crate) async fn respawn_coordinator(
    db: SqlitePool,
    config: NodeConfig,
    run: &WorkflowRun,
    workflows: WorkflowRegistry,
    auth: Arc<RwLock<Option<WorkflowAuth>>>,
    last_seen: LastSeen,
) {
    let instance_name = run.instance_name.clone();
    let kind = run.kind;
    tracing::info!(
        "Resuming {kind:?} coordinator run {instance_name} at step {} \
         ({} of {} peers completed)",
        run.current_step,
        run.completed_peers.len(),
        run.expected_peers.len()
    );

    // Parse the persisted config for this kind into the matching typed option.
    let mut onboarding_config = None;
    let mut kick_config = None;
    let mut contracts_config = None;
    let mut dars_config = None;
    let mut add_party_config = None;
    let mut change_threshold_config = None;
    let mut rotate_key_config = None;
    let parsed = match kind {
        WorkflowKind::Onboarding => {
            serde_json::from_str::<workflow::OnboardingConfig>(&run.config_json)
                .map(|c| onboarding_config = Some(c))
        }
        WorkflowKind::Kick => serde_json::from_str::<workflow::KickConfig>(&run.config_json)
            .map(|c| kick_config = Some(c)),
        WorkflowKind::Contracts => {
            serde_json::from_str::<workflow::ContractsConfig>(&run.config_json)
                .map(|c| contracts_config = Some(c))
        }
        WorkflowKind::Dars => serde_json::from_str::<workflow::DarsConfig>(&run.config_json)
            .map(|c| dars_config = Some(c)),
        WorkflowKind::AddParty => {
            serde_json::from_str::<workflow::AddPartyConfig>(&run.config_json)
                .map(|c| add_party_config = Some(c))
        }
        WorkflowKind::ChangeThreshold => {
            serde_json::from_str::<workflow::ChangeThresholdConfig>(&run.config_json)
                .map(|c| change_threshold_config = Some(c))
        }
        WorkflowKind::RotateKey => {
            serde_json::from_str::<workflow::RotateKeyConfig>(&run.config_json)
                .map(|c| rotate_key_config = Some(c))
        }
    };
    if let Err(e) = parsed {
        tracing::warn!("respawn_coordinator: bad {kind:?} config_json for {instance_name}: {e}");
        handlers::mark_run_failed(&db, kind, &instance_name, "Resume failed: invalid config").await;
        return;
    }

    // Recovery-window guard: this row was loaded as InProgress, but between then
    // and registering the in-memory instance a per-kind cancel could have hit
    // the persisted-row cancel path (`cancel_persisted_run`, reached only while
    // no instance is registered) and flipped it to Cancelled. Re-read the status
    // and skip resuming if it's no longer InProgress, so we don't resurrect a run
    // the operator just cancelled. (The initial-start path is already safe:
    // `register_and_persist` registers the instance before it persists the row.)
    match SchemaRead::get_workflow_run(&db, &instance_name).await {
        Ok(Some(r)) if r.status == WorkflowProgress::InProgress => {}
        Ok(Some(r)) => {
            tracing::info!(
                "respawn_coordinator: {instance_name} is now {:?}, not resuming",
                r.status
            );
            return;
        }
        Ok(None) => {
            tracing::warn!("respawn_coordinator: {instance_name} row vanished; not resuming");
            return;
        }
        Err(e) => {
            tracing::warn!(
                "respawn_coordinator: status re-check failed for {instance_name}: {e}; resuming anyway"
            );
        }
    }

    let instance = WorkflowInstance::new(instance_name.clone(), kind, WorkflowRole::Coordinator);
    *instance.http.invited_peers.write().await = run.expected_peers.clone();
    *instance.http.status.write().await = WorkflowProgress::InProgress;
    if !workflows.insert(instance.clone()) {
        tracing::warn!("respawn_coordinator: {instance_name} already registered; skipping");
        return;
    }

    let auth_snapshot = auth.read().await.clone();
    let handle = spawn_coordinator_run(
        db,
        config,
        kind,
        instance.clone(),
        workflows,
        onboarding_config,
        kick_config,
        contracts_config,
        dars_config,
        add_party_config,
        change_threshold_config,
        rotate_key_config,
        auth_snapshot,
        last_seen,
    );
    *instance.http.abort_handle.lock().await = Some(handle.abort_handle());
}

/// Spawn the coordinator workflow task for `instance`: drive `start_coordinator`
/// to completion, reflect the terminal status onto the instance's HTTP state and
/// the persisted row, and remove the instance from the registry on return
/// (success, failure, or abort) via a [`WorkflowGuard`].
#[allow(clippy::too_many_arguments)]
fn spawn_coordinator_run(
    db: SqlitePool,
    config: NodeConfig,
    kind: WorkflowKind,
    instance: Arc<WorkflowInstance>,
    workflows: WorkflowRegistry,
    onboarding_config: Option<workflow::OnboardingConfig>,
    kick_config: Option<workflow::KickConfig>,
    contracts_config: Option<workflow::ContractsConfig>,
    dars_config: Option<workflow::DarsConfig>,
    add_party_config: Option<workflow::AddPartyConfig>,
    change_threshold_config: Option<workflow::ChangeThresholdConfig>,
    rotate_key_config: Option<workflow::RotateKeyConfig>,
    auth: Option<WorkflowAuth>,
    last_seen: LastSeen,
) -> tokio::task::JoinHandle<()> {
    let workflow_type = match kind {
        WorkflowKind::Onboarding => WorkflowType::Onboarding,
        WorkflowKind::Kick => WorkflowType::Kick,
        WorkflowKind::Contracts => WorkflowType::Contracts,
        WorkflowKind::Dars => WorkflowType::Dars,
        WorkflowKind::AddParty => WorkflowType::AddParty,
        WorkflowKind::ChangeThreshold => WorkflowType::ChangeThreshold,
        WorkflowKind::RotateKey => WorkflowType::RotateKey,
    };
    tokio::spawn(async move {
        let instance_name = instance.instance_name.clone();
        // Removes the registry entry on return — including panic/abort — so a
        // finished run stops being routed to.
        let _guard = WorkflowGuard::new(workflows, instance_name.clone());
        let result = workflow::start_coordinator(
            config,
            db.clone(),
            workflow_type,
            onboarding_config,
            kick_config,
            contracts_config,
            dars_config,
            add_party_config,
            change_threshold_config,
            rotate_key_config,
            auth,
            last_seen,
            instance.clone(),
        )
        .await;

        match result {
            Ok(_) => {
                *instance.http.status.write().await = WorkflowProgress::Completed;
                tracing::info!("{kind:?} workflow {instance_name} completed");
                handlers::mark_run_completed(&db, kind, &instance_name).await;
            }
            Err(e) => {
                let msg = format!("{e}");
                {
                    let mut status = instance.http.status.write().await;
                    let mut error = instance.http.error.write().await;
                    *status = WorkflowProgress::Failed;
                    *error = Some(msg.clone());
                }
                tracing::error!("{kind:?} workflow {instance_name} failed: {e:#}");
                handlers::mark_run_failed(&db, kind, &instance_name, &msg).await;
            }
        }
    })
}

/// Re-enqueue a peer-side run as a [`PeerJob`] so the peer listener re-spins
/// `start_peer` against the persisted coordinator pubkey.
pub(crate) fn refire_peer(run: &WorkflowRun, peer_job_sender: &mpsc::UnboundedSender<PeerJob>) {
    let Some(pk) = run.coordinator_pubkey.clone() else {
        tracing::warn!(
            "Skipping peer recover for {}: no coordinator_pubkey persisted",
            run.instance_name
        );
        return;
    };
    let job = PeerJob {
        kind: run.kind,
        instance_name: run.instance_name.clone(),
        // Persisted at accept time (the invite's `workflow_instance`), so a
        // resumed peer routes its commands to the exact coordinator run instead
        // of relying on the sole-active fallback. Empty only for rows that
        // predate instance routing.
        coordinator_instance: run.coordinator_instance.clone().unwrap_or_default(),
        coordinator_pubkey: pk,
    };
    if peer_job_sender.send(job).is_err() {
        tracing::warn!(
            "Failed to re-enqueue {:?} peer job for resumed run {}: receiver dropped",
            run.kind,
            run.instance_name
        );
    } else {
        tracing::info!(
            "Re-enqueued {:?} peer job for resumed run {} (coordinator may be past the \
             config-bearing command — run will fail if so; remediation: dismiss and re-accept)",
            run.kind,
            run.instance_name
        );
    }
}

pub(crate) async fn mark_failed_via_pool(db: &SqlitePool, instance_name: &str, error: &str) {
    if let Err(e) = set_run_status(
        db,
        instance_name,
        WorkflowProgress::Failed,
        Some(error.to_string()),
    )
    .await
    {
        tracing::warn!("Failed to mark resumed run {instance_name} failed: {e:#}");
    }
}

async fn set_run_status(
    db: &SqlitePool,
    instance_name: &str,
    status: WorkflowProgress,
    error: Option<String>,
) -> Result {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tx = db.begin_transaction().await?;
    tx.set_workflow_run_status(instance_name, status, error.as_deref(), now)
        .await?;
    Commitable::commit(tx).await
}

impl WorkflowTriggers {
    async fn record_invitation(
        &self,
        invitation_type: InvitationType,
        coordinator_pubkey: &str,
        meta: InvitationMeta,
    ) {
        let mut prefix = None;
        let mut participants = Vec::new();
        let mut dar_filenames = Vec::new();
        let mut dar_hashes = Vec::new();
        let mut kicked_participant = None;
        let mut kicked_owner_key = None;
        let mut rotated_key = None;
        let mut new_participant = None;
        let mut new_threshold = None;
        let mut previous_threshold = None;
        let mut confirmation_threshold = None;
        let mut dec_party_id = None;
        let mut package_names = Vec::new();
        let mut contract_intents = Vec::new();
        let mut workflow_instance = None;
        match meta {
            InvitationMeta::None => {}
            InvitationMeta::Onboarding(p) => {
                prefix = Some(p.prefix);
                participants = p.participants;
                new_threshold = p.threshold;
                confirmation_threshold = p.confirmation_threshold;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::Dars(p) => {
                dar_filenames = p.dar_filenames;
                dar_hashes = p.dar_hashes;
                participants = p.participants;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::Kick(p) => {
                kicked_participant = p.kicked_participant;
                kicked_owner_key = p.kicked_owner_key;
                new_threshold = Some(p.new_threshold);
                previous_threshold = Some(p.previous_threshold);
                confirmation_threshold = p.confirmation_threshold;
                dec_party_id = Some(p.dec_party_id);
                participants = p.participants;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::Contracts(p) => {
                dec_party_id = Some(p.dec_party_id);
                participants = p.participants;
                package_names = p.package_names;
                contract_intents = p.contract_intents;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::AddParty(p) => {
                new_participant = Some(p.new_participant);
                new_threshold = Some(p.new_threshold);
                previous_threshold = Some(p.previous_threshold);
                confirmation_threshold = p.confirmation_threshold;
                dec_party_id = Some(p.dec_party_id);
                participants = p.participants;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::ChangeThreshold(p) => {
                new_threshold = Some(p.new_threshold);
                previous_threshold = Some(p.previous_threshold);
                confirmation_threshold = p.confirmation_threshold;
                dec_party_id = Some(p.dec_party_id);
                participants = p.participants;
                workflow_instance = p.workflow_instance;
            }
            InvitationMeta::RotateKey(p) => {
                rotated_key = Some(p.rotated_key);
                new_threshold = Some(p.threshold);
                confirmation_threshold = Some(p.confirmation_threshold);
                dec_party_id = Some(p.dec_party_id);
                participants = p.participants;
                workflow_instance = p.workflow_instance;
            }
        }
        // Key the id on the coordinator's run instance when available so a
        // NEW run's invite never silently morphs an older card in place — an
        // accept/decline racing the replacement then misses (404) instead of
        // acting on an invitation the user never saw. Re-sends of the SAME
        // run still dedup (same instance → same id). Invites from old
        // coordinators (no instance) keep the legacy type+pubkey id.
        let type_str = invitation_type.as_str().to_lowercase();
        let pubkey_short = &coordinator_pubkey[..16];
        let id = match &workflow_instance {
            Some(instance) => format!("{type_str}-{pubkey_short}-{instance}"),
            None => format!("{type_str}-{pubkey_short}"),
        };
        let invitation = PendingInvitation {
            id,
            invitation_type,
            coordinator_pubkey: coordinator_pubkey.to_string(),
            coordinator_name: None,
            received_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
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
        };

        // Dedup by `id` (which includes the coordinator's run `instance`), not
        // by (type, coordinator): a coordinator can now run several workflows
        // of the same kind concurrently, so each distinct run must surface as
        // its own card. Only a re-send of the SAME run (same id) replaces the
        // existing card; `upsert_pending_invitation` is keyed on `id`, so the
        // upsert alone dedups same-run re-sends without dropping sibling runs.
        //
        // A coordinator resends a DAR run's invitation when it cannot
        // confirm delivery. If this node already answered that run, the
        // resend changes nothing: an accepted or declined invitation never
        // becomes pending again. Only DAR invitations are resent, and only
        // DAR run names are unique per run. Other kinds keep the plain
        // upsert, because a party creation reuses `{prefix}-creation` for
        // each attempt. Legacy ids carry no run and keep the upsert too.
        let guarded = invitation.invitation_type == InvitationType::Dars
            && invitation.workflow_instance.is_some();
        match self.db.begin_transaction().await {
            Ok(mut tx) => {
                let stored = if guarded {
                    tx.insert_pending_invitation_unless_handled(&invitation)
                        .await
                } else {
                    tx.upsert_pending_invitation(&invitation)
                        .await
                        .map(|()| true)
                };
                match stored {
                    Ok(true) => {
                        if let Err(e) = Commitable::commit(tx).await {
                            tracing::warn!("Failed to commit pending invitation: {e}");
                        }
                    }
                    Ok(false) => {
                        tracing::info!(
                            "Ignored invitation {id}: this node already handled it",
                            id = invitation.id
                        );
                        return;
                    }
                    Err(e) => tracing::warn!("Failed to persist pending invitation: {e}"),
                }
            }
            Err(e) => tracing::warn!("Failed to begin tx for pending invitation: {e}"),
        }

        let mut invitations = self.pending_invitations.write().await;
        invitations.retain(|i| i.id != invitation.id);
        invitations.push(invitation);

        // Bound the per-coordinator backlog: invites are recorded
        // unconditionally now (no busy-gating), so a buggy or hostile —
        // though authenticated — peer could otherwise grow
        // pending_invitations without limit by inventing fresh instances.
        // Keep the newest MAX_PENDING_INVITES_PER_COORDINATOR per sender,
        // evicting the oldest.
        const MAX_PENDING_INVITES_PER_COORDINATOR: usize = 16;
        let coordinator = invitations
            .last()
            .map(|i| i.coordinator_pubkey.clone())
            .unwrap_or_default();
        let mut from_sender: Vec<(i64, String)> = invitations
            .iter()
            .filter(|i| i.coordinator_pubkey == coordinator)
            .map(|i| (i.received_at, i.id.clone()))
            .collect();
        if from_sender.len() > MAX_PENDING_INVITES_PER_COORDINATOR {
            from_sender.sort_by_key(|(at, _)| *at);
            let evict: Vec<String> = from_sender
                [..from_sender.len() - MAX_PENDING_INVITES_PER_COORDINATOR]
                .iter()
                .map(|(_, id)| id.clone())
                .collect();
            tracing::warn!(
                "Pending-invitation cap hit for coordinator {coordinator}: evicting {} \
                 oldest invite(s)",
                evict.len()
            );
            invitations.retain(|i| !evict.contains(&i.id));
            drop(invitations);
            match self.db.begin_transaction().await {
                Ok(mut tx) => {
                    let mut ok = true;
                    for id in &evict {
                        if let Err(e) = tx.delete_pending_invitation(id).await {
                            tracing::warn!("Failed to delete evicted invitation {id}: {e}");
                            ok = false;
                            break;
                        }
                    }
                    if ok && let Err(e) = Commitable::commit(tx).await {
                        tracing::warn!("Failed to commit invitation eviction: {e}");
                    }
                }
                Err(e) => tracing::warn!("Failed to begin tx for invitation eviction: {e}"),
            }
        }
    }

    /// Drop pending invitations from `coordinator_pubkey`. When `instance` is
    /// non-empty (the CancelInvite was stamped with the cancelled run's
    /// `instance_name`), drop only the invitation(s) for that run so a sibling
    /// concurrent run's invite survives. An empty `instance` (legacy
    /// coordinator) keeps the old drop-everything-from-sender behaviour.
    async fn drop_invitations_from(&self, coordinator_pubkey: &str, instance: &str) {
        let mut invitations = self.pending_invitations.write().await;
        let matches = |i: &PendingInvitation| {
            i.coordinator_pubkey == coordinator_pubkey
                && (instance.is_empty() || i.workflow_instance.as_deref() == Some(instance))
        };
        let dropped_ids: Vec<String> = invitations
            .iter()
            .filter(|i| matches(i))
            .map(|i| i.id.clone())
            .collect();
        invitations.retain(|i| !matches(i));
        drop(invitations);

        match self.db.begin_transaction().await {
            Ok(mut tx) => {
                let result = if instance.is_empty() {
                    tx.delete_pending_invitations_by_coordinator(coordinator_pubkey)
                        .await
                } else {
                    let mut res = Ok(());
                    for id in &dropped_ids {
                        if let Err(e) = tx.delete_pending_invitation(id).await {
                            res = Err(e);
                            break;
                        }
                    }
                    res
                };
                if let Err(e) = result {
                    tracing::warn!("Failed to delete persisted invitations: {e}");
                } else if let Err(e) = Commitable::commit(tx).await {
                    tracing::warn!("Failed to commit invitation deletion: {e}");
                }
            }
            Err(e) => tracing::warn!("Failed to begin tx for invitation deletion: {e}"),
        }
    }

    /// Cancel peer-side workflow_runs whose coordinator matches the sender of
    /// a CancelInvite. Same authority — the coordinator who started the
    /// workflow is also the one who's allowed to abort it. Used by the
    /// CancelInvite listener arm so a single message covers both un-accepted
    /// invites AND accepted-but-running runs. When `instance` is non-empty,
    /// only the run(s) belonging to that coordinator run are cancelled —
    /// sibling concurrent runs from the same coordinator keep going; empty
    /// (legacy sender) cancels everything from the sender as before.
    async fn cancel_peer_runs_from(&self, coordinator_pubkey: &str, instance: &str) {
        let runs = match SchemaRead::get_in_progress_workflow_runs(&self.db).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("cancel_peer_runs_from: load failed: {e}");
                return;
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for run in runs.into_iter().filter(|r| {
            r.role == WorkflowRole::Peer
                && r.coordinator_pubkey.as_deref() == Some(coordinator_pubkey)
                && (instance.is_empty() || r.coordinator_instance.as_deref() == Some(instance))
        }) {
            let mut tx = match self.db.begin_transaction().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("cancel_peer_runs_from: begin_transaction: {e}");
                    continue;
                }
            };
            if let Err(e) = tx
                .set_workflow_run_status(
                    &run.instance_name,
                    WorkflowProgress::Cancelled,
                    Some("Coordinator cancelled the workflow"),
                    now,
                )
                .await
            {
                tracing::warn!(
                    "cancel_peer_runs_from: update failed for {}: {e}",
                    run.instance_name
                );
                continue;
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::warn!(
                    "cancel_peer_runs_from: commit failed for {}: {e}",
                    run.instance_name
                );
            } else {
                tracing::info!(
                    "Cancelled peer workflow run {} (coordinator cancelled)",
                    run.instance_name
                );
            }
        }
    }

    /// Coordinator-initiated retry: find Failed peer rows whose
    /// `coordinator_pubkey` matches the sender, flip them back to InProgress,
    /// and re-enqueue their peer jobs. Same authority model as
    /// `cancel_peer_runs_from` — the coordinator who started the run is also
    /// the one allowed to retry it. When `instance` is non-empty, only the
    /// run(s) belonging to that coordinator run are retried; empty (legacy
    /// sender) retries every Failed run from the sender as before.
    async fn retry_peer_runs_from(&self, coordinator_pubkey: &str, instance: &str) {
        let runs = match SchemaRead::get_visible_workflow_runs(&self.db).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("retry_peer_runs_from: load failed: {e}");
                return;
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for run in runs.into_iter().filter(|r| {
            r.role == WorkflowRole::Peer
                && r.status == WorkflowProgress::Failed
                && r.coordinator_pubkey.as_deref() == Some(coordinator_pubkey)
                && (instance.is_empty() || r.coordinator_instance.as_deref() == Some(instance))
        }) {
            let _start = if let Some(party) = &run.dec_party_id {
                match workflow_exclusion::claim_party_for_workflow(&self.workflows, &self.db, party)
                    .await
                {
                    Ok(claim) => Some(claim),
                    Err(refusal) => {
                        if matches!(
                            refusal,
                            workflow_exclusion::PartyStartRefusal::Unavailable { .. }
                        ) {
                            tracing::error!(error = ?refusal, "Cannot retry peer workflow");
                        } else {
                            tracing::warn!(%refusal, "Cannot retry peer workflow");
                        }
                        continue;
                    }
                }
            } else {
                None
            };
            let mut tx = match self.db.begin_transaction().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("retry_peer_runs_from: begin_transaction: {e}");
                    continue;
                }
            };
            // Conditional on Failed: a cancel that landed after the read above
            // keeps its status, and so does a retry that another request won.
            match tx.reopen_failed_workflow_run(&run.instance_name, now).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        "retry_peer_runs_from: {} is no longer Failed; not re-firing it",
                        run.instance_name
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        "retry_peer_runs_from: status flip failed for {}: {e}",
                        run.instance_name
                    );
                    continue;
                }
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::warn!(
                    "retry_peer_runs_from: commit failed for {}: {e}",
                    run.instance_name
                );
                continue;
            }
            refire_peer(&run, &self.peer_job_sender);
            tracing::info!(
                "Re-fired peer workflow run {} (coordinator retried)",
                run.instance_name
            );
        }
    }
}

/// Refuse to boot with insecure mode enabled on anything but devnet.
///
/// Insecure mode disables authentication, so a stray `DECPM_INSECURE=true` on a
/// testnet/mainnet node would silently turn off all auth with only a log line.
/// This turns that footgun into a hard boot failure. Guards the runtime flag
/// only — `cfg!(test)` / `feature = "test-mode"` builds force insecure on
/// regardless of network and are expected to run off-devnet.
fn ensure_insecure_allowed(insecure: bool, network: Network) -> Result {
    if insecure && network != Network::Devnet {
        anyhow::bail!(
            "--insecure / DECPM_INSECURE is only permitted on the devnet network; \
             refusing to start on {network:?}"
        );
    }
    Ok(())
}

/// Start the HTTP server and a heartbeat system for peer status tracking
pub async fn start_server(
    host: &str,
    port: u16,
    config: NodeConfig,
    db: SqlitePool,
    admin_role: Option<String>,
    jwt_role_claim: Option<String>,
    allowed_origin: Option<String>,
) -> Result {
    // Fail fast before any setup: the runtime `--insecure` flag must never be
    // honored off devnet (see `ensure_insecure_allowed`).
    ensure_insecure_allowed(config.insecure, config.canton.network)?;

    // Insecure mode is a runtime decision: `--insecure` / `DECPM_INSECURE`
    // selects mock auth (accept any inbound token, present an unsafe HMAC token
    // to Canton) in any build. It is also forced on under `cargo test` and in
    // `--features test-mode` builds so those keep working without the flag.
    // Downstream (`AppState.test_mode`, query filtering) this means "using the
    // permissive wildcard token".
    let insecure = config.insecure || cfg!(any(test, feature = "test-mode"));

    if insecure {
        tracing::warn!(
            "INSECURE MODE ENABLED: inbound auth accepts ANY token and Canton auth uses an \
             unsafe HMAC token. Authentication is effectively disabled — never use in production."
        );
    } else {
        tracing::info!("Running with real JWT validation.");
    }

    // Make the admin-role policy explicit at boot so a single-user deployment
    // doesn't quietly lose authorization on multi-user upgrade. With
    // `admin_role = None` (the default since the gating became opt-in),
    // every authenticated caller passes `require_admin`.
    match admin_role.as_deref() {
        Some(role) if !role.is_empty() => {
            tracing::info!("Admin gate active: requests must carry role '{role}'");
        }
        _ => {
            tracing::warn!(
                "DECPM_ADMIN_ROLE not set: every authenticated caller is treated as admin. \
                 Set DECPM_ADMIN_ROLE=<role> to require a specific Keycloak role on \
                 PUT /party-config, POST /kick, POST /auth/grant-rights, and other \
                 admin-gated endpoints."
            );
        }
    }

    let db_party_creds = db.get_all_party_credentials().await.unwrap_or_else(|e| {
        tracing::warn!("Failed to load party credentials from DB: {e}");
        Vec::new()
    });
    let party_credentials = Arc::new(RwLock::new(db_party_creds.clone()));

    // Initialize outbound auth (the token DecMan presents to Canton) based on mode
    let auth = if insecure {
        Some(WorkflowAuth::Mock(Arc::new(MockAuthRegistry::with_config(
            party_credentials.clone(),
            &config.insecure_auth,
        ))))
    } else if db_party_creds.is_empty() {
        tracing::info!("No party credentials configured, auth disabled");
        None
    } else {
        tracing::info!(
            "Initializing auth registry for {} parties",
            db_party_creds.len()
        );
        Some(WorkflowAuth::Keycloak(Arc::new(
            AuthRegistry::new(&db_party_creds).await?,
        )))
    };

    let auth = Arc::new(RwLock::new(auth));

    // Inbound token validator. Production verifies JWT signatures locally
    // against the JWKS of any trusted issuer derived from the top-level
    // Single process-wide `reqwest::Client`. Shared by `AppState.http_client`
    // (proxy-style handlers) and the JWT/OIDC validators so all outbound
    // HTTPS traffic goes through the same connection pool / TLS session
    // cache and inherits the same 10s timeout.
    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client build");

    // keycloak config plus any `party_credentials` rows. The permissive
    // `MockValidator` is selected only in insecure mode; production verifies
    // real JWTs.
    let token_validator = if insecure {
        TokenValidator::Mock(Arc::new(MockValidator::new(
            admin_role.clone().unwrap_or_default(),
        )))
    } else {
        let no_top_level_config = !config.has_top_level_idp();
        let no_party_creds = party_credentials.read().await.is_empty();
        if no_top_level_config && no_party_creds {
            tracing::warn!(
                "No top-level IdP config (--keycloak-url/realm/client-id or \
                 DECPM_AUTH0_DOMAIN/CLIENT_ID) and no party credentials yet. Inbound \
                 auth will reject every request except the first-run PUT /party-config \
                 bootstrap. Configure the IdP and provision a party to make the node \
                 usable."
            );
        } else if no_top_level_config {
            tracing::info!(
                "No top-level IdP config; trusting only issuers from \
                 party_credentials ({} configured).",
                party_credentials.read().await.len()
            );
        }
        TokenValidator::Jwt(Arc::new(JwtValidator::new(
            config.keycloak.clone(),
            config.auth0.clone(),
            jwt_role_claim,
            party_credentials.clone(),
            http_client.clone(),
        )))
    };

    let peer_status = Arc::new(RwLock::new(HashMap::new()));
    let last_seen: LastSeen = Arc::new(RwLock::new(HashMap::new()));
    let (peer_job_sender, peer_job_receiver) = mpsc::unbounded_channel::<PeerJob>();
    let workflows = WorkflowRegistry::new();
    let persisted_invitations = db.get_all_pending_invitations().await.unwrap_or_else(|e| {
        tracing::warn!("Failed to load persisted pending invitations: {e}");
        Vec::new()
    });
    if !persisted_invitations.is_empty() {
        tracing::info!(
            "Loaded {} persisted pending invitation(s) from DB",
            persisted_invitations.len()
        );
    }
    let pending_invitations = Arc::new(RwLock::new(persisted_invitations));

    let relay_sessions = Arc::new(crate::workflow::party_replication::relay::RelaySessions::new());

    let app_state = web::Data::new(AppState {
        db: db.clone(),
        config: config.clone(),
        last_seen: last_seen.clone(),
        peer_job_sender: peer_job_sender.clone(),
        pending_invitations: pending_invitations.clone(),
        auth: auth.clone(),
        token_validator,
        admin_role,
        party_credentials: party_credentials.clone(),
        bootstrap_mu: Arc::new(Mutex::new(())),
        tenant_import_mu: Arc::new(Mutex::new(())),
        relay_sessions: relay_sessions.clone(),
        workflows: workflows.clone(),
        // "test_mode" here means the permissive/wildcard-token mode; driven by
        // `--insecure` (or tests). See the `insecure` binding above.
        test_mode: insecure,
        refreshing_prefixes: Arc::new(RwLock::new(HashSet::new())),
        discovery_permits: Arc::new(Semaphore::new(
            crate::server::handlers::MAX_CONCURRENT_DISCOVERIES,
        )),
        discovery_generations: Arc::new(RwLock::new(HashMap::new())),
        discovery_completed: Arc::new(RwLock::new(HashMap::new())),
        http_client,
        health_cache: HealthCache::new(),
        external_parties: Default::default(),
        tenant_rate_limiter: Default::default(),
    });

    // A coordinator killed while it signed a party proposal leaves that
    // proposal's temporary topology store on the participant. Sweep them
    // before any run resumes, because a resumed run creates its own and a
    // sweep running alongside would drop it (#448). Bounded, so a participant
    // that is down does not hold up the boot.
    match tokio::time::timeout(
        Duration::from_secs(15),
        workflow::proposal_store::drop_leftover_stores(&config),
    )
    .await
    {
        Ok(Ok(0)) => {}
        Ok(Ok(dropped)) => tracing::info!(
            dropped,
            "Dropped temporary topology stores an earlier process left behind"
        ),
        Ok(Err(e)) => tracing::warn!(
            error = format!("{e:#}"),
            "Could not sweep leftover temporary topology stores"
        ),
        Err(_) => tracing::warn!("Timed out sweeping leftover temporary topology stores"),
    }

    // A purge runs inside this process, so one still marked running was cut
    // off by the restart and will never record its own outcome. Its row would
    // block every later purge and workflow start, so decman does not start
    // until the row is repaired.
    let interrupted = db
        .fail_interrupted_purges(former_parties::INTERRUPTED_PURGE_ERROR)
        .await
        .context("Could not mark the purges a restart interrupted as failed")?;
    if !interrupted.is_empty() {
        tracing::error!(
            "{} purge(s) of former-party contracts were interrupted by a restart; \
             the participant may still be disconnected from its synchronizer",
            interrupted.len()
        );
    }
    for party_id in &interrupted {
        match CantonId::parse(party_id) {
            Ok(party) => {
                audit::log_purge_audit(
                    &db,
                    audit::PurgeAuditEvent::End(Err(
                        former_parties::INTERRUPTED_PURGE_ERROR.to_string()
                    )),
                    &party,
                    None,
                )
                .await;
            }
            Err(e) => tracing::warn!("Skipping the audit row of an interrupted purge: {e}"),
        }
    }

    // Before anything lists runs: older releases kept a DAR run's bytes in its
    // config, so every listing loaded them.
    match workflow::dars::move_inline_dars(&db).await {
        Ok(0) => {}
        Ok(moved) => tracing::info!("Moved the DARs of {moved} run(s) out of their configs"),
        Err(e) => tracing::warn!("Could not move DARs out of run configs: {e:#}"),
    }

    // Boot-time workflow recovery. For any `workflow_runs` row that was
    // InProgress when we shut down, re-spawn the coordinator task (which
    // resumes at the persisted `current_step` via `WorkflowState::from_persisted`)
    // or re-enqueue the peer job so the peer listener picks the run back up.
    recover_in_progress_workflows(
        db.clone(),
        config.clone(),
        workflows.clone(),
        peer_job_sender.clone(),
        app_state.auth.clone(),
        last_seen.clone(),
    )
    .await;
    // A DAR run resumed at WaitingForPeers cannot tell whether its invitations
    // reached the peers, so ask them.
    tokio::spawn(dar_invitations::reconcile_waiting_runs(
        db.clone(),
        config.clone(),
        workflows.clone(),
    ));

    // Start heartbeat background task (pings peers, listens for invites, and
    // routes workflow commands to the matching coordinator run).
    let heartbeat_config = config.clone();
    let heartbeat_db = db.clone();
    let heartbeat_status = peer_status.clone();
    let heartbeat_last_seen = last_seen.clone();
    let heartbeat_triggers = WorkflowTriggers {
        pending_invitations: pending_invitations.clone(),
        config: config.clone(),
        peer_chunk_cache: Arc::new(Mutex::new(HashMap::new())),
        db: db.clone(),
        party_credentials: party_credentials.clone(),
        workflows: workflows.clone(),
        peer_job_sender: peer_job_sender.clone(),
    };
    spawn_supervised(
        "heartbeat",
        "peer liveness stops updating until this node restarts",
        async move {
            run_heartbeat(
                heartbeat_config,
                heartbeat_db,
                heartbeat_status,
                heartbeat_last_seen,
                heartbeat_triggers,
            )
            .await;
        },
    );

    // Background task: CIP-104 Mode A reward-assignment automation. Clone the
    // existing `web::Data<AppState>` (an Arc) so the loop shares the SAME state —
    // live party credentials, auth, config — never a fresh AppState.
    let reward_automation_state = app_state.clone();
    spawn_supervised(
        "reward automation",
        "coupons will expire unassigned until this node restarts",
        async move {
            reward_automation::run_reward_automation_loop(reward_automation_state).await;
        },
    );

    let custody_config = config.clone();
    let custody_db = db.clone();
    tokio::spawn(async move {
        crate::signing::custody::log_rule_at_boot(&custody_config, &custody_db).await;
    });

    let key_migration_config = config.clone();
    let key_migration_db = db.clone();
    spawn_supervised(
        "party key migration",
        "keys not yet in DecMan's key store stay uncopied until this node restarts",
        async move {
            crate::signing::migration::run_key_migration(key_migration_config, key_migration_db)
                .await;
        },
    );

    let governance_poller_state = app_state.clone();
    spawn_supervised(
        "governance poller",
        "the pending-governance gauges stop updating until this node restarts",
        async move {
            governance_poller::run_governance_poller(governance_poller_state).await;
        },
    );

    // Single peer-job listener: drains the queue and spawns one
    // `workflow::start_peer` per accepted / retried / resumed invite, so this
    // node can be a peer in many concurrent workflows at once.
    let peer_listener_config = config.clone();
    let peer_listener_db = db.clone();
    let peer_listener_auth = auth.clone();
    spawn_supervised(
        "peer listener",
        "this node accepts no further peer jobs until it restarts",
        async move {
            run_peer_listener(
                peer_listener_config,
                peer_listener_db,
                peer_listener_auth,
                peer_job_receiver,
            )
            .await;
        },
    );

    // Background task: sync decentralized parties from Canton on startup
    let sync_config = config.clone();
    let sync_db = db.clone();
    let sync_auth = app_state.auth.clone();
    let sync_party_creds = app_state.party_credentials.clone();
    let sync_gate = handlers::DiscoveryGate::of(&app_state);
    tokio::spawn(async move {
        // Delay to let Canton stabilize after startup
        tokio::time::sleep(Duration::from_secs(5)).await;
        tracing::info!("Starting background sync of decentralized parties from Canton...");

        let auth_snapshot = sync_auth.read().await.clone();
        let creds_snapshot = sync_party_creds.read().await.clone();

        // Through the same gate as the request paths: a direct call would
        // duplicate an in-flight discovery for the empty prefix and put both
        // results into the cache in an undefined order.
        match handlers::discover_and_cache(
            &sync_gate,
            &sync_config,
            &sync_db,
            "",
            auth_snapshot,
            &creds_snapshot,
            Default::default(),
        )
        .await
        {
            handlers::Discovery::Done(response) => {
                tracing::info!(
                    "Cached {} decentralized parties from Canton",
                    response.parties.len()
                );
                handlers::resolve_owner_keys_from_peers(&sync_config, &sync_db, &response.parties)
                    .await;
            }
            handlers::Discovery::InFlight
            | handlers::Discovery::AtCapacity
            | handlers::Discovery::Superseded => {
                tracing::info!("Startup sync skipped: a discovery is already running");
            }
            handlers::Discovery::Failed(e) => {
                tracing::warn!("Background Canton sync failed on startup: {e}");
            }
        }
    });

    reward_automation::register_metrics();
    node_health::register_metrics();
    handlers::register_run_metrics();
    peer_status::register_metrics();
    handlers::register_governance_metrics();
    governance_poller::register_metrics();

    // Separate from the API server, whose ingress forwards every path. 0 disables it.
    let metrics_port = config.metrics_port;
    if metrics_port == 0 {
        tracing::info!("Metrics endpoint disabled (metrics_port = 0)");
    } else if metrics_port == port || metrics_port == config.node.port {
        // The metrics listener binds first, so racing it against the API or the
        // noise server would let a signal take down governance. It yields the
        // port instead, which is the same rule the bind-failure arm below keeps.
        tracing::error!(
            metrics_port,
            api_port = port,
            noise_port = config.node.port,
            "metrics_port collides with another listener; this node reports no metrics"
        );
    } else {
        match metrics_server(host, metrics_port) {
            Ok(running) => {
                tracing::info!("Serving metrics on {host}:{metrics_port}/metrics");
                spawn_supervised(
                    "metrics server",
                    "every alert rule reads an empty series while this node looks healthy",
                    async move {
                        if let Err(e) = running.await {
                            tracing::error!(error = %e, "the metrics server stopped");
                        }
                    },
                );
            }
            Err(e) => tracing::error!(
                error = %e,
                port = metrics_port,
                "binding the metrics port failed; this node reports no metrics"
            ),
        }

        // Keeps the node-health gauges live while no browser is polling the
        // Config tab, so an alert on them does not silently depend on someone
        // having the tab open. Shares the snapshot cache with the handler, so a
        // tick that a watching browser already paid for costs nothing.
        let health_cache = app_state.health_cache.clone();
        let health_config = config.clone();
        spawn_supervised(
            "node health refresh",
            "the node-health gauges freeze at their last value",
            async move {
                let mut ticker = tokio::time::interval(node_health::BACKGROUND_REFRESH);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    health_cache
                        .refresh_if_older_than(&health_config, node_health::BACKGROUND_REFRESH)
                        .await;
                }
            },
        );
    }

    // A wallet-relayed transfer holds a Canton export stream open on the source
    // and keeps the joiner off the synchronizer for the duration. A wallet that
    // vanishes mid-transfer would leave both that way, so idle sessions are
    // reaped — which fails the import and reconnects the participant.
    {
        let sessions = relay_sessions.clone();
        spawn_supervised(
            "ACS relay session reaper",
            "a wallet that abandons a transfer leaves its joiner off the synchronizer",
            async move {
                crate::workflow::party_replication::relay::reap_forever(sessions).await;
            },
        );
    }

    tracing::info!("Starting HTTP server on {host}:{port}");
    tracing::info!("Frontend available at http://{host}:{port}/");

    let http_keep_alive = Duration::from_secs(config.http_keep_alive_secs);
    HttpServer::new(move || {
        // Frontend is embedded and served from this same origin, so no
        // cross-origin access is required by default. `Cors::default()` is
        // same-origin only — tightening the previous `Cors::permissive()`.
        //
        // For split-origin deployments (reverse proxy, separate dev server,
        // etc.) the operator can set `--allowed-origin` to permit one
        // additional origin with credentials.
        let cors = match allowed_origin.as_deref() {
            Some(origin) => Cors::default()
                .allowed_origin(origin)
                .allow_any_method()
                .allow_any_header()
                .supports_credentials(),
            None => Cors::default(),
        };

        let json_config = json_config(MAX_REQUEST_BODY);
        let payload_config = web::PayloadConfig::default().limit(MAX_REQUEST_BODY);

        // Build app with utoipa-actix-web: each .service() call both registers
        // the actix route AND collects its OpenAPI path automatically.
        // No separate path list to maintain.
        let (app, api) = App::new()
            .into_utoipa_app()
            .app_data(json_config)
            .app_data(payload_config)
            .app_data(app_state.clone())
            .service(handlers::healthz)
            .service(handlers::get_network_config)
            .service(handlers::save_network_config)
            .service(handlers::get_node_config)
            .service(handlers::get_decentralized_parties)
            .service(handlers::get_participants_status)
            .service(handlers::get_node_health)
            .service(handlers::compare_peer_packages)
            .service(handlers::get_vetted_packages)
            .service(handlers::get_expected_versions)
            .service(handlers::clear_acs_import_quarantine)
            .service(handlers::list_former_parties)
            .service(handlers::preview_former_party_purge)
            .service(handlers::purge_former_party)
            .service(handlers::reconnect_after_purge)
            .service(handlers::dismiss_former_party)
            .service(handlers::start_kick)
            .service(handlers::get_kick_status)
            .service(handlers::cancel_kick)
            .service(handlers::start_add_party)
            .service(handlers::get_add_party_status)
            .service(handlers::cancel_add_party)
            .service(handlers::start_change_threshold)
            .service(handlers::get_change_threshold_status)
            .service(handlers::cancel_change_threshold)
            .service(handlers::start_rotate_key)
            .service(handlers::get_rotate_key_status)
            .service(handlers::cancel_rotate_key)
            .service(handlers::list_external_parties)
            .service(handlers::unhost_external_party)
            .service(handlers::preview_unhost_external_party)
            .service(handlers::get_unhost_audit)
            .service(handlers::get_tenant_call_audit)
            .service(handlers::tenant_prepare)
            .service(handlers::tenant_execute)
            .service(handlers::tenant_add_hosts_prepare)
            .service(handlers::tenant_add_hosts_authorize)
            .service(handlers::tenant_add_hosts_execute)
            .service(handlers::tenant_add_hosts_stage)
            .service(handlers::tenant_add_hosts_publish)
            .service(handlers::tenant_acs_snapshot)
            .service(handlers::tenant_acs_import)
            .service(handlers::tenant_threshold_prepare)
            .service(handlers::tenant_threshold_authorize)
            .service(handlers::tenant_threshold_execute)
            .service(handlers::tenant_local_party_adopt_prepare)
            .service(handlers::tenant_local_party_adopt_execute)
            .service(handlers::tenant_party_state)
            .service(handlers::tenant_unhost)
            .service(handlers::tenant_status)
            .service(handlers::start_onboarding)
            .service(handlers::get_onboarding_status)
            .service(handlers::cancel_onboarding)
            .service(handlers::start_contracts)
            .service(handlers::get_contracts_status)
            .service(handlers::cancel_contracts)
            .service(handlers::upload_dars_local)
            .service(handlers::start_dars)
            .service(handlers::start_dars_for_package)
            .service(handlers::get_dars_status)
            .service(handlers::cancel_dars)
            .service(handlers::list_workflows)
            .service(handlers::dismiss_workflow)
            .service(handlers::retry_workflow)
            .service(handlers::cancel_workflow_instance)
            .service(handlers::resend_workflow_invitations)
            .service(handlers::get_key_status)
            .service(handlers::check_kms_signing)
            .service(handlers::get_invitations)
            .service(handlers::list_handled_invitations)
            .service(handlers::get_invitation_dar)
            .service(handlers::accept_invitation)
            .service(handlers::decline_invitation)
            .service(handlers::get_auth_config)
            .service(handlers::get_auth_status)
            .service(handlers::test_auth)
            .service(handlers::grant_rights)
            .service(handlers::get_governance)
            .service(handlers::get_governance_state)
            .service(handlers::get_proposals_page)
            .service(handlers::get_known_members)
            .service(handlers::get_provider_services_handler)
            .service(handlers::get_user_services_handler)
            .service(handlers::get_credential_offers_handler)
            .service(handlers::get_credentials_handler)
            .service(handlers::get_registrar_service_requests_handler)
            .service(handlers::get_provider_configurations_handler)
            .service(handlers::get_block_list_shards_handler)
            .service(handlers::get_registrar_services_handler)
            .service(handlers::get_instruments_handler)
            .service(handlers::get_transfer_instructions_handler)
            .service(handlers::get_mint_requests_handler)
            .service(handlers::get_burn_requests_handler)
            .service(handlers::get_transfer_preapprovals_handler)
            .service(handlers::get_transfer_factories_handler)
            .service(handlers::get_holdings_handler)
            .service(handlers::query_contracts_handler)
            .service(handlers::get_packages)
            .service(handlers::propose_action)
            .service(handlers::confirm_action)
            .service(handlers::execute_action)
            .service(handlers::expire_confirmation)
            .service(handlers::cancel_confirmation)
            .service(handlers::cancel_proposal)
            .service(handlers::hide_confirmations)
            .service(handlers::unhide_confirmations)
            .service(handlers::get_governance_audit)
            .service(handlers::get_governance_chain_audit)
            .service(handlers::get_token_standard_contracts)
            .service(handlers::get_coupon_reassignment_delegation)
            .service(handlers::get_reward_status)
            .service(handlers::get_network_info)
            .service(handlers::get_open_mining_round)
            .service(handlers::get_operator_info)
            .service(handlers::get_party_config)
            .service(handlers::save_party_config)
            .service(handlers::discover_member_party)
            .split_for_parts();

        let mut app = app.wrap(AuthMiddleware).wrap(cors);
        if insecure {
            app = app
                .service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/api-docs/openapi.json", api));
        }
        app.service(assets::serve_frontend)
    })
    .keep_alive(http_keep_alive)
    .bind((host, port))?
    .run()
    .await?;

    Ok(())
}

/// Binds and starts the server that answers `/metrics`.
///
/// It ignores SIGTERM and SIGINT, so it ends only with the process. The API server
/// handles shutdown. A stop on the signal would end the supervised task, which then
/// logs a normal shutdown at `error`.
pub fn metrics_server(host: &str, port: u16) -> std::io::Result<actix_web::dev::Server> {
    Ok(
        HttpServer::new(|| App::new().route("/metrics", web::get().to(handlers::metrics)))
            // One worker: the default is one per logical CPU.
            .workers(1)
            .disable_signals()
            .bind((host, port))?
            .run(),
    )
}

/// Spawns a task that must live as long as the process, and reports its death at
/// `error` with what the operator loses. `consequence` completes the sentence
/// "… returned; " and "… died; ".
///
/// The outer task is what catches a clean return, which never panics and so never
/// reaches the panic hook in `main`. Nothing respawns: a task that returned left
/// state nobody has inspected, and restarting it would hide that.
fn spawn_supervised<F>(name: &'static str, consequence: &'static str, task: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        match tokio::spawn(task).await {
            Ok(()) => tracing::error!(task = name, "{name} loop returned; {consequence}"),
            Err(e) => tracing::error!(task = name, error = %e, "{name} task died; {consequence}"),
        }
    });
}

/// Background task that runs a Noise server for handling pings and invites
async fn run_heartbeat(
    config: NodeConfig,
    db: SqlitePool,
    peer_status: Arc<RwLock<HashMap<String, bool>>>,
    last_seen: LastSeen,
    triggers: WorkflowTriggers,
) {
    use tokio::net::TcpListener;

    let listen_addr = format!(
        "{addr}:{port}",
        addr = config.node.listen_address,
        port = config.node.port
    );

    // Load or generate keypair for Noise handshakes
    let keypair = match load_or_generate_keypair(&config.key_file_path()).await {
        Ok(kp) => Arc::new(kp),
        Err(e) => {
            tracing::error!("Failed to load or generate keypair: {e}");
            return;
        }
    };
    // Surface our own Noise public key at startup so operators can confirm the
    // running node is using the key it published to peers. A mismatch fails
    // every handshake symmetrically and is otherwise invisible in the logs.
    tracing::info!("Noise public key: {key}", key = keypair.public_key_hex());

    // Peer keys for inbound authentication are resolved LIVE from the DB on
    // each incoming connection (see `handle_incoming_connection`) rather than
    // snapshotted here. A frozen snapshot meant that after a `/network-config`
    // key correction the node would accept a peer *outbound* (which reads the
    // live DB) but keep rejecting it *inbound* until a process restart —
    // producing asymmetric red/green across the mesh. Resolving live makes a
    // key fix take effect for both directions immediately.
    let self_id = config.participant_id().clone();

    // Listener loop: bind the always-on Noise listener and accept forever. It is
    // never paused — workflow traffic is routed in-process via the
    // active-workflow slot, so the listener stays up (and keeps answering
    // Health / Ping) even while this node is participating in a workflow.
    let keypair_spawn = keypair.clone();
    let last_seen_spawn = last_seen.clone();
    let db_spawn = db.clone();
    let self_id_spawn = self_id.clone();
    let triggers_spawn = triggers.clone();

    spawn_supervised(
        "noise listener",
        "this node accepts no inbound peer connections until it restarts",
        async move {
            loop {
                match TcpListener::bind(&listen_addr).await {
                    Ok(listener) => {
                        tracing::info!("Noise listener started on {listen_addr}");

                        loop {
                            match listener.accept().await {
                                Ok((socket, peer_addr)) => {
                                    let keypair = keypair_spawn.clone();
                                    let last_seen = last_seen_spawn.clone();
                                    let db = db_spawn.clone();
                                    let self_id = self_id_spawn.clone();
                                    let triggers = triggers_spawn.clone();

                                    tokio::spawn(async move {
                                        handle_incoming_connection(
                                            socket, peer_addr, keypair, db, self_id, triggers,
                                            last_seen,
                                        )
                                        .await;
                                    });
                                }
                                Err(e) => {
                                    // Don't tight-loop on persistent accept errors (e.g. FD
                                    // exhaustion): log and back off briefly before retrying.
                                    tracing::warn!(
                                        "Noise listener accept error on {listen_addr}: {e}; \
                                         backing off 100ms"
                                    );
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to bind Noise listener on {listen_addr}: {e}, retrying in 5s"
                        );
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        },
    );

    // Ping peers every 5 seconds
    run_peer_ping_loop(config, db, peer_status, last_seen, keypair).await;
}

/// Build the identity → public-key allowlist used to authenticate inbound
/// Noise handshakes, from the current `peers` table. Skips self and any peer
/// whose public key is empty or unparseable (the latter is logged so a bad
/// key is visible rather than silently dropped). Read fresh per connection so
/// `/network-config` updates take effect without a restart; a DB error yields
/// an empty allowlist (all inbound handshakes fail closed) rather than a panic.
async fn build_peer_key_map(
    db: &SqlitePool,
    self_id: &CantonId,
) -> HashMap<String, secp256k1::PublicKey> {
    let peers = match db.get_all_peers().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Failed to load peers for inbound Noise auth: {e}");
            return HashMap::new();
        }
    };
    let mut map = HashMap::new();
    for peer in &peers {
        if peer.participant_id == *self_id || peer.public_key.is_empty() {
            continue;
        }
        match parse_public_key(&peer.public_key) {
            Ok(pub_key) => {
                map.insert(peer.participant_id.to_string(), pub_key);
            }
            Err(e) => tracing::warn!(
                "Skipping inbound auth key for {} — unparseable public key: {e}",
                peer.participant_id
            ),
        }
    }
    map
}

/// Handle an incoming Noise connection (either ping or invite)
async fn handle_incoming_connection(
    socket: tokio::net::TcpStream,
    peer_addr: std::net::SocketAddr,
    keypair: Arc<NoiseKeypair>,
    db: SqlitePool,
    self_id: CantonId,
    triggers: WorkflowTriggers,
    last_seen: LastSeen,
) {
    // Resolve the identity→public-key allowlist LIVE from the DB for this
    // connection so a `/network-config` key correction authenticates inbound
    // handshakes immediately, without a process restart (see `run_heartbeat`).
    let peer_keys = Arc::new(build_peer_key_map(&db, &self_id).await);
    let keypair_for_closure = keypair.clone();
    let peer_keys_clone = peer_keys.clone();
    let our_public_key_hex = keypair.public_key_hex();

    // Create PSK derivation responder. Identity MUST be the sender's
    // `participant_id` string — looked up in `peer_keys_clone` (the
    // allowlist) before any ECDH happens. Returns the raw [u8; 32] by
    // deref-copy from the Zeroizing wrapper; the wrapper drops here so
    // the in-keypair secret material is the only long-lived copy.
    //
    // The earlier "raw 33-byte compressed public key" fallback was
    // removed: it bypassed the allowlist, letting any keypair-holder
    // complete the handshake and inject Invite* messages (audit finding).
    let responder = Responder::new(move |identity: &[u8]| -> Option<[u8; 32]> {
        let peer_id = std::str::from_utf8(identity).ok()?;
        let peer_pub_key = peer_keys_clone.get(peer_id)?;
        Some(*keypair_for_closure.derive_psk(peer_pub_key))
    });

    let result = hyper_noise::server::serve_http(
        socket,
        responder,
        move |peer_id: &[u8], req: hyper::Request<Body>| {
            let triggers = triggers.clone();
            let our_pubkey = our_public_key_hex.clone();
            let peer_keys = peer_keys.clone();
            let last_seen = last_seen.clone();

            // The responder above only authenticates identities that are
            // valid utf-8 participant_id strings present in `peer_keys` (the
            // raw 33-byte fallback was removed in #136 as an audit finding).
            // We extract `peer_id_str` once so both `peer_pubkey_hex` and the
            // `last_seen` bump below can reuse it; the conservative
            // `peer_keys` re-check on the bump path is defensive against any
            // future responder change.
            let peer_id_str = std::str::from_utf8(peer_id).ok().map(str::to_owned);
            let peer_pubkey_hex = peer_id_str
                .as_deref()
                .and_then(|id| peer_keys.get(id))
                .map(|pk| hex::encode(pk.serialize()));

            async move {
                // Bump last_seen for known peers.
                if let Some(id) = peer_id_str.as_deref()
                    && peer_keys.contains_key(id)
                {
                    let now = std::time::Instant::now();
                    let mut map = last_seen.write().await;
                    peer_status::bump(&mut map, id.to_string(), now);
                }

                let body_bytes = hyper::body::to_bytes(req.into_body()).await?;

                if body_bytes.len() < 6 {
                    return Ok::<_, hyper::Error>(Response::new(Body::empty()));
                }

                // Parse the frame exactly once: this is the always-on listener
                // hot path (5s heartbeats per peer + all workflow/chunk traffic),
                // so re-decoding would needlessly re-allocate the payload Vec and
                // the instance String on every request. Deny anything we can't
                // parse EXPLICITLY — most importantly frames from pre-0.1.9
                // builds, whose wire format predates the version byte. An old
                // coordinator inviting this node lands in the Err arm: warn with
                // the sender's identity so the operator can see who needs
                // upgrading, and answer 503 so the old sender's call fails fast
                // instead of silently vanishing.
                let msg = match Message::from_bytes(&body_bytes) {
                    Ok(msg) => msg,
                    Err(e) => {
                        tracing::warn!(
                            "Denied Noise request from {sender}: {e}",
                            sender = peer_id_str.as_deref().unwrap_or("<unidentified peer>")
                        );
                        // Answer WITH the reason rather than an empty body.
                        // An empty 503 here is indistinguishable at the
                        // requester from a proxy with no healthy backend, so
                        // the operator on the other side saw only "message too
                        // short" (#332). Status stays 503, so an older
                        // requester behaves exactly as before.
                        let mut resp = Response::new(Body::from(
                            Message::new(
                                MessageType::Error,
                                format!("request rejected: {e}").into_bytes(),
                            )
                            .to_bytes(),
                        ));
                        *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                        return Ok(resp);
                    }
                };

                {
                    tracing::debug!("Received message type {:?}", msg.msg_type);

                    match msg.msg_type {
                        MessageType::Ping => {
                            tracing::debug!("Received ping, responding with pong");
                            let pong = Message::new(MessageType::Pong, our_pubkey.into_bytes());
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(pong.to_bytes()))
                                .unwrap());
                        }
                        MessageType::AddPartyReceipt => {
                            let receipt = validate_add_party_receipt(&triggers.db, peer_id_str.as_deref(), &msg).await;
                            let response = match receipt {
                                Ok(()) => Message::new_empty(MessageType::Ack),
                                Err(error) => {
                                    tracing::warn!(%error, "AddParty receipt query refused");
                                    Message::new_empty(MessageType::Error)
                                }
                            };
                            return Ok(Response::new(Body::from(response.to_bytes())));
                        }
                        MessageType::Health => {
                            // Always answer health — even mid-workflow. Reports
                            // liveness plus this node's in-flight workflow (if
                            // any) so peers don't infer "offline" from a busy node.
                            let resp = health::build_health_response(
                                &triggers.db,
                                &triggers.config.participant_id().to_string(),
                            )
                            .await;
                            let msg = Message::new(MessageType::HealthResponse, resp.to_payload());
                            // `Response::new` defaults to 200 OK and is infallible,
                            // so there is no builder error to unwrap.
                            return Ok(Response::new(Body::from(msg.to_bytes())));
                        }
                        MessageType::RequestDar => {
                            tracing::debug!("Received RequestDar request");
                            let sender = peer_id_str.as_deref();
                            let dar = match dar_for_invited_peer(
                                &triggers.db,
                                sender,
                                &msg.payload,
                            )
                            .await
                            {
                                Ok(bytes) => bytes,
                                Err(e) => {
                                    // Refusals are the interesting case here: a
                                    // peer asking for a DAR of a run it was not
                                    // invited to is worth seeing in the log.
                                    tracing::warn!(
                                        "Refused a DAR to {}: {e:#}",
                                        sender.unwrap_or("<unidentified peer>")
                                    );
                                    let response_msg = Message::new(
                                        MessageType::Error,
                                        format!("{e:#}").into_bytes(),
                                    );
                                    return Ok(Response::new(Body::from(
                                        response_msg.to_bytes(),
                                    )));
                                }
                            };
                            return Ok(peer_payload_response(
                                dar,
                                peer_pubkey_hex.as_deref(),
                                &triggers.peer_chunk_cache,
                                "the requested DAR",
                            )
                            .await);
                        }
                        MessageType::GetChunk => {
                            // GetChunk serves BOTH the chunked RequestDar transfer and a
                            // workflow's chunked command. The routing key disambiguates:
                            // workflow chunk requests are ALWAYS stamped with their
                            // coordinator run's instance (NoiseClient stamps every command),
                            // so a keyed GetChunk routes to exactly that run — and an
                            // EMPTY key means a RequestDar transfer and goes straight to
                            // the chunk cache below. No sole-active fallback here: with
                            // concurrent workflows a node is routinely mid-run while a peer
                            // reads a DAR, and falling back would feed the RequestDar
                            // transfer INTO a live workflow's chunk server.
                            if !msg.instance.is_empty() {
                                let active = triggers.workflows.route(&msg.instance);
                                let peer =
                                    peer_id_str.as_deref().and_then(|s| CantonId::parse(s).ok());
                                let resp = match (active, peer) {
                                    (Some(wf), Some(pid)) => {
                                        wf.handle_command(pid, msg).await.unwrap_or_else(|e| {
                                            Message::new(
                                                MessageType::Error,
                                                format!("{e}").into_bytes(),
                                            )
                                        })
                                    }
                                    (None, _) => {
                                        // The named run is gone (cancelled/finished) —
                                        // 503 so the peer's bounded retry gives up.
                                        // Says so in the body, so the requester
                                        // reports the cause rather than an empty reply.
                                        let mut resp = Response::new(Body::from(
                                            Message::new(
                                                MessageType::Error,
                                                b"no such workflow run on this peer: it was \
                                                  cancelled or already finished"
                                                    .to_vec(),
                                            )
                                            .to_bytes(),
                                        ));
                                        *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                                        return Ok(resp);
                                    }
                                    (Some(_), None) => Message::new_empty(MessageType::Wait),
                                };
                                return Ok(Response::new(Body::from(resp.to_bytes())));
                            }
                            if msg.payload.len() < 4 {
                                tracing::warn!("Received GetChunk request with payload < 4 bytes");
                                return Ok(Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::empty())
                                    .unwrap());
                            }
                            let chunk_index = u32::from_be_bytes([
                                msg.payload[0],
                                msg.payload[1],
                                msg.payload[2],
                                msg.payload[3],
                            ]) as usize;

                            let Some(ref pk) = peer_pubkey_hex else {
                                tracing::warn!(
                                    "Received GetChunk request without identifiable peer pubkey"
                                );
                                return Ok(Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::empty())
                                    .unwrap());
                            };

                            let chunk_bytes = {
                                let mut cache = triggers.peer_chunk_cache.lock().await;

                                // Pre-check expiry without holding a borrow into the entry,
                                // so we can `remove` the expired entry without borrowck pain.
                                let entry_state = cache
                                    .get(pk)
                                    .map(|(_, t)| t.elapsed() >= PEER_CHUNK_CACHE_TTL);
                                match entry_state {
                                    None => {
                                        tracing::warn!(
                                            "GetChunk request from {pk} for chunk {chunk_index} \
                                             but no cached payload"
                                        );
                                        return Ok(Response::builder()
                                            .status(StatusCode::NOT_FOUND)
                                            .body(Body::empty())
                                            .unwrap());
                                    }
                                    Some(true) => {
                                        // Expired — drop the stale entry now so it doesn't
                                        // linger until the next RequestDar-driven `retain`.
                                        cache.remove(pk);
                                        tracing::warn!(
                                            "GetChunk for {pk} chunk {chunk_index}: cache entry \
                                             expired (removed)"
                                        );
                                        return Ok(Response::builder()
                                            .status(StatusCode::NOT_FOUND)
                                            .body(Body::empty())
                                            .unwrap());
                                    }
                                    Some(false) => {}
                                }

                                let (payload, t) = cache.get_mut(pk).expect("checked above");
                                let start = chunk_index * CHUNK_SIZE;
                                if start >= payload.len() {
                                    tracing::warn!(
                                        "GetChunk for {pk} chunk {chunk_index}: out of range \
                                         (start={start}, payload_len={})",
                                        payload.len(),
                                    );
                                    return Ok(Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .body(Body::empty())
                                        .unwrap());
                                }
                                let end = (start + CHUNK_SIZE).min(payload.len());
                                let bytes = payload[start..end].to_vec();
                                // Extend TTL on successful read so a slow peer
                                // mid-reassembly can't have entries evicted out from
                                // under it just because the original 30s window from
                                // insertion ran out.
                                *t = Instant::now();
                                bytes
                            };

                            // Build Chunk response: [chunk_index:4][chunk_data]
                            let mut response_payload = Vec::with_capacity(4 + chunk_bytes.len());
                            response_payload.extend_from_slice(&(chunk_index as u32).to_be_bytes());
                            response_payload.extend_from_slice(&chunk_bytes);

                            let response_msg = Message::new(MessageType::Chunk, response_payload);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(response_msg.to_bytes()))
                                .unwrap());
                        }
                        MessageType::RequestOwnerKeys => {
                            tracing::debug!("Received RequestOwnerKeys request");
                            // Payload is a JSON array of decentralized party_ids
                            // the caller wants this node's owner_keys for (see
                            // #149: peer no longer enumerates the synchronizer).
                            // A malformed or absent payload is treated as
                            // "nothing requested" — return an empty list rather
                            // than fall back to a slow whole-synchronizer scan.
                            let requested_party_ids: Vec<String> =
                                serde_json::from_slice(&msg.payload).unwrap_or_default();
                            let payload =
                                match list_my_owner_keys(
                                    &triggers.config,
                                    &triggers.db,
                                    &requested_party_ids,
                                )
                                    .await
                                {
                                    Ok(data) => data,
                                    Err(e) => {
                                        tracing::error!("Failed to list owner keys: {e}");
                                        b"[]".to_vec()
                                    }
                                };
                            let response_msg = Message::new(MessageType::OwnerKeys, payload);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(response_msg.to_bytes()))
                                .unwrap());
                        }
                        MessageType::ListPeers => {
                            tracing::debug!("Received ListPeers request");
                            let payload = match triggers.db.get_all_peers().await {
                                Ok(peers) => {
                                    let ids: Vec<String> = peers
                                        .into_iter()
                                        .map(|p| p.participant_id.to_string())
                                        .collect();
                                    serde_json::to_vec(&ids).unwrap_or_else(|_| b"[]".to_vec())
                                }
                                Err(e) => {
                                    tracing::error!("Failed to list peers: {e}");
                                    b"[]".to_vec()
                                }
                            };
                            let response_msg = Message::new(MessageType::PeerList, payload);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(response_msg.to_bytes()))
                                .unwrap());
                        }
                        MessageType::RequestMemberParty => {
                            let dec_party_id =
                                std::str::from_utf8(&msg.payload).unwrap_or("").to_string();
                            tracing::debug!("Received RequestMemberParty for {dec_party_id}",);
                            let payload = {
                                let creds = triggers.party_credentials.read().await;
                                creds
                                    .iter()
                                    .find(|c| c.dec_party_id.to_string() == dec_party_id)
                                    .map(|c| c.member_party_id.to_string().into_bytes())
                                    .unwrap_or_default()
                            };
                            let response_msg =
                                Message::new(MessageType::MemberPartyResponse, payload);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(response_msg.to_bytes()))
                                .unwrap());
                        }
                        MessageType::GetNextCommand
                        | MessageType::GetNextAcsBlock
                        | MessageType::KeysUpload
                        | MessageType::DnsSignature
                        | MessageType::P2pSignatures
                        | MessageType::SubmissionSignatures
                        | MessageType::KickSignatures
                        | MessageType::AddPartyKeysUpload
                        | MessageType::AddPartySignatures
                        | MessageType::AddPartyClearSignatures
                        | MessageType::AddPartyClearProposal
                        | MessageType::ChangeThresholdSignatures
                        | MessageType::RotateKeySignatures
                        | MessageType::StatusUpdate
                        | MessageType::DeclineInvitation => {
                            // Route workflow-command traffic to the coordinator
                            // run identified by `msg.instance` (the peer stamps
                            // its coordinator's run name). The registry lock is
                            // held only long enough to clone the handle out —
                            // never across the await.
                            let routed =
                                triggers.workflows.route_instance(&msg.instance).and_then(|i| {
                                    let active =
                                        i.active.read().unwrap_or_else(|e| e.into_inner()).clone();
                                    active.map(|wf| (i, wf))
                                });
                            let peer = peer_id_str.as_deref().and_then(|s| CantonId::parse(s).ok());
                            let resp = match (routed, peer) {
                                (Some((instance, wf)), Some(pid))
                                    if msg.msg_type == MessageType::DeclineInvitation
                                        && instance.kind == WorkflowKind::Dars =>
                                {
                                    // A decline fails the DAR run and sends
                                    // CancelInvite to the other peers. It waits
                                    // for an invitation send of the run, so no
                                    // invitation follows the CancelInvite. The
                                    // task outlives this connection, because
                                    // the peer may stop waiting for the reply.
                                    tokio::spawn(async move {
                                        let _sending = instance.invitation_send.lock().await;
                                        if let Err(e) = wf.handle_command(pid, msg).await {
                                            tracing::warn!(
                                                "Could not handle an invitation decline: {e}"
                                            );
                                        }
                                    });
                                    Message::new_empty(MessageType::Ack)
                                }
                                (Some((_, wf)), Some(pid)) => {
                                    wf.handle_command(pid, msg).await.unwrap_or_else(|e| {
                                        Message::new(
                                            MessageType::Error,
                                            format!("{e}").into_bytes(),
                                        )
                                    })
                                }
                                (None, _) => {
                                    // No matching coordinator run on this node. The peer is
                                    // resuming a run whose coordinator workflow is gone
                                    // (cancelled, dismissed, never resumed), or its routing
                                    // key matched nothing. Replying Wait would make it poll
                                    // forever, leaving its run InProgress and the node
                                    // perpetually "busy" to invite/pre-flight checks. Return
                                    // a non-success status so the peer's bounded retry (3
                                    // strikes) gives up and finalizes the run. A coordinator
                                    // merely busy on a slow step keeps its registry entry and
                                    // still returns Wait via handle_command above, so this
                                    // fires only when no matching run exists.
                                    let mut resp = Response::new(Body::empty());
                                    *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                                    return Ok(resp);
                                }
                                (Some(_), None) => Message::new_empty(MessageType::Wait),
                            };
                            return Ok(Response::new(Body::from(resp.to_bytes())));
                        }
                        MessageType::InviteOnboarding
                        | MessageType::InviteKick
                        | MessageType::InviteContracts
                        | MessageType::InviteDars
                        | MessageType::InviteAddParty
                        | MessageType::InviteChangeThreshold
                        | MessageType::InviteRotateKey => {
                            // Invites are accepted unconditionally: workflows are
                            // multi-instance now, so a node already coordinating or
                            // participating in runs can take part in more
                            // concurrently. Each invite surfaces as its own pending
                            // card (deduped by id, which carries the coordinator's
                            // run instance); the old refuse-while-busy gate was a
                            // one-workflow-at-a-time leftover.
                            let invitation_type = match msg.msg_type {
                                MessageType::InviteOnboarding => InvitationType::Onboarding,
                                MessageType::InviteKick => InvitationType::Kick,
                                MessageType::InviteContracts => InvitationType::Contracts,
                                MessageType::InviteDars => InvitationType::Dars,
                                MessageType::InviteAddParty => InvitationType::AddParty,
                                MessageType::InviteChangeThreshold => {
                                    InvitationType::ChangeThreshold
                                }
                                MessageType::InviteRotateKey => InvitationType::RotateKey,
                                _ => unreachable!(),
                            };
                            tracing::info!(
                                "Received {invitation_type} invite, storing as pending invitation"
                            );
                            let meta = if msg.payload.is_empty() {
                                InvitationMeta::None
                            } else {
                                match invitation_type {
                                    InvitationType::Onboarding => {
                                        match serde_json::from_slice::<OnboardingInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::Onboarding(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Onboarding invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::Dars => {
                                        match serde_json::from_slice::<DarsInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::Dars(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Dars invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::Kick => {
                                        match serde_json::from_slice::<KickInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::Kick(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Kick invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::Contracts => {
                                        match serde_json::from_slice::<ContractsInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::Contracts(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Contracts invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::AddParty => {
                                        match serde_json::from_slice::<AddPartyInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::AddParty(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Add-party invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::ChangeThreshold => {
                                        match serde_json::from_slice::<ChangeThresholdInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::ChangeThreshold(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Change-threshold invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                    InvitationType::RotateKey => {
                                        match serde_json::from_slice::<RotateKeyInvitePayload>(
                                            &msg.payload,
                                        ) {
                                            Ok(p) => InvitationMeta::RotateKey(p),
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Rotate-key invite payload was unparseable: {e}"
                                                );
                                                InvitationMeta::None
                                            }
                                        }
                                    }
                                }
                            };
                            if let Some(ref pubkey) = peer_pubkey_hex {
                                triggers
                                    .record_invitation(invitation_type, pubkey, meta)
                                    .await;
                            }

                            let ack = Message::new_empty(MessageType::Ack);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(ack.to_bytes()))
                                .unwrap());
                        }
                        MessageType::QueryInvitationStatus => {
                            let reply = dar_invitations::answer_status_query(
                                &triggers.db,
                                &triggers.pending_invitations,
                                peer_pubkey_hex.as_deref(),
                                &msg.payload,
                            )
                            .await;
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(reply.to_bytes()))
                                .unwrap());
                        }
                        MessageType::CancelInvite => {
                            // `msg.instance` scopes the cancel to one coordinator
                            // run; empty (legacy sender) cancels everything from
                            // the sender.
                            tracing::info!(
                                "Received CancelInvite (instance: {:?}), dropping pending \
                                 invites + cancelling matching in-flight peer runs from sender",
                                msg.instance
                            );
                            if let Some(ref pubkey) = peer_pubkey_hex {
                                triggers.drop_invitations_from(pubkey, &msg.instance).await;
                                triggers.cancel_peer_runs_from(pubkey, &msg.instance).await;
                            }
                            let ack = Message::new_empty(MessageType::Ack);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(ack.to_bytes()))
                                .unwrap());
                        }
                        MessageType::RetryWorkflow => {
                            // `msg.instance` scopes the retry to one coordinator
                            // run; empty (legacy sender) retries every Failed run
                            // from the sender.
                            tracing::info!(
                                "Received RetryWorkflow (instance: {:?}), retrying matching \
                                 Failed peer runs from sender",
                                msg.instance
                            );
                            if let Some(ref pubkey) = peer_pubkey_hex {
                                triggers.retry_peer_runs_from(pubkey, &msg.instance).await;
                            }
                            let ack = Message::new_empty(MessageType::Ack);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(ack.to_bytes()))
                                .unwrap());
                        }
                        _ => {
                            tracing::debug!("Ignoring message type {:?}", msg.msg_type);
                        }
                    }
                }

                Ok(Response::new(Body::empty()))
            }
        },
        // Must exceed the client's per-chunk timeout (NOISE_CHUNK_TIMEOUT) — this
        // bounds the whole response write, and a 1 MiB chunk can take well over
        // the old 5s on a CPU-constrained node, which truncated DAR transfers
        // mid-body ("end of file before message length reached").
        Some(NOISE_HANDLER_TIMEOUT),
    )
    .await;

    match result {
        Ok(()) => {
            tracing::debug!("Connection from {peer_addr} handled successfully");
        }
        Err(e) => {
            tracing::debug!("Noise connection from {peer_addr} failed: {e}");
        }
    }
}

/// Ping peers every 5 seconds
async fn run_peer_ping_loop(
    config: NodeConfig,
    db: SqlitePool,
    peer_status: Arc<RwLock<HashMap<String, bool>>>,
    last_seen: LastSeen,
    keypair: Arc<NoiseKeypair>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;

        let peers = match db.get_all_peers().await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to load peers from database for heartbeat");
                continue;
            }
        };

        let our_canton_id = config.participant_id();
        let our_id = our_canton_id.to_string();
        let futures: Vec<_> = peers
            .iter()
            .filter(|p| &p.participant_id != our_canton_id)
            .map(|peer| {
                let id = peer.participant_id.to_string();
                let address = peer.address.clone();
                let port = peer.port;
                let public_key_hex = peer.public_key.clone();
                let last_seen = last_seen.clone();
                let keypair = keypair.clone();
                let our_id = our_id.clone();

                async move {
                    // Parse the peer's pubkey from the freshly-loaded DB row.
                    // (Cannot rely on a startup-only cache: new peers must be probed.)
                    let peer_pubkey = match parse_public_key(&public_key_hex) {
                        Ok(pk) => pk,
                        Err(e) => return (id, Err(format!("malformed public_key: {e}"))),
                    };

                    let now = std::time::Instant::now();
                    let stale = {
                        let map = last_seen.read().await;
                        peer_status::should_probe(&map, &id, now)
                    };

                    if !stale {
                        return (id, Ok(()));
                    }

                    let psk = keypair.derive_psk(&peer_pubkey);
                    let result = crate::noise::send_noise_message(
                        &address,
                        port,
                        &psk,
                        our_id.as_bytes(),
                        &Message::new_empty(MessageType::Ping),
                    )
                    .await;

                    let verdict = match result {
                        Ok(bytes) => match Message::from_bytes(&bytes) {
                            Ok(m) if m.msg_type == MessageType::Pong => Ok(()),
                            Ok(m) => Err(format!("answered {:?} instead of Pong", m.msg_type)),
                            Err(e) => Err(format!("unreadable reply: {e}")),
                        },
                        Err(e) => Err(e.to_string()),
                    };

                    if verdict.is_ok() {
                        let now = std::time::Instant::now();
                        let mut map = last_seen.write().await;
                        peer_status::bump(&mut map, id.clone(), now);
                    }

                    let verdict = {
                        let map = last_seen.read().await;
                        peer_status::settle_probe(&map, &id, std::time::Instant::now(), verdict)
                    };
                    (id, verdict)
                }
            })
            .collect();

        let verdicts = futures::future::join_all(futures).await;
        peer_status::record_verdicts(&mut *peer_status.write().await, verdicts);
    }
}

/// Take the peer-side `instance_name` slot and flip the matching
/// `workflow_runs` row to a terminal status. No-op if no slot was set (the
/// peer row creation may have failed; we don't want to over-write
/// unrelated state).
/// Mark a finished peer-side run terminal in the DB (the notification feed is
/// driven off `workflow_runs`, so peer status flows through here rather than an
/// in-memory singleton). `instance_name` is the peer-side row's primary key.
async fn finalize_peer_run(
    db: &SqlitePool,
    instance_name: &str,
    success: bool,
    error_msg: Option<String>,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tx = match db.begin_transaction().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("finalize_peer_run: begin_transaction failed: {e}");
            return;
        }
    };
    let status = if success {
        WorkflowProgress::Completed
    } else {
        WorkflowProgress::Failed
    };
    // A task that ends well keeps a run that its coordinator cancelled as
    // Cancelled: the first terminal status wins. A task that fails still
    // records Failed. A coordinator retry reopens only Failed peer rows, so a
    // peer that a decline's teardown cancelled can rejoin a retry that starts
    // after its task failed.
    if success {
        match tx
            .finish_workflow_run(instance_name, status, error_msg.as_deref(), now)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    "finalize_peer_run: {instance_name} already has a terminal status; keeping it"
                );
                return;
            }
            Err(e) => {
                tracing::warn!("finalize_peer_run: update failed: {e}");
                return;
            }
        }
    } else if let Err(e) = tx
        .set_workflow_run_status(instance_name, status, error_msg.as_deref(), now)
        .await
    {
        tracing::warn!("finalize_peer_run: update failed: {e}");
        return;
    }
    if let Err(e) = Commitable::commit(tx).await {
        tracing::warn!("finalize_peer_run: commit failed: {e}");
    }
}

/// Single peer-job listener. Drains the `PeerJob` queue and spawns one
/// `workflow::start_peer` task per job, so a node can participate as a peer in
/// any number of concurrent workflows at once (the cross-acceptance scenario).
/// Each job carries its own peer-side `instance_name`, the coordinator's run
/// `instance_name` (for command routing), and the coordinator pubkey, so jobs
/// never race over a shared slot. Replaces the four per-kind trigger loops.
async fn run_peer_listener(
    config: NodeConfig,
    db: SqlitePool,
    auth: Arc<RwLock<Option<WorkflowAuth>>>,
    mut peer_jobs: mpsc::UnboundedReceiver<PeerJob>,
) {
    while let Some(job) = peer_jobs.recv().await {
        let config = config.clone();
        let db = db.clone();
        let auth = auth.clone();
        tokio::spawn(async move {
            tracing::info!(
                "Starting {:?} peer workflow {} (coordinator run {:?})",
                job.kind,
                job.instance_name,
                job.coordinator_instance
            );

            // Resolve the coordinator peer from its stored public key.
            let coordinator = match db.get_peer_by_public_key(&job.coordinator_pubkey).await {
                Ok(Some(peer)) => peer,
                Ok(None) => {
                    tracing::error!(
                        "Coordinator with pubkey {} not found; failing peer run {}",
                        job.coordinator_pubkey,
                        job.instance_name
                    );
                    finalize_peer_run(
                        &db,
                        &job.instance_name,
                        false,
                        Some("Coordinator not found in peer database".to_string()),
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    tracing::error!("Failed to look up coordinator peer: {e}");
                    finalize_peer_run(&db, &job.instance_name, false, Some(format!("{e}"))).await;
                    return;
                }
            };

            let auth_snapshot = auth.read().await.clone();
            let result = workflow::start_peer(
                config,
                coordinator,
                db.clone(),
                job.instance_name.clone(),
                job.coordinator_instance.clone(),
                auth_snapshot,
            )
            .await;

            let success = result.is_ok();
            let err_msg = result.as_ref().err().map(|e| format!("{e}"));
            match &result {
                Ok(()) => tracing::info!(
                    "{:?} peer workflow {} completed",
                    job.kind,
                    job.instance_name
                ),
                Err(e) => tracing::error!(
                    "{:?} peer workflow {} failed: {e}",
                    job.kind,
                    job.instance_name
                ),
            }
            finalize_peer_run(&db, &job.instance_name, success, err_msg).await;
        });
    }
    tracing::warn!("peer-job listener exited: all senders dropped");
}

/// Query Canton for this node's owner keys across a caller-supplied set of
/// decentralized parties. Returns JSON:
/// `[{"party_id": "prefix::namespace", "owner_key": "fingerprint",
/// "signing_key": "fingerprint"}, ...]`.
///
/// `signing_key` is this node's Daml (protocol) signing key for the party —
/// its entry in `PartyToParticipant.party_signing_keys`. That mapping exists
/// nowhere else: the protobuf records no owner per key and the key is not
/// delegated in topology, so only the node that generated it can say it is
/// theirs. Kick needs it to drop the removed member's key. `null` when this
/// node has no such key for the party, which the reader treats the same way
/// as the absent field it gets from a caller's older peers.
///
/// `requested_party_ids` is the list of parties the caller cares about, sent
/// in the Noise `RequestOwnerKeys` payload by `resolve_owner_keys_from_peers`.
/// Building the `namespace → party_id` map directly from this list lets us
/// skip the unfiltered `list_party_to_participant` call that previously
/// scanned every party on the synchronizer — that scan does not complete
/// within the Noise budget against a kubectl-tunneled Canton admin API on
/// devnet (~170 parties, never returns within 60s; see #149).
async fn list_my_owner_keys(
    config: &NodeConfig,
    db: &SqlitePool,
    requested_party_ids: &[String],
) -> Result<Vec<u8>> {
    if requested_party_ids.is_empty() {
        return Ok(b"[]".to_vec());
    }

    // Caller provides full party_ids ("prefix::namespace_fingerprint"). The
    // namespace is the suffix after the final "::"; we use it to look up the
    // matching `DecentralizedNamespaceDefinition` entry. Party IDs without
    // "::" are dropped (malformed; nothing we could match against).
    let namespace_to_party: HashMap<String, &str> = requested_party_ids
        .iter()
        .filter_map(|pid| {
            pid.rsplit_once("::")
                .map(|(_, ns)| (ns.to_string(), pid.as_str()))
        })
        .collect();
    if namespace_to_party.is_empty() {
        return Ok(b"[]".to_vec());
    }

    let channel = config.admin_channel().await?;

    let mut vault_client = VaultServiceClient::new(channel.clone());
    let mut topology_client = TopologyManagerReadServiceClient::new(channel);

    // Get this node's namespace key fingerprints
    let keys_response = vault_client
        .list_my_keys(tonic::Request::new(ListMyKeysRequest {
            filters: None,
            base_request: None,
        }))
        .await?
        .into_inner();

    let mut my_fingerprints: Vec<String> = Vec::new();
    // Every protocol key this node holds, by fingerprint. The by-name map
    // below only finds a key minted under this tool's naming convention; a
    // party old enough to predate it can hold the key under any name, and
    // then only the fingerprint identifies it.
    let mut my_protocol_fingerprints: HashSet<Fingerprint> = HashSet::new();
    // Protocol-usage keys, with the key name onboarding, add-party or
    // rotate-key gave them (`<party prefix>-daml-transactions...`). The name is how
    // `get_or_create_signing_key` finds the key again on a retry, so it is
    // also the only local record of which party a protocol key belongs to.
    // A key DecMan generated carries the same kind of name, and a vault key
    // may share it, so two entries can have one name.
    let mut my_protocol_keys_by_name: Vec<(String, Fingerprint)> = Vec::new();
    for key_meta in keys_response.private_keys_metadata {
        if let Some(private_key_metadata::PublicKeyWithName::V30(pub_key_with_name)) =
            &key_meta.public_key_with_name
            && let Some(pub_key) = &pub_key_with_name.public_key
            && let Some(public_key::Key::SigningPublicKey(signing_key)) = &pub_key.key
        {
            if signing_key
                .usage
                .contains(&(SigningKeyUsage::Namespace as i32))
            {
                my_fingerprints.push(compute_fingerprint(signing_key).into());
            }
            if signing_key
                .usage
                .contains(&(SigningKeyUsage::Protocol as i32))
            {
                my_protocol_keys_by_name.push((
                    pub_key_with_name.name.clone(),
                    compute_fingerprint(signing_key),
                ));
                my_protocol_fingerprints.insert(compute_fingerprint(signing_key));
            }
        }
    }
    match generated_party_keys(config, db).await {
        Ok(generated) => {
            for (name, fingerprint) in generated {
                my_protocol_fingerprints.insert(fingerprint.clone());
                my_protocol_keys_by_name.push((name, fingerprint));
            }
        }
        Err(e) => tracing::warn!("Cannot list the Daml keys DecMan generated: {e:#}"),
    }

    // Cached after first call (`get_synchronizer_id` memoises via OnceCell).
    let synchronizer_id = utils::get_synchronizer_id(config).await?;

    let base_query = BaseQuery {
        store: Some(StoreId {
            store: Some(store_id::Store::Synchronizer(Synchronizer {
                kind: Some(synchronizer::Kind::PhysicalId(synchronizer_id)),
            })),
        }),
        proposals: false,
        operation: 0,
        time_query: Some(base_query::TimeQuery::HeadState(())),
        filter_signed_key: String::new(),
        protocol_version: None,
        client_version: None,
    };

    // Get all decentralized namespace definitions. The response is bounded by
    // the number of decentralized parties allocated on the synchronizer
    // (49 entries observed on devnet — completes in <1s).
    let dns_response = topology_client
        .list_decentralized_namespace_definition(tonic::Request::new(
            ListDecentralizedNamespaceDefinitionRequest {
                base_query: Some(base_query),
                filter_namespace: String::new(),
            },
        ))
        .await?
        .into_inner();

    // Match this node's fingerprints against each party's owners list, but
    // only for namespaces the caller asked about.
    let mut entries = Vec::new();
    for result in dns_response.results {
        let Some(item) = result.item else { continue };
        let Some(full_party_id) = namespace_to_party.get(&item.decentralized_namespace) else {
            continue;
        };
        let owned: Vec<&String> = item
            .owners
            .iter()
            .filter(|owner| my_fingerprints.contains(owner))
            .collect();
        if owned.is_empty() {
            continue;
        }

        // A rotation leaves the old key in the vault under the onboarding
        // name, next to the new one under its own name. Only the party's key
        // list says which one is in force, so two named keys go to the
        // fingerprint match below.
        let named = full_party_id.rsplit_once("::").and_then(|(prefix, _)| {
            let mut named = my_protocol_keys_by_name
                .iter()
                .filter(|(name, _)| workflow::signing_keys::is_party_daml_key_name(name, prefix));
            match (named.next(), named.next()) {
                (Some((_, fingerprint)), None) => Some(fingerprint.clone()),
                _ => None,
            }
        });
        // Falling back to the fingerprint matters for the parties that need it
        // most: a peer that reports no key cannot be attributed by a
        // coordinator, and no amount of refreshing repairs that.
        let signing_key = match named {
            Some(fingerprint) => Some(fingerprint),
            None => {
                party_signing_key_by_fingerprint(config, full_party_id, &my_protocol_fingerprints)
                    .await
            }
        };

        for owner in owned {
            entries.push(serde_json::json!({
                "party_id": full_party_id,
                "owner_key": owner,
                "signing_key": signing_key,
            }));
        }
    }

    Ok(serde_json::to_vec(&entries)?)
}

/// The name and fingerprint of each Daml key DecMan generated, or none when
/// the key store is off.
async fn generated_party_keys(
    config: &NodeConfig,
    db: &SqlitePool,
) -> Result<Vec<(String, Fingerprint)>> {
    match crate::signing::key_store::KeyStore::open(config, db.clone()).await? {
        Some(store) => store.generated_keys().await,
        None => Ok(Vec::new()),
    }
}

/// This node's Daml signing key for a party, identified by fingerprint rather
/// than by vault name: the one key in the party's on-chain key list whose
/// private half this node holds.
///
/// `mine` is every protocol-usage fingerprint in this node's vault, and every
/// key DecMan generated. Answers
/// `None` when the party's keys cannot be read or none of them is ours; the
/// caller then reports no key, exactly as it did before this fallback existed.
async fn party_signing_key_by_fingerprint(
    config: &NodeConfig,
    full_party_id: &str,
    mine: &HashSet<Fingerprint>,
) -> Option<Fingerprint> {
    let resolve = async {
        let party_id = CantonId::parse(full_party_id)?;
        let synchronizer_id = utils::get_synchronizer_id(config).await?;
        let mut keys = workflow::topology::fetch_p2p_mapping(config, &synchronizer_id, &party_id)
            .await?
            .party_signing_keys
            .map(|k| k.keys)
            .unwrap_or_default();
        if keys.is_empty() {
            keys =
                workflow::topology::fetch_party_to_key_mapping(config, &synchronizer_id, &party_id)
                    .await?
                    .map(|mapping| mapping.signing_keys)
                    .unwrap_or_default();
        }
        Ok::<_, anyhow::Error>(
            keys.iter()
                .map(compute_fingerprint)
                .find(|fingerprint| mine.contains(fingerprint)),
        )
    };

    match resolve.await {
        Ok(Some(fingerprint)) => {
            tracing::info!(
                "Reporting Daml signing key {fingerprint} for {full_party_id}: matched by \
                 fingerprint, not by vault name"
            );
            Some(fingerprint)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                "Cannot match a vault key against {full_party_id}'s signing keys: {e:#}"
            );
            None
        }
    }
}

/// Read one DAR of a Dars run for a peer that run invited, so its operator can
/// look at the DAR before accepting. Everything is checked against the run the
/// coordinator actually started: an uninvited peer, another kind of run, or a
/// name that no longer matches the offered index gets nothing.
async fn dar_for_invited_peer(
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
async fn peer_payload_response(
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
    use super::{Network, ensure_insecure_allowed};

    /// A peer run that its coordinator cancelled stays Cancelled when its task
    /// ends well. A task that fails still records Failed, so a coordinator
    /// retry can restart the peer. A run in progress takes the task's outcome.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_peer_task_that_ends_well_keeps_a_cancelled_run_cancelled(
        pool: sqlx::SqlitePool,
    ) -> crate::error::Result {
        use crate::server::WorkflowProgress;

        for (start, success, expected) in [
            ("cancelled", true, WorkflowProgress::Cancelled),
            ("cancelled", false, WorkflowProgress::Failed),
            ("inprogress", true, WorkflowProgress::Completed),
            ("inprogress", false, WorkflowProgress::Failed),
        ] {
            sqlx::query("DELETE FROM workflow_runs")
                .execute(&pool)
                .await?;
            sqlx::query(
                "INSERT INTO workflow_runs
                 (instance_name, kind, role, status, current_step, step_index, step_total,
                  config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
                 VALUES ('peer-run', 'Kick', 'Peer', ?, 'Active', 0, 1, '{}', '[]', '[]', 0, 0)",
            )
            .bind(start)
            .execute(&pool)
            .await?;

            super::finalize_peer_run(&pool, "peer-run", success, (!success).then(|| "x".into()))
                .await;

            let row = crate::db::schema::SchemaRead::get_workflow_run(&pool, "peer-run")
                .await?
                .ok_or_else(|| anyhow::anyhow!("row vanished"))?;
            assert_eq!(row.status, expected, "{start} + success={success}");
        }
        Ok(())
    }

    #[test]
    fn insecure_allowed_on_devnet() {
        assert!(ensure_insecure_allowed(true, Network::Devnet).is_ok());
    }

    #[test]
    fn insecure_refused_off_devnet() {
        assert!(ensure_insecure_allowed(true, Network::Testnet).is_err());
        assert!(ensure_insecure_allowed(true, Network::Mainnet).is_err());
    }

    #[test]
    fn secure_allowed_on_any_network() {
        assert!(ensure_insecure_allowed(false, Network::Devnet).is_ok());
        assert!(ensure_insecure_allowed(false, Network::Testnet).is_ok());
        assert!(ensure_insecure_allowed(false, Network::Mainnet).is_ok());
    }

    mod serving_a_dar_to_a_peer {
        use std::{
            sync::{Arc, PoisonError},
            time::Duration,
        };

        use super::super::{
            BundleReads, PeerChunkCache, dar_for_invited_peer, peer_payload_response,
        };
        use crate::{
            canton_id::CantonId,
            db::{
                MIGRATOR,
                schema::{Commitable, SchemaRead, SchemaWrite},
            },
            noise::{
                CHUNK_SIZE, MAX_CHUNKED_TOTAL_SIZE, Message, MessageType, NoiseError,
                check_chunked_metadata, parse_chunked_command_metadata,
            },
            server::types::{
                RequestDarPayload, WorkflowKind, WorkflowProgress, WorkflowRole, WorkflowRun,
            },
            workflow::{
                DarListing, DarsConfig, bundle_of,
                storage::{WorkflowStorage, artifact_kinds},
                validation::hash_dar,
            },
        };
        use sqlx::SqlitePool;

        const DAR: &[u8] = b"not really a DAR, but bytes are bytes";

        fn pid(prefix: &str, tag: u8) -> anyhow::Result<CantonId> {
            CantonId::parse(&format!(
                "{prefix}::1220{}",
                format!("{tag:02x}").repeat(32)
            ))
            .map_err(|e| anyhow::anyhow!("bad test id {prefix}: {e}"))
        }

        fn dars_run(instance: &str, invited: Vec<CantonId>) -> anyhow::Result<WorkflowRun> {
            let config = DarsConfig {
                dar_files: vec![DarListing::of("app.dar", DAR)],
                peer_ids: invited.clone(),
                instance_name: instance.to_string(),
            };
            Ok(WorkflowRun {
                instance_name: instance.to_string(),
                kind: WorkflowKind::Dars,
                role: WorkflowRole::Coordinator,
                status: WorkflowProgress::InProgress,
                current_step: "WaitingForPeers".to_string(),
                step_index: 0,
                step_total: 3,
                config_json: serde_json::to_string(&config)?,
                coordinator_pubkey: None,
                coordinator_instance: None,
                coordinator_name: None,
                expected_peers: invited,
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
                created_at: 0,
                updated_at: 0,
            })
        }

        async fn save(pool: &SqlitePool, run: &WorkflowRun) -> anyhow::Result<()> {
            let mut tx = pool.begin_transaction().await?;
            tx.upsert_workflow_run(run).await?;
            Commitable::commit(tx).await?;
            Ok(())
        }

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
        async fn peer_retry_respects_party_exclusion(pool: SqlitePool) -> anyhow::Result<()> {
            let party = pid("party", 66)?;
            let mut failed = dars_run("peer-retry", Vec::new())?;
            failed.kind = WorkflowKind::AddParty;
            failed.role = WorkflowRole::Peer;
            failed.status = WorkflowProgress::Failed;
            failed.dec_party_id = Some(party.clone());
            failed.coordinator_pubkey = Some("coordinator".to_string());
            failed.coordinator_instance = Some("remote-run".to_string());
            save(&pool, &failed).await?;
            let state = super::super::AppState::for_test_on(None, pool.clone());
            let (sender, mut jobs) = tokio::sync::mpsc::unbounded_channel();
            let triggers = super::super::WorkflowTriggers {
                pending_invitations: state.pending_invitations.clone(),
                config: state.config.clone(),
                peer_chunk_cache: Default::default(),
                db: pool.clone(),
                party_credentials: state.party_credentials.clone(),
                workflows: state.workflows.clone(),
                peer_job_sender: sender,
            };
            let claim = state.workflows.claim_start(&party).expect("fresh party");
            triggers
                .retry_peer_runs_from("coordinator", "remote-run")
                .await;
            assert!(jobs.try_recv().is_err());
            assert_eq!(
                pool.get_workflow_run("peer-retry").await?.unwrap().status,
                WorkflowProgress::Failed
            );
            drop(claim);
            let mut active = dars_run("active-other", Vec::new())?;
            active.dec_party_id = Some(party);
            save(&pool, &active).await?;
            triggers
                .retry_peer_runs_from("coordinator", "remote-run")
                .await;
            assert!(jobs.try_recv().is_err());
            assert_eq!(
                pool.get_workflow_run("peer-retry").await?.unwrap().status,
                WorkflowProgress::Failed
            );
            active.status = WorkflowProgress::Completed;
            save(&pool, &active).await?;
            triggers
                .retry_peer_runs_from("coordinator", "remote-run")
                .await;
            assert_eq!(jobs.try_recv()?.instance_name, "peer-retry");
            assert_eq!(
                pool.get_workflow_run("peer-retry").await?.unwrap().status,
                WorkflowProgress::InProgress
            );
            Ok(())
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

    mod reading_a_json_body {
        use actix_web::{App, HttpResponse, http::StatusCode, test, web};
        use serde_json::Value;

        use super::super::json_config;

        async fn post(
            limit: usize,
            path: &'static str,
            body: &'static str,
        ) -> (StatusCode, Option<String>, String) {
            let app = test::init_service(App::new().app_data(json_config(limit)).route(
                path,
                web::post().to(|_: web::Json<Value>| async { HttpResponse::Ok().finish() }),
            ))
            .await;
            let request = test::TestRequest::post()
                .uri(path)
                .insert_header(("content-type", "application/json"))
                .set_payload(body)
                .to_request();
            let response = test::call_service(&app, request).await;
            let status = response.status();
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = test::read_body(response).await;
            (
                status,
                content_type,
                String::from_utf8_lossy(&body).into_owned(),
            )
        }

        /// The web dialog shows the `error` field of a JSON reply. A plain
        /// text 413 made it show a parse error instead.
        #[actix_web::test]
        async fn a_body_above_the_limit_gets_a_json_413_with_the_next_step() -> anyhow::Result<()> {
            let body = r#"{"dar_files": "more than thirty-two bytes of JSON"}"#;

            let (status, content_type, reply) = post(32, "/dars/distribute", body).await;

            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{reply}");
            assert_eq!(content_type.as_deref(), Some("application/json"));
            let error = serde_json::from_str::<Value>(&reply)?["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_default();
            assert!(
                error.contains(&format!("The request takes {} bytes", body.len())),
                "{error}"
            );
            assert!(error.contains("at most 32 bytes"), "{error}");
            assert!(
                error.contains("split them over several requests"),
                "{error}"
            );
            Ok(())
        }

        /// The DAR advice cannot help a request that carries no DARs.
        #[actix_web::test]
        async fn a_body_above_the_limit_elsewhere_gets_no_dar_advice() -> anyhow::Result<()> {
            let body = r#"{"name": "more than thirty-two bytes of JSON here"}"#;

            let (status, _, reply) = post(32, "/network-config", body).await;

            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{reply}");
            let error = serde_json::from_str::<Value>(&reply)?["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_default();
            assert!(error.contains("at most 32 bytes"), "{error}");
            assert!(!error.contains("DAR"), "{error}");
            Ok(())
        }

        #[actix_web::test]
        async fn a_malformed_body_keeps_the_actix_reply() {
            let (status, _, reply) = post(1024, "/dars/distribute", "{not json").await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
            assert!(!reply.contains("several requests"), "{reply}");
        }
    }
}

pub(crate) async fn validate_add_party_receipt(
    db: &SqlitePool,
    peer_id: Option<&str>,
    msg: &Message,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !msg.instance.is_empty() && msg.payload.is_empty(),
        "Invalid receipt query"
    );
    let peer = CantonId::parse(peer_id.ok_or_else(|| anyhow::anyhow!("Missing identity"))?)?;
    let run = db
        .get_workflow_run(&msg.instance)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Unknown run"))?;
    anyhow::ensure!(
        run.kind == WorkflowKind::AddParty && run.role == WorkflowRole::Coordinator,
        "Wrong workflow"
    );
    anyhow::ensure!(run.status != WorkflowProgress::Cancelled, "Cancelled run");
    anyhow::ensure!(run.expected_peers.contains(&peer), "Unexpected peer");
    let receipt = db
        .read_artifact(
            &msg.instance,
            workflow::add_party::COMPLETION_ARTIFACT,
            Some(&peer.to_string()),
        )
        .await?;
    anyhow::ensure!(
        receipt.as_deref() == Some(workflow::add_party::COMPLETION_STATUS),
        "No receipt"
    );
    Ok(())
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn encrypted_receipt_query_binds_authenticated_session(
        db: SqlitePool,
    ) -> anyhow::Result<()> {
        let server_keys = Arc::new(NoiseKeypair::generate());
        let self_id = CantonId::parse(&format!("server::1220{}", "c".repeat(64)))?;
        let peer = format!("peer::1220{}", "a".repeat(64));
        let other = format!("other::1220{}", "b".repeat(64));
        let state = AppState::for_test_on(None, db.clone());
        let (sender, _jobs) = tokio::sync::mpsc::unbounded_channel();
        let triggers = WorkflowTriggers {
            pending_invitations: state.pending_invitations.clone(),
            config: state.config.clone(),
            peer_chunk_cache: Default::default(),
            db: db.clone(),
            party_credentials: state.party_credentials.clone(),
            workflows: state.workflows.clone(),
            peer_job_sender: sender,
        };
        sqlx::query("INSERT INTO workflow_runs (instance_name, kind, role, status, current_step, step_index, step_total, config_json, expected_peers_json, completed_peers_json, created_at, updated_at) VALUES ('receipt', 'AddParty', 'Coordinator', 'completed', 'Complete', 13, 14, '{}', ?, '[]', 0, 0)")
            .bind(serde_json::to_string(&vec![&peer])?).execute(&db).await?;
        db.write_artifact(
            "receipt",
            workflow::add_party::COMPLETION_ARTIFACT,
            Some(&peer),
            workflow::add_party::COMPLETION_STATUS,
        )
        .await?;
        for (identity, expected) in [(&peer, MessageType::Ack), (&other, MessageType::Error)] {
            let keys = NoiseKeypair::generate();
            sqlx::query("INSERT INTO peers (participant_id, name, address, port, public_key) VALUES (?, 'test', '127.0.0.1', 1, ?)").bind(identity).bind(keys.public_key_hex()).execute(&db).await?;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
            let (incoming, addr) = listener.accept().await?;
            let task = tokio::spawn(handle_incoming_connection(
                incoming,
                addr,
                server_keys.clone(),
                db.clone(),
                self_id.clone(),
                triggers.clone(),
                Default::default(),
            ));
            let psk = keys.derive_psk(&server_keys.public_key);
            let request = hyper::Request::new(Body::from(
                Message::new_empty(MessageType::AddPartyReceipt)
                    .with_instance("receipt")
                    .to_bytes(),
            ));
            let response = hyper_noise::client::send_request(
                socket,
                tokio_noise::handshakes::nn_psk2::Initiator {
                    psk: &psk[..],
                    identity: identity.as_bytes(),
                },
                request,
                Some(Duration::from_secs(5)),
            )
            .await?;
            let bytes = hyper::body::to_bytes(response.into_body()).await?;
            assert_eq!(Message::from_bytes(&bytes)?.msg_type, expected);
            task.await?;
        }
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn receipt_requires_persisted_authenticated_evidence(
        db: SqlitePool,
    ) -> anyhow::Result<()> {
        let peer = format!("peer::1220{}", "a".repeat(64));
        let other = format!("other::1220{}", "b".repeat(64));
        sqlx::query("INSERT INTO workflow_runs (instance_name, kind, role, status, current_step, step_index, step_total, config_json, expected_peers_json, completed_peers_json, created_at, updated_at) VALUES ('receipt', 'AddParty', 'Coordinator', 'completed', 'Complete', 13, 14, '{}', ?, '[]', 0, 0)")
            .bind(serde_json::to_string(&vec![&peer])?).execute(&db).await?;
        let msg = Message::new_empty(MessageType::AddPartyReceipt).with_instance("receipt");
        assert!(
            validate_add_party_receipt(&db, Some(&peer), &msg)
                .await
                .is_err()
        );
        for payload in [b"bad".as_slice(), workflow::add_party::COMPLETION_STATUS] {
            db.write_artifact(
                "receipt",
                workflow::add_party::COMPLETION_ARTIFACT,
                Some(&peer),
                payload,
            )
            .await?;
            assert_eq!(
                validate_add_party_receipt(&db, Some(&peer), &msg)
                    .await
                    .is_ok(),
                payload == workflow::add_party::COMPLETION_STATUS
            );
        }
        assert!(
            validate_add_party_receipt(&db, Some(&other), &msg)
                .await
                .is_err()
        );
        assert!(validate_add_party_receipt(&db, None, &msg).await.is_err());
        for instance in ["", "unknown"] {
            assert!(
                validate_add_party_receipt(&db, Some(&peer), &msg.clone().with_instance(instance))
                    .await
                    .is_err()
            );
        }
        for (field, value) in [("kind", "Kick"), ("role", "Peer"), ("status", "cancelled")] {
            sqlx::query(&format!("UPDATE workflow_runs SET {field} = ?"))
                .bind(value)
                .execute(&db)
                .await?;
            assert!(
                validate_add_party_receipt(&db, Some(&peer), &msg)
                    .await
                    .is_err()
            );
            sqlx::query("UPDATE workflow_runs SET kind = 'AddParty', role = 'Coordinator', status = 'completed'").execute(&db).await?;
        }
        db.close().await;
        assert!(
            validate_add_party_receipt(&db, Some(&peer), &msg)
                .await
                .is_err()
        );
        Ok(())
    }
}
