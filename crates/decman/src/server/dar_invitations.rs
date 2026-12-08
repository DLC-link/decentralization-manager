//! Delivery, status queries, resend, and restart reconciliation of DAR
//! invitations.
//!
//! The coordinator records each send attempt per recipient. After a restart
//! it asks each waiting recipient what it did with the invitation, and it
//! resends only when the recipient confirms that it holds no record. A
//! recipient that cannot answer, or whose pruned history could hide an
//! answer, stays unknown, and the operator decides whether to resend.

use std::{collections::HashMap, time::Duration};

use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::{
    canton_id::CantonId,
    config::{NetworkConfig, NodeConfig},
    db::schema::SchemaRead,
    error::Result,
    noise::{Message, MessageType, NoiseKeypair, parse_public_key, send_noise_message},
    server::{
        DarsInvitePayload, InvitationAcceptance, InvitationRecipient, InvitationResendOutcome,
        InvitationResendResponse, InvitationResendResult, InvitationStatusQuery,
        InvitationStatusReply, PendingInvitation, WorkflowInstance, WorkflowKind, WorkflowProgress,
        WorkflowRegistry, WorkflowRole, WorkflowRun,
    },
    workflow::{DarsConfig, DarsStep, dars::recipients, state::WorkflowStep},
};

/// How far the receiver's history must reach back before the coordinator's
/// run start for the receiver to report absence. The two clocks belong to
/// different nodes, so the margin absorbs any skew between them.
pub(crate) const ABSENCE_CLOCK_MARGIN_SECS: i64 = 24 * 60 * 60;

/// How long startup waits before it reconciles, so the node finishes coming
/// up first.
const RECONCILE_START_DELAY: Duration = Duration::from_secs(10);

/// The outcome of one invitation send.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Delivery {
    Delivered,
    /// The recipient refused new work. Only receivers that predate
    /// concurrent workflows answer this.
    Busy,
    Failed(String),
}

/// Why a resend did not run.
#[derive(Debug)]
pub(crate) enum ResendRefusal {
    NotFound(String),
    Conflict(String),
    Internal(String),
}

/// The invitation of a DAR run. A resend rebuilds it from the run's config,
/// so it carries the same run instance and the receiver keys it the same.
pub(crate) fn dars_invite_message(config: &DarsConfig) -> Result<Message> {
    let payload = DarsInvitePayload {
        dar_filenames: config
            .dar_files
            .iter()
            .map(|f| f.filename.clone())
            .collect(),
        // Pin the content, not just the name: the invitation the operator
        // sees carries the hash of the exact bytes the peers will be asked to
        // upload and vet.
        dar_hashes: config.dar_files.iter().map(|f| f.hash.clone()).collect(),
        // Carry the member set so the peer card shows the same participant
        // list the coordinator shows.
        participants: config.peer_ids.clone(),
        workflow_instance: Some(config.instance_name.clone()),
    };
    Ok(Message::new(
        MessageType::InviteDars,
        serde_json::to_vec(&payload)?,
    ))
}

/// What a coordinator needs to reach its peers.
pub(crate) struct Sender {
    config: NodeConfig,
    keypair: NoiseKeypair,
    network: NetworkConfig,
}

impl Sender {
    pub(crate) async fn load(config: &NodeConfig, db: &SqlitePool) -> Result<Self> {
        Ok(Self {
            config: config.clone(),
            keypair: NoiseKeypair::from_file(&config.key_file_path()).await?,
            network: NetworkConfig::from_peers(db.get_all_peers().await?),
        })
    }

    async fn send(
        &self,
        peer_id: &CantonId,
        message: &Message,
    ) -> std::result::Result<Vec<u8>, String> {
        let peer = self
            .network
            .peers
            .iter()
            .find(|p| &p.participant_id == peer_id)
            .ok_or_else(|| "the peer is not in the network config".to_string())?;
        if peer.public_key.is_empty() {
            return Err("the peer has no public key configured".to_string());
        }
        let public_key = parse_public_key(&peer.public_key)
            .map_err(|e| format!("the peer's public key is invalid: {e}"))?;
        let psk = self.keypair.derive_psk(&public_key);
        let identity = self.config.participant_id().to_string();
        send_noise_message(&peer.address, peer.port, &psk, identity.as_bytes(), message)
            .await
            .map(|reply| reply.to_vec())
            .map_err(|e| e.to_string())
    }

    /// Send `invite` to `peer_id` and record the outcome on the run.
    pub(crate) async fn deliver(
        &self,
        db: &SqlitePool,
        instance_name: &str,
        peer_id: &CantonId,
        invite: &Message,
    ) -> Delivery {
        tracing::info!("Sending DARs invite for run {instance_name} to {peer_id}");
        let delivery = match self.send(peer_id, invite).await {
            Ok(reply) => match Message::from_bytes(&reply) {
                Ok(msg) if msg.msg_type == MessageType::Ack => Delivery::Delivered,
                Ok(msg) if msg.msg_type == MessageType::Busy => Delivery::Busy,
                Ok(msg) => Delivery::Failed(format!(
                    "the peer answered {:?} instead of Ack",
                    msg.msg_type
                )),
                Err(_) => Delivery::Failed("the peer sent an unreadable reply".to_string()),
            },
            Err(e) => Delivery::Failed(e),
        };
        let outcome = match &delivery {
            Delivery::Delivered => Ok(()),
            Delivery::Busy => Err("the peer is busy with another workflow"),
            Delivery::Failed(reason) => Err(reason.as_str()),
        };
        match outcome {
            Ok(()) => {
                tracing::info!("Peer {peer_id} acknowledged the DARs invite for {instance_name}")
            }
            Err(reason) => tracing::warn!(
                "DARs invite for run {instance_name} did not reach {peer_id}: {reason}"
            ),
        }
        if let Err(e) =
            recipients::record_attempt(db, instance_name, peer_id, outcome, unix_now()).await
        {
            tracing::warn!(
                "Could not record the DARs invite to {peer_id} for {instance_name}: {e}"
            );
        }
        delivery
    }

    /// Ask `peer_id` what it did with the invitation. Any failure, and any
    /// answer an older receiver gives, is unknown.
    pub(crate) async fn query(
        &self,
        peer_id: &CantonId,
        query: &InvitationStatusQuery,
    ) -> InvitationAcceptance {
        let payload = match serde_json::to_vec(query) {
            Ok(payload) => payload,
            Err(e) => {
                tracing::warn!("Could not encode the invitation status query: {e}");
                return InvitationAcceptance::Unknown;
            }
        };
        let message = Message::new(MessageType::QueryInvitationStatus, payload);
        let reply = match self.send(peer_id, &message).await {
            Ok(reply) => reply,
            Err(e) => {
                tracing::warn!(
                    "Could not ask {peer_id} about the invitation for {}: {e}",
                    query.workflow_instance
                );
                return InvitationAcceptance::Unknown;
            }
        };
        parse_status_reply(&reply)
    }
}

fn parse_status_reply(reply: &[u8]) -> InvitationAcceptance {
    match Message::from_bytes(reply) {
        Ok(msg) if msg.msg_type == MessageType::InvitationStatus => {
            serde_json::from_slice::<InvitationStatusReply>(&msg.payload)
                .map_or(InvitationAcceptance::Unknown, |r| r.status)
        }
        _ => InvitationAcceptance::Unknown,
    }
}

/// The receiver's answer to a `QueryInvitationStatus` from
/// `coordinator_pubkey`, the authenticated sender.
pub(crate) async fn answer_status_query(
    db: &SqlitePool,
    pending: &RwLock<Vec<PendingInvitation>>,
    coordinator_pubkey: Option<&str>,
    payload: &[u8],
) -> Message {
    let query = serde_json::from_slice::<InvitationStatusQuery>(payload);
    let status = match (coordinator_pubkey, query) {
        // Only DAR runs record their recipients, so only they are queried.
        (Some(_), Ok(query)) if query.kind != WorkflowKind::Dars => {
            tracing::warn!(
                "Refused an invitation status query for a {:?} run",
                query.kind
            );
            InvitationAcceptance::Unknown
        }
        (Some(pubkey), Ok(query)) => {
            let held_in_memory = pending.read().await.iter().any(|i| {
                i.coordinator_pubkey == pubkey
                    && i.workflow_instance.as_deref() == Some(query.workflow_instance.as_str())
            });
            receiver_status(db, pubkey, &query, held_in_memory)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        "Could not read the invitation status of {}: {e}",
                        query.workflow_instance
                    );
                    InvitationAcceptance::Unknown
                })
        }
        (None, _) => InvitationAcceptance::Unknown,
        (Some(_), Err(e)) => {
            tracing::warn!("Unreadable invitation status query: {e}");
            InvitationAcceptance::Unknown
        }
    };
    let reply = serde_json::to_vec(&InvitationStatusReply { status }).unwrap_or_default();
    Message::new(MessageType::InvitationStatus, reply)
}

/// What this node, as a receiver, did with the invitation of the
/// coordinator's run.
///
/// A peer run proves acceptance, and it outlives the pruned invitation
/// history. Absence is reported only when the history provably reaches back
/// past the run's start.
pub(crate) async fn receiver_status(
    db: &SqlitePool,
    coordinator_pubkey: &str,
    query: &InvitationStatusQuery,
    held_in_memory: bool,
) -> Result<InvitationAcceptance> {
    let runs: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM workflow_runs
         WHERE role = ? AND coordinator_pubkey = ? AND coordinator_instance = ?",
    )
    .bind(WorkflowRole::Peer.as_str())
    .bind(coordinator_pubkey)
    .bind(&query.workflow_instance)
    .fetch_all(db)
    .await?;
    if !runs.is_empty() {
        let cancelled = WorkflowProgress::Cancelled.as_str();
        return Ok(if runs.iter().all(|s| s == cancelled) {
            InvitationAcceptance::Cancelled
        } else {
            InvitationAcceptance::Accepted
        });
    }

    let invitation: Option<String> = sqlx::query_scalar(
        "SELECT status FROM pending_invitations
         WHERE coordinator_pubkey = ? AND workflow_instance = ?
         ORDER BY status = 'pending' LIMIT 1",
    )
    .bind(coordinator_pubkey)
    .bind(&query.workflow_instance)
    .fetch_optional(db)
    .await?;
    match invitation.as_deref() {
        Some("accepted") => return Ok(InvitationAcceptance::Accepted),
        Some("declined") => return Ok(InvitationAcceptance::Declined),
        Some(_) => return Ok(InvitationAcceptance::Pending),
        None if held_in_memory => return Ok(InvitationAcceptance::Pending),
        None => {}
    }

    let complete_after: Option<i64> =
        sqlx::query_scalar("SELECT complete_after FROM invitation_history_floor WHERE id = 1")
            .fetch_optional(db)
            .await?;
    Ok(if history_covers(complete_after, query.created_at) {
        InvitationAcceptance::Absent
    } else {
        InvitationAcceptance::Unknown
    })
}

/// Whether the handled history holds every answer to an invitation of a run
/// created at `created_at`.
///
/// The history may lack an answer given at or before `complete_after`. The
/// migration sets it to the upgrade time, because older builds deleted
/// answers. A prune or a replacement of an answered invitation moves it
/// forward. Without the record, nothing proves absence.
pub(crate) fn history_covers(complete_after: Option<i64>, created_at: i64) -> bool {
    complete_after.is_some_and(|after| after.saturating_add(ABSENCE_CLOCK_MARGIN_SECS) < created_at)
}

/// Resend the invitation of a DAR run to every recipient that has not
/// joined and has not answered for good.
///
/// The coordinator first asks each recipient about the invitation, as restart
/// reconciliation does. A receiver acknowledges a resend that it ignores, so
/// without the query a lost decline would read as a pending invitation. A
/// recipient that still holds the invitation, or that answered, gets nothing.
/// A recipient that reports absence or unknown status gets the invitation:
/// the operator asked for the resend. The invitation keeps the run instance,
/// so a receiver that holds it replaces it in place.
pub(crate) async fn resend(
    db: &SqlitePool,
    config: &NodeConfig,
    workflows: &WorkflowRegistry,
    instance_name: &str,
) -> std::result::Result<InvitationResendResponse, ResendRefusal> {
    let internal = |e: anyhow::Error| ResendRefusal::Internal(format!("{e:#}"));
    let run = db
        .get_workflow_run(instance_name)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            ResendRefusal::NotFound(format!("workflow run {instance_name} not found"))
        })?;
    if run.kind != WorkflowKind::Dars || run.role != WorkflowRole::Coordinator {
        return Err(ResendRefusal::Conflict(format!(
            "Run {instance_name} is not a DAR distribution coordinated by this node"
        )));
    }
    let Some(instance) = workflows.get(instance_name) else {
        return Err(ResendRefusal::Conflict(format!(
            "Run {instance_name} is not active on this node"
        )));
    };
    let _sending = instance.invitation_send.lock().await;
    let run = waiting_run(db, instance_name)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            ResendRefusal::Conflict(format!(
                "Run {instance_name} no longer waits for its peers, so it sends no invitations"
            ))
        })?;
    let dars: DarsConfig = serde_json::from_str(&run.config_json)
        .map_err(|e| ResendRefusal::Internal(format!("The run's config does not parse: {e}")))?;
    let invite = dars_invite_message(&dars).map_err(internal)?;
    let sender = Sender::load(config, db).await.map_err(internal)?;
    let query = InvitationStatusQuery {
        kind: WorkflowKind::Dars,
        workflow_instance: instance_name.to_string(),
        created_at: run.created_at,
    };

    let records = records_by_peer(db, instance_name).await.map_err(internal)?;
    let joined = joined_peers(workflows, instance_name).await;
    let mut results = Vec::with_capacity(run.expected_peers.len());
    let mut waiting = true;
    for peer in &run.expected_peers {
        let outcome = if !waiting {
            InvitationResendOutcome::NotSent
        } else if joined.contains(peer) {
            InvitationResendOutcome::Joined
        } else if records.get(peer).is_some_and(|r| r.acceptance.is_final()) {
            InvitationResendOutcome::Answered
        } else {
            let status = sender.query(peer, &query).await;
            recipients::record_acceptance(db, instance_name, peer, status, unix_now())
                .await
                .map_err(internal)?;
            if status.is_final() {
                InvitationResendOutcome::Answered
            } else if status == InvitationAcceptance::Pending {
                InvitationResendOutcome::StillPending
            } else if waiting_run(db, instance_name)
                .await
                .map_err(internal)?
                .is_none()
            {
                waiting = false;
                InvitationResendOutcome::NotSent
            } else {
                match sender.deliver(db, instance_name, peer, &invite).await {
                    Delivery::Delivered => InvitationResendOutcome::Delivered,
                    Delivery::Busy | Delivery::Failed(_) => InvitationResendOutcome::Failed,
                }
            }
        };
        results.push(InvitationResendResult {
            participant_id: peer.clone(),
            outcome,
        });
    }
    Ok(InvitationResendResponse {
        recipients: recipients::list(db, instance_name)
            .await
            .map_err(internal)?,
        results,
    })
}

/// Reconcile every DAR run this node coordinates that waits for its peers.
/// Startup calls this once the runs are resumed.
pub(crate) async fn reconcile_waiting_runs(
    db: SqlitePool,
    config: NodeConfig,
    workflows: WorkflowRegistry,
) {
    tokio::time::sleep(RECONCILE_START_DELAY).await;
    let runs = match db.get_in_progress_workflow_runs().await {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!("Could not load the DAR runs to reconcile their invitations: {e}");
            return;
        }
    };
    for run in runs.iter().filter(|r| is_waiting_dars_coordinator(r)) {
        let Some(instance) = workflows.get(&run.instance_name) else {
            tracing::warn!(
                "Skipped invitation reconciliation of {}: the run is not active",
                run.instance_name
            );
            continue;
        };
        reconcile_run(&db, &config, &workflows, &instance).await;
    }
}

/// Ask each waiting recipient of one run about its invitation, record the
/// answer, and resend only to a recipient that confirms absence.
pub(crate) async fn reconcile_run(
    db: &SqlitePool,
    config: &NodeConfig,
    workflows: &WorkflowRegistry,
    instance: &WorkflowInstance,
) {
    let instance_name = instance.instance_name.as_str();
    let _sending = instance.invitation_send.lock().await;
    if let Err(e) = try_reconcile_run(db, config, workflows, instance_name).await {
        tracing::warn!("Invitation reconciliation of {instance_name} stopped: {e:#}");
    }
}

async fn try_reconcile_run(
    db: &SqlitePool,
    config: &NodeConfig,
    workflows: &WorkflowRegistry,
    instance_name: &str,
) -> Result {
    let Some(run) = waiting_run(db, instance_name).await? else {
        return Ok(());
    };
    let dars: DarsConfig = serde_json::from_str(&run.config_json)?;
    let invite = dars_invite_message(&dars)?;
    let sender = Sender::load(config, db).await?;
    // A run that predates the records has none: nothing says what happened.
    recipients::seed(
        db,
        instance_name,
        &run.expected_peers,
        crate::server::InvitationDelivery::Unknown,
        unix_now(),
    )
    .await?;
    let records = records_by_peer(db, instance_name).await?;
    let joined = joined_peers(workflows, instance_name).await;
    let query = InvitationStatusQuery {
        kind: WorkflowKind::Dars,
        workflow_instance: instance_name.to_string(),
        created_at: run.created_at,
    };

    for peer in &run.expected_peers {
        let answered = records.get(peer).is_some_and(|r| r.acceptance.is_final());
        if answered || joined.contains(peer) {
            continue;
        }
        let status = sender.query(peer, &query).await;
        recipients::record_acceptance(db, instance_name, peer, status, unix_now()).await?;
        match status {
            InvitationAcceptance::Absent => {
                // The cancel path takes the same lock, so a run still in
                // progress here is not cancelled before this send lands.
                if waiting_run(db, instance_name).await?.is_none() {
                    return Ok(());
                }
                tracing::info!("Peer {peer} holds no invitation for {instance_name}; resending");
                sender.deliver(db, instance_name, peer, &invite).await;
            }
            InvitationAcceptance::Unknown => tracing::warn!(
                "Cannot confirm that {peer} holds the invitation for {instance_name}. Resend it \
                 from the run card if the peer has no invitation."
            ),
            other => tracing::info!(
                "Peer {peer} reports the invitation for {instance_name} as {}",
                other.as_str()
            ),
        }
    }
    Ok(())
}

fn is_waiting_dars_coordinator(run: &WorkflowRun) -> bool {
    run.kind == WorkflowKind::Dars
        && run.role == WorkflowRole::Coordinator
        && run.status == WorkflowProgress::InProgress
        && run.current_step == DarsStep::WaitingForPeers.step_name()
}

/// The run, re-read, while it is still in progress and waiting for its peers.
async fn waiting_run(db: &SqlitePool, instance_name: &str) -> Result<Option<WorkflowRun>> {
    Ok(db
        .get_workflow_run(instance_name)
        .await?
        .filter(is_waiting_dars_coordinator))
}

async fn records_by_peer(
    db: &SqlitePool,
    instance_name: &str,
) -> Result<HashMap<CantonId, InvitationRecipient>> {
    Ok(recipients::list(db, instance_name)
        .await?
        .into_iter()
        .map(|r| (r.participant_id.clone(), r))
        .collect())
}

async fn joined_peers(
    workflows: &WorkflowRegistry,
    instance_name: &str,
) -> std::collections::HashSet<CantonId> {
    match workflows.route(instance_name) {
        Some(active) => active.connected_peers().await,
        None => Default::default(),
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
#[path = "dar_invitations_tests.rs"]
mod tests;
