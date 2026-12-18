//! Generic workflow state machine.
//!
//! `WorkflowState<S>` holds the live state for a single workflow run on this
//! node — the current step, the set of expected peers, who's connected, and
//! the buffered command/peer data — and writes through to the persisted
//! `workflow_runs` row so the run survives a restart.

use std::{
    collections::{HashMap, HashSet},
    marker::PhantomData,
    sync::Arc,
};

use bytes::Bytes;
use common::types::{AcsTransferDirection, AcsTransferProgress};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, RwLock};

use crate::{
    canton_id::CantonId,
    db::schema::{Commitable, SchemaWrite},
    error::Result,
    noise::MessageType,
    server::{InvitationAcceptance, WorkflowKind},
    utils,
    workflow::{
        dars::recipients,
        party_replication::pipe::{ExportSession, PipeBlock},
        storage::WorkflowStorage,
    },
};

/// The order and names of one workflow's steps.
///
/// `workflow_steps!` implements this from the enum declaration, so a step's
/// index is its position and its name is its identifier. The database stores
/// both, so a step must never move or be renamed.
pub trait StepList: Sized + Copy + PartialEq + 'static {
    /// Every step, in declaration order.
    const STEPS: &'static [Self];

    /// This step's position in [`Self::STEPS`].
    fn position(self) -> usize;

    /// This step's identifier.
    fn ident(self) -> &'static str;
}

/// Declare a workflow's step enum and implement [`StepList`] for it.
macro_rules! workflow_steps {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident,
            )+
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )+
        }

        impl $crate::workflow::state::StepList for $name {
            const STEPS: &'static [Self] = &[$(Self::$variant),+];

            fn position(self) -> usize {
                self as usize
            }

            fn ident(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($variant),)+
                }
            }
        }
    };
}
pub(crate) use workflow_steps;

/// Trait for workflow steps. Implementations are small `Copy` enums per
/// workflow kind (Onboarding, Kick, Contracts, Dars), declared with
/// `workflow_steps!`.
pub trait WorkflowStep:
    StepList + Copy + std::fmt::Debug + PartialEq + Eq + std::hash::Hash + Send + Sync
{
    fn to_command(&self) -> Option<MessageType>;
    fn requires_peers(&self) -> bool;
    fn is_waiting_for_peers(&self) -> bool;

    /// The step after this one, in declaration order.
    fn next(&self) -> Option<Self> {
        Self::STEPS.get(self.position() + 1).copied()
    }

    /// Stable index of this variant (0..step_total). Used for the persisted
    /// `step_index` column on `workflow_runs` — the frontend renders progress
    /// as `step_index + 1 / step_total`.
    fn step_index(&self) -> i64 {
        self.position() as i64
    }

    /// Total number of variants.
    fn step_total() -> i64 {
        Self::STEPS.len() as i64
    }

    /// Stable string name for this variant. Matches the Debug-formatted name
    /// (e.g. `"SignDns"`). Used as the persisted `current_step` column.
    fn step_name(&self) -> &'static str {
        self.ident()
    }

    /// Reverse of `step_name`, used to re-hydrate `WorkflowState` from a
    /// persisted row at resume time.
    fn try_from_step_name(name: &str) -> Option<Self> {
        Self::STEPS
            .iter()
            .copied()
            .find(|step| step.ident() == name)
    }

    /// Reverse of `to_command`: the step a coordinator command drives.
    fn for_command(command: MessageType) -> Option<Self> {
        Self::STEPS
            .iter()
            .copied()
            .find(|step| step.to_command() == Some(command))
    }

    /// The workflow kind this step enum belongs to. Used to reject routed
    /// messages (e.g. invitation declines) that target a different kind.
    fn kind() -> WorkflowKind;

    /// Whether a peer's status update completes this step for that peer. A
    /// step that names its status ignores a late status of an earlier step.
    fn accepts_status(&self, _status: &[u8]) -> bool {
        true
    }
}

/// Generic workflow state tracker. Reads/writes the matching `workflow_runs`
/// row through `db` so a node restart can pick the run back up.
pub struct WorkflowState<S> {
    db: SqlitePool,
    instance_name: String,
    /// Current workflow step
    current_step: RwLock<S>,
    /// Expected peer IDs
    expected_peers: HashSet<CantonId>,
    /// Peer quorum for both gates; `None` requires all expected peers.
    peer_threshold: Option<usize>,
    /// Peers that have connected (transient — not persisted, recoverable
    /// via Noise reconnect after a restart)
    connected_peers: RwLock<HashSet<CantonId>>,
    /// Peers that have completed the current step
    completed_peers: RwLock<HashSet<CantonId>>,
    /// Data received from peers (e.g., keys, signatures)
    peer_data: RwLock<HashMap<CantonId, Vec<u8>>>,
    /// Payload data to send with the next command (e.g., proposals for signing).
    /// Shared so that serving it to a peer does not copy it.
    command_payload: RwLock<Bytes>,
    /// The source's open ACS export, held between block requests, with the one
    /// participant allowed to pull from it.
    ///
    /// A live gRPC stream, so it cannot be persisted and does not survive a
    /// restart: a resumed run re-opens it and the transfer starts from block 1.
    ///
    /// The authorized puller is stored with the session rather than derived at
    /// request time because this state is generic over the workflow kind and
    /// knows nothing about add-party's config.
    acs_export: Mutex<Option<(CantonId, ExportSession)>>,
    _p: PhantomData<()>,
}

impl<S: WorkflowStep + 'static> WorkflowState<S> {
    /// Construct a fresh workflow state. Caller is expected to have already
    /// inserted a `workflow_runs` row for `instance_name` — this struct only
    /// updates the row, it doesn't create it.
    pub fn new(
        db: SqlitePool,
        instance_name: String,
        initial_step: S,
        expected_peers: Vec<CantonId>,
        peer_threshold: Option<usize>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            instance_name,
            current_step: RwLock::new(initial_step),
            expected_peers: expected_peers.into_iter().collect(),
            peer_threshold,
            connected_peers: RwLock::new(HashSet::new()),
            completed_peers: RwLock::new(HashSet::new()),
            peer_data: RwLock::new(HashMap::new()),
            command_payload: RwLock::new(Bytes::new()),
            acs_export: Mutex::new(None),
            _p: PhantomData,
        })
    }

    /// Re-hydrate from a persisted `workflow_runs` row. The previously-completed
    /// peers (for the current step) are restored so the run picks back up
    /// without losing partial progress.
    pub fn from_persisted(
        db: SqlitePool,
        instance_name: String,
        current_step: S,
        expected_peers: Vec<CantonId>,
        completed_peers: Vec<CantonId>,
        peer_threshold: Option<usize>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            instance_name,
            current_step: RwLock::new(current_step),
            expected_peers: expected_peers.into_iter().collect(),
            peer_threshold,
            connected_peers: RwLock::new(HashSet::new()),
            completed_peers: RwLock::new(completed_peers.into_iter().collect()),
            peer_data: RwLock::new(HashMap::new()),
            command_payload: RwLock::new(Bytes::new()),
            acs_export: Mutex::new(None),
            _p: PhantomData,
        })
    }

    pub fn instance_name(&self) -> &str {
        &self.instance_name
    }

    /// The peers this run waits on.
    pub fn expected_peers(&self) -> &HashSet<CantonId> {
        &self.expected_peers
    }

    /// Whether the current step can no longer reach its peer quorum once the
    /// `unavailable` peers are counted out. A peer that already completed the
    /// step still counts. Returns the step's name and the unavailable peers it
    /// still waits on when it cannot; `None` while it can, and on steps that do
    /// not wait on peer completions.
    pub async fn stranded_by(
        &self,
        unavailable: &HashMap<CantonId, String>,
    ) -> Option<(&'static str, Vec<(CantonId, String)>)> {
        let step = *self.current_step.read().await;
        if !step.requires_peers() {
            return None;
        }
        let completed = self.completed_peers.read().await.clone();
        // An advance clears the completed set, so a set read across one
        // belongs to the next step.
        if *self.current_step.read().await != step {
            return None;
        }
        let mut missing: Vec<(CantonId, String)> = self
            .expected_peers
            .iter()
            .filter(|peer| !completed.contains(*peer))
            .filter_map(|peer| unavailable.get(peer).map(|why| (peer.clone(), why.clone())))
            .collect();
        if self.expected_peers.len() - missing.len() >= self.peers_quorum() {
            return None;
        }
        missing.sort();
        Some((step.step_name(), missing))
    }

    /// Set payload data to be sent with the next command
    pub async fn set_command_payload(&self, payload: Vec<u8>) {
        *self.command_payload.write().await = Bytes::from(payload);
    }

    /// The payload to send with the command. A DAR bundle can take many MiB
    /// and every peer poll and chunk request reads it, so this returns a
    /// shared handle rather than a copy.
    pub async fn get_command_payload(&self) -> Bytes {
        self.command_payload.read().await.clone()
    }

    /// Install a freshly opened export session, replacing any previous one.
    ///
    /// `authorized` is the only participant that may pull blocks from it: the
    /// stream carries the party's entire active contract set and is
    /// forward-only, so anyone else reading it would both see contracts they
    /// are not entitled to and desynchronize the real target.
    pub async fn set_acs_export(&self, authorized: CantonId, session: ExportSession) {
        *self.acs_export.lock().await = Some((authorized, session));
    }

    /// Whether an export session is currently open.
    pub async fn has_acs_export(&self) -> bool {
        self.acs_export.lock().await.is_some()
    }

    /// Serve block `seq` from the open export session to `caller`.
    ///
    /// # Errors
    /// Returns an error if no session is open, if `caller` is not the
    /// participant the session was opened for, or if the session refuses the
    /// sequence number (see [`ExportSession::block`]).
    pub async fn next_acs_block(
        &self,
        caller: &CantonId,
        seq: u64,
        block_size: usize,
    ) -> Result<PipeBlock> {
        let mut guard = self.acs_export.lock().await;

        // Authenticated at the Noise layer, but any peer in the allowlist can
        // route to this run. Only the participant being replicated onto may
        // read the export.
        if let Some((authorized, _)) = guard.as_ref()
            && authorized != caller
        {
            anyhow::bail!(
                "{caller} is not the target of this replication and may not read \
                 its ACS export"
            );
        }

        // The target restarts its step from block 1, but the export is
        // forward-only: once it has served past block 1 it can never answer
        // that again. Drop the session so the coordinator's step loop re-opens
        // it, rather than failing every retry until the process restarts.
        if seq <= 1
            && guard
                .as_ref()
                .is_some_and(|(_, session)| session.served_past_first())
        {
            *guard = None;
            anyhow::bail!(
                "ACS export restarted: the target asked for block {seq} after the \
                 stream had advanced, so it was discarded and will be re-opened. \
                 Retry the transfer."
            );
        }

        let (_, session) = guard.as_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "no ACS export is open on this run — the coordinator restarted, so the \
                 transfer must begin again from block 1"
            )
        })?;
        session.block(seq, block_size).await
    }

    /// Bytes the open export session has served so far, or 0 when none is open.
    pub async fn acs_export_served(&self) -> u64 {
        self.acs_export
            .lock()
            .await
            .as_ref()
            .map_or(0, |(_, session)| session.served_bytes())
    }

    /// Live progress of the open export session, for the UI. `None` when no
    /// export is open, which is every run and step that shifts no ACS.
    ///
    /// `updated_at_ms` is when a block was last actually served, not when this
    /// was called, so an export that stops moving reads as stalled instead of
    /// looking permanently fresh to anything polling it.
    pub async fn acs_export_progress(&self) -> Option<AcsTransferProgress> {
        self.acs_export
            .lock()
            .await
            .as_ref()
            .map(|(_, session)| AcsTransferProgress {
                direction: AcsTransferDirection::Export,
                bytes: i64::try_from(session.served_bytes()).unwrap_or(i64::MAX),
                block: i64::try_from(session.served_blocks()).unwrap_or(i64::MAX),
                started_at_ms: session.started_at_ms(),
                updated_at_ms: session.last_served_at_ms(),
            })
    }

    /// Drop the export session, closing the Canton stream.
    pub async fn clear_acs_export(&self) {
        *self.acs_export.lock().await = None;
    }

    /// Clear the command payload
    pub async fn clear_command_payload(&self) {
        *self.command_payload.write().await = Bytes::new();
    }

    pub async fn current_step(&self) -> S {
        *self.current_step.read().await
    }

    /// `None`/no-peer → all; else clamped into `[1, total]` (the `>= 1` matters:
    /// gates fire on peer events, so a `0` requirement would never trip).
    fn peers_quorum(&self) -> usize {
        let total = self.expected_peers.len();
        match self.peer_threshold {
            Some(k) if total > 0 => k.clamp(1, total),
            _ => total,
        }
    }

    /// Re-evaluate the current step's peer gate and advance if it is satisfied.
    /// Called on every peer poll and completion (not just the triggering event),
    /// so a gate that became satisfiable without a fresh event — e.g. a quorum
    /// restored from the persisted row after a restart — still advances the next
    /// time a peer polls. Advancing goes through [`Self::advance_step_if`], so
    /// concurrent callers can't double-advance.
    async fn maybe_advance(&self) {
        let cur = *self.current_step.read().await;
        let quorum = self.peers_quorum();
        let ready = if cur.is_waiting_for_peers() {
            self.connected_peers.read().await.len() >= quorum
        } else if cur.requires_peers() {
            // Advance as soon as the quorum has signed. M signatures satisfy an
            // M-of-N party, so we do NOT also wait for every *connected* peer: a
            // peer that connected but then never signs (crash, refusal, or a
            // straggler) must not hold the gate open. Waiting on the connected
            // set is what hung the run in the connect-then-stall case.
            self.completed_peers.read().await.len() >= quorum
        } else {
            false
        };
        if ready {
            self.advance_step_if(cur).await;
        }
    }

    /// The peers that have connected to this run.
    ///
    /// Transient, like the set itself: a restart empties it and the peers'
    /// next poll refills it. This is what the `WaitingForPeers` gate counts,
    /// so it is also the only join progress the API can report on that step.
    pub async fn connected_peers(&self) -> HashSet<CantonId> {
        self.connected_peers.read().await.clone()
    }

    /// The peers this run marked complete for the current step.
    ///
    /// Restored by [`Self::from_persisted`], unlike `peer_data`, so a resumed
    /// coordinator can reconcile what it has on disk against who it believes
    /// already uploaded.
    pub async fn completed_peers(&self) -> HashSet<CantonId> {
        self.completed_peers.read().await.clone()
    }

    pub async fn store_peer_data(&self, peer_id: CantonId, data: Vec<u8>) {
        let mut peer_data = self.peer_data.write().await;
        peer_data.insert(peer_id, data);
    }

    pub async fn get_all_peer_data(&self) -> HashMap<CantonId, Vec<u8>> {
        self.peer_data.read().await.clone()
    }

    pub async fn clear_peer_data(&self) {
        let mut peer_data = self.peer_data.write().await;
        peer_data.clear();
    }

    pub async fn has_peer_completed(&self, peer_id: &CantonId) -> bool {
        let completed = self.completed_peers.read().await;
        completed.contains(peer_id)
    }

    pub async fn peer_connected(&self, peer_id: CantonId) {
        if !self.expected_peers.contains(&peer_id) {
            tracing::warn!(
                "ignoring connect from unexpected peer {peer_id} (not in expected set for {instance_name})",
                instance_name = self.instance_name
            );
            return;
        }

        let joined = {
            let mut connected = self.connected_peers.write().await;
            let joined = connected.insert(peer_id.clone());
            if joined {
                tracing::info!(
                    "Peer connected: {peer_id} ({connected}/{expected}, need {quorum} to start)",
                    connected = connected.len(),
                    expected = self.expected_peers.len(),
                    quorum = self.peers_quorum()
                );
            }
            joined
        };
        // A peer polls only after it accepted the invitation.
        if joined && S::kind() == WorkflowKind::Dars {
            self.record_acceptance(&peer_id, InvitationAcceptance::Accepted)
                .await;
        }
        // Re-evaluate on every poll, not just the first connect: peers keep
        // polling while they wait, so this re-checks a gate that became
        // satisfiable without a fresh event (e.g. a quorum restored after a
        // restart).
        self.maybe_advance().await;
    }

    pub async fn current_command(&self) -> Option<MessageType> {
        let step = self.current_step.read().await;
        step.to_command()
    }

    pub async fn peer_completed(&self, peer_id: CantonId) {
        self.peer_completed_if(peer_id, |_| true).await;
    }

    /// Count a completion only while the current step still accepts it.
    pub(crate) async fn peer_completed_if(
        &self,
        peer_id: CantonId,
        accepts: impl FnOnce(S) -> bool,
    ) -> bool {
        if !self.expected_peers.contains(&peer_id) {
            tracing::warn!(
                "ignoring step completion from unexpected peer {peer_id} (not in expected set for {instance_name})",
                instance_name = self.instance_name
            );
            return false;
        }

        {
            // An advance takes the step lock before the completed set.
            let current = self.current_step.read().await;
            if !accepts(*current) {
                return false;
            }
            let mut completed = self.completed_peers.write().await;
            completed.insert(peer_id.clone());
            let completed_vec: Vec<CantonId> = completed.iter().cloned().collect();
            tracing::info!(
                "Peer completed step {current:?}: {peer_id} ({completed}/{expected})",
                completed = completed_vec.len(),
                expected = self.expected_peers.len(),
                current = *current
            );
            // A failed progress write leaves the durable upload available for
            // the peer's retry after a restart.
            self.persist_step_progress(*current, completed_vec).await;
        }
        self.maybe_advance().await;
        true
    }

    /// Store an expected peer's upload before counting its completion.
    ///
    /// # Errors
    /// Returns an error for an unexpected peer or a failed storage write.
    pub(crate) async fn write_peer_artifact(
        &self,
        artifact_kind: &str,
        peer_id: &CantonId,
        data: &[u8],
    ) -> Result {
        anyhow::ensure!(
            self.expected_peers.contains(peer_id),
            "{peer_id} is not a peer of run {instance_name}",
            instance_name = self.instance_name
        );
        self.db
            .write_artifact(
                &self.instance_name,
                artifact_kind,
                Some(&peer_id.to_string()),
                data,
            )
            .await
    }

    /// Unconditional advance, used by the coordinator loop which drives its own
    /// non-peer steps sequentially (one task, no self-race).
    pub async fn advance_step(&self) {
        let mut current = self.current_step.write().await;
        self.advance_locked(&mut current).await;
    }

    /// Advance only if the machine is still on `expected`. Peer events run on
    /// per-connection tasks, so with quorum < total two of them can observe the
    /// same gate open at once; without this check-then-act guard both would
    /// advance and skip a step. The CAS re-check under the write lock makes the
    /// second call a no-op. Also used by a coordinator loop to self-advance a
    /// peer gate that no peer event will ever trip (the 1-of-N solo case).
    pub async fn advance_step_if(&self, expected: S) {
        let mut current = self.current_step.write().await;
        if *current != expected {
            return;
        }
        self.advance_locked(&mut current).await;
    }

    /// Shared advance body; caller holds the `current_step` write lock.
    /// Does NOT flip status to Completed — the spawning task does that via
    /// `mark_run_completed` once `start_coordinator` returns (doing it here
    /// triggers the artifact cleanup before the post-workflow PARTY_ID read and
    /// re-marks the run Failed).
    async fn advance_locked(&self, current: &mut S) {
        let mut completed = self.completed_peers.write().await;
        if let Some(next_step) = current.next() {
            tracing::info!(
                "Advancing workflow: {current:?} -> {next_step:?}",
                current = *current
            );
            *current = next_step;
            completed.clear();
            self.persist_step_progress(next_step, Vec::new()).await;
        } else {
            tracing::info!("Workflow complete!");
        }
    }

    /// Record a recipient's answer to this run's invitation. Only DAR runs
    /// keep recipient records.
    pub async fn record_acceptance(&self, peer_id: &CantonId, acceptance: InvitationAcceptance) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if let Err(e) =
            recipients::record_acceptance(&self.db, &self.instance_name, peer_id, acceptance, now)
                .await
        {
            tracing::warn!(
                "Could not record {peer_id} as {acceptance} for {instance_name}: {e}",
                acceptance = acceptance.as_str(),
                instance_name = self.instance_name
            );
        }
    }

    /// Mark the run as Failed with an error message. Used when a workflow
    /// step returns an error.
    pub async fn mark_failed(&self, error: impl Into<String>) {
        crate::server::mark_run_failed(&self.db, S::kind(), &self.instance_name, &error.into())
            .await;
    }

    async fn persist_step_progress(&self, step: S, completed: Vec<CantonId>) {
        let updated_at = utils::now_secs();

        let mut tx = match self.db.begin_transaction().await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(
                    "persist_step_progress: begin_transaction failed for {instance_name}: {e}",
                    instance_name = self.instance_name
                );
                return;
            }
        };
        if let Err(e) = tx
            .update_workflow_run_step(
                &self.instance_name,
                step.step_name(),
                step.step_index(),
                &completed,
                updated_at,
            )
            .await
        {
            tracing::warn!(
                "persist_step_progress: update failed for {instance_name}: {e}",
                instance_name = self.instance_name
            );
            return;
        }
        if let Err(e) = Commitable::commit(tx).await {
            tracing::warn!(
                "persist_step_progress: commit failed for {instance_name}: {e}",
                instance_name = self.instance_name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    // `SqlitePool` and the workflow types come in via `use super::*` (the parent
    // module already imports `sqlx::SqlitePool`).
    use super::*;
    use crate::{
        canton_id::{NAMESPACE_LENGTH, Namespace},
        db::MIGRATOR,
    };

    workflow_steps! {
        /// Minimal three-step workflow used to exercise the generic state machine.
        /// `Sign` is the only peer-gated step; `WaitPeers` is the connection-gated
        /// waiting step.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum TestStep {
            WaitPeers,
            Sign,
            Done,
        }
    }

    impl WorkflowStep for TestStep {
        fn to_command(&self) -> Option<MessageType> {
            match self {
                TestStep::Sign => Some(MessageType::SignDns),
                _ => None,
            }
        }
        fn requires_peers(&self) -> bool {
            matches!(self, TestStep::Sign)
        }
        fn is_waiting_for_peers(&self) -> bool {
            matches!(self, TestStep::WaitPeers)
        }
        fn kind() -> WorkflowKind {
            WorkflowKind::Onboarding
        }
    }

    /// Build a distinct, deterministic peer id from a single byte.
    fn peer(n: u8) -> CantonId {
        CantonId::new(format!("p{n}"), Namespace::new([n; NAMESPACE_LENGTH]))
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_completed_advances_only_on_last_expected_peer(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);

        state.peer_completed(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_completed_does_not_advance_on_non_requires_peers_step(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1)],
            None,
        );

        // WaitPeers does not require peers, so a completion must not advance it.
        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_connected_advances_from_waiting_on_last_peer(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        // Duplicate connect from the same peer is deduped and must not count.
        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        state.peer_connected(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn connected_peers_is_the_progress_while_waiting(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1), peer(2), peer(3)],
            None,
        );

        state.peer_connected(peer(1)).await;
        state.peer_connected(peer(2)).await;

        // Two of three joined, so the run still waits — and `completed_peers`
        // is empty, because a waiting step carries no command for a peer to
        // complete. Reporting it as run progress is what showed "0 responded"
        // to an operator whose peers had in fact accepted.
        assert_eq!(state.current_step().await, TestStep::WaitPeers);
        assert!(state.completed_peers().await.is_empty());
        let joined = state.connected_peers().await;
        assert_eq!(joined.len(), 2);
        assert!(joined.contains(&peer(1)));
        assert!(joined.contains(&peer(2)));
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_connected_does_not_advance_when_not_waiting(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1)],
            None,
        );

        // Sign is not a waiting step, so a connect must not advance it.
        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn ignores_completion_from_unexpected_peer(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);

        // peer(9) is not in the expected set. Without the guard its insert would
        // make the completed count 2 == 2 and wrongly advance to Done.
        state.peer_completed(peer(9)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);

        // The last genuinely-expected peer still advances the workflow.
        state.peer_completed(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn ignores_connect_from_unexpected_peer(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        // peer(9) is not expected; it must neither count nor advance.
        state.peer_connected(peer(9)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        state.peer_connected(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn from_persisted_resumes_without_losing_progress(pool: SqlitePool) {
        // Resume mid-Sign with peer(1) already completed; only peer(2) remains.
        let state = WorkflowState::from_persisted(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            vec![peer(1)],
            None,
        );

        state.peer_completed(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn advance_step_at_terminal_is_noop(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Done,
            vec![peer(1)],
            None,
        );

        // Done has no successor, so advancing is a no-op.
        state.advance_step().await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_connected_advances_at_threshold(pool: SqlitePool) {
        // quorum 1 of 2: the first connect starts the workflow.
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1), peer(2)],
            Some(1),
        );

        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn signing_gate_advances_at_quorum_despite_connected_non_signer(pool: SqlitePool) {
        // Regression (#207): quorum 1, both peers connect, but peer(2) never
        // signs (connect-then-stall — crash or refusal). The run must still
        // advance once the quorum (peer(1)) has signed; a connected-but-silent
        // peer must not hold the gate open. M signatures satisfy an M-of-N party.
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            Some(1),
        );

        state.peer_connected(peer(1)).await;
        state.peer_connected(peer(2)).await; // connects, then stalls forever

        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn signing_gate_reevaluated_on_poll_after_restart(pool: SqlitePool) {
        // Regression (#207): the quorum was met before a restart (peer(1)
        // completed) but the advance never happened. On resume no fresh
        // completion arrives — the completed peer only re-polls — so the gate
        // must be re-evaluated on that poll rather than hanging.
        let state = WorkflowState::from_persisted(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            vec![peer(1)], // restored: peer(1) already completed pre-restart
            Some(1),
        );

        // A bare poll (no new completion) must trip the already-met gate.
        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn signing_gate_skips_absent_peer_at_quorum(pool: SqlitePool) {
        // quorum 1, peer(2) never connects → peer(1) signing is enough.
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            Some(1),
        );

        state.peer_connected(peer(1)).await;

        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn require_all_signing_gate_unchanged_with_connections(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_connected(peer(1)).await;
        state.peer_connected(peer(2)).await;

        state.peer_completed(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);

        state.peer_completed(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Done);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn start_threshold_above_peer_count_clamps_to_all(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1), peer(2)],
            Some(5),
        );

        state.peer_connected(peer(1)).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        state.peer_connected(peer(2)).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    fn unavailable(peers: &[u8]) -> HashMap<CantonId, String> {
        peers
            .iter()
            .map(|&n| (peer(n), format!("gave up: reason {n}")))
            .collect()
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_step_needing_every_peer_strands_on_one_unavailable_peer(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            None,
        );

        assert_eq!(
            state.stranded_by(&unavailable(&[2])).await,
            Some(("Sign", vec![(peer(2), "gave up: reason 2".to_string())]))
        );
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_quorum_step_strands_only_when_the_quorum_is_out_of_reach(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2), peer(3)],
            Some(2),
        );

        assert_eq!(state.stranded_by(&unavailable(&[3])).await, None);
        let (step, missing) = state
            .stranded_by(&unavailable(&[2, 3]))
            .await
            .expect("two of three out leaves one peer for a quorum of two");
        assert_eq!(step, "Sign");
        assert_eq!(
            missing.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
            vec![peer(2), peer(3)]
        );
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_peer_that_completed_the_step_still_counts(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::Sign,
            vec![peer(1), peer(2)],
            None,
        );

        state.peer_completed(peer(1)).await;
        assert_eq!(state.stranded_by(&unavailable(&[1])).await, None);
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn steps_that_wait_on_no_peer_completion_never_strand(pool: SqlitePool) {
        // WaitPeers waits on operators accepting invitations, at human pace;
        // Done waits on nobody.
        for step in [TestStep::WaitPeers, TestStep::Done] {
            let state = WorkflowState::new(
                pool.clone(),
                "test-run".to_string(),
                step,
                vec![peer(1)],
                None,
            );
            assert_eq!(state.stranded_by(&unavailable(&[1])).await, None);
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn advance_step_if_only_advances_from_expected(pool: SqlitePool) {
        let state = WorkflowState::new(
            pool,
            "test-run".to_string(),
            TestStep::WaitPeers,
            vec![peer(1)],
            None,
        );

        // Stale "from" (a step we're already past / not on): no-op. This is the
        // CAS guard that stops two concurrent peer events from double-advancing.
        state.advance_step_if(TestStep::Sign).await;
        assert_eq!(state.current_step().await, TestStep::WaitPeers);

        // Matching "from": advances exactly one step.
        state.advance_step_if(TestStep::WaitPeers).await;
        assert_eq!(state.current_step().await, TestStep::Sign);

        // A second call with the now-stale "from" must not advance again.
        state.advance_step_if(TestStep::WaitPeers).await;
        assert_eq!(state.current_step().await, TestStep::Sign);
    }

    /// The database stores each run's `current_step` name and `step_index`,
    /// and a resumed run reads the name back. These values must never move.
    #[test]
    fn persisted_step_names_and_indexes_are_pinned() {
        use crate::workflow::{
            AddPartyStep, ChangeThresholdStep, ContractsStep, DarsStep, KickStep, OnboardingStep,
            RotateKeyStep,
        };

        fn pinned<S: WorkflowStep>(expected: &[(S, &str)]) {
            assert_eq!(S::step_total(), expected.len() as i64);
            for (index, (step, name)) in expected.iter().enumerate() {
                assert_eq!(step.step_index(), index as i64, "{step:?}");
                assert_eq!(step.step_name(), *name, "{step:?}");
                assert_eq!(S::try_from_step_name(name), Some(*step), "{name}");
                let after = expected.get(index + 1).map(|(next, _)| *next);
                assert_eq!(step.next(), after, "{step:?}");
            }
            assert_eq!(S::try_from_step_name("NotAStep"), None);
            assert_eq!(S::try_from_step_name(""), None);
        }

        pinned(&[
            (OnboardingStep::WaitingForPeers, "WaitingForPeers"),
            (OnboardingStep::GenerateKeys, "GenerateKeys"),
            (OnboardingStep::CreateProposals, "CreateProposals"),
            (OnboardingStep::SignDns, "SignDns"),
            (OnboardingStep::SubmitDns, "SubmitDns"),
            (OnboardingStep::SignP2p, "SignP2p"),
            (OnboardingStep::SubmitFinal, "SubmitFinal"),
            (OnboardingStep::Complete, "Complete"),
        ]);
        pinned(&[
            (KickStep::WaitingForPeers, "WaitingForPeers"),
            (KickStep::ExportState, "ExportState"),
            (KickStep::CreateProposals, "CreateProposals"),
            (KickStep::SignProposals, "SignProposals"),
            (KickStep::SubmitKick, "SubmitKick"),
            (KickStep::RetireLegacyKeys, "RetireLegacyKeys"),
            (KickStep::Complete, "Complete"),
        ]);
        pinned(&[
            (ContractsStep::WaitingForPeers, "WaitingForPeers"),
            (ContractsStep::PrepareSubmissions, "PrepareSubmissions"),
            (ContractsStep::SignSubmissions, "SignSubmissions"),
            (ContractsStep::ExecuteSubmissions, "ExecuteSubmissions"),
            (ContractsStep::Complete, "Complete"),
        ]);
        pinned(&[
            (DarsStep::WaitingForPeers, "WaitingForPeers"),
            (DarsStep::LoadDars, "LoadDars"),
            (DarsStep::UploadDars, "UploadDars"),
            (DarsStep::Complete, "Complete"),
        ]);
        pinned(&[
            (AddPartyStep::WaitingForPeers, "WaitingForPeers"),
            (AddPartyStep::GenerateNewMemberKeys, "GenerateNewMemberKeys"),
            (AddPartyStep::ExportState, "ExportState"),
            (AddPartyStep::CreateProposals, "CreateProposals"),
            (AddPartyStep::SignProposals, "SignProposals"),
            (AddPartyStep::SubmitProposals, "SubmitProposals"),
            (AddPartyStep::SyncAcs, "SyncAcs"),
            (
                AddPartyStep::PrepareClearOnboarding,
                "PrepareClearOnboarding",
            ),
            (
                AddPartyStep::ProposeClearOnboarding,
                "ProposeClearOnboarding",
            ),
            (AddPartyStep::PrepareClearSign, "PrepareClearSign"),
            (AddPartyStep::SignClearOnboarding, "SignClearOnboarding"),
            (AddPartyStep::SubmitClearOnboarding, "SubmitClearOnboarding"),
            (AddPartyStep::RetireLegacyKeys, "RetireLegacyKeys"),
            (AddPartyStep::Complete, "Complete"),
        ]);
        pinned(&[
            (ChangeThresholdStep::WaitingForPeers, "WaitingForPeers"),
            (ChangeThresholdStep::ExportState, "ExportState"),
            (ChangeThresholdStep::CreateProposals, "CreateProposals"),
            (ChangeThresholdStep::SignProposals, "SignProposals"),
            (ChangeThresholdStep::Submit, "Submit"),
            (ChangeThresholdStep::RetireLegacyKeys, "RetireLegacyKeys"),
            (ChangeThresholdStep::Complete, "Complete"),
        ]);
        pinned(&[
            (RotateKeyStep::WaitingForPeers, "WaitingForPeers"),
            (RotateKeyStep::GenerateKey, "GenerateKey"),
            (RotateKeyStep::CreateProposal, "CreateProposal"),
            (RotateKeyStep::SignProposal, "SignProposal"),
            (RotateKeyStep::Submit, "Submit"),
            (RotateKeyStep::RetireLegacyKeys, "RetireLegacyKeys"),
            (RotateKeyStep::RecordKey, "RecordKey"),
            (RotateKeyStep::Complete, "Complete"),
        ]);
    }
}
