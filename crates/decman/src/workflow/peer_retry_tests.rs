//! Drive the real peer loop with scripted Noise commands, without a Canton node.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use hyper::{Body, Response};
use tokio::net::TcpListener;
use tokio_noise::handshakes::nn_psk2::Responder;

use super::add_party::AddPartyStep;
use super::*;
use crate::noise::{Message, NoiseKeypair, server::NoiseServer};

/// What the scripted coordinator saw of one peer run.
struct PeerRun {
    result: Result,
    polls: Vec<std::time::Instant>,
    completions: usize,
    /// Failure reports the peer sent after giving up.
    reports: Vec<DeclineInvitationPayload>,
}

/// Drive the real peer loop through `commands` from a scripted coordinator.
///
/// Each run opens its own database, so concurrent runs never wait on one
/// SQLite write lock.
async fn run_commands(kind: WorkflowKind, commands: Vec<Message>) -> Result<PeerRun> {
    let root = tempfile::tempdir()?;
    let mut node = NodeConfig::default().with_root_dir(root.path());
    node.node.participant_id = Some(CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?);
    run_commands_on(node, PeerRow::in_progress(kind), commands).await
}

/// The peer's own `workflow_runs` row, as its operator left it.
struct PeerRow {
    kind: WorkflowKind,
    status: &'static str,
    dec_party_id: Option<String>,
}

impl PeerRow {
    fn in_progress(kind: WorkflowKind) -> Self {
        Self {
            kind,
            status: "inprogress",
            dec_party_id: None,
        }
    }
}

/// Drive the real peer loop on `node` from a peer row in the state `row`.
async fn run_commands_on(
    node: NodeConfig,
    row: PeerRow,
    commands: Vec<Message>,
) -> Result<PeerRun> {
    run_commands_with_route(node, row, commands, None, None).await
}

async fn run_commands_with_route(
    node: NodeConfig,
    row: PeerRow,
    commands: Vec<Message>,
    route: Option<Arc<NoiseServer<AddPartyStep>>>,
    receipt_path: Option<std::path::PathBuf>,
) -> Result<PeerRun> {
    let kind = row.kind;
    let db = crate::db::connect(&node.db_path()).await?;
    crate::db::MIGRATOR.run(&db).await?;
    let keys = NoiseKeypair::generate();
    tokio::fs::create_dir_all(node.data_dir()).await?;
    keys.save_to_file(node.key_file_path()).await?;

    let coordinator_keys = NoiseKeypair::generate();
    let psk = *coordinator_keys.derive_psk(&keys.public_key);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let coordinator = Peer {
        participant_id: CantonId::parse(&format!("coordinator::1220{}", "b".repeat(64)))?,
        name: "Scripted coordinator".into(),
        address: "127.0.0.1".into(),
        port: listener.local_addr()?.port(),
        public_key: coordinator_keys.public_key_hex(),
        party: None,
    };
    let instance = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at,
          dec_party_id)
         VALUES (?, ?, 'Peer', ?, 'Active', 0, 1, '{}', '[]', '[]', 0, 0, ?)",
    )
    .bind(&instance)
    .bind(kind.as_str())
    .bind(row.status)
    .bind(row.dec_party_id)
    .execute(&db)
    .await?;

    let polls = Arc::new(Mutex::new(Vec::new()));
    let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reports = Arc::new(Mutex::new(Vec::new()));
    let commands = Arc::new(Mutex::new(VecDeque::from(commands)));
    let server_polls = polls.clone();
    let server_completions = completions.clone();
    let server_reports = reports.clone();
    let route = Arc::new(tokio::sync::Mutex::new(route));
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await?;
            let route = route.clone();
            let receipt_path = receipt_path.clone();
            let commands = commands.clone();
            let polls = server_polls.clone();
            let completions = server_completions.clone();
            let reports = server_reports.clone();
            hyper_noise::server::serve_http(
                socket,
                Responder::new(move |_: &[u8]| Some(psk)),
                move |_: &[u8], request: hyper::Request<Body>| {
                    let route = route.clone();
                    let receipt_path = receipt_path.clone();
                    let commands = commands.clone();
                    let polls = polls.clone();
                    let completions = completions.clone();
                    let reports = reports.clone();
                    async move {
                        let bytes = hyper::body::to_bytes(request.into_body()).await?;
                        let message = Message::from_bytes(&bytes)?;
                        if message.msg_type == MessageType::Health {
                            let reply = Message::new(MessageType::HealthResponse, serde_json::to_vec(&serde_json::json!({"participant_id":"test", "in_workflow":false, "workflow":null, "version":"1.17.1", "features":[crate::consts::ADD_PARTY_DISCONNECT_ACK]}))?);
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        if message.msg_type == MessageType::AddPartyReceipt {
                            let reply = if let Some(path) = receipt_path.as_ref() {
                                let db = crate::db::connect(path).await?;
                                let peer = format!("peer::1220{}", "a".repeat(64));
                                let valid = crate::server::validate_add_party_receipt(&db, Some(&peer), &message).await.is_ok();
                                db.close().await;
                                Message::new_empty(if valid { MessageType::Ack } else { MessageType::Error })
                            } else {
                                Message::new_empty(MessageType::Error)
                            };
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        let mut active_route = route.lock().await;
                        if let Some(route) = active_route.as_ref() {
                            if message.msg_type == MessageType::GetNextCommand {
                                tokio::time::sleep(Duration::from_secs(3)).await;
                            }
                            let terminal = message.msg_type == MessageType::StatusUpdate
                                && message.payload == add_party::COMPLETION_STATUS;
                            let reply = route
                                .handle_command(
                                    CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?,
                                    message,
                                )
                                .await?;
                            let reply = if terminal && receipt_path.is_some() {
                                assert_eq!(reply.msg_type, MessageType::Ack);
                                active_route.take();
                                Message::new_empty(MessageType::Error)
                            } else { reply };
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(
                                reply.to_bytes(),
                            )));
                        }
                        if receipt_path.is_some() && message.msg_type == MessageType::GetNextCommand {
                            return Ok::<_, anyhow::Error>(Response::builder()
                                .status(503)
                                .body(Body::empty())?);
                        }
                        let reply = if message.msg_type == MessageType::DeclineInvitation {
                            reports
                                .lock()
                                .map_err(|_| anyhow::anyhow!("report lock poisoned"))?
                                .push(serde_json::from_slice(&message.payload)?);
                            Message::new_empty(MessageType::Ack)
                        } else if message.msg_type == MessageType::GetNextCommand {
                            polls
                                .lock()
                                .map_err(|_| anyhow::anyhow!("poll lock poisoned"))?
                                .push(std::time::Instant::now());
                            commands
                                .lock()
                                .map_err(|_| anyhow::anyhow!("command lock poisoned"))?
                                .pop_front()
                                .unwrap_or_else(|| Message::new_empty(MessageType::Disconnect))
                        } else {
                            let attempt =
                                completions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            // A status update waits for an ack; other reports
                            // take any reply.
                            if message.msg_type == MessageType::StatusUpdate {
                                if receipt_path.is_some()
                                    || (message.payload == add_party::COMPLETION_STATUS && attempt == 0)
                                {
                                    Message::new_empty(MessageType::Error)
                                } else {
                                    Message::new_empty(MessageType::Ack)
                                }
                            } else {
                                Message::new_empty(MessageType::Wait)
                            }
                        };
                        Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())))
                    }
                },
                Some(Duration::from_secs(5)),
            )
            .await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        start_peer(
            node,
            coordinator,
            db.clone(),
            instance,
            "coordinator-run".into(),
            None,
        ),
    )
    .await;
    if matches!(outcome, Ok(Err(_))) {
        // The peer reports its failure from a background task.
        let reported = async {
            while reports.lock().map_or(true, |reports| reports.is_empty()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), reported).await;
    }
    server.abort();
    match server.await {
        Err(error) if error.is_cancelled() => {}
        result => result??,
    }
    db.close().await;
    let polls = polls
        .lock()
        .map_err(|_| anyhow::anyhow!("poll lock poisoned"))?
        .clone();
    let reports = reports
        .lock()
        .map_err(|_| anyhow::anyhow!("report lock poisoned"))?
        .clone();
    Ok(PeerRun {
        result: outcome?,
        polls,
        completions: completions.load(std::sync::atomic::Ordering::Relaxed),
        reports,
    })
}

/// Check that a peer which gave up told the coordinator, once, and why.
fn assert_reported(run: &PeerRun, kind: WorkflowKind) {
    let [report] = run.reports.as_slice() else {
        panic!("expected one failure report, got {}", run.reports.len());
    };
    let error = run.result.as_ref().err().map(|e| format!("{e:#}"));
    assert!(report.abandoned, "the report was sent as a plain decline");
    assert_eq!(report.kind, kind);
    assert_eq!(report.workflow_instance.as_deref(), Some("coordinator-run"));
    assert_eq!(
        report.reason, error,
        "the report must carry the peer's error"
    );
}

#[tokio::test]
async fn malformed_commands_back_off_and_exhaust_the_budget() -> Result {
    let mut cases = Vec::new();
    for (kind, command, item_count) in [
        (WorkflowKind::Contracts, MessageType::SignSubmissions, 2),
        (WorkflowKind::Kick, MessageType::SignKick, 3),
        (
            WorkflowKind::ChangeThreshold,
            MessageType::SignChangeThreshold,
            3,
        ),
        (WorkflowKind::AddParty, MessageType::SignAddParty, 3),
        (WorkflowKind::AddParty, MessageType::ImportAcs, 2),
    ] {
        for payload in [
            Vec::new(),
            vec![0xff],
            utils::encode_length_prefixed(&vec![b"{}".as_slice(); item_count]),
        ] {
            cases.push((kind, Message::new(command, payload)));
        }
    }
    for command in [
        MessageType::GenerateAddPartyKeys,
        MessageType::ClearOnboardingFlag,
    ] {
        cases.push((
            WorkflowKind::AddParty,
            Message::new(command, b"{}".to_vec()),
        ));
    }
    cases.push((
        WorkflowKind::AddParty,
        Message::new_empty(MessageType::SignClearOnboarding),
    ));
    cases.push((
        WorkflowKind::Onboarding,
        Message::new_empty(MessageType::GenerateKeys),
    ));

    futures::future::try_join_all(cases.into_iter().map(|(kind, message)| async move {
        let command = message.msg_type;
        let run = run_commands(kind, vec![message; MAX_CONSECUTIVE_STEP_FAILURES]).await?;
        let error = run
            .result
            .as_ref()
            .err()
            .ok_or_else(|| anyhow::anyhow!("{command:?} did not abort"))?;
        assert!(
            error.to_string().contains(&format!("({command:?})")),
            "{error}"
        );
        assert_reported(&run, kind);
        assert_eq!(
            run.polls.len(),
            MAX_CONSECUTIVE_STEP_FAILURES,
            "{command:?}"
        );
        assert_eq!(run.completions, 0, "malformed {command:?} was completed");
        for pair in run.polls.windows(2) {
            assert!(
                pair[1].duration_since(pair[0]) >= Duration::from_secs(2),
                "{command:?} polled without backoff"
            );
        }
        Ok::<(), anyhow::Error>(())
    }))
    .await?;
    Ok(())
}

#[tokio::test]
async fn control_messages_preserve_failures_but_completed_steps_reset_them() -> Result {
    let bad = Message::new_empty(MessageType::SignClearOnboarding);
    let mut controls = Vec::new();
    for _ in 0..MAX_CONSECUTIVE_STEP_FAILURES {
        controls.push(bad.clone());
        controls.push(Message::new_empty(MessageType::Wait));
        controls.push(Message::new_empty(MessageType::Ping));
    }
    let mut recovered = vec![bad.clone(); MAX_CONSECUTIVE_STEP_FAILURES - 1];
    // Empty proposal is the coordinator's legitimate "already cleared" marker.
    recovered.push(Message::new(
        MessageType::SignClearOnboarding,
        utils::encode_length_prefixed(&[b"{}", b""]),
    ));
    recovered.push(bad);
    let (control, recovered) = tokio::try_join!(
        run_commands(WorkflowKind::AddParty, controls),
        run_commands(WorkflowKind::AddParty, recovered),
    )?;
    assert!(control.result.is_err(), "Wait/Ping reset the failure count");
    assert_reported(&control, WorkflowKind::AddParty);
    assert_eq!(
        control.polls.len(),
        (MAX_CONSECUTIVE_STEP_FAILURES - 1) * 3 + 1
    );
    recovered.result?;
    assert_eq!(recovered.polls.len(), MAX_CONSECUTIVE_STEP_FAILURES + 2);
    assert_eq!(
        recovered.completions, 2,
        "step and Disconnect acknowledgements"
    );
    assert!(
        recovered.reports.is_empty(),
        "a peer that finished reported a failure"
    );
    Ok(())
}

/// A coordinator payload above this node's limit never fits, so the peer stops
/// at the first poll and tells the coordinator why.
#[tokio::test]
async fn an_oversized_command_ends_the_peer_run_at_once() -> Result {
    let mut meta = MessageType::UploadDars.to_u16().to_be_bytes().to_vec();
    meta.extend_from_slice(&u32::try_from(crate::noise::MAX_CHUNKED_TOTAL_SIZE + 1)?.to_be_bytes());
    meta.extend_from_slice(&u32::try_from(crate::noise::MAX_CHUNK_COUNT + 1)?.to_be_bytes());
    let oversized = Message::new(MessageType::ChunkedCommand, meta);

    let run = run_commands(WorkflowKind::Dars, vec![oversized]).await?;

    let error = run
        .result
        .as_ref()
        .err()
        .ok_or_else(|| anyhow::anyhow!("the oversized command did not end the run"))?;
    assert!(
        format!("{error:#}")
            .contains("Peer failed on the coordinator's payload: Payload too large"),
        "{error:#}"
    );
    assert_eq!(
        format!("{error:#}")
            .to_lowercase()
            .matches("too large")
            .count(),
        1,
        "{error:#}"
    );
    assert_eq!(run.polls.len(), 1, "the peer retried an oversized payload");
    assert_eq!(run.completions, 0);
    assert_reported(&run, WorkflowKind::Dars);
    Ok(())
}

/// Issue #616: the peer's report must state the size and the limit, so the
/// coordinator shows the cause and not a protocol fault.
#[tokio::test]
async fn an_oversized_upload_reports_its_size_and_the_limit() -> Result {
    let size: u32 = 20_000_000;
    let chunks = usize::try_from(size)?.div_ceil(crate::noise::CHUNK_SIZE);
    let mut meta = MessageType::UploadDars.to_u16().to_be_bytes().to_vec();
    meta.extend_from_slice(&size.to_be_bytes());
    meta.extend_from_slice(&u32::try_from(chunks)?.to_be_bytes());

    let run = run_commands(
        WorkflowKind::Dars,
        vec![Message::new(MessageType::ChunkedCommand, meta)],
    )
    .await?;

    let [report] = run.reports.as_slice() else {
        anyhow::bail!("expected one failure report, got {}", run.reports.len());
    };
    let reason = report.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("20000000 bytes"), "{reason}");
    assert!(
        reason.contains(&crate::noise::MAX_CHUNKED_TOTAL_SIZE.to_string()),
        "{reason}"
    );
    assert!(!reason.contains("Invalid message format"), "{reason}");
    Ok(())
}

/// A fake Canton node whose party still holds the legacy key mapping, and a
/// peer row that names that party.
async fn awaiting_retirement(
    status: &'static str,
) -> Result<(
    crate::signing::fake_admin_api::FakeAdminApi,
    crate::signing::fake_admin_api::TestNode,
    PeerRow,
)> {
    use crate::{
        canton_id::{NAMESPACE_LENGTH, Namespace},
        signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi},
    };

    let fake = FakeAdminApi::start(vec![]).await?;
    let party = CantonId::new("party".to_string(), Namespace::new([7; NAMESPACE_LENGTH]));
    fake.publish_party_awaiting_key_retirement(&party);
    let node = fake.node(SoftwareKeys::Allowed, false).await?;
    let row = PeerRow {
        kind: WorkflowKind::Kick,
        status,
        dec_party_id: Some(party.to_string()),
    };
    Ok((fake, node, row))
}

/// The guard must not block a peer whose run is in progress: it signs the
/// legacy mapping's removal and reports the step done.
#[tokio::test]
async fn a_peer_in_progress_signs_the_legacy_mapping_removal() -> Result {
    use canton_proto_rs::com::digitalasset::canton::{
        protocol::v30::enums::TopologyChangeOp, topology::admin::v30::authorize_request::Type,
    };

    let (fake, node, row) = awaiting_retirement("inprogress").await?;

    let run = run_commands_on(
        node.config.clone(),
        row,
        vec![Message::new_empty(MessageType::RetireLegacyKeys)],
    )
    .await?;

    run.result?;
    assert_eq!(run.completions, 1, "the peer did not report the step done");
    let sent = fake.authorized();
    let [request] = sent.as_slice() else {
        anyhow::bail!("expected one Authorize request, got {}", sent.len());
    };
    let change = match request.r#type.as_ref() {
        Some(Type::Proposal(proposal)) => Some(proposal.change),
        _ => None,
    };
    assert_eq!(change, Some(TopologyChangeOp::Remove as i32));
    Ok(())
}

/// Issue #660, peer side: a coordinator can still ask for the retirement
/// after this peer's run left `InProgress`. The peer must sign nothing, and
/// must give up after its retry budget instead of reporting the step done.
#[tokio::test]
async fn a_peer_run_not_in_progress_signs_no_legacy_mapping_removal() -> Result {
    futures::future::try_join_all(["failed", "completed", "idle"].map(|status| async move {
        let (fake, node, row) = awaiting_retirement(status).await?;

        let run = run_commands_on(
            node.config.clone(),
            row,
            vec![Message::new_empty(MessageType::RetireLegacyKeys); MAX_CONSECUTIVE_STEP_FAILURES],
        )
        .await?;

        let error = run
            .result
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .ok_or_else(|| anyhow::anyhow!("a {status} peer run finished the retirement"))?;
        assert!(
            error.contains(&format!("is {status}, not in progress")),
            "{error}"
        );
        assert!(fake.authorized().is_empty(), "a {status} peer run signed");
        assert_eq!(run.completions, 0, "a {status} peer run reported success");
        assert_eq!(run.polls.len(), MAX_CONSECUTIVE_STEP_FAILURES);
        assert_reported(&run, WorkflowKind::Kick);
        Ok::<(), anyhow::Error>(())
    }))
    .await?;
    Ok(())
}

/// A peer whose coordinator cancelled the run stops at the next command, whatever
/// it asks for. The peer signs nothing and does not count the command as a
/// failed step, so its run cannot end as Failed and be retried.
#[tokio::test]
async fn a_cancelled_peer_stops_at_the_next_command() -> Result {
    for command in [MessageType::RetireLegacyKeys, MessageType::SignKick] {
        let (fake, node, row) = awaiting_retirement("cancelled").await?;

        let run = run_commands_on(
            node.config.clone(),
            row,
            vec![Message::new_empty(command); MAX_CONSECUTIVE_STEP_FAILURES],
        )
        .await?;

        run.result?;
        assert_eq!(
            run.polls.len(),
            1,
            "{command:?}: a cancelled peer kept polling"
        );
        assert_eq!(run.completions, 0, "{command:?}: a cancelled peer reported");
        assert!(
            fake.authorized().is_empty(),
            "{command:?}: a cancelled peer signed"
        );
        assert!(
            run.reports.is_empty(),
            "{command:?}: a cancelled peer reported a failure"
        );
    }
    Ok(())
}

/// A cancel can land on the peer while its signing waits out a retry backoff.
/// The next attempt must read the peer's row again and sign nothing.
#[tokio::test]
async fn a_peer_cancelled_during_a_retry_backoff_signs_nothing_more() -> Result {
    let (fake, node, row) = awaiting_retirement("inprogress").await?;
    fake.reject_authorizations_until_key_ready(1);
    let db_path = node.config.db_path();

    let cancel = async {
        tokio::time::timeout(Duration::from_secs(20), fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the peer never tried to sign"))?;
        // The first attempt failed, so the retry now waits out its delay.
        let db = crate::db::connect(&db_path).await?;
        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&db)
            .await?;
        db.close().await;
        Ok::<(), anyhow::Error>(())
    };
    let peer = run_commands_on(
        node.config.clone(),
        row,
        vec![Message::new_empty(MessageType::RetireLegacyKeys)],
    );
    let (cancelled, run) = tokio::join!(cancel, peer);
    cancelled?;
    let run = run?;

    // The cancel ends the run quietly. A failure would count against the retry
    // budget and finish the run as Failed.
    run.result?;
    assert_eq!(run.polls.len(), 1, "the peer polled again after its cancel");
    assert!(
        run.reports.is_empty(),
        "a cancelled peer reported a failure"
    );
    assert_eq!(fake.authorized().len(), 1, "a cancelled peer signed again");
    assert_eq!(run.completions, 0, "a cancelled peer reported success");
    Ok(())
}

#[tokio::test]
async fn add_party_peer_retries_failed_completion_ack_before_exiting() -> Result {
    let run = run_commands(
        WorkflowKind::AddParty,
        vec![Message::new_empty(MessageType::Disconnect)],
    )
    .await?;
    run.result?;
    assert_eq!(
        run.completions, 2,
        "Disconnect must retry the rejected acknowledgement"
    );
    assert!(run.reports.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn delayed_add_party_peer_and_coordinator_both_complete(db: sqlx::SqlitePool) -> Result {
    let root = tempfile::tempdir()?;
    let mut node = NodeConfig::default().with_root_dir(root.path());
    let peer = CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?;
    node.node.participant_id = Some(peer.clone());
    let coordinator_root = tempfile::tempdir()?;
    let coordinator_node = NodeConfig::default().with_root_dir(coordinator_root.path());
    tokio::fs::create_dir_all(coordinator_node.data_dir()).await?;
    NoiseKeypair::generate()
        .save_to_file(coordinator_node.key_file_path())
        .await?;
    sqlx::query(
        "INSERT INTO workflow_runs (instance_name, kind, role, status,
        current_step, step_index, step_total, config_json, expected_peers_json,
        completed_peers_json, created_at, updated_at)
        VALUES ('coordinator-run', 'AddParty', 'Coordinator', 'inprogress', 'Complete',
        13, 14, '{}', ?, '[]', 0, 0)",
    )
    .bind(serde_json::to_string(&vec![peer])?)
    .execute(&db)
    .await?;
    let server = Arc::new(
        NoiseServer::new(
            coordinator_node,
            NetworkConfig::default(),
            db.clone(),
            "coordinator-run".into(),
            AddPartyStep::WaitingForPeers,
            None,
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        )
        .await?,
    );
    let state = server.get_workflow_state();
    let coordinator_db = db.clone();
    let coordinator = tokio::spawn(async move {
        add_party::coordinator::wait_for_completion_acknowledgements(&state, &coordinator_db).await
    });
    let peer = tokio::spawn(run_commands_with_route(
        node,
        PeerRow::in_progress(WorkflowKind::AddParty),
        vec![],
        Some(server),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        !coordinator.is_finished(),
        "the coordinator exits before the delayed peer"
    );
    assert!(
        !peer.is_finished(),
        "the peer must remain delayed beyond two seconds"
    );
    let run = tokio::time::timeout(Duration::from_secs(10), peer).await???;
    run.result?;
    assert!(run.reports.is_empty());
    tokio::time::timeout(Duration::from_secs(2), coordinator).await???;
    Ok(())
}

#[tokio::test]
async fn lost_add_party_ack_recovers_from_reopened_receipt_database() -> Result {
    let database_root = tempfile::tempdir()?;
    let database_path = database_root.path().join("coordinator.sqlite");
    let db = crate::db::connect(&database_path).await?;
    crate::db::MIGRATOR.run(&db).await?;
    let root = tempfile::tempdir()?;
    let mut node = NodeConfig::default().with_root_dir(root.path());
    let peer = CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?;
    node.node.participant_id = Some(peer.clone());
    let coordinator_root = tempfile::tempdir()?;
    let coordinator_node = NodeConfig::default().with_root_dir(coordinator_root.path());
    tokio::fs::create_dir_all(coordinator_node.data_dir()).await?;
    NoiseKeypair::generate()
        .save_to_file(coordinator_node.key_file_path())
        .await?;
    sqlx::query(
        "INSERT INTO workflow_runs (instance_name, kind, role, status,
        current_step, step_index, step_total, config_json, expected_peers_json,
        completed_peers_json, created_at, updated_at)
        VALUES ('coordinator-run', 'AddParty', 'Coordinator', 'inprogress', 'Complete',
        13, 14, '{}', ?, '[]', 0, 0)",
    )
    .bind(serde_json::to_string(&vec![peer])?)
    .execute(&db)
    .await?;
    let query = Message::new_empty(MessageType::AddPartyReceipt).with_instance("coordinator-run");
    let peer_id = node.node.participant_id.as_ref().unwrap().to_string();
    assert!(
        crate::server::validate_add_party_receipt(&db, Some(&peer_id), &query)
            .await
            .is_err()
    );
    let server = Arc::new(
        NoiseServer::new(
            coordinator_node.clone(),
            NetworkConfig::default(),
            db.clone(),
            "coordinator-run".into(),
            AddPartyStep::WaitingForPeers,
            None,
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        )
        .await?,
    );
    let state = server.get_workflow_state();
    let coordinator_db = db.clone();
    let coordinator = tokio::spawn(async move {
        add_party::coordinator::wait_for_completion_acknowledgements(&state, &coordinator_db).await
    });
    let peer = tokio::spawn(run_commands_with_route(
        node.clone(),
        PeerRow::in_progress(WorkflowKind::AddParty),
        vec![],
        Some(server),
        Some(database_path.clone()),
    ));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        !coordinator.is_finished(),
        "the coordinator exits before the delayed peer"
    );
    assert!(
        !peer.is_finished(),
        "the peer must remain delayed beyond two seconds"
    );
    let run = tokio::time::timeout(Duration::from_secs(10), peer).await???;
    run.result?;
    assert!(run.reports.is_empty());
    tokio::time::timeout(Duration::from_secs(2), coordinator).await???;
    db.close().await;
    let reopened = crate::db::connect(&database_path).await?;
    let reconstructed = NoiseServer::new(
        coordinator_node,
        NetworkConfig::default(),
        reopened.clone(),
        "coordinator-run".into(),
        AddPartyStep::WaitingForPeers,
        None,
        Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
    )
    .await?;
    crate::server::validate_add_party_receipt(&reopened, Some(&peer_id), &query).await?;
    drop(reconstructed);
    reopened.close().await;
    // A restarted peer has no in-memory Disconnect and must recover from its first 503 poll.
    let restarted = run_commands_with_route(
        node,
        PeerRow::in_progress(WorkflowKind::AddParty),
        vec![],
        None,
        Some(database_path),
    )
    .await?;
    restarted.result?;
    assert!(restarted.reports.is_empty());
    assert_eq!(
        restarted.completions, 0,
        "restart must use the persisted receipt"
    );
    Ok(())
}
