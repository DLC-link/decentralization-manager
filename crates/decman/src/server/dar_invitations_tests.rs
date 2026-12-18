//! A coordinator and a receiver, each with its own database and Noise
//! listener, talk over localhost. Restarts close and reopen the databases
//! and rebuild every in-memory structure.

use std::{collections::HashMap, path::Path, sync::Arc};

use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock, mpsc},
};

use super::*;
use crate::{
    config::Peer,
    db::{
        MIGRATOR,
        schema::{Commitable, SchemaWrite},
    },
    noise::server::{ActiveWorkflow, NoiseServer},
    server::{
        InvitationDelivery, InvitationOutcome,
        handlers::MAX_HANDLED_INVITATIONS,
        peer_listener::{WorkflowTriggers, handle_incoming_connection},
        peer_status::LastSeen,
    },
    workflow::DarListing,
};

const RUN: &str = "dars-distribute-1000";
const DAR: &[u8] = b"dar bytes";

/// A node with its own data directory and Noise key.
struct Node {
    root: tempfile::TempDir,
    config: NodeConfig,
    keys: NoiseKeypair,
}

impl Node {
    async fn new(name: &str, fill: char) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut config = NodeConfig::default().with_root_dir(root.path());
        let id = format!("{name}::1220{}", fill.to_string().repeat(64));
        config.node.participant_id = Some(CantonId::parse(&id)?);
        let keys = NoiseKeypair::generate();
        tokio::fs::create_dir_all(config.data_dir()).await?;
        keys.save_to_file(config.key_file_path()).await?;
        let node = Self { root, config, keys };
        let db = open_db(&node.db_path()).await?;
        trust_history(&db).await?;
        db.close().await;
        Ok(node)
    }

    fn id(&self) -> CantonId {
        self.config.participant_id().clone()
    }

    fn as_peer(&self, port: u16) -> Peer {
        Peer {
            participant_id: self.id(),
            name: "test node".into(),
            address: "127.0.0.1".into(),
            port,
            public_key: self.keys.public_key_hex(),
            party: None,
        }
    }

    fn db_path(&self) -> std::path::PathBuf {
        self.root.path().join("node.db")
    }
}

async fn open_db(path: &Path) -> Result<SqlitePool> {
    let db = crate::db::connect(path).await?;
    MIGRATOR.run(&db).await?;
    Ok(db)
}

async fn insert_peer(db: &SqlitePool, peer: &Peer) -> Result {
    let mut tx = db.begin_transaction().await?;
    tx.insert_peer(peer).await?;
    Commitable::commit(tx).await
}

async fn set_peer_port(db: &SqlitePool, peer: &CantonId, port: u16) -> Result {
    sqlx::query("UPDATE peers SET port = ? WHERE participant_id = ?")
        .bind(i64::from(port))
        .bind(peer.to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// A running receiver: its database and its listener.
struct Receiver {
    db: SqlitePool,
    pending: Arc<RwLock<Vec<PendingInvitation>>>,
    port: u16,
    listener: tokio::task::JoinHandle<()>,
}

impl Receiver {
    /// Start the receiver from what its database holds, as a restart does.
    async fn start(node: &Node, coordinator: &Node) -> Result<Self> {
        let db = open_db(&node.db_path()).await?;
        if db
            .get_peer_by_public_key(&coordinator.keys.public_key_hex())
            .await?
            .is_none()
        {
            insert_peer(&db, &coordinator.as_peer(1)).await?;
        }
        let pending = Arc::new(RwLock::new(db.get_all_pending_invitations().await?));
        let (port, listener) = serve(node, &db, pending.clone(), WorkflowRegistry::new()).await?;
        Ok(Self {
            db,
            pending,
            port,
            listener,
        })
    }

    async fn stop(self) {
        self.listener.abort();
        self.db.close().await;
    }

    /// The invitation rows this receiver holds for the run, as (status, count).
    async fn invitations(&self) -> Result<Vec<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT status, COUNT(*) FROM pending_invitations
             WHERE workflow_instance = ? GROUP BY status ORDER BY status",
        )
        .bind(RUN)
        .fetch_all(&self.db)
        .await?)
    }

    async fn cards(&self) -> usize {
        self.pending
            .read()
            .await
            .iter()
            .filter(|i| i.workflow_instance.as_deref() == Some(RUN))
            .count()
    }

    /// The receiver accepted the run: its invitation is history, and it runs
    /// its side of the run.
    async fn accept(&self, coordinator: &Node) -> Result {
        let id = self.invitation_id().await?;
        let mut tx = self.db.begin_transaction().await?;
        assert!(
            tx.mark_invitation_handled(&id, InvitationOutcome::Accepted, 1)
                .await?
        );
        Commitable::commit(tx).await?;
        self.pending.write().await.retain(|i| i.id != id);
        insert_peer_run(&self.db, coordinator, "inprogress").await
    }

    async fn invitation_id(&self) -> Result<String> {
        Ok(
            sqlx::query_scalar("SELECT id FROM pending_invitations WHERE workflow_instance = ?")
                .bind(RUN)
                .fetch_one(&self.db)
                .await?,
        )
    }
}

/// Run `node`'s Noise listener on a free port.
async fn serve(
    node: &Node,
    db: &SqlitePool,
    pending: Arc<RwLock<Vec<PendingInvitation>>>,
    workflows: WorkflowRegistry,
) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port();
    let keypair = Arc::new(NoiseKeypair::from_file(node.config.key_file_path()).await?);
    let triggers = WorkflowTriggers {
        pending_invitations: pending,
        config: node.config.clone(),
        peer_chunk_cache: Arc::new(Mutex::new(HashMap::new())),
        db: db.clone(),
        party_credentials: Arc::new(RwLock::new(Vec::new())),
        workflows,
        peer_job_sender: mpsc::unbounded_channel().0,
    };
    let last_seen: LastSeen = Arc::new(RwLock::new(HashMap::new()));
    let self_id = node.id();
    let listener_db = db.clone();
    let listener = tokio::spawn(async move {
        while let Ok((socket, address)) = socket.accept().await {
            tokio::spawn(handle_incoming_connection(
                socket,
                address,
                keypair.clone(),
                listener_db.clone(),
                self_id.clone(),
                triggers.clone(),
                last_seen.clone(),
            ));
        }
    });
    Ok((port, listener))
}

async fn insert_peer_run(db: &SqlitePool, coordinator: &Node, status: &str) -> Result {
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, coordinator_pubkey, coordinator_instance, expected_peers_json,
          completed_peers_json, created_at, updated_at)
         VALUES (?, ?, ?, ?, 'Active', 0, 4, '{}', ?, ?, '[]', '[]', 1, 1)",
    )
    .bind(format!("peer-dars-{RUN}"))
    .bind(WorkflowKind::Dars.as_str())
    .bind(WorkflowRole::Peer.as_str())
    .bind(status)
    .bind(coordinator.keys.public_key_hex())
    .bind(RUN)
    .execute(db)
    .await?;
    Ok(())
}

/// Record that the receiver's history holds every answer it ever gave, as on
/// a node that started on this build.
async fn trust_history(db: &SqlitePool) -> Result {
    sqlx::query("UPDATE invitation_history_floor SET complete_after = 0")
        .execute(db)
        .await?;
    Ok(())
}

async fn complete_after(db: &SqlitePool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT complete_after FROM invitation_history_floor")
            .fetch_one(db)
            .await?,
    )
}

/// Fill the receiver's handled history past its cap with answers given at
/// `handled_at`, and prune it, so the prune removes one answer.
async fn prune_history(db: &SqlitePool, handled_at: i64) -> Result {
    for n in 0..=MAX_HANDLED_INVITATIONS {
        sqlx::query(
            "INSERT INTO pending_invitations
             (id, invitation_type, coordinator_pubkey, received_at, status, handled_at)
             VALUES (?, 'Dars', 'other', ?, 'accepted', ?)",
        )
        .bind(format!("old-{n}"))
        .bind(handled_at)
        .bind(handled_at)
        .execute(db)
        .await?;
    }
    let mut tx = db.begin_transaction().await?;
    assert_eq!(
        tx.prune_handled_invitations(MAX_HANDLED_INVITATIONS)
            .await?,
        1
    );
    Commitable::commit(tx).await
}

/// The coordinator's DAR run, waiting for `receiver`, created at `created_at`.
async fn insert_coordinator_run(
    db: &SqlitePool,
    receiver: &CantonId,
    status: &str,
    created_at: i64,
) -> Result {
    let config = DarsConfig {
        dar_files: vec![DarListing::of("app.dar", DAR)],
        instance_name: RUN.into(),
        peer_ids: vec![receiver.clone()],
    };
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
         VALUES (?, ?, ?, ?, 'WaitingForPeers', 0, 4, ?, ?, '[]', ?, ?)",
    )
    .bind(RUN)
    .bind(WorkflowKind::Dars.as_str())
    .bind(WorkflowRole::Coordinator.as_str())
    .bind(status)
    .bind(serde_json::to_string(&config)?)
    .bind(serde_json::to_string(&[receiver])?)
    .bind(created_at)
    .bind(created_at)
    .execute(db)
    .await?;
    Ok(())
}

/// A coordinator process: the run is registered, as `respawn_coordinator`
/// registers it on startup.
fn start_coordinator() -> (WorkflowRegistry, Arc<WorkflowInstance>) {
    let workflows = WorkflowRegistry::new();
    let instance = WorkflowInstance::new(RUN.into(), WorkflowKind::Dars, WorkflowRole::Coordinator);
    assert!(workflows.insert(instance.clone()));
    (workflows, instance)
}

async fn only_record(db: &SqlitePool) -> Result<InvitationRecipient> {
    let mut records = recipients::list(db, RUN).await?;
    assert_eq!(records.len(), 1, "{records:?}");
    Ok(records.remove(0))
}

async fn resend_ok(
    db: &SqlitePool,
    coordinator: &Node,
    workflows: &WorkflowRegistry,
) -> Result<InvitationResendResponse> {
    resend(db, &coordinator.config, workflows, RUN)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))
}

fn outcome_of(response: &InvitationResendResponse, peer: &CantonId) -> InvitationResendOutcome {
    response
        .results
        .iter()
        .find(|r| &r.participant_id == peer)
        .map(|r| r.outcome)
        .expect("a result for the peer")
}

/// Send the run's invitation as the coordinator's launch does.
async fn send_invite(db: &SqlitePool, coordinator: &Node, receiver: &CantonId) -> Result<Delivery> {
    let run = db.get_workflow_run(RUN).await?.expect("run");
    let config: DarsConfig = serde_json::from_str(&run.config_json)?;
    let sender = Sender::load(&coordinator.config, db).await?;
    Ok(sender
        .deliver(db, RUN, receiver, &dars_invite_message(&config)?)
        .await)
}

/// The launch cannot reach the receiver. The record keeps the error, and the
/// card warns. After a coordinator restart, the receiver confirms it holds
/// nothing, so reconciliation resends, and the delivery clears the error.
#[sqlx::test(migrations = "./migrations")]
async fn a_failed_delivery_is_resent_after_a_coordinator_restart(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let closed = TcpListener::bind("127.0.0.1:0").await?;
    let closed_port = closed.local_addr()?.port();
    drop(closed);
    insert_peer(&db, &node.as_peer(closed_port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    recipients::seed(&db, RUN, &[node.id()], InvitationDelivery::NotSent, 1).await?;

    assert!(matches!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Failed(_)
    ));
    let failed = only_record(&db).await?;
    assert_eq!(failed.delivery, InvitationDelivery::Failed);
    assert!(failed.last_error.is_some());
    assert!(failed.needs_attention());

    let receiver = Receiver::start(&node, &coordinator).await?;
    set_peer_port(&db, &node.id(), receiver.port).await?;
    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;

    let delivered = only_record(&db).await?;
    assert_eq!(delivered.delivery, InvitationDelivery::Delivered);
    assert_eq!(delivered.acceptance, InvitationAcceptance::Pending);
    assert_eq!(delivered.last_error, None);
    assert_eq!(delivered.attempts, 2);
    assert!(!delivered.needs_attention());
    assert_eq!(receiver.invitations().await?, vec![("pending".into(), 1)]);
    assert_eq!(receiver.cards().await, 1);
    receiver.stop().await;
    Ok(())
}

/// The receiver restarts with the invitation pending. After a coordinator
/// restart, the receiver still reports it pending, and nothing is resent.
#[sqlx::test(migrations = "./migrations")]
async fn a_pending_invitation_survives_both_restarts_without_a_resend(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );
    receiver.stop().await;

    let receiver = Receiver::start(&node, &coordinator).await?;
    set_peer_port(&db, &node.id(), receiver.port).await?;
    assert_eq!(receiver.cards().await, 1);
    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;

    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Pending);
    assert_eq!(record.delivery, InvitationDelivery::Delivered);
    assert_eq!(record.attempts, 1);
    assert_eq!(receiver.invitations().await?, vec![("pending".into(), 1)]);
    receiver.stop().await;
    Ok(())
}

/// The receiver accepted, and newer answers pushed the invitation out of its
/// history. Its peer run still proves the acceptance, so reconciliation
/// records it and sends nothing.
#[sqlx::test(migrations = "./migrations")]
async fn an_accepted_run_with_pruned_history_is_not_resent(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let created_at = now_secs();
    {
        let receiver_db = open_db(&node.db_path()).await?;
        insert_peer_run(&receiver_db, &coordinator, "inprogress").await?;
        prune_history(&receiver_db, created_at + 60).await?;
        receiver_db.close().await;
    }
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", created_at).await?;

    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;

    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Accepted);
    assert_eq!(record.attempts, 0);
    assert!(receiver.invitations().await?.is_empty());
    assert_eq!(receiver.cards().await, 0);
    receiver.stop().await;
    Ok(())
}

/// The receiver holds no record, but its history is full of answers newer
/// than the run, so pruning may have removed this one. The status stays
/// unknown, nothing is resent, and the card asks the operator.
#[sqlx::test(migrations = "./migrations")]
async fn pruned_history_without_proof_stays_unknown(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let created_at = now_secs();
    {
        let receiver_db = open_db(&node.db_path()).await?;
        prune_history(&receiver_db, created_at + 60).await?;
        receiver_db.close().await;
    }
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", created_at).await?;

    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;

    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Unknown);
    assert_eq!(record.delivery, InvitationDelivery::Unknown);
    assert_eq!(record.attempts, 0);
    assert!(record.needs_attention());
    assert!(receiver.invitations().await?.is_empty());
    receiver.stop().await;
    Ok(())
}

/// A receiver that cannot answer stays unknown and gets no invitation.
#[sqlx::test(migrations = "./migrations")]
async fn an_unreachable_receiver_stays_unknown(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let closed = TcpListener::bind("127.0.0.1:0").await?;
    let closed_port = closed.local_addr()?.port();
    drop(closed);
    insert_peer(&db, &node.as_peer(closed_port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;

    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;

    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Unknown);
    assert_eq!(record.attempts, 0);
    Ok(())
}

/// An older receiver does not know the query: it answers with something
/// else, or with nothing.
#[test]
fn a_reply_without_a_status_is_unknown() {
    assert_eq!(
        parse_status_reply(&Message::new_empty(MessageType::Ack).to_bytes()),
        InvitationAcceptance::Unknown
    );
    assert_eq!(parse_status_reply(b""), InvitationAcceptance::Unknown);
    let garbled = Message::new(MessageType::InvitationStatus, b"{".to_vec()).to_bytes();
    assert_eq!(parse_status_reply(&garbled), InvitationAcceptance::Unknown);
}

/// A declined invitation is reported as declined and is not resent.
#[sqlx::test(migrations = "./migrations")]
async fn a_declined_invitation_is_not_resent(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );
    let id = receiver.invitation_id().await?;
    let mut tx = receiver.db.begin_transaction().await?;
    tx.mark_invitation_handled(&id, InvitationOutcome::Declined, 1)
        .await?;
    Commitable::commit(tx).await?;

    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;
    resend_ok(&db, &coordinator, &workflows).await?;

    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Declined);
    assert_eq!(record.attempts, 1);
    assert_eq!(receiver.invitations().await?, vec![("declined".into(), 1)]);
    receiver.stop().await;
    Ok(())
}

/// Resending twice leaves the receiver one pending invitation for the run.
/// The second resend finds the invitation pending and sends nothing.
#[sqlx::test(migrations = "./migrations")]
async fn repeated_resends_keep_one_invitation(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    let (workflows, _instance) = start_coordinator();

    for expected in [
        InvitationResendOutcome::Delivered,
        InvitationResendOutcome::StillPending,
    ] {
        let response = resend_ok(&db, &coordinator, &workflows).await?;
        assert_eq!(outcome_of(&response, &node.id()), expected);
        assert_eq!(
            response.recipients[0].delivery,
            InvitationDelivery::Delivered
        );
    }

    let record = only_record(&db).await?;
    assert_eq!(record.attempts, 1);
    assert_eq!(record.acceptance, InvitationAcceptance::Pending);
    assert_eq!(receiver.invitations().await?, vec![("pending".into(), 1)]);
    assert_eq!(receiver.cards().await, 1);
    receiver.stop().await;
    Ok(())
}

/// The receiver accepts while the coordinator still thinks the invitation is
/// pending. The resend asks first: the coordinator records the acceptance and
/// sends nothing, and the receiver shows no new card.
#[sqlx::test(migrations = "./migrations")]
async fn a_resend_after_acceptance_keeps_the_acceptance(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );
    receiver.accept(&coordinator).await?;

    let (workflows, _instance) = start_coordinator();
    let response = resend_ok(&db, &coordinator, &workflows).await?;

    assert_eq!(
        outcome_of(&response, &node.id()),
        InvitationResendOutcome::Answered
    );
    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Accepted);
    assert_eq!(record.attempts, 1);
    assert!(!record.needs_attention());
    assert_eq!(receiver.invitations().await?, vec![("accepted".into(), 1)]);
    assert_eq!(receiver.cards().await, 0);
    receiver.stop().await;
    Ok(())
}

/// The receiver answered the invitation without starting a run yet. A resend
/// still leaves the answer in place.
#[sqlx::test(migrations = "./migrations")]
async fn a_handled_invitation_never_becomes_pending_again(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );
    let id = receiver.invitation_id().await?;
    let mut tx = receiver.db.begin_transaction().await?;
    tx.mark_invitation_handled(&id, InvitationOutcome::Accepted, 1)
        .await?;
    Commitable::commit(tx).await?;
    receiver.pending.write().await.clear();

    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );

    assert_eq!(receiver.invitations().await?, vec![("accepted".into(), 1)]);
    assert_eq!(receiver.cards().await, 0);
    receiver.stop().await;
    Ok(())
}

/// A cancel holds the send lock while it records the cancellation. A resend
/// that waited for the lock finds the run cancelled and sends nothing.
#[sqlx::test(migrations = "./migrations")]
async fn a_resend_behind_a_cancel_sends_nothing(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    let (workflows, instance) = start_coordinator();

    let cancelling = instance.invitation_send.lock().await;
    let resending = {
        let db = db.clone();
        let config = coordinator.config.clone();
        let workflows = workflows.clone();
        tokio::spawn(async move { resend(&db, &config, &workflows, RUN).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    sqlx::query("UPDATE workflow_runs SET status = 'cancelled' WHERE instance_name = ?")
        .bind(RUN)
        .execute(&db)
        .await?;
    drop(cancelling);

    assert!(matches!(resending.await?, Err(ResendRefusal::Conflict(_))));
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;
    assert!(recipients::list(&db, RUN).await?.is_empty());
    assert!(receiver.invitations().await?.is_empty());
    receiver.stop().await;
    Ok(())
}

/// A resend for a run that is not active on this node is refused.
#[sqlx::test(migrations = "./migrations")]
async fn a_resend_needs_an_active_run(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    insert_peer(&db, &node.as_peer(1)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;

    let refusal = resend(&db, &coordinator.config, &WorkflowRegistry::new(), RUN).await;
    assert!(matches!(refusal, Err(ResendRefusal::Conflict(_))));
    let refusal = resend(
        &db,
        &coordinator.config,
        &WorkflowRegistry::new(),
        "missing",
    )
    .await;
    assert!(matches!(refusal, Err(ResendRefusal::NotFound(_))));
    Ok(())
}

/// A cancelled peer run is reported as cancelled.
#[sqlx::test(migrations = "./migrations")]
async fn a_cancelled_peer_run_reports_cancelled(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    trust_history(&db).await?;
    insert_peer_run(&db, &coordinator, "cancelled").await?;
    let query = InvitationStatusQuery {
        kind: WorkflowKind::Dars,
        workflow_instance: RUN.into(),
        created_at: now_secs(),
    };
    let status = receiver_status(&db, &coordinator.keys.public_key_hex(), &query, false).await?;
    assert_eq!(status, InvitationAcceptance::Cancelled);
    let other = receiver_status(&db, "another coordinator", &query, false).await?;
    assert_eq!(other, InvitationAcceptance::Absent);
    Ok(())
}

#[test]
fn history_proves_absence_only_for_runs_after_its_floor() {
    let created_at = 1_000_000;
    assert!(history_covers(
        Some(created_at - ABSENCE_CLOCK_MARGIN_SECS - 1),
        created_at
    ));
    assert!(!history_covers(
        Some(created_at - ABSENCE_CLOCK_MARGIN_SECS),
        created_at
    ));
    assert!(!history_covers(None, created_at));
}

fn absence_query(created_at: i64) -> InvitationStatusQuery {
    InvitationStatusQuery {
        kind: WorkflowKind::Dars,
        workflow_instance: RUN.into(),
        created_at,
    }
}

/// Older builds deleted answered invitations. An upgraded receiver therefore
/// proves absence only for runs that start after the upgrade.
#[sqlx::test(migrations = "./migrations")]
async fn an_upgraded_receiver_proves_absence_only_after_the_upgrade(db: SqlitePool) -> Result {
    let upgraded_at = complete_after(&db).await?;
    assert!(upgraded_at >= now_secs() - 60);
    let before = receiver_status(&db, "coordinator", &absence_query(now_secs()), false).await?;
    assert_eq!(before, InvitationAcceptance::Unknown);
    let after = upgraded_at + ABSENCE_CLOCK_MARGIN_SECS + 1;
    let after = receiver_status(&db, "coordinator", &absence_query(after), false).await?;
    assert_eq!(after, InvitationAcceptance::Absent);
    Ok(())
}

/// A prune records the newest answer that it deletes, whatever the number
/// of rows left.
#[sqlx::test(migrations = "./migrations")]
async fn a_prune_moves_the_history_floor(db: SqlitePool) -> Result {
    trust_history(&db).await?;
    let handled_at = now_secs() + 3_600;
    prune_history(&db, handled_at).await?;
    assert_eq!(complete_after(&db).await?, handled_at);
    let mut tx = db.begin_transaction().await?;
    let pruned = tx.prune_handled_invitations(1).await?;
    assert_eq!(i64::try_from(pruned)?, MAX_HANDLED_INVITATIONS - 1);
    Commitable::commit(tx).await?;
    assert_eq!(complete_after(&db).await?, handled_at);

    let lost = receiver_status(&db, "coordinator", &absence_query(now_secs()), false).await?;
    assert_eq!(lost, InvitationAcceptance::Unknown);
    let later = handled_at + ABSENCE_CLOCK_MARGIN_SECS + 1;
    let later = receiver_status(&db, "coordinator", &absence_query(later), false).await?;
    assert_eq!(later, InvitationAcceptance::Absent);
    Ok(())
}

/// An unknown answer requires an operator, who can still recover the same run.
#[sqlx::test(migrations = "./migrations")]
async fn manual_resend_recovers_an_unknown_recipient(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    prune_history(&receiver.db, now_secs() + 60).await?;
    let (workflows, instance) = start_coordinator();
    reconcile_run(&db, &coordinator.config, &workflows, &instance).await;
    assert_eq!(
        only_record(&db).await?.acceptance,
        InvitationAcceptance::Unknown
    );
    assert_eq!(only_record(&db).await?.attempts, 0);
    let response = resend_ok(&db, &coordinator, &workflows).await?;
    assert_eq!(
        outcome_of(&response, &node.id()),
        InvitationResendOutcome::Delivered
    );
    assert_eq!(only_record(&db).await?.attempts, 1);
    assert_eq!(receiver.invitations().await?, vec![("pending".into(), 1)]);
    assert_eq!(receiver.cards().await, 1);
    receiver.stop().await;
    Ok(())
}

/// The query requires an authenticated sender even when a run proves acceptance.
#[sqlx::test(migrations = "./migrations")]
async fn status_query_requires_the_authenticated_coordinator(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    trust_history(&db).await?;
    insert_peer_run(&db, &coordinator, "inprogress").await?;
    let payload = serde_json::to_vec(&InvitationStatusQuery {
        kind: WorkflowKind::Dars,
        workflow_instance: RUN.into(),
        created_at: now_secs(),
    })?;
    let pending = RwLock::new(Vec::new());
    for (sender, expected) in [
        (None, InvitationAcceptance::Unknown),
        (Some("other"), InvitationAcceptance::Absent),
        (
            Some(coordinator.keys.public_key_hex().as_str()),
            InvitationAcceptance::Accepted,
        ),
    ] {
        let reply = answer_status_query(&db, &pending, sender, &payload).await;
        assert_eq!(parse_status_reply(&reply.to_bytes()), expected);
    }
    Ok(())
}

/// The receiver answers only about DAR runs, the one kind that queries.
#[sqlx::test(migrations = "./migrations")]
async fn a_status_query_for_another_kind_is_unknown(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    insert_peer_run(&db, &coordinator, "inprogress").await?;
    let query = |kind| InvitationStatusQuery {
        kind,
        workflow_instance: RUN.into(),
        created_at: now_secs(),
    };
    let pending = RwLock::new(Vec::new());
    let sender = coordinator.keys.public_key_hex();
    for (kind, expected) in [
        (WorkflowKind::Dars, InvitationAcceptance::Accepted),
        (WorkflowKind::AddParty, InvitationAcceptance::Unknown),
    ] {
        let payload = serde_json::to_vec(&query(kind))?;
        let reply = answer_status_query(&db, &pending, Some(&sender), &payload).await;
        assert_eq!(parse_status_reply(&reply.to_bytes()), expected);
    }
    Ok(())
}

/// The receiver declined, but its decline never reached the coordinator,
/// which still records the invitation as pending. A manual resend asks first:
/// it records the decline and sends nothing.
#[sqlx::test(migrations = "./migrations")]
async fn a_manual_resend_finds_a_lost_decline(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );
    let id = receiver.invitation_id().await?;
    let mut tx = receiver.db.begin_transaction().await?;
    tx.mark_invitation_handled(&id, InvitationOutcome::Declined, 1)
        .await?;
    Commitable::commit(tx).await?;
    receiver.pending.write().await.clear();
    assert_eq!(
        only_record(&db).await?.acceptance,
        InvitationAcceptance::Pending
    );

    let (workflows, _instance) = start_coordinator();
    let response = resend_ok(&db, &coordinator, &workflows).await?;

    assert_eq!(
        outcome_of(&response, &node.id()),
        InvitationResendOutcome::Answered
    );
    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Declined);
    assert_eq!(record.attempts, 1);
    assert_eq!(receiver.invitations().await?, vec![("declined".into(), 1)]);
    assert_eq!(receiver.cards().await, 0);
    receiver.stop().await;
    Ok(())
}

/// The receiver cancelled its side of the run, and the coordinator did not
/// hear of it. A manual resend records the cancellation and sends nothing.
#[sqlx::test(migrations = "./migrations")]
async fn a_manual_resend_finds_a_cancelled_peer_run(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    {
        let receiver_db = open_db(&node.db_path()).await?;
        insert_peer_run(&receiver_db, &coordinator, "cancelled").await?;
        receiver_db.close().await;
    }
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    recipients::record_attempt(&db, RUN, &node.id(), Ok(()), 1).await?;

    let (workflows, _instance) = start_coordinator();
    let response = resend_ok(&db, &coordinator, &workflows).await?;

    assert_eq!(
        outcome_of(&response, &node.id()),
        InvitationResendOutcome::Answered
    );
    let record = only_record(&db).await?;
    assert_eq!(record.acceptance, InvitationAcceptance::Cancelled);
    assert_eq!(record.attempts, 1);
    assert!(receiver.invitations().await?.is_empty());
    receiver.stop().await;
    Ok(())
}

/// A manual resend to a receiver that cannot be reached reports the failure
/// for that recipient, and the record keeps the error.
#[sqlx::test(migrations = "./migrations")]
async fn a_manual_resend_reports_a_failed_delivery(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let closed = TcpListener::bind("127.0.0.1:0").await?;
    let closed_port = closed.local_addr()?.port();
    drop(closed);
    insert_peer(&db, &node.as_peer(closed_port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    let (workflows, _instance) = start_coordinator();

    let response = resend_ok(&db, &coordinator, &workflows).await?;

    assert_eq!(
        outcome_of(&response, &node.id()),
        InvitationResendOutcome::Failed
    );
    let record = only_record(&db).await?;
    assert_eq!(record.delivery, InvitationDelivery::Failed);
    assert!(record.last_error.is_some());
    assert!(record.needs_attention());
    Ok(())
}

/// A decline waits for an invitation send of its run, then fails the run. A
/// resend after the decline finds the run failed and sends nothing, so no
/// invitation follows the decline's `CancelInvite`.
#[sqlx::test(migrations = "./migrations")]
async fn a_decline_waits_for_an_invitation_send(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    insert_peer(&db, &node.as_peer(1)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    recipients::record_attempt(&db, RUN, &node.id(), Ok(()), 1).await?;
    let (workflows, instance) = start_coordinator();
    let server = NoiseServer::new(
        coordinator.config.clone(),
        NetworkConfig::from_peers(db.get_all_peers().await?),
        db.clone(),
        RUN.into(),
        DarsStep::WaitingForPeers,
        None,
        Arc::new(RwLock::new(HashMap::new())),
    )
    .await?;
    *instance.active.write().unwrap_or_else(|e| e.into_inner()) =
        Some(ActiveWorkflow::Dars(Arc::new(server)));
    let pending = Arc::new(RwLock::new(Vec::new()));
    let (port, listener) = serve(&coordinator, &db, pending, workflows.clone()).await?;

    let sending = instance.invitation_send.lock().await;
    let decline = crate::server::DeclineInvitationPayload {
        kind: WorkflowKind::Dars,
        reason: None,
        workflow_instance: Some(RUN.into()),
        abandoned: false,
    };
    let message = Message::new(
        MessageType::DeclineInvitation,
        serde_json::to_vec(&decline)?,
    )
    .with_instance(RUN);
    let psk = node
        .keys
        .derive_psk(&parse_public_key(&coordinator.keys.public_key_hex())?);
    let reply = send_noise_message(
        "127.0.0.1",
        port,
        &psk,
        node.id().to_string().as_bytes(),
        &message,
    )
    .await?;
    assert_eq!(Message::from_bytes(&reply)?.msg_type, MessageType::Ack);

    tokio::time::sleep(Duration::from_millis(200)).await;
    let run = db.get_workflow_run(RUN).await?.expect("run");
    assert_eq!(run.status, WorkflowProgress::InProgress);
    drop(sending);

    let mut status = run.status;
    for _ in 0..50 {
        status = db.get_workflow_run(RUN).await?.expect("run").status;
        if status != WorkflowProgress::InProgress {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, WorkflowProgress::Failed);
    assert_eq!(
        only_record(&db).await?.acceptance,
        InvitationAcceptance::Declined
    );
    assert!(matches!(
        resend(&db, &coordinator.config, &workflows, RUN).await,
        Err(ResendRefusal::Conflict(_))
    ));
    assert_eq!(only_record(&db).await?.attempts, 1);
    listener.abort();
    Ok(())
}

/// Every party creation with a prefix uses this run name.
const CREATION: &str = "p-creation";

fn creation_invite() -> Result<Message> {
    let payload = crate::server::OnboardingInvitePayload {
        prefix: "p".into(),
        participants: Vec::new(),
        threshold: Some(2),
        confirmation_threshold: None,
        workflow_instance: Some(CREATION.into()),
    };
    Ok(Message::new(
        MessageType::InviteOnboarding,
        serde_json::to_vec(&payload)?,
    ))
}

/// Send `message` from `coordinator` to the receiver and expect an `Ack`.
async fn send_to(
    coordinator: &Node,
    node: &Node,
    receiver: &Receiver,
    message: &Message,
) -> Result {
    let psk = coordinator
        .keys
        .derive_psk(&parse_public_key(&node.keys.public_key_hex())?);
    let reply = send_noise_message(
        "127.0.0.1",
        receiver.port,
        &psk,
        coordinator.id().to_string().as_bytes(),
        message,
    )
    .await?;
    assert_eq!(Message::from_bytes(&reply)?.msg_type, MessageType::Ack);
    Ok(())
}

/// A peer run of `kind` for the coordinator run `instance`.
async fn insert_peer_run_of(
    db: &SqlitePool,
    coordinator: &Node,
    kind: WorkflowKind,
    instance: &str,
) -> Result {
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, coordinator_pubkey, coordinator_instance, expected_peers_json,
          completed_peers_json, created_at, updated_at)
         VALUES (?, ?, ?, 'failed', 'Active', 0, 4, '{}', ?, ?, '[]', '[]', 1, 1)",
    )
    .bind(format!("peer-{}-{instance}", kind.as_str().to_lowercase()))
    .bind(kind.as_str())
    .bind(WorkflowRole::Peer.as_str())
    .bind(coordinator.keys.public_key_hex())
    .bind(instance)
    .execute(db)
    .await?;
    Ok(())
}

/// The receiver answers a party creation, and the run ends. The coordinator
/// starts the creation again with the same prefix, so the new run has the
/// same name. The receiver shows the new invitation as pending.
async fn a_retried_creation_reaches_a_peer_that_answered(outcome: InvitationOutcome) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    send_to(&coordinator, &node, &receiver, &creation_invite()?).await?;
    let id: String =
        sqlx::query_scalar("SELECT id FROM pending_invitations WHERE workflow_instance = ?")
            .bind(CREATION)
            .fetch_one(&receiver.db)
            .await?;
    let accepted = matches!(outcome, InvitationOutcome::Accepted);
    let mut tx = receiver.db.begin_transaction().await?;
    assert!(tx.mark_invitation_handled(&id, outcome, 1).await?);
    Commitable::commit(tx).await?;
    receiver.pending.write().await.retain(|i| i.id != id);
    if accepted {
        insert_peer_run_of(
            &receiver.db,
            &coordinator,
            WorkflowKind::Onboarding,
            CREATION,
        )
        .await?;
    }

    send_to(&coordinator, &node, &receiver, &creation_invite()?).await?;

    let statuses: Vec<String> =
        sqlx::query_scalar("SELECT status FROM pending_invitations WHERE workflow_instance = ?")
            .bind(CREATION)
            .fetch_all(&receiver.db)
            .await?;
    assert_eq!(statuses, vec!["pending".to_string()]);
    let cards = receiver
        .pending
        .read()
        .await
        .iter()
        .filter(|i| i.workflow_instance.as_deref() == Some(CREATION))
        .count();
    assert_eq!(cards, 1);
    receiver.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_retried_creation_reaches_a_peer_that_accepted() -> Result {
    a_retried_creation_reaches_a_peer_that_answered(InvitationOutcome::Accepted).await
}

#[tokio::test]
async fn a_retried_creation_reaches_a_peer_that_declined() -> Result {
    a_retried_creation_reaches_a_peer_that_answered(InvitationOutcome::Declined).await
}

/// The receiver joined the DAR run, so a resent invitation for that run adds
/// no card.
#[sqlx::test(migrations = "./migrations")]
async fn a_dar_peer_run_blocks_its_invitation(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    insert_peer_run(&receiver.db, &coordinator, "inprogress").await?;

    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );

    assert!(receiver.invitations().await?.is_empty());
    assert_eq!(receiver.cards().await, 0);
    receiver.stop().await;
    Ok(())
}

/// A peer run of another kind with the same coordinator run name does not
/// hide a DAR invitation.
#[sqlx::test(migrations = "./migrations")]
async fn a_peer_run_of_another_kind_does_not_block_a_dar_invitation(db: SqlitePool) -> Result {
    let coordinator = Node::new("coordinator", 'c').await?;
    let node = Node::new("receiver", 'b').await?;
    let receiver = Receiver::start(&node, &coordinator).await?;
    insert_peer(&db, &node.as_peer(receiver.port)).await?;
    insert_coordinator_run(&db, &node.id(), "inprogress", now_secs()).await?;
    insert_peer_run_of(&receiver.db, &coordinator, WorkflowKind::Onboarding, RUN).await?;

    assert_eq!(
        send_invite(&db, &coordinator, &node.id()).await?,
        Delivery::Delivered
    );

    assert_eq!(receiver.invitations().await?, vec![("pending".into(), 1)]);
    assert_eq!(receiver.cards().await, 1);
    receiver.stop().await;
    Ok(())
}
