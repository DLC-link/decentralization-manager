use sqlx::SqlitePool;
use tokio::time::Duration;

use super::{
    failure::{report_departure, retry_peer_step},
    party_change::Membership,
    steps::{command_matches_kind, persist_peer_step},
};
use crate::{
    auth::WorkflowAuth,
    config::{NodeConfig, Peer},
    consts::{MAX_CONSECUTIVE_NO_WORKFLOW_POLLS, peer_wait_poll_delay_ms},
    db::schema::SchemaRead,
    error::Result,
    noise::{Message, MessageType, NoiseError, client::NoiseClient},
    server::{DeclineInvitationPayload, WorkflowKind, WorkflowProgress, health},
    workflow::{dars::peer::DarPull, validation::PeerExpectations},
};

/// Whether this node's own row for a peer run says `Cancelled`. A missing row
/// answers no. Only a coordinator's `CancelInvite` sets this status on a peer.
///
/// # Errors
///
/// Errors when the row cannot be read.
pub(crate) async fn peer_run_is_cancelled(db: &SqlitePool, instance_name: &str) -> Result<bool> {
    let run = SchemaRead::get_workflow_run(db, instance_name).await?;
    Ok(run.is_some_and(|run| run.status == WorkflowProgress::Cancelled))
}

/// Start node in peer mode (client)
/// Called when this node receives a workflow invite from the coordinator.
///
/// `instance_name` is the local peer-side `workflow_runs` row's primary
/// key — accept_invitation creates the row with a synthetic name (e.g.
/// `peer-onboarding-<pubkey>-<ts>`) and we use that same name for every
/// `workflow_artifacts` write, so the FK constraint to `workflow_runs` is
/// satisfied. The coordinator's logical instance_name (carried in
/// OnboardingConfig/ContractsConfig/KickConfig payloads) is the coordinator's
/// own primary key on its DB and is not used for storage on the peer side.
///
/// # Errors
///
/// Returns an error if the accepted invitation cannot be loaded, or if the
/// Noise client cannot read this node's keypair or parse the coordinator's key.
/// Returns an error if polling the coordinator fails three times in a row, or
/// if it reports no active workflow for `MAX_CONSECUTIVE_NO_WORKFLOW_POLLS`
/// polls. Returns an error after `MAX_CONSECUTIVE_STEP_FAILURES` step failures
/// in a row, such as commands or payloads the invitation does not allow.
/// Returns an error at once if the coordinator's payload is larger than this
/// node accepts, if the DAR pull is refused, or if the ACS import fails. For
/// an add-party run, returns an error if the coordinator cannot take the
/// completion acknowledgement. A cancelled run stops without an error.
pub async fn start_peer(
    node_config: NodeConfig,
    coordinator: Peer,
    db: SqlitePool,
    instance_name: String,
    coordinator_instance: String,
    workflow_auth: Option<WorkflowAuth>,
) -> Result {
    tracing::info!(
        "Initializing Noise client to connect to coordinator {participant_id}...",
        participant_id = coordinator.participant_id
    );

    // The invitation the operator accepted, read back before the first
    // command arrives. Every payload this loop is asked to act on is checked
    // against it, so a coordinator cannot widen the run beyond what was
    // agreed. Without it the peer cannot tell what it consented to, so the
    // run fails rather than signing blind.
    let coordinator_id = coordinator.participant_id.clone();
    let expectations =
        PeerExpectations::load(&db, &instance_name, &node_config, &coordinator_id).await?;
    let dar_pull = DarPull::new(
        &coordinator,
        &coordinator_instance,
        &expectations.dar_filenames,
        &expectations.dar_hashes,
    );

    let client = NoiseClient::new(
        node_config.clone(),
        coordinator,
        coordinator_instance.clone(),
    )
    .await?;

    tracing::info!("Noise client initialized, entering command polling loop");

    let kind = expectations.kind;
    let reporter = client.clone();
    // A refused pull is reported like any failure of the run.
    let result = match dar_pull {
        Ok(dar_pull) => {
            run_peer(
                node_config,
                client,
                db,
                instance_name,
                expectations,
                dar_pull,
                workflow_auth,
            )
            .await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = &result {
        let report = DeclineInvitationPayload {
            kind,
            reason: Some(format!("{e:#}")),
            workflow_instance: (!coordinator_instance.is_empty()).then_some(coordinator_instance),
            abandoned: true,
        };
        tokio::spawn(report_departure(reporter, report));
    }
    result
}

/// Poll the coordinator and execute its commands until it disconnects this
/// peer, or until a failure ends the run.
async fn run_peer(
    node_config: NodeConfig,
    client: NoiseClient,
    db: SqlitePool,
    instance_name: String,
    expectations: PeerExpectations,
    dar_pull: Option<DarPull>,
    workflow_auth: Option<WorkflowAuth>,
) -> Result {
    PeerRun {
        node_config,
        client,
        db,
        instance_name,
        expectations,
        dar_pull,
        workflow_auth,
        refreshed_owner_keys: false,
        consecutive_errors: 0,
        consecutive_no_workflow: 0,
        consecutive_step_failures: 0,
        consecutive_upload_failures: 0,
    }
    .run()
    .await
}

/// Why a command did not complete.
pub(super) enum StepError {
    /// The step failed, and the coordinator may send the command again. The
    /// failure counts against the run's retry budget.
    Retry(String),
    /// The run cannot go on.
    Abort(anyhow::Error),
}

impl From<anyhow::Error> for StepError {
    fn from(e: anyhow::Error) -> Self {
        Self::Abort(e)
    }
}

impl From<NoiseError> for StepError {
    fn from(e: NoiseError) -> Self {
        Self::Abort(e.into())
    }
}

/// The result of one command.
pub(super) type StepResult<T = ()> = std::result::Result<T, StepError>;

/// What the loop does after a command.
pub(super) enum Next {
    /// Poll the coordinator for the next command.
    Poll,
    /// The coordinator disconnected this peer: the run is over.
    Disconnect,
    /// This node's run is cancelled: the run stops without a failure.
    Stop,
}

/// The outcome of one poll of the coordinator.
enum Polled {
    /// The coordinator sent a command.
    Command(Message),
    /// The poll failed and has already waited before the next one.
    Again,
    /// The coordinator has no run, but its durable receipt shows that this
    /// add-party member already finished: the run is over.
    Finished,
}

/// One peer run: what its commands need, and the counters that decide when
/// it gives up.
pub(super) struct PeerRun {
    pub(super) node_config: NodeConfig,
    pub(super) client: NoiseClient,
    pub(super) db: SqlitePool,
    pub(super) instance_name: String,
    pub(super) expectations: PeerExpectations,
    /// The pull of the invitation's DARs one by one, when the coordinator
    /// keeps the bundle.
    pub(super) dar_pull: Option<DarPull>,
    pub(super) workflow_auth: Option<WorkflowAuth>,
    /// A kick refused on stale owner-key records asks the peers for their
    /// keys once per run, then checks again.
    pub(super) refreshed_owner_keys: bool,
    /// Polls in a row that did not reach the coordinator.
    consecutive_errors: i32,
    /// Polls in a row that the coordinator answered with no active workflow.
    consecutive_no_workflow: usize,
    /// Steps in a row that failed, whatever the cause.
    pub(super) consecutive_step_failures: usize,
    /// Signature uploads in a row that failed. Only a successful upload
    /// resets it.
    pub(super) consecutive_upload_failures: usize,
}

impl PeerRun {
    async fn run(mut self) -> Result {
        let peer_kind = self.expectations.kind;
        if peer_kind == WorkflowKind::AddParty {
            self.check_completion_acknowledgement_support().await?;
        }

        // Command polling loop
        loop {
            // Poll coordinator for next command (with payload for commands that need data)
            let message = match self.next_command().await? {
                Polled::Command(message) => message,
                Polled::Again => continue,
                Polled::Finished => break,
            };
            let command = message.msg_type;
            let payload = message.payload;

            // A cancelled peer run stops here. The coordinator can keep asking for
            // signatures and topology writes after its own cancel or its teardown
            // after a decline, and this node must not sign for a run that the
            // coordinator cancelled. `Wait` and `Disconnect` change nothing. A
            // status that cannot be read counts as a failed step, so the command
            // does not run on a guess.
            if !matches!(command, MessageType::Wait | MessageType::Disconnect) {
                match peer_run_is_cancelled(&self.db, &self.instance_name).await {
                    Ok(true) => {
                        tracing::info!(
                            "Peer run {instance_name} is cancelled; ignoring {command:?} and stopping",
                            instance_name = self.instance_name
                        );
                        break;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        retry_peer_step(
                            &mut self.consecutive_step_failures,
                            command,
                            format!("Could not read the run status before {command:?}: {e:#}"),
                        )
                        .await?;
                        continue;
                    }
                }
            }

            // Only commands that belong to the accepted workflow kind are
            // executed. A Contracts invitation must not become a licence to sign
            // a kick's topology transactions.
            let outcome = if command_matches_kind(peer_kind, command) {
                persist_peer_step(&self.db, &self.instance_name, peer_kind, command).await;
                self.run_command(command, &payload).await
            } else {
                Err(StepError::Retry(format!(
                    "Refusing {command:?}: the accepted invitation is for a {peer_kind:?} workflow"
                )))
            };

            // Keep every failure path on the same counter and backoff policy.
            match outcome {
                Ok(Next::Poll) => {}
                Ok(Next::Disconnect | Next::Stop) => break,
                Err(StepError::Retry(reason)) => {
                    retry_peer_step(&mut self.consecutive_step_failures, command, reason).await?;
                }
                Err(StepError::Abort(e)) => return Err(e),
            }
        }

        tracing::info!("Peer shutting down");
        Ok(())
    }

    /// Refuse a coordinator that cannot take this add-party member's
    /// completion acknowledgement.
    async fn check_completion_acknowledgement_support(&self) -> Result {
        let mut attempts = 0;
        let response = loop {
            match self
                .client
                .send_message(&Message::new_empty(MessageType::Health))
                .await
            {
                Ok(response) => break response,
                Err(error) => {
                    attempts += 1;
                    if attempts >= 3 {
                        return Err(error.into());
                    }
                    tracing::warn!(%error, attempts, "Retrying coordinator capability probe");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        let health = health::classify_health_reply(&response);
        anyhow::ensure!(
            health
                .features
                .iter()
                .any(|feature| feature == crate::consts::ADD_PARTY_DISCONNECT_ACK),
            "Coordinator lacks AddParty completion acknowledgement support"
        );
        Ok(())
    }

    /// Poll the coordinator once.
    async fn next_command(&mut self) -> Result<Polled> {
        // A peer that can read each DAR by index leaves the bundle on the
        // coordinator, so the chunked limit applies to one DAR, not the set.
        let left_on_coordinator = self.dar_pull.as_ref().map(|_| MessageType::UploadDars);
        match self
            .client
            .get_next_command_leaving_chunks(left_on_coordinator)
            .await
        {
            Ok(msg) => {
                self.consecutive_errors = 0; // Reset error count on success
                self.consecutive_no_workflow = 0;
                Ok(Polled::Command(msg))
            }
            Err(e) => {
                // A 503 means the coordinator is reachable but has no active
                // workflow registered — either it is still resuming after a
                // restart (transient) or its workflow was cancelled / dismissed
                // while we were offline (permanent). The TCP round-trip
                // succeeded, so reset the connection-error count and instead
                // give the coordinator a bounded number of polls to
                // (re-)register before giving up, so a resumed run doesn't poll
                // a dead coordinator forever. The counter resets on any real
                // reply above, so a slow resume rides through.
                if matches!(&e, NoiseError::BadStatusCode(code, _) if code.as_u16() == 503) {
                    if self.expectations.kind == WorkflowKind::AddParty
                        && self.client.verify_add_party_receipt().await.is_ok()
                    {
                        tracing::info!("Recovered AddParty completion from its durable receipt");
                        return Ok(Polled::Finished);
                    }
                    self.consecutive_errors = 0;
                    self.consecutive_no_workflow += 1;
                    if self.consecutive_no_workflow >= MAX_CONSECUTIVE_NO_WORKFLOW_POLLS {
                        tracing::error!(
                            "Coordinator reported no active workflow for \
                             {MAX_CONSECUTIVE_NO_WORKFLOW_POLLS} polls; the workflow was \
                             cancelled or dismissed. Aborting."
                        );
                        anyhow::bail!(
                            "Peer failed: coordinator has no active workflow (cancelled or dismissed)"
                        );
                    }
                    tracing::warn!(
                        "Poll {consecutive_no_workflow}/{MAX_CONSECUTIVE_NO_WORKFLOW_POLLS}: \
                         coordinator has no active workflow yet, retrying",
                        consecutive_no_workflow = self.consecutive_no_workflow
                    );
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    return Ok(Polled::Again);
                }

                // The coordinator serves the same payload on every poll, so
                // one above this node's limit never fits. A retry only delays
                // the report.
                if matches!(e, NoiseError::PayloadTooLarge { .. }) {
                    anyhow::bail!("Peer failed on the coordinator's payload: {e}");
                }

                self.consecutive_errors += 1;

                // Per-attempt failures are WARN, not ERROR — the loop's design
                // is to tolerate transient blips (e.g. coordinator restarting
                // briefly during peer-config reload). Only the final-strike
                // bail is logged at ERROR. This keeps test logs readable when
                // a known restart cycle produces one or two retries that
                // succeed on the next attempt.
                tracing::warn!(
                    "Attempt {consecutive_errors}/3: failed to get next command: {e}",
                    consecutive_errors = self.consecutive_errors
                );

                // If we get multiple connection refused errors in a row,
                // the coordinator has likely shut down or there's a persistent error
                if self.consecutive_errors >= 3 {
                    tracing::error!(
                        "Failed to communicate with coordinator after 3 attempts. Aborting."
                    );
                    anyhow::bail!(
                        "Peer failed: persistent communication errors with coordinator: {e}"
                    );
                }

                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(Polled::Again)
            }
        }
    }

    /// Execute one command of the accepted workflow kind.
    async fn run_command(&mut self, command: MessageType, payload: &[u8]) -> StepResult<Next> {
        match command {
            MessageType::Wait => {
                tracing::trace!("Received command: Wait");
                // Coordinator says to wait, poll again after delay
                tokio::time::sleep(Duration::from_millis(peer_wait_poll_delay_ms())).await;
            }
            MessageType::RetireLegacyKeys => return self.retire_legacy_keys(payload).await,
            MessageType::Disconnect => {
                if self.expectations.kind == WorkflowKind::AddParty {
                    self.acknowledge_add_party_completion().await?;
                }
                tracing::info!("Received disconnect command, shutting down");
                return Ok(Next::Disconnect);
            }
            MessageType::UploadDars => self.upload_dars(payload).await?,
            MessageType::GenerateKeys => self.generate_keys(payload).await?,
            MessageType::SignDns => self.sign_dns(payload).await?,
            MessageType::SignP2p => self.sign_p2p(payload).await?,
            MessageType::SignSubmissions => self.sign_submissions(payload).await?,
            MessageType::SignKick => self.sign_membership(Membership::Kick, payload).await?,
            MessageType::SignChangeThreshold => {
                self.sign_membership(Membership::ChangeThreshold, payload)
                    .await?
            }
            MessageType::SignRotateKey => self.sign_rotate_key(payload).await?,
            MessageType::RecordRotatedKey => self.record_rotated_key(payload).await?,
            MessageType::GenerateAddPartyKeys => self.generate_add_party_keys(payload).await?,
            MessageType::SignAddParty => {
                self.sign_membership(Membership::AddParty, payload).await?
            }
            MessageType::ImportAcs => self.import_acs(payload).await?,
            MessageType::ClearOnboardingFlag => self.clear_onboarding_flag(payload).await?,
            MessageType::SignClearOnboarding => self.sign_clear_onboarding(payload).await?,
            _ => {
                tracing::warn!("Unexpected message type: {command:?}");
            }
        }
        Ok(Next::Poll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn insert_peer_run(db: &SqlitePool, status: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES ('run', 'Kick', 'Peer', ?, 'Active', 0, 1, '{}', '[]', '[]', 0, 0)",
        )
        .bind(status)
        .execute(db)
        .await?;
        Ok(())
    }

    /// The peer loop stops quietly when this check says yes. A cancelled run
    /// that reads as live would sign for a run its coordinator dropped. A
    /// failed, finished or idle run that reads as cancelled would stop without
    /// reporting its failure. A missing row is not a cancel.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn only_a_cancelled_row_cancels_a_peer_run(db: SqlitePool) -> Result {
        assert!(
            !peer_run_is_cancelled(&db, "run").await?,
            "a run with no row read as cancelled"
        );
        for (status, cancelled) in [
            ("cancelled", true),
            ("inprogress", false),
            ("failed", false),
            ("completed", false),
            ("idle", false),
        ] {
            sqlx::query("DELETE FROM workflow_runs")
                .execute(&db)
                .await?;
            insert_peer_run(&db, status).await?;
            assert_eq!(
                peer_run_is_cancelled(&db, "run").await?,
                cancelled,
                "a {status} peer run"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod old_add_party_coordinator_tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use hyper::{Body, Response};
    use tokio::net::TcpListener;
    use tokio_noise::handshakes::nn_psk2::Responder;

    use super::*;
    use crate::{
        canton_id::CantonId,
        noise::{Message, NoiseKeypair, server::NoiseServer},
        workflow::add_party::{self, AddPartyStep},
    };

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
        node.node.participant_id = Some(CantonId::parse(&format!(
            "peer::1220{digest}",
            digest = "a".repeat(64)
        ))?);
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
        run_commands_with_route(node, row, commands, None, None, false).await
    }

    async fn run_commands_with_route(
        node: NodeConfig,
        row: PeerRow,
        commands: Vec<Message>,
        route: Option<Arc<NoiseServer<AddPartyStep>>>,
        receipt_path: Option<std::path::PathBuf>,
        retry_health: bool,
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
            participant_id: CantonId::parse(&format!(
                "coordinator::1220{digest}",
                digest = "b".repeat(64)
            ))?,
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
        let completions = Arc::new(AtomicUsize::new(0));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::new(Mutex::new(VecDeque::from(commands)));
        let server_polls = polls.clone();
        let server_completions = completions.clone();
        let server_reports = reports.clone();
        let route = Arc::new(tokio::sync::Mutex::new(route));
        let server = tokio::spawn(async move {
            let mut dropped_probe = false;
            loop {
                let (socket, _) = listener.accept().await?;
                if retry_health && !dropped_probe {
                    dropped_probe = true;
                    drop(socket);
                    continue;
                }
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
                            let reply = Message::new(MessageType::HealthResponse, serde_json::to_vec(&serde_json::json!({"participant_id":"test", "in_workflow":false, "workflow":null, "version":"1.17.1", "features": if retry_health { vec![crate::consts::ADD_PARTY_DISCONNECT_ACK] } else { vec![] }}))?);
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        if message.msg_type == MessageType::AddPartyReceipt {
                            let reply = if let Some(path) = receipt_path.as_ref() {
                                let db = crate::db::connect(path).await?;
                                let peer = format!("peer::1220{digest}", digest = "a".repeat(64));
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
                                    CantonId::parse(&format!("peer::1220{digest}", digest = "a".repeat(64)))?,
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
                                completions.fetch_add(1, Ordering::Relaxed);
                            // A status update waits for an ack; other reports
                            // take any reply.
                            if message.msg_type == MessageType::StatusUpdate {
                                if message.payload == add_party::COMPLETION_STATUS && attempt == 0 {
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
            completions: completions.load(Ordering::Relaxed),
            reports,
        })
    }

    /// Check that a peer which gave up told the coordinator, once, and why.

    #[tokio::test]
    async fn capability_probe_recovers_after_transport_failure() -> Result {
        let dir = tempfile::tempdir()?;
        let mut node = NodeConfig::default().with_root_dir(dir.path());
        node.node.participant_id = Some(CantonId::parse(&format!(
            "peer::1220{digest}",
            digest = "a".repeat(64)
        ))?);
        let run = run_commands_with_route(
            node,
            PeerRow::in_progress(WorkflowKind::AddParty),
            vec![Message::new_empty(MessageType::Disconnect)],
            None,
            None,
            true,
        )
        .await?;
        run.result?;
        assert_eq!(run.polls.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn old_coordinator_is_refused_before_any_command_poll() -> Result {
        let run = run_commands(
            WorkflowKind::AddParty,
            vec![Message::new(
                MessageType::GenerateAddPartyKeys,
                b"{}".to_vec(),
            )],
        )
        .await?;
        let error = run.result.expect_err("an old coordinator must be refused");
        assert!(format!("{error:#}").contains("Coordinator lacks AddParty"));
        assert!(
            run.polls.is_empty(),
            "the peer requested an AddParty command"
        );
        assert_eq!(run.completions, 0, "the peer executed a command");
        Ok(())
    }
}
