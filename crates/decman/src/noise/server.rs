use std::{
    collections::{HashMap, HashSet},
    marker::PhantomData,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use bytes::Bytes;
use canton_proto_rs::com::digitalasset::canton::protocol::v30::{
    PartyToParticipant, SignedTopologyTransaction,
};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, RwLock};

use common::types::AcsTransferProgress;

use crate::{
    canton_id::CantonId,
    config::{NetworkConfig, NodeConfig, Peer},
    consts::PEER_SILENCE_LIMIT,
    db::schema::SchemaRead,
    noise::{
        CHUNK_SIZE, MAX_PAYLOAD_SIZE, Message, MessageType, NoiseError, NoiseKeypair,
        acs_block_size, parse_public_key, send_noise_message,
    },
    server::{
        DeclineInvitationPayload, InvitationAcceptance, WorkflowKind, WorkflowProgress,
        WorkflowRun,
        peer_status::{LastSeen, bump},
    },
    utils,
    workflow::{
        WorkflowState,
        add_party::{AddPartyConfig, AddPartyStep},
        change_threshold::ChangeThresholdStep,
        contracts::ContractsStep,
        dars::DarsStep,
        kick::{KickConfig, KickStep},
        onboarding::OnboardingStep,
        party_replication::pipe::{PipeBlock, encode_block},
        rotate_key::RotateKeyStep,
        signature_pairs::split_signed_pair,
        signing_keys::requires_signing_key_adoption,
        state::WorkflowStep,
        storage::{WorkflowStorage, artifact_kinds},
        topology,
    },
};

/// How often the source logs ACS export progress, in blocks. The target is
/// disconnected from every synchronizer for the whole transfer, so both sides
/// need to show movement in production logs.
const ACS_PROGRESS_EVERY_BLOCKS: u64 = 64;

#[derive(Debug, thiserror::Error)]
#[error("Invalid signature protobuf")]
struct InvalidSignatureProtobuf;

/// How often a coordinator checks whether its peers can still finish the run.
const PEER_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Whether an outgoing command should carry the workflow's `command_payload`.
///
/// `Disconnect` is a pure control signal marking the end of a workflow and
/// must never inherit the residual payload from an earlier step (e.g. the
/// DAR bundle from `UploadDars`). Shipping it would turn a small control
/// message into a multi-MB chunked transfer and delay the peer's invite
/// listener from resuming, which has caused Contracts-invite races in CI.
const fn command_carries_payload(command: MessageType) -> bool {
    !matches!(command, MessageType::Disconnect)
}

/// Whether a peer's invitation decline targets THIS coordinator run. The
/// workflow kind must match, and when the decline echoes the run identity
/// (carried on invites since `workflow_instance` was added) it must match
/// the active run's instance name; declines from older peers without the
/// field pass on the kind check alone.
fn decline_matches_run(
    payload: &DeclineInvitationPayload,
    run_kind: WorkflowKind,
    run_instance: &str,
) -> bool {
    if payload.kind != run_kind {
        return false;
    }
    match &payload.workflow_instance {
        Some(instance) => instance == run_instance,
        None => true,
    }
}

/// Coordinator server that accepts connections from peers
pub struct NoiseServer<S: WorkflowStep + 'static> {
    db: SqlitePool,
    /// Serializes the conflict check, write, and completion for concurrent retries.
    recorded_upload: Mutex<()>,
    node_config: Arc<NodeConfig>,
    keypair: Arc<NoiseKeypair>,
    /// Full peer records (address + port + public_key) kept around so the
    /// server can fan out broadcast notifications (e.g. CancelInvite after
    /// a DeclineInvitation) without going through the DB on the hot path.
    peers: Vec<Peer>,
    workflow_state: Arc<WorkflowState<S>>,
    last_seen: LastSeen,
    /// Peers that reported giving up on this run, with why.
    departed: RwLock<HashMap<CantonId, String>>,
    /// When this process began serving the run. A peer not heard from since
    /// counts as silent from here, so a restart does not count it out at once.
    serving_since: Instant,
    _p: PhantomData<S>,
}

/// A coordinator's in-flight workflow server, type-erased over the step type so
/// the single always-on Noise listener can route workflow-command messages to
/// it via `AppState.active_workflow`. An enum rather than a `dyn` trait object
/// because the codebase uses native `async fn in trait`, which is not
/// object-safe, and we avoid pulling in `async-trait`.
#[derive(Clone)]
pub enum ActiveWorkflow {
    Onboarding(Arc<NoiseServer<OnboardingStep>>),
    Kick(Arc<NoiseServer<KickStep>>),
    Contracts(Arc<NoiseServer<ContractsStep>>),
    Dars(Arc<NoiseServer<DarsStep>>),
    AddParty(Arc<NoiseServer<AddPartyStep>>),
    ChangeThreshold(Arc<NoiseServer<ChangeThresholdStep>>),
    RotateKey(Arc<NoiseServer<RotateKeyStep>>),
}

impl ActiveWorkflow {
    /// Route a workflow-command message to the underlying typed server.
    pub async fn handle_command(
        &self,
        peer_id: CantonId,
        message: Message,
    ) -> Result<Message, NoiseError> {
        match self {
            Self::Onboarding(s) => s.handle_command(peer_id, message).await,
            Self::Kick(s) => s.handle_command(peer_id, message).await,
            Self::Contracts(s) => s.handle_command(peer_id, message).await,
            Self::Dars(s) => s.handle_command(peer_id, message).await,
            Self::AddParty(s) => s.handle_command(peer_id, message).await,
            Self::ChangeThreshold(s) => s.handle_command(peer_id, message).await,
            Self::RotateKey(s) => s.handle_command(peer_id, message).await,
        }
    }

    /// Resolve once this run can no longer finish, with the reason. See
    /// [`NoiseServer::wait_until_stranded`].
    pub async fn wait_until_stranded(&self) -> String {
        match self {
            Self::Onboarding(s) => s.wait_until_stranded().await,
            Self::Kick(s) => s.wait_until_stranded().await,
            Self::Contracts(s) => s.wait_until_stranded().await,
            Self::Dars(s) => s.wait_until_stranded().await,
            Self::AddParty(s) => s.wait_until_stranded().await,
            Self::ChangeThreshold(s) => s.wait_until_stranded().await,
            Self::RotateKey(s) => s.wait_until_stranded().await,
        }
    }

    /// The peers that have joined this run. `WaitingForPeers` gates on this
    /// set rather than on `completed_peers`, so it is the join progress the
    /// runs API reports while a run waits for its invitees.
    pub async fn connected_peers(&self) -> HashSet<CantonId> {
        match self {
            Self::Onboarding(s) => s.workflow_state.connected_peers().await,
            Self::Kick(s) => s.workflow_state.connected_peers().await,
            Self::Contracts(s) => s.workflow_state.connected_peers().await,
            Self::Dars(s) => s.workflow_state.connected_peers().await,
            Self::AddParty(s) => s.workflow_state.connected_peers().await,
            Self::ChangeThreshold(s) => s.workflow_state.connected_peers().await,
            Self::RotateKey(s) => s.workflow_state.connected_peers().await,
        }
    }

    /// Live ACS export progress for this run, when a transfer is open.
    ///
    /// Only AddParty replicates a party, so every other kind answers `None`
    /// without touching its state.
    pub async fn acs_export_progress(&self) -> Option<AcsTransferProgress> {
        match self {
            Self::AddParty(s) => s.workflow_state.acs_export_progress().await,
            _ => None,
        }
    }
}

/// Peer quorum: `m - 1` (the coordinator signs itself), clamped to
/// `[1, expected_peers]` so a peer event can always trip it (`0` if no peers).
fn peers_for_party_threshold(m: usize, expected_peers: usize) -> usize {
    if expected_peers == 0 {
        return 0;
    }
    m.saturating_sub(1).clamp(1, expected_peers)
}

/// Peer quorum for a run (`WorkflowState::peer_threshold`). `None` = require
/// every expected peer — also the fallback when the threshold can't be resolved.
async fn resolve_peer_threshold(
    kind: WorkflowKind,
    config: &NodeConfig,
    run: Option<&WorkflowRun>,
    db: &SqlitePool,
    expected_peers: usize,
) -> Option<usize> {
    if expected_peers == 0 {
        return None;
    }
    match kind {
        // These define/extend the owner set or need every member — require all.
        WorkflowKind::Onboarding
        | WorkflowKind::Dars
        | WorkflowKind::AddParty
        | WorkflowKind::ChangeThreshold
        | WorkflowKind::RotateKey => None,
        // Existing M-of-N party: a quorum is enough.
        WorkflowKind::Kick | WorkflowKind::Contracts => {
            let run = run?;
            let party_id = run.dec_party_id.as_ref()?;
            if kind == WorkflowKind::Kick {
                let mapping = kick_party_mapping(config, party_id).await;
                return kick_peer_threshold_from_mapping(db, run, expected_peers, mapping.as_ref())
                    .await;
            }
            let m = lookup_party_threshold(db, party_id).await?;
            Some(peers_for_party_threshold(m, expected_peers))
        }
    }
}

/// A kick signs the DNS under the current threshold, then signs the P2P
/// update under the new one. Missing or invalid saved config requires all
/// peers rather than allowing the signature gate to advance too soon.
async fn lookup_kick_peer_threshold(
    db: &SqlitePool,
    run: &WorkflowRun,
    expected_peers: usize,
) -> Option<usize> {
    let party_id = run.dec_party_id.as_ref()?;
    let current = lookup_party_threshold(db, party_id).await?;
    let config: KickConfig = serde_json::from_str(&run.config_json).ok()?;
    let proposed = usize::try_from(config.new_threshold)
        .ok()
        .filter(|t| *t > 0)?;
    Some(peers_for_party_threshold(
        current.max(proposed),
        expected_peers,
    ))
}

/// Fully and partially legacy parties need each added key to sign. Requiring
/// every invitee prevents an ordinary namespace quorum from skipping one.
async fn kick_peer_threshold_from_mapping(
    db: &SqlitePool,
    run: &WorkflowRun,
    expected_peers: usize,
    mapping: Option<&PartyToParticipant>,
) -> Option<usize> {
    let mapping = mapping?;
    if requires_signing_key_adoption(mapping) {
        tracing::info!(
            "This kick must move legacy signing keys inline; every invited peer must sign"
        );
        return None;
    }
    lookup_kick_peer_threshold(db, run, expected_peers).await
}

/// Read the P2P mapping for the kick's signature gate. An unavailable mapping
/// requires every invitee rather than risking an unsigned key adoption.
async fn kick_party_mapping(
    config: &NodeConfig,
    party_id: &CantonId,
) -> Option<PartyToParticipant> {
    let synchronizer_id = match utils::get_synchronizer_id(config).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!("Cannot resolve the synchronizer id to classify {party_id}: {e:#}");
            return None;
        }
    };
    match topology::fetch_p2p_mapping(config, &synchronizer_id, party_id).await {
        Ok(mapping) => Some(mapping),
        Err(e) => {
            tracing::warn!("Cannot read the P2P mapping for {party_id}: {e:#}");
            None
        }
    }
}

/// Party signing threshold `M` from the `dec_parties` cache, or `None` (caller
/// requires all) when it's absent or invalid (`< 1`).
pub(crate) async fn lookup_party_threshold(db: &SqlitePool, party_id: &CantonId) -> Option<usize> {
    let party_id_str = party_id.to_string();
    let parties = match SchemaRead::get_dec_parties_by_prefix(db, &party_id.prefix).await {
        Ok(parties) => parties,
        Err(e) => {
            tracing::warn!(
                "Could not read dec party threshold for {party_id_str}: {e}; requiring all peers"
            );
            return None;
        }
    };
    let threshold = parties
        .into_iter()
        .find(|p| p.party_id == party_id_str)
        .map(|p| p.threshold)?;
    match usize::try_from(threshold) {
        Ok(m) if m >= 1 => Some(m),
        _ => {
            tracing::warn!(
                "Dec party {party_id_str} has invalid threshold {threshold}; requiring all peers"
            );
            None
        }
    }
}

impl<S: WorkflowStep + 'static> NoiseServer<S> {
    /// Create a new Noise server
    ///
    /// # Arguments
    /// * `node_config` - Node configuration
    /// * `network_config` - Network configuration
    /// * `db` - SQLite pool used to persist `WorkflowState` updates against the
    ///   matching `workflow_runs` row.
    /// * `instance_name` - Identifier for the persisted run (matches the row's
    ///   primary key).
    /// * `initial_step` - Initial workflow step
    /// * `exclude_participants` - Optional list of participant IDs to exclude from peers (e.g., participants being kicked)
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        node_config: NodeConfig,
        network_config: NetworkConfig,
        db: SqlitePool,
        instance_name: String,
        initial_step: S,
        exclude_participants: Option<Vec<String>>,
        last_seen: LastSeen,
    ) -> Result<Self, NoiseError> {
        let keypair = NoiseKeypair::from_file(&node_config.key_file_path()).await?;

        let excluded: HashSet<String> = exclude_participants
            .unwrap_or_default()
            .into_iter()
            .collect();

        if !excluded.is_empty() {
            tracing::info!(
                "Excluding {count} participant(s) from peers: {participants}",
                count = excluded.len(),
                participants = excluded.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }

        // Look up the persisted run up-front. Its `expected_peers` is the
        // authoritative invitee set the start handler selected for *this* run,
        // which can be a strict subset of the configured mesh — onboarding and
        // dars both invite a chosen subset of the peers this node knows about.
        // Deriving the wait set from the full configured mesh instead made the
        // coordinator wait in `WaitingForPeers` for peers it was never going to
        // invite and that can never connect, so any party smaller than the full
        // mesh (e.g. 1 coordinator + 1 peer) hung forever.
        // Prefer the persisted invitees; the coordinator always
        // inserts its row before constructing this server, so the
        // configured-mesh fallback only covers the (unexpected) no-row case.
        let persisted = match SchemaRead::get_workflow_run(&db, &instance_name).await {
            Ok(run) => run,
            Err(e) => {
                tracing::warn!(
                    "Failed to look up persisted workflow_runs row for {instance_name}: {e}; \
                     falling back to configured peers"
                );
                None
            }
        };

        let restored_payload = match persisted.as_ref() {
            Some(run) if run.status == WorkflowProgress::InProgress => {
                Self::signature_command_payload(&db, run).await?
            }
            _ => None,
        };

        let expected_peers: Vec<CantonId> = match persisted.as_ref() {
            Some(run) => run.expected_peers.clone(),
            None => network_config
                .peers
                .iter()
                .filter(|p| {
                    p.participant_id != *node_config.participant_id()
                        && !excluded.contains(&p.participant_id.to_string())
                })
                .map(|p| p.participant_id.clone())
                .collect(),
        };

        tracing::info!(
            "Expected {count} peer(s): {peers}",
            count = expected_peers.len(),
            peers = expected_peers
                .iter()
                .map(CantonId::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );

        // Scope the fan-out peer records to this run's participant set so
        // best-effort broadcasts (e.g. CancelInvite on decline) only reach the
        // peers actually invited to this run, never unrelated configured peers.
        let expected_set: HashSet<CantonId> = expected_peers.iter().cloned().collect();
        let peers = network_config
            .peers
            .iter()
            .filter(|p| expected_set.contains(&p.participant_id))
            .cloned()
            .collect();

        let peer_threshold = resolve_peer_threshold(
            S::kind(),
            &node_config,
            persisted.as_ref(),
            &db,
            expected_peers.len(),
        )
        .await;

        // Resume-aware construction: if an InProgress workflow_runs row already
        // exists for `instance_name` (we restarted mid-flight), re-hydrate the
        // state machine from its persisted `current_step` + already-completed
        // peers instead of starting fresh from `initial_step`. The
        // coordinator workflow loop is naturally driven by `current_step`, so
        // seeding it from the row picks the run back up at the right place.
        let storage = db.clone();
        let workflow_state = match persisted {
            Some(run) if run.status == WorkflowProgress::InProgress => {
                match S::try_from_step_name(&run.current_step) {
                    Some(step) => {
                        tracing::info!(
                            "Resuming workflow {instance_name} at step {step:?} \
                             ({} of {} peers completed)",
                            run.completed_peers.len(),
                            expected_peers.len()
                        );
                        WorkflowState::from_persisted(
                            db,
                            instance_name,
                            step,
                            expected_peers,
                            run.completed_peers,
                            peer_threshold,
                        )
                    }
                    None => {
                        tracing::warn!(
                            "Persisted current_step {:?} for {instance_name} is not a valid \
                             {kind} step; starting fresh from {initial_step:?}",
                            run.current_step,
                            kind = std::any::type_name::<S>()
                        );
                        WorkflowState::new(
                            db,
                            instance_name,
                            initial_step,
                            expected_peers,
                            peer_threshold,
                        )
                    }
                }
            }
            _ => WorkflowState::new(
                db,
                instance_name,
                initial_step,
                expected_peers,
                peer_threshold,
            ),
        };

        if let Some(payload) = restored_payload {
            workflow_state.set_command_payload(payload).await;
        }

        Ok(Self {
            db: storage,
            recorded_upload: Mutex::new(()),
            node_config: Arc::new(node_config),
            keypair: Arc::new(keypair),
            peers,
            workflow_state,
            last_seen,
            departed: RwLock::new(HashMap::new()),
            serving_since: Instant::now(),
            _p: PhantomData,
        })
    }

    /// Rebuild signature commands before the server can become active.
    /// The persisted proposals must remain byte-identical across a restart.
    async fn signature_command_payload(
        db: &SqlitePool,
        run: &WorkflowRun,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let command = S::try_from_step_name(&run.current_step).and_then(|step| step.to_command());
        let kinds: &[&str] = match command {
            Some(MessageType::SignKick) => &[
                artifact_kinds::KICK_DNS_PROPOSAL,
                artifact_kinds::KICK_P2P_PROPOSAL,
            ],
            Some(MessageType::SignChangeThreshold) => &[
                artifact_kinds::CHANGE_THRESHOLD_DNS_PROPOSAL,
                artifact_kinds::CHANGE_THRESHOLD_P2P_PROPOSAL,
            ],
            Some(MessageType::SignAddParty) => &[
                artifact_kinds::ADD_PARTY_DNS_PROPOSAL,
                artifact_kinds::ADD_PARTY_P2P_PROPOSAL,
            ],
            Some(MessageType::SignClearOnboarding) => &[artifact_kinds::ADD_PARTY_CLEAR_PROPOSAL],
            _ => return Ok(None),
        };
        let mut items = vec![run.config_json.as_bytes().to_vec()];
        for kind in kinds {
            let proposal = db
                .read_artifact(&run.instance_name, kind, None)
                .await?
                .with_context(|| {
                    format!(
                        "Cannot resume {} at {}: {kind} artifact missing",
                        run.instance_name, run.current_step
                    )
                })?;
            items.push(proposal);
        }
        let slices: Vec<&[u8]> = items.iter().map(Vec::as_slice).collect();
        Ok(Some(utils::encode_length_prefixed(&slices)))
    }

    pub fn get_workflow_state(&self) -> Arc<WorkflowState<S>> {
        self.workflow_state.clone()
    }

    /// Resolve once this run can no longer finish, with the reason: the
    /// current step waits on peers that gave up or went silent, and the rest
    /// cannot reach its quorum.
    ///
    /// A step that waits on peers advances only when they report, so without
    /// this a peer that dies mid-step parks the run forever (#442).
    pub async fn wait_until_stranded(&self) -> String {
        let mut check = tokio::time::interval(PEER_CHECK_INTERVAL);
        loop {
            check.tick().await;
            if let Some(reason) = self.stranded_reason(Instant::now()).await {
                return reason;
            }
        }
    }

    /// Why this run can no longer finish as of `now`, or `None` while it can.
    pub(crate) async fn stranded_reason(&self, now: Instant) -> Option<String> {
        let unavailable = self.unavailable_peers(now).await;
        if unavailable.is_empty() {
            return None;
        }
        let (step, missing) = self.workflow_state.stranded_by(&unavailable).await?;
        let peers = missing
            .iter()
            .map(|(peer, why)| format!("peer {peer} {why}"))
            .collect::<Vec<_>>()
            .join("; ");
        Some(format!("{step} cannot complete: {peers}"))
    }

    /// The peers this run can no longer count on, with why: those that reported
    /// giving up, and those not heard from for [`PEER_SILENCE_LIMIT`] as of
    /// `now`. `last_seen` counts heartbeats as well as workflow traffic, so a
    /// peer busy in a long step stays available.
    async fn unavailable_peers(&self, now: Instant) -> HashMap<CantonId, String> {
        let mut unavailable = self.departed.read().await.clone();
        let last_seen = self.last_seen.read().await;
        for peer in self.workflow_state.expected_peers() {
            if unavailable.contains_key(peer) {
                continue;
            }
            let heard = last_seen
                .get(&peer.to_string())
                .map_or(self.serving_since, |seen| (*seen).max(self.serving_since));
            let silent = now.saturating_duration_since(heard);
            if silent >= PEER_SILENCE_LIMIT {
                unavailable.insert(
                    peer.clone(),
                    format!("has been unreachable for {}s", silent.as_secs()),
                );
            }
        }
        unavailable
    }

    /// Handle a workflow-command message routed from the always-on listener.
    /// These are exactly the workflow arms of the former `handle_request`,
    /// relocated unchanged.
    pub async fn handle_command(
        &self,
        peer_id: CantonId,
        message: Message,
    ) -> Result<Message, NoiseError> {
        // Track liveness of the peer we exchange workflow commands with.
        {
            let now = Instant::now();
            let mut map = self.last_seen.write().await;
            bump(&mut map, peer_id.to_string(), now);
        }

        match message.msg_type {
            MessageType::GetNextCommand => self.handle_get_next_command(peer_id).await,
            MessageType::GetChunk => self.handle_get_chunk(message.payload).await,
            MessageType::GetNextAcsBlock => {
                self.handle_get_next_acs_block(peer_id, message.payload)
                    .await
            }
            MessageType::KeysUpload => {
                self.handle_peer_data(peer_id, message.payload, "keys upload")
                    .await
            }
            MessageType::DnsSignature => {
                self.handle_peer_data(peer_id, message.payload, "DNS signature")
                    .await
            }
            MessageType::P2pSignatures => {
                self.handle_peer_data(peer_id, message.payload, "P2P signatures")
                    .await
            }
            MessageType::SubmissionSignatures => {
                self.handle_peer_data(peer_id, message.payload, "submission signatures")
                    .await
            }
            MessageType::KickSignatures => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::SignKick,
                    artifact_kinds::KICK_SIGNATURE_UPLOAD,
                )
                .await
            }
            MessageType::AddPartyKeysUpload => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::GenerateAddPartyKeys,
                    artifact_kinds::ADD_PARTY_KEYS_UPLOAD,
                )
                .await
            }
            MessageType::AddPartySignatures => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::SignAddParty,
                    artifact_kinds::ADD_PARTY_SIGNATURE_UPLOAD,
                )
                .await
            }
            MessageType::AddPartyClearSignatures => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::SignClearOnboarding,
                    artifact_kinds::SIGNED_ADD_PARTY_CLEAR,
                )
                .await
            }
            MessageType::AddPartyClearProposal => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::ClearOnboardingFlag,
                    artifact_kinds::ADD_PARTY_CLEAR_PROPOSAL_UPLOAD,
                )
                .await
            }
            MessageType::ChangeThresholdSignatures => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::SignChangeThreshold,
                    artifact_kinds::CHANGE_THRESHOLD_SIGNATURE_UPLOAD,
                )
                .await
            }
            MessageType::RotateKeySignatures => {
                self.handle_recorded_upload(
                    peer_id,
                    &message.payload,
                    MessageType::SignRotateKey,
                    artifact_kinds::SIGNED_ROTATE_KEY_P2P,
                )
                .await
            }
            MessageType::StatusUpdate => self.handle_status_update(peer_id, message.payload).await,
            MessageType::DeclineInvitation => Ok(self
                .handle_decline_invitation(peer_id, message.payload)
                .await),
            other => {
                tracing::warn!("Unsupported routed workflow message: {other:?}");
                Ok(Message::new(
                    MessageType::Error,
                    b"Unsupported message type".to_vec(),
                ))
            }
        }
    }

    /// Handle peer requesting next command
    async fn handle_get_next_command(&self, peer_id: CantonId) -> Result<Message, NoiseError> {
        // Mark peer as connected on first command poll
        self.workflow_state.peer_connected(peer_id.clone()).await;

        // Check if peer has already completed current step
        let has_completed = self.workflow_state.has_peer_completed(&peer_id).await;
        if has_completed {
            // Peer has completed current step, tell them to wait
            tracing::debug!("Sending Wait to {peer_id} (already completed current step)");
            return Ok(Message::new_empty(MessageType::Wait));
        }

        // Get current command from workflow state
        if let Some(command) = self.workflow_state.current_command().await {
            // A resumed coordinator re-opens its ACS export inside the SyncAcs
            // step, and Canton can take minutes to answer. The new member
            // pulls block 1 as soon as it has the command and gives up if no
            // export is open, so it waits until the export is there.
            if command == MessageType::ImportAcs && !self.workflow_state.has_acs_export().await {
                tracing::debug!("Sending Wait to {peer_id} (ACS export not open yet)");
                return Ok(Message::new_empty(MessageType::Wait));
            }
            tracing::info!("Sending command {command:?} to {peer_id}");
            // Include payload only for commands that carry data (e.g. UploadDars,
            // SignDns). See `command_carries_payload` for why Disconnect is excluded.
            let payload = if command_carries_payload(command) {
                self.workflow_state.get_command_payload().await
            } else {
                Bytes::new()
            };
            if payload.is_empty() {
                Ok(Message::new_empty(command))
            } else if payload.len() <= MAX_PAYLOAD_SIZE {
                // Small payload - send directly
                Ok(Message::new(command, payload.to_vec()))
            } else {
                // Larger than one frame: announce the size and the chunk count
                // instead. A peer that pulls each DAR fetches none of the chunks.
                // A size that does not fit the metadata is far above any limit.
                let total_size = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                let chunk_count =
                    u32::try_from(payload.len().div_ceil(CHUNK_SIZE)).unwrap_or(u32::MAX);
                tracing::info!(
                    "Announcing the {command:?} payload to {peer_id} as {chunk_count} chunks ({total_size} bytes) instead of sending it inline"
                );

                // Build ChunkedCommand payload: [command_type (2 bytes)] [total_size (4 bytes)] [chunk_count (4 bytes)]
                let mut meta = Vec::with_capacity(10);
                meta.extend_from_slice(&command.to_u16().to_be_bytes());
                meta.extend_from_slice(&total_size.to_be_bytes());
                meta.extend_from_slice(&chunk_count.to_be_bytes());

                Ok(Message::new(MessageType::ChunkedCommand, meta))
            }
        } else {
            // No command for peers right now (coordinator-only step)
            tracing::debug!("Sending Wait to {peer_id} (coordinator-only step)");
            Ok(Message::new_empty(MessageType::Wait))
        }
    }

    /// Handle chunk request from peer
    async fn handle_get_chunk(&self, request_payload: Vec<u8>) -> Result<Message, NoiseError> {
        if request_payload.len() < 4 {
            return Err(NoiseError::InvalidMessage);
        }

        let chunk_index = u32::from_be_bytes([
            request_payload[0],
            request_payload[1],
            request_payload[2],
            request_payload[3],
        ]) as usize;

        let payload = self.workflow_state.get_command_payload().await;
        let start = chunk_index * CHUNK_SIZE;

        if start >= payload.len() {
            return Err(NoiseError::InvalidMessage);
        }

        let end = std::cmp::min(start + CHUNK_SIZE, payload.len());
        let chunk_data = &payload[start..end];

        tracing::debug!(
            "Sending chunk {chunk_index} ({start}..{end}, {} bytes)",
            chunk_data.len()
        );

        // Build Chunk response: [chunk_index (4 bytes)] [chunk_data (variable)]
        let mut response = Vec::with_capacity(4 + chunk_data.len());
        response.extend_from_slice(&(chunk_index as u32).to_be_bytes());
        response.extend_from_slice(chunk_data);

        Ok(Message::new(MessageType::Chunk, response))
    }

    /// Serve the next block of this run's open ACS export.
    ///
    /// Nothing is stored on either side: the block is read from the live Canton
    /// export stream on demand, so the source's memory is one block regardless
    /// of how large the party is.
    async fn handle_get_next_acs_block(
        &self,
        peer_id: CantonId,
        request_payload: Vec<u8>,
    ) -> Result<Message, NoiseError> {
        if request_payload.len() < 8 {
            return Err(NoiseError::InvalidMessage);
        }
        let mut seq_bytes = [0u8; 8];
        seq_bytes.copy_from_slice(&request_payload[..8]);
        let seq = u64::from_be_bytes(seq_bytes);

        let block = self
            .workflow_state
            .next_acs_block(&peer_id, seq, acs_block_size())
            .await?;

        if let PipeBlock::Data { .. } = &block
            && seq.is_multiple_of(ACS_PROGRESS_EVERY_BLOCKS)
        {
            tracing::info!(
                "ACS export progress: block {seq}, {mib} MiB served",
                mib = self.workflow_state.acs_export_served().await / (1024 * 1024)
            );
        }
        if let PipeBlock::End { trailer, .. } = &block {
            tracing::info!(
                "ACS export exhausted at block {seq}: {total} bytes, sha256 {digest}",
                total = trailer.total_len,
                digest = trailer.sha256
            );
        }

        let (is_end, payload) = encode_block(&block);
        let msg_type = if is_end {
            MessageType::AcsBlockEnd
        } else {
            MessageType::AcsBlock
        };
        Ok(Message::new(msg_type, payload))
    }

    /// Handle peer data upload (keys, signatures, etc.)
    async fn handle_peer_data(
        &self,
        peer_id: CantonId,
        payload: Vec<u8>,
        data_type: &str,
    ) -> Result<Message, NoiseError> {
        tracing::info!("Handling {data_type} from {peer_id}");

        self.workflow_state
            .store_peer_data(peer_id.clone(), payload)
            .await;

        self.workflow_state.peer_completed(peer_id).await;

        Ok(Message::new_empty(MessageType::Ack))
    }

    /// Persist each upload before completion, because completed peers do not
    /// upload again after a coordinator restart.
    async fn handle_recorded_upload(
        &self,
        peer_id: CantonId,
        payload: &[u8],
        command: MessageType,
        artifact_kind: &str,
    ) -> Result<Message, NoiseError> {
        if self.workflow_state.current_command().await != Some(command) {
            tracing::warn!(
                "Ignoring {artifact_kind} from {peer_id}: the run no longer sends {command:?}"
            );
            return Ok(Message::new_empty(MessageType::Ack));
        }
        if !self.workflow_state.expected_peers().contains(&peer_id) {
            tracing::warn!("Ignoring {artifact_kind} from unexpected peer {peer_id}");
            return Ok(Message::new(
                MessageType::Error,
                b"The peer is not expected in this workflow".to_vec(),
            ));
        }
        let _upload_guard = self.recorded_upload.lock().await;
        let new_member_upload = matches!(
            command,
            MessageType::GenerateAddPartyKeys | MessageType::ClearOnboardingFlag
        );
        let validation: anyhow::Result<()> = async {
            if new_member_upload {
                anyhow::ensure!(
                    S::kind() == WorkflowKind::AddParty,
                    "Wrong workflow for add-party upload"
                );
                let run = self
                    .db
                    .get_workflow_run(self.workflow_state.instance_name())
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let config: AddPartyConfig = serde_json::from_str(&run.config_json)?;
                anyhow::ensure!(
                    peer_id == config.new_participant_id,
                    "Only the new member may upload"
                );
                if command == MessageType::GenerateAddPartyKeys {
                    utils::decode_length_prefixed(payload, 2)?;
                } else if !payload.is_empty() {
                    let _: SignedTopologyTransaction =
                        validate_uploaded_signature(payload).context(InvalidSignatureProtobuf)?;
                }
                if let Some(saved) = self
                    .db
                    .read_artifact(
                        self.workflow_state.instance_name(),
                        artifact_kind,
                        Some(&peer_id.to_string()),
                    )
                    .await?
                {
                    anyhow::ensure!(saved == payload, "Upload conflicts with saved payload");
                }
            } else if matches!(
                command,
                MessageType::SignKick
                    | MessageType::SignAddParty
                    | MessageType::SignChangeThreshold
            ) {
                let pair = if command == MessageType::SignAddParty {
                    crate::workflow::add_party::owner_proof::signature_pair(payload)?
                } else {
                    payload.to_vec()
                };
                let (dns, p2p) = split_signed_pair(&pair)?;
                let _: SignedTopologyTransaction =
                    validate_uploaded_signature(&dns).context(InvalidSignatureProtobuf)?;
                let _: SignedTopologyTransaction =
                    validate_uploaded_signature(&p2p).context(InvalidSignatureProtobuf)?;
            } else if matches!(
                command,
                MessageType::SignClearOnboarding | MessageType::SignRotateKey
            ) {
                let _: SignedTopologyTransaction =
                    validate_uploaded_signature(payload).context(InvalidSignatureProtobuf)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = validation {
            if error.downcast_ref::<sqlx::Error>().is_some() {
                tracing::error!(%error, "Failed to read {artifact_kind} storage for {peer_id}");
                return Ok(Message::new(
                    MessageType::Error,
                    b"The coordinator could not store the upload".to_vec(),
                ));
            }
            tracing::warn!(error = %format_args!("{error:#}"), "Invalid {artifact_kind} from {peer_id}");
            let response = if error.downcast_ref::<InvalidSignatureProtobuf>().is_some() {
                b"Invalid upload".to_vec()
            } else {
                format!("Invalid upload: {error}").into_bytes()
            };
            return Ok(Message::new(MessageType::Error, response));
        }
        if let Err(e) = self
            .workflow_state
            .write_peer_artifact(artifact_kind, &peer_id, payload)
            .await
        {
            tracing::error!("Failed to store {artifact_kind} from {peer_id}: {e:#}");
            return Ok(Message::new(
                MessageType::Error,
                b"The coordinator could not store the upload".to_vec(),
            ));
        }
        self.workflow_state
            .peer_completed_if(peer_id, |step| step.to_command() == Some(command))
            .await;
        Ok(Message::new_empty(MessageType::Ack))
    }

    /// Handle status update from peer
    async fn handle_status_update(
        &self,
        peer_id: CantonId,
        payload: Vec<u8>,
    ) -> Result<Message, NoiseError> {
        let status = String::from_utf8_lossy(&payload);
        tracing::info!("Handling status update from {peer_id}: {status}");

        if S::kind() == WorkflowKind::AddParty
            && payload == crate::workflow::add_party::COMPLETION_STATUS
            && self.workflow_state.current_step().await.to_command()
                == Some(MessageType::Disconnect)
            && self.workflow_state.expected_peers().contains(&peer_id)
            && let Err(error) = self
                .workflow_state
                .write_peer_artifact(
                    crate::workflow::add_party::COMPLETION_ARTIFACT,
                    &peer_id,
                    &payload,
                )
                .await
        {
            tracing::error!("Failed to store completion acknowledgement from {peer_id}: {error:#}");
            return Ok(Message::new(
                MessageType::Error,
                b"Could not store completion acknowledgement".to_vec(),
            ));
        }

        if !self
            .workflow_state
            .peer_completed_if(peer_id.clone(), |step| step.accepts_status(&payload))
            .await
        {
            tracing::warn!("Status update from {peer_id} completes no step: {status}");
        }

        Ok(Message::new_empty(MessageType::Ack))
    }

    /// Handle a peer-initiated decline of an outstanding invitation. Fails
    /// this coordinator run with a descriptive error so the UI doesn't have
    /// to wait for the timeout path, then broadcasts a `CancelInvite` to the
    /// remaining peers so their pending invites / in-flight peer runs roll
    /// back instead of hanging. Always replies with `Ack` — the declining
    /// peer treats the send as fire-and-forget.
    ///
    /// An `abandoned` decline comes from a peer that accepted and later gave
    /// up. It only counts that peer out; [`Self::wait_until_stranded`] fails
    /// the run if the rest cannot finish it. The other peers keep their runs,
    /// so a coordinator retry can still re-drive them.
    ///
    /// The decline is validated before failing the run: the always-on
    /// listener routes EVERY `DeclineInvitation` to whatever workflow is
    /// currently active, so a peer denying a STALE invitation card (left
    /// over from an earlier run that failed without a `CancelInvite`) must
    /// not kill an unrelated run that happens to be active now.
    async fn handle_decline_invitation(&self, peer_id: CantonId, payload: Vec<u8>) -> Message {
        let payload = serde_json::from_slice::<DeclineInvitationPayload>(&payload).ok();

        // Only peers this run actually invited may fail it.
        if !self.peers.iter().any(|p| p.participant_id == peer_id) {
            tracing::warn!(
                "Ignoring invitation decline from {peer_id}: not a participant of run {}",
                self.workflow_state.instance_name()
            );
            return Message::new_empty(MessageType::Ack);
        }

        let Some(payload) = payload else {
            tracing::warn!("Ignoring invitation decline from {peer_id}: unparseable payload");
            return Message::new_empty(MessageType::Ack);
        };

        if !decline_matches_run(&payload, S::kind(), self.workflow_state.instance_name()) {
            tracing::warn!(
                "Ignoring invitation decline from {peer_id} for {kind:?} run {instance:?}: \
                 active run is {active_kind:?} {active_instance}",
                kind = payload.kind,
                instance = payload.workflow_instance,
                active_kind = S::kind(),
                active_instance = self.workflow_state.instance_name()
            );
            return Message::new_empty(MessageType::Ack);
        }

        if payload.abandoned {
            let reason = payload.reason.as_deref().unwrap_or("no reason given");
            tracing::warn!(
                "Peer {peer_id} gave up on run {}: {reason}",
                self.workflow_state.instance_name()
            );
            self.departed
                .write()
                .await
                .insert(peer_id, format!("gave up: {reason}"));
            return Message::new_empty(MessageType::Ack);
        }

        let msg = match &payload.reason {
            Some(r) => format!("Peer {peer_id} declined the invitation: {r}"),
            None => format!("Peer {peer_id} declined the invitation"),
        };
        tracing::warn!("{msg}");
        if S::kind() == WorkflowKind::Dars {
            self.workflow_state
                .record_acceptance(&peer_id, InvitationAcceptance::Declined)
                .await;
        }
        self.workflow_state.mark_failed(msg).await;

        self.broadcast_cancel_to_others(&peer_id).await;

        Message::new_empty(MessageType::Ack)
    }

    /// Best-effort fan-out of `CancelInvite` to every peer we expected to
    /// participate in this run *except* the one whose decline triggered the
    /// teardown. Their listener treats `CancelInvite` as "drop the invite
    /// and mark any in-progress peer run as Cancelled" (see
    /// `Triggers::cancel_peer_runs_from`), which is the same outcome we want
    /// here. Failures are logged and ignored.
    async fn broadcast_cancel_to_others(&self, declining_peer: &CantonId) {
        let identity = self.node_config.participant_id().to_string();
        let identity_bytes = identity.as_bytes();
        // Stamp this run's instance so peers cancel only THIS run's
        // invite/peer-run — a sibling concurrent run from the same
        // coordinator must survive the teardown.
        let message = Message::new_empty(MessageType::CancelInvite)
            .with_instance(self.workflow_state.instance_name());

        for peer in &self.peers {
            if &peer.participant_id == declining_peer {
                continue;
            }
            if peer.public_key.is_empty() {
                continue;
            }
            let Ok(peer_pub_key) = parse_public_key(&peer.public_key) else {
                continue;
            };
            let psk = self.keypair.derive_psk(&peer_pub_key);
            if let Err(e) =
                send_noise_message(&peer.address, peer.port, &psk, identity_bytes, &message).await
            {
                tracing::warn!(
                    "Best-effort CancelInvite to {} after decline failed: {e}",
                    peer.participant_id
                );
            }
        }
    }
}

fn validate_uploaded_signature(payload: &[u8]) -> anyhow::Result<SignedTopologyTransaction> {
    let mut remaining = payload;
    let signed =
        <SignedTopologyTransaction as prost::Message>::decode_length_delimited(&mut remaining)?;
    anyhow::ensure!(
        remaining.is_empty(),
        "Trailing data after signed transaction"
    );
    anyhow::ensure!(
        !signed.transaction.is_empty(),
        "Signed transaction has no transaction"
    );
    Ok(signed)
}

#[cfg(test)]
mod recorded_upload_tests;

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::{
        crypto::v30::{SigningKeyUsage, SigningKeysWithThreshold, SigningPublicKey},
        protocol::v30::{enums::ParticipantPermission, party_to_participant::HostingParticipant},
    };

    use super::*;
    use crate::{
        canton_id::{NAMESPACE_LENGTH, Namespace},
        db::{
            MIGRATOR,
            rows::WorkflowRunRow,
            schema::{Commitable, SchemaWrite},
        },
    };

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn add_party_disconnect_ack_is_durable_and_expected(
        db: SqlitePool,
    ) -> anyhow::Result<()> {
        let expected = CantonId::new("p1".into(), Namespace::new([1; NAMESPACE_LENGTH]));
        let unexpected = CantonId::new("p2".into(), Namespace::new([2; NAMESPACE_LENGTH]));
        sqlx::query(
            "INSERT INTO workflow_runs (instance_name, kind, role, status,
            current_step, step_index, step_total, config_json, expected_peers_json,
            completed_peers_json, created_at, updated_at)
            VALUES ('completion', 'AddParty', 'Coordinator', 'inprogress', 'Complete',
            13, 14, '{}', ?, '[]', 0, 0)",
        )
        .bind(serde_json::to_string(&vec![expected.clone()])?)
        .execute(&db)
        .await?;
        let root = tempfile::tempdir()?;
        let node = NodeConfig::default().with_root_dir(root.path());
        tokio::fs::create_dir_all(node.data_dir()).await?;
        NoiseKeypair::generate()
            .save_to_file(node.key_file_path())
            .await?;
        let server = NoiseServer::new(
            node,
            NetworkConfig::default(),
            db.clone(),
            "completion".into(),
            AddPartyStep::WaitingForPeers,
            None,
            Arc::new(RwLock::new(HashMap::new())),
        )
        .await?;
        let command = server
            .handle_command(
                expected.clone(),
                Message::new_empty(MessageType::GetNextCommand),
            )
            .await?;
        assert_eq!(command.msg_type, MessageType::Disconnect);
        for (peer, status) in [
            (&expected, b"late retirement".as_slice()),
            (&unexpected, crate::workflow::add_party::COMPLETION_STATUS),
        ] {
            server
                .handle_command(
                    peer.clone(),
                    Message::new(MessageType::StatusUpdate, status.to_vec()),
                )
                .await?;
            assert!(
                db.read_artifact(
                    "completion",
                    crate::workflow::add_party::COMPLETION_ARTIFACT,
                    Some(&peer.to_string())
                )
                .await?
                .is_none()
            );
        }
        let reply = server
            .handle_command(
                expected.clone(),
                Message::new(
                    MessageType::StatusUpdate,
                    crate::workflow::add_party::COMPLETION_STATUS.to_vec(),
                ),
            )
            .await?;
        assert_eq!(reply.msg_type, MessageType::Ack);
        assert!(
            db.read_artifact(
                "completion",
                crate::workflow::add_party::COMPLETION_ARTIFACT,
                Some(&expected.to_string())
            )
            .await?
            .is_some()
        );
        db.close().await;
        let failed = server
            .handle_command(
                expected,
                Message::new(
                    MessageType::StatusUpdate,
                    crate::workflow::add_party::COMPLETION_STATUS.to_vec(),
                ),
            )
            .await?;
        assert_eq!(failed.msg_type, MessageType::Error);
        Ok(())
    }

    #[test]
    fn disconnect_never_carries_a_payload() {
        assert!(!command_carries_payload(MessageType::Disconnect));
        assert!(command_carries_payload(MessageType::RetireLegacyKeys));
    }

    #[test]
    fn data_carrying_commands_preserve_their_payload() {
        assert!(command_carries_payload(MessageType::UploadDars));
        assert!(command_carries_payload(MessageType::SignDns));
        assert!(command_carries_payload(MessageType::SignP2p));
        assert!(command_carries_payload(MessageType::SignSubmissions));
        assert!(command_carries_payload(MessageType::SignKick));
        assert!(command_carries_payload(MessageType::GenerateKeys));
        assert!(command_carries_payload(MessageType::GenerateAddPartyKeys));
        assert!(command_carries_payload(MessageType::SignAddParty));
        assert!(command_carries_payload(MessageType::ImportAcs));
        assert!(command_carries_payload(MessageType::ClearOnboardingFlag));
        assert!(command_carries_payload(MessageType::SignClearOnboarding));
        assert!(command_carries_payload(MessageType::SignChangeThreshold));
    }

    fn decline(kind: WorkflowKind, workflow_instance: Option<&str>) -> DeclineInvitationPayload {
        DeclineInvitationPayload {
            kind,
            reason: None,
            workflow_instance: workflow_instance.map(str::to_string),
            abandoned: false,
        }
    }

    #[test]
    fn decline_with_matching_kind_and_instance_matches() {
        let payload = decline(WorkflowKind::Kick, Some("acme-kick-1"));

        assert!(decline_matches_run(
            &payload,
            WorkflowKind::Kick,
            "acme-kick-1"
        ));
    }

    #[test]
    fn decline_with_wrong_kind_is_rejected() {
        // Stale Kick card denied while a Dars run is active.
        let payload = decline(WorkflowKind::Kick, None);

        assert!(!decline_matches_run(
            &payload,
            WorkflowKind::Dars,
            "dars-distribute-1"
        ));
    }

    #[test]
    fn decline_with_stale_instance_is_rejected() {
        // Stale Kick #1 card denied while Kick #2 (same kind, same party,
        // same member set) is active — only the instance tells them apart.
        let payload = decline(WorkflowKind::Kick, Some("acme-kick-1"));

        assert!(!decline_matches_run(
            &payload,
            WorkflowKind::Kick,
            "acme-kick-2"
        ));
    }

    #[test]
    fn decline_without_instance_passes_on_kind_alone() {
        // Invites from coordinators that predate `workflow_instance` carry
        // no run identity — the kind check alone must keep working.
        let payload = decline(WorkflowKind::Onboarding, None);

        assert!(decline_matches_run(
            &payload,
            WorkflowKind::Onboarding,
            "acme-creation"
        ));
    }

    fn kick_peer(tag: u8) -> CantonId {
        CantonId::new(
            format!("peer-{tag}"),
            Namespace::new([tag; NAMESPACE_LENGTH]),
        )
    }

    async fn saved_kick(
        pool: &SqlitePool,
        current: i64,
        proposed: i32,
    ) -> anyhow::Result<WorkflowRun> {
        let party = kick_peer(42);
        sqlx::query(
            "INSERT INTO dec_party (party_id, prefix, threshold, updated_at) VALUES (?, ?, ?, 0)",
        )
        .bind(party.to_string())
        .bind(&party.prefix)
        .bind(current)
        .execute(pool)
        .await?;
        let config = KickConfig::new(
            party.clone(),
            Some(kick_peer(9)),
            "owner-9".to_string(),
            proposed,
            None,
            0,
            "raised-threshold-kick".to_string(),
        );
        let run = WorkflowRunRow {
            instance_name: config.instance_name.clone(),
            kind: "Kick".to_string(),
            role: "Coordinator".to_string(),
            status: "inprogress".to_string(),
            current_step: "WaitingForPeers".to_string(),
            step_index: 0,
            step_total: KickStep::step_total(),
            config_json: serde_json::to_string(&config)?,
            coordinator_pubkey: None,
            coordinator_instance: None,
            expected_peers_json: serde_json::to_string(&vec![
                kick_peer(2),
                kick_peer(3),
                kick_peer(4),
            ])?,
            completed_peers_json: "[]".to_string(),
            dec_party_id: Some(party.to_string()),
            error: None,
            dismissed: 0,
            created_at: 0,
            updated_at: 0,
        }
        .into_domain()?;
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_workflow_run(&run).await?;
        Commitable::commit(tx).await?;
        pool.get_workflow_run(&config.instance_name)
            .await?
            .ok_or_else(|| anyhow::anyhow!("saved kick missing"))
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_raised_kick_threshold_gates_connections_and_signatures(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let run = saved_kick(&pool, 2, 3).await?;
        // The display field is not stored; the quorum must read saved config.
        assert_eq!(run.new_threshold, None);
        let threshold = lookup_kick_peer_threshold(&pool, &run, 3).await;
        assert_eq!(threshold, Some(2));
        let state = WorkflowState::new(
            pool.clone(),
            run.instance_name.clone(),
            KickStep::WaitingForPeers,
            run.expected_peers,
            threshold,
        );

        state.peer_connected(kick_peer(2)).await;
        assert_eq!(state.current_step().await, KickStep::WaitingForPeers);
        state.peer_connected(kick_peer(3)).await;
        assert_eq!(state.current_step().await, KickStep::ExportState);
        state.advance_step().await;
        state.advance_step().await;
        assert_eq!(state.current_step().await, KickStep::SignProposals);

        state.peer_completed(kick_peer(2)).await;
        assert_eq!(state.current_step().await, KickStep::SignProposals);
        state.peer_completed(kick_peer(3)).await;
        assert_eq!(state.current_step().await, KickStep::SubmitKick);
        let saved = pool
            .get_workflow_run(&run.instance_name)
            .await?
            .ok_or_else(|| anyhow::anyhow!("updated kick missing"))?;
        assert_eq!(saved.current_step, "SubmitKick");
        Ok(())
    }

    /// A DAR run whose bundle is above the chunked limit reaches its upload.
    /// The coordinator announces `UploadDars` in chunks with the real size. A
    /// peer that pulls each DAR leaves that announcement on the coordinator.
    /// An older peer refuses it by size, so the start asks for the feature.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dar_bundle_above_the_chunked_limit_is_announced_by_its_size(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        use crate::noise::{
            MAX_CHUNKED_TOTAL_SIZE, check_chunked_metadata, parse_chunked_command_metadata,
        };

        let run = "large-dars";
        let peer = kick_peer(2);
        let step = DarsStep::UploadDars;
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES (?, 'Dars', 'Coordinator', 'inprogress', ?, ?, ?, '{}', ?, '[]', 0, 0)",
        )
        .bind(run)
        .bind(step.step_name())
        .bind(step.step_index())
        .bind(DarsStep::step_total())
        .bind(serde_json::to_string(&[&peer])?)
        .execute(&pool)
        .await?;
        let bundle_len = MAX_CHUNKED_TOTAL_SIZE + 1;
        pool.write_artifact(run, artifact_kinds::DARS_BUNDLE, None, &vec![0; bundle_len])
            .await?;
        let root = tempfile::tempdir()?;
        let config = NodeConfig::default().with_root_dir(root.path());
        tokio::fs::create_dir_all(config.data_dir()).await?;
        NoiseKeypair::generate()
            .save_to_file(config.key_file_path())
            .await?;
        let server = NoiseServer::new(
            config,
            NetworkConfig::default(),
            pool.clone(),
            run.to_string(),
            step,
            None,
            Arc::new(RwLock::new(HashMap::new())),
        )
        .await?;
        server
            .workflow_state
            .set_command_payload(crate::workflow::dars::load_bundle(&pool, run).await?)
            .await;

        let reply = server
            .handle_command(peer, Message::new_empty(MessageType::GetNextCommand))
            .await?;

        assert_eq!(reply.msg_type, MessageType::ChunkedCommand);
        let (command, size, chunks) = parse_chunked_command_metadata(&reply.payload)?;
        assert_eq!(command, MessageType::UploadDars);
        assert_eq!(size, bundle_len);
        assert_eq!(chunks, bundle_len.div_ceil(CHUNK_SIZE));
        assert!(matches!(
            check_chunked_metadata(size, chunks),
            Err(NoiseError::PayloadTooLarge { .. })
        ));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_lowered_kick_threshold_still_needs_the_current_quorum(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let mut run = saved_kick(&pool, 3, 2).await?;
        assert_eq!(lookup_kick_peer_threshold(&pool, &run, 3).await, Some(2));
        for invalid_config in ["{}", "not JSON"] {
            run.config_json = invalid_config.to_string();
            assert_eq!(lookup_kick_peer_threshold(&pool, &run, 3).await, None);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_kick_with_an_invalid_saved_threshold_requires_all_peers(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let mut run = saved_kick(&pool, 2, 0).await?;
        assert_eq!(lookup_kick_peer_threshold(&pool, &run, 3).await, None);
        let mut config: KickConfig = serde_json::from_str(&run.config_json)?;
        config.new_threshold = -1;
        run.config_json = serde_json::to_string(&config)?;
        assert_eq!(lookup_kick_peer_threshold(&pool, &run, 3).await, None);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_partial_key_adoption_cannot_advance_at_just_namespace_quorum(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        let run = saved_kick(&pool, 2, 2).await?;
        let mut mapping = PartyToParticipant {
            participants: [1, 2, 3, 4, 9]
                .into_iter()
                .map(|tag| HostingParticipant {
                    participant_uid: kick_peer(tag).to_string(),
                    permission: ParticipantPermission::Confirmation as i32,
                    ..Default::default()
                })
                .collect(),
            party_signing_keys: Some(SigningKeysWithThreshold {
                keys: vec![SigningPublicKey {
                    public_key: vec![1; 32],
                    usage: vec![SigningKeyUsage::Protocol as i32],
                    ..Default::default()
                }],
                threshold: 1,
            }),
            threshold: 2,
            ..Default::default()
        };
        let threshold = kick_peer_threshold_from_mapping(&pool, &run, 3, Some(&mapping)).await;
        assert_eq!(threshold, None);
        let state = WorkflowState::new(
            pool.clone(),
            run.instance_name.clone(),
            KickStep::SignProposals,
            run.expected_peers.clone(),
            threshold,
        );
        state.peer_completed(kick_peer(2)).await;
        assert_eq!(state.current_step().await, KickStep::SignProposals);
        state.peer_completed(kick_peer(3)).await;
        assert_eq!(state.current_step().await, KickStep::SignProposals);
        state.peer_completed(kick_peer(4)).await;
        assert_eq!(state.current_step().await, KickStep::SubmitKick);
        mapping.party_signing_keys = Some(SigningKeysWithThreshold {
            keys: (1..=5)
                .map(|seed| SigningPublicKey {
                    public_key: vec![seed; 32],
                    usage: vec![SigningKeyUsage::Protocol as i32],
                    ..Default::default()
                })
                .collect(),
            threshold: 2,
        });
        assert_eq!(
            kick_peer_threshold_from_mapping(&pool, &run, 3, Some(&mapping)).await,
            Some(1)
        );
        assert_eq!(
            kick_peer_threshold_from_mapping(&pool, &run, 3, None).await,
            None
        );
        Ok(())
    }

    #[test]
    fn party_threshold_subtracts_the_coordinators_own_signature() {
        assert_eq!(peers_for_party_threshold(2, 2), 1);
        assert_eq!(peers_for_party_threshold(3, 3), 2);
        assert_eq!(peers_for_party_threshold(4, 4), 3);
    }

    #[test]
    fn party_threshold_is_clamped_into_range() {
        assert_eq!(peers_for_party_threshold(1, 3), 1); // M=1 → 0 clamps up to 1
        assert_eq!(peers_for_party_threshold(9, 2), 2); // over-count clamps to all
        assert_eq!(peers_for_party_threshold(5, 0), 0); // no peers
    }

    /// A rotation coordinator's server, driven through `handle_command` the
    /// way the Noise listener routes peer messages to it.
    mod rotate_key_replies {
        use common::types::WorkflowRole;

        use super::*;
        use crate::{
            canton_id::{NAMESPACE_LENGTH, Namespace},
            error::Result,
            workflow::{
                rotate_key::RECORDED_KEY_STATUS, storage::WorkflowStorage,
                topology::RETIRED_LEGACY_KEYS_STATUS,
            },
        };

        const RUN: &str = "rotate-key-run";

        fn peer(n: u8) -> CantonId {
            CantonId::new(format!("p{n}"), Namespace::new([n; NAMESPACE_LENGTH]))
        }

        async fn insert_run(db: &SqlitePool, step: RotateKeyStep, peers: &[CantonId]) -> Result {
            sqlx::query(
                "INSERT INTO workflow_runs
                 (instance_name, kind, role, status, current_step, step_index, step_total,
                  config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
                 VALUES (?, ?, ?, 'inprogress', ?, ?, ?, '{}', ?, '[]', 0, 0)",
            )
            .bind(RUN)
            .bind(WorkflowKind::RotateKey.as_str())
            .bind(WorkflowRole::Coordinator.as_str())
            .bind(step.step_name())
            .bind(step.step_index())
            .bind(RotateKeyStep::step_total())
            .bind(serde_json::to_string(peers)?)
            .execute(db)
            .await?;
            Ok(())
        }

        /// Start the coordinator's server the way a node does, from its
        /// persisted row. Calling it again acts as a restart.
        async fn start(
            db: &SqlitePool,
            root: &tempfile::TempDir,
        ) -> Result<NoiseServer<RotateKeyStep>> {
            let config = NodeConfig::default().with_root_dir(root.path());
            if !config.key_file_path().exists() {
                tokio::fs::create_dir_all(config.data_dir()).await?;
                NoiseKeypair::generate()
                    .save_to_file(config.key_file_path())
                    .await?;
            }
            Ok(NoiseServer::new(
                config,
                NetworkConfig::default(),
                db.clone(),
                RUN.into(),
                RotateKeyStep::WaitingForPeers,
                None,
                Arc::new(RwLock::new(HashMap::new())),
            )
            .await?)
        }

        async fn send(
            server: &NoiseServer<RotateKeyStep>,
            from: &CantonId,
            msg_type: MessageType,
            payload: &[u8],
        ) -> Result<MessageType> {
            let reply = server
                .handle_command(from.clone(), Message::new(msg_type, payload.to_vec()))
                .await?;
            Ok(reply.msg_type)
        }

        #[sqlx::test(migrations = "./migrations")]
        async fn a_late_retirement_reply_does_not_complete_record_key(db: SqlitePool) -> Result {
            let root = tempfile::tempdir()?;
            insert_run(&db, RotateKeyStep::RecordKey, &[peer(1)]).await?;
            let server = start(&db, &root).await?;

            let reply = send(
                &server,
                &peer(1),
                MessageType::StatusUpdate,
                RETIRED_LEGACY_KEYS_STATUS,
            )
            .await?;
            assert_eq!(reply, MessageType::Ack);
            let state = server.get_workflow_state();
            assert_eq!(state.current_step().await, RotateKeyStep::RecordKey);
            assert!(!state.has_peer_completed(&peer(1)).await);

            // The member still gets the command it has not run.
            let command = send(&server, &peer(1), MessageType::GetNextCommand, &[]).await?;
            assert_eq!(command, MessageType::RecordRotatedKey);

            send(
                &server,
                &peer(1),
                MessageType::StatusUpdate,
                RECORDED_KEY_STATUS,
            )
            .await?;
            assert_eq!(state.current_step().await, RotateKeyStep::Complete);
            Ok(())
        }

        #[sqlx::test(migrations = "./migrations")]
        async fn signatures_survive_a_coordinator_restart(db: SqlitePool) -> Result {
            let root = tempfile::tempdir()?;
            insert_run(&db, RotateKeyStep::SignProposal, &[peer(1), peer(2)]).await?;
            let before = start(&db, &root).await?;
            let reply = send(
                &before,
                &peer(1),
                MessageType::RotateKeySignatures,
                &[3, 10, 1, 1],
            )
            .await?;
            assert_eq!(reply, MessageType::Ack);
            drop(before);

            let after = start(&db, &root).await?;
            let state = after.get_workflow_state();
            assert_eq!(state.current_step().await, RotateKeyStep::SignProposal);
            assert_eq!(
                send(&after, &peer(1), MessageType::GetNextCommand, &[]).await?,
                MessageType::Wait,
                "p1 already signed, so it is not asked again"
            );
            send(
                &after,
                &peer(2),
                MessageType::RotateKeySignatures,
                &[3, 10, 1, 2],
            )
            .await?;
            assert_eq!(state.current_step().await, RotateKeyStep::Submit);

            let mut stored = db
                .list_artifacts(RUN, artifact_kinds::SIGNED_ROTATE_KEY_P2P)
                .await?;
            stored.sort();
            let mut expected = vec![
                (peer(1).to_string(), vec![3, 10, 1, 1]),
                (peer(2).to_string(), vec![3, 10, 1, 2]),
            ];
            expected.sort();
            assert_eq!(stored, expected);
            Ok(())
        }

        #[sqlx::test(migrations = "./migrations")]
        async fn a_signature_after_sign_proposal_counts_for_nothing(db: SqlitePool) -> Result {
            let root = tempfile::tempdir()?;
            insert_run(&db, RotateKeyStep::RetireLegacyKeys, &[peer(1)]).await?;
            let server = start(&db, &root).await?;

            let reply = send(
                &server,
                &peer(1),
                MessageType::RotateKeySignatures,
                b"a late copy",
            )
            .await?;
            assert_eq!(reply, MessageType::Ack);
            assert!(
                !server
                    .get_workflow_state()
                    .has_peer_completed(&peer(1))
                    .await
            );
            assert!(
                db.list_artifacts(RUN, artifact_kinds::SIGNED_ROTATE_KEY_P2P)
                    .await?
                    .is_empty()
            );
            Ok(())
        }

        #[sqlx::test(migrations = "./migrations")]
        async fn a_status_does_not_stand_in_for_a_signature(db: SqlitePool) -> Result {
            let root = tempfile::tempdir()?;
            insert_run(&db, RotateKeyStep::SignProposal, &[peer(1)]).await?;
            let server = start(&db, &root).await?;

            send(
                &server,
                &peer(1),
                MessageType::StatusUpdate,
                RECORDED_KEY_STATUS,
            )
            .await?;
            let state = server.get_workflow_state();
            assert_eq!(state.current_step().await, RotateKeyStep::SignProposal);
            assert!(!state.has_peer_completed(&peer(1)).await);
            Ok(())
        }
    }

    mod add_party_resume {
        use common::types::WorkflowRole;

        use super::*;
        use crate::{
            canton_id::{NAMESPACE_LENGTH, Namespace},
            error::Result,
        };

        const RUN: &str = "add-party-run";

        fn peer(n: u8) -> CantonId {
            CantonId::new(format!("p{n}"), Namespace::new([n; NAMESPACE_LENGTH]))
        }

        /// A coordinator restarted at SyncAcs has no ACS export until its step
        /// loop re-opens one. Handing out ImportAcs before then makes the new
        /// member ask for block 1, get refused, and abort the run.
        #[sqlx::test(migrations = "./migrations")]
        async fn a_resumed_sync_acs_holds_import_until_the_export_is_open(
            db: SqlitePool,
        ) -> Result {
            let root = tempfile::tempdir()?;
            sqlx::query(
                "INSERT INTO workflow_runs
                 (instance_name, kind, role, status, current_step, step_index, step_total,
                  config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
                 VALUES (?, ?, ?, 'inprogress', ?, ?, ?, '{}', ?, '[]', 0, 0)",
            )
            .bind(RUN)
            .bind(WorkflowKind::AddParty.as_str())
            .bind(WorkflowRole::Coordinator.as_str())
            .bind(AddPartyStep::SyncAcs.step_name())
            .bind(AddPartyStep::SyncAcs.step_index())
            .bind(AddPartyStep::step_total())
            .bind(serde_json::to_string(&[peer(1)])?)
            .execute(&db)
            .await?;

            let config = NodeConfig::default().with_root_dir(root.path());
            tokio::fs::create_dir_all(config.data_dir()).await?;
            NoiseKeypair::generate()
                .save_to_file(config.key_file_path())
                .await?;
            let server = NoiseServer::new(
                config,
                NetworkConfig::default(),
                db.clone(),
                RUN.into(),
                AddPartyStep::WaitingForPeers,
                None,
                Arc::new(RwLock::new(HashMap::new())),
            )
            .await?;
            let state = server.get_workflow_state();
            assert_eq!(state.current_step().await, AddPartyStep::SyncAcs);
            assert_eq!(
                state.current_command().await,
                Some(MessageType::ImportAcs),
                "the step itself still maps to ImportAcs"
            );
            assert!(!state.has_acs_export().await);

            let reply = server
                .handle_command(
                    peer(1),
                    Message::new(MessageType::GetNextCommand, Vec::new()),
                )
                .await?;
            assert_eq!(reply.msg_type, MessageType::Wait);
            assert!(!state.has_peer_completed(&peer(1)).await);
            Ok(())
        }
    }
}
