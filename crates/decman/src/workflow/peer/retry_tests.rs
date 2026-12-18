//! Drive the real peer loop with scripted Noise commands, without a Canton node.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use canton_proto_rs::com::digitalasset::canton::admin::participant::v30::{
    UploadDarRequest, UploadDarResponse,
};
use hyper::{Body, Response, header::HeaderValue, server::conn::Http};
use prost::Message as _;
use sqlx::SqlitePool;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_noise::handshakes::nn_psk2::Responder;

use super::start_peer;
use crate::{
    canton_id::CantonId,
    config::{NetworkConfig, NodeConfig, Peer},
    consts::MAX_CONSECUTIVE_STEP_FAILURES,
    error::Result,
    noise::{
        CHUNK_SIZE, MAX_PAYLOAD_SIZE, Message, MessageType, NoiseKeypair, server::NoiseServer,
    },
    server::{DeclineInvitationPayload, RequestDarPayload, WorkflowKind},
    signing::fake_admin_api::{FakeAdminApi, TestNode},
    utils,
    workflow::{
        add_party::{self, AddPartyStep},
        kick,
        storage::WorkflowStorage,
    },
};

/// The coordinator's run instance, as the accepted invitation names it.
pub(in crate::workflow) const COORDINATOR_RUN: &str = "coordinator-run";

/// What the scripted coordinator saw of one peer run.
pub(in crate::workflow) struct PeerRun {
    pub(in crate::workflow) result: Result,
    pub(in crate::workflow) polls: Vec<Instant>,
    pub(in crate::workflow) completions: usize,
    /// Failure reports the peer sent after giving up.
    pub(in crate::workflow) reports: Vec<DeclineInvitationPayload>,
    /// The DARs the peer asked for with `RequestDar`, in order.
    pub(in crate::workflow) dar_requests: Vec<RequestDarPayload>,
    /// Chunks the peer read of a chunked command's payload.
    pub(in crate::workflow) command_chunks: usize,
    /// The DARs the peer uploaded to its participant, as (description, bytes).
    pub(in crate::workflow) uploads: Vec<(String, Vec<u8>)>,
}

/// A scripted coordinator's side of one peer run.
#[derive(Default)]
pub(in crate::workflow) struct Script {
    /// Answers to the peer's polls, in order. `Disconnect` once they run out.
    pub(in crate::workflow) commands: Vec<Message>,
    /// The DAR filenames of the accepted invitation.
    pub(in crate::workflow) dar_filenames: Vec<String>,
    /// The DAR hashes of the accepted invitation.
    pub(in crate::workflow) dar_hashes: Vec<String>,
    /// The payload of a chunked command, read by a `GetChunk` routed to the run.
    pub(in crate::workflow) command_payload: Vec<u8>,
    /// The run's DARs, served by index to `RequestDar`.
    pub(in crate::workflow) dars: Vec<(String, Vec<u8>)>,
    /// A real AddParty coordinator that answers the peer in place of the
    /// script.
    pub(in crate::workflow) route: Option<Arc<NoiseServer<AddPartyStep>>>,
    /// The coordinator database that answers `AddPartyReceipt`. While it is
    /// set, the script refuses every status update, and a poll that no route
    /// answers gets a 503.
    pub(in crate::workflow) receipt_path: Option<std::path::PathBuf>,
}

/// The scripted coordinator, shared by every connection the peer opens.
#[derive(Default)]
struct Coordinator {
    commands: Mutex<VecDeque<Message>>,
    command_payload: Vec<u8>,
    dars: Vec<(String, Vec<u8>)>,
    /// The DAR whose chunks an unrouted `GetChunk` reads.
    dar_chunks: Mutex<Vec<u8>>,
    polls: Mutex<Vec<Instant>>,
    completions: AtomicUsize,
    reports: Mutex<Vec<DeclineInvitationPayload>>,
    dar_requests: Mutex<Vec<RequestDarPayload>>,
    command_chunks: AtomicUsize,
    dar_chunks_served: AtomicUsize,
    /// How long each `RequestDar` answer waits after the DAR is cached.
    dar_hold: Duration,
    dar_reply: DarReply,
    route: tokio::sync::Mutex<Option<Arc<NoiseServer<AddPartyStep>>>>,
    receipt_path: Option<std::path::PathBuf>,
}

/// How the scripted coordinator answers a `RequestDar`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::workflow) enum DarReply {
    /// Inline while the DAR fits one frame, chunked above that.
    #[default]
    Served,
    /// The reply head, then a body that never ends.
    Stalled,
    /// The whole DAR in one reply, whatever its size.
    Inline,
    /// A 503 with an `Error` frame on this build's wire version. Its reason
    /// holds a line break and a direction override, then `pad` bytes.
    Refused { pad: usize },
    /// Served as by default, but each chunk fetch of a DAR gets the 503 of
    /// [`DarReply::Refused`].
    ChunkRefused { pad: usize },
    /// Served as by default, but each chunk of a DAR carries `extra` more
    /// bytes than its share of the announced size.
    ChunkPadded { extra: usize },
}

impl Coordinator {
    fn answer(&self, message: Message) -> Result<Message> {
        Ok(match message.msg_type {
            MessageType::DeclineInvitation => {
                lock(&self.reports)?.push(serde_json::from_slice(&message.payload)?);
                Message::new_empty(MessageType::Ack)
            }
            MessageType::GetNextCommand => {
                lock(&self.polls)?.push(Instant::now());
                lock(&self.commands)?
                    .pop_front()
                    .unwrap_or_else(|| Message::new_empty(MessageType::Disconnect))
            }
            MessageType::RequestDar => self.serve_dar(&message.payload)?,
            // An unrouted chunk belongs to a DAR, a routed one to the command.
            MessageType::GetChunk if message.instance.is_empty() => {
                self.dar_chunks_served.fetch_add(1, Ordering::Relaxed);
                chunk(&lock(&self.dar_chunks)?, &message.payload)?
            }
            MessageType::GetChunk => {
                self.command_chunks.fetch_add(1, Ordering::Relaxed);
                chunk(&self.command_payload, &message.payload)?
            }
            // A status update waits for an ack; other reports take any reply.
            MessageType::StatusUpdate => {
                let attempt = self.completions.fetch_add(1, Ordering::Relaxed);
                let refused = self.receipt_path.is_some()
                    || (message.payload == add_party::COMPLETION_STATUS && attempt == 0);
                Message::new_empty(if refused {
                    MessageType::Error
                } else {
                    MessageType::Ack
                })
            }
            _ => {
                self.completions.fetch_add(1, Ordering::Relaxed);
                Message::new_empty(MessageType::Wait)
            }
        })
    }

    /// Serve DAR `index` as the coordinator does: inline while it fits one
    /// frame, chunked above that.
    fn serve_dar(&self, payload: &[u8]) -> Result<Message> {
        let request: RequestDarPayload = serde_json::from_slice(payload)?;
        lock(&self.dar_requests)?.push(request.clone());
        let Some((filename, dar)) = self.dars.get(request.index) else {
            let refusal = format!("run has no DAR at index {index}", index = request.index);
            return Ok(Message::new(MessageType::Error, refusal.into_bytes()));
        };
        if request.workflow_instance != COORDINATOR_RUN || *filename != request.filename {
            let refusal = format!(
                "DAR {index} of this run is {filename}",
                index = request.index
            );
            return Ok(Message::new(MessageType::Error, refusal.into_bytes()));
        }
        if dar.len() <= MAX_PAYLOAD_SIZE || self.dar_reply == DarReply::Inline {
            return Ok(Message::new(MessageType::Data, dar.clone()));
        }
        *lock(&self.dar_chunks)? = dar.clone();
        Ok(Message::new(
            MessageType::ChunkedCommand,
            chunked_meta(MessageType::Data, dar.len())?,
        ))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| anyhow::anyhow!("scripted coordinator lock poisoned"))
}

/// `ChunkedCommand` metadata that announces `size` bytes of `command`.
pub(in crate::workflow) fn chunked_meta(command: MessageType, size: usize) -> Result<Vec<u8>> {
    let mut meta = command.to_u16().to_be_bytes().to_vec();
    meta.extend_from_slice(&u32::try_from(size)?.to_be_bytes());
    meta.extend_from_slice(&u32::try_from(size.div_ceil(CHUNK_SIZE))?.to_be_bytes());
    Ok(meta)
}

/// The chunk of `payload` that a `GetChunk` asks for, framed with its index.
fn chunk(payload: &[u8], request: &[u8]) -> Result<Message> {
    let index: [u8; 4] = request.get(..4).context("short GetChunk")?.try_into()?;
    let start = usize::try_from(u32::from_be_bytes(index))? * CHUNK_SIZE;
    let data = payload
        .get(start..payload.len().min(start + CHUNK_SIZE))
        .context("GetChunk past the payload")?;
    let mut framed = index.to_vec();
    framed.extend_from_slice(data);
    Ok(Message::new(MessageType::Chunk, framed))
}

/// The DARs a participant received, as (description, bytes).
type Uploads = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A participant admin API that accepts every DAR upload and records it.
struct Participant {
    port: u16,
    uploads: Uploads,
    server: JoinHandle<()>,
}

impl Participant {
    async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let recorded = uploads.clone();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let service = hyper::service::service_fn(move |request| {
                    upload_dar(request, recorded.clone())
                });
                tokio::spawn(
                    Http::new()
                        .http2_only(true)
                        .serve_connection(socket, service),
                );
            }
        });
        Ok(Self {
            port,
            uploads,
            server,
        })
    }
}

/// Answer one unary `PackageService/UploadDar` call with success.
async fn upload_dar(request: hyper::Request<Body>, uploads: Uploads) -> Result<Response<Body>> {
    // A unary gRPC body is one frame: a compression flag, a length, the message.
    let body = hyper::body::to_bytes(request.into_body()).await?;
    let upload = UploadDarRequest::decode(body.get(5..).unwrap_or_default())?;
    for dar in upload.dars {
        lock(&uploads)?.push((dar.description.unwrap_or_default(), dar.bytes));
    }
    let reply = UploadDarResponse::default().encode_to_vec();
    let mut frame = vec![0];
    frame.extend_from_slice(&u32::try_from(reply.len())?.to_be_bytes());
    frame.extend_from_slice(&reply);
    let (mut sender, body) = Body::channel();
    tokio::spawn(async move {
        if sender.send_data(frame.into()).await.is_ok() {
            let mut trailers = hyper::HeaderMap::new();
            trailers.insert("grpc-status", HeaderValue::from_static("0"));
            sender.send_trailers(trailers).await.ok();
        }
    });
    Ok(Response::builder()
        .header(hyper::header::CONTENT_TYPE, "application/grpc")
        .body(body)?)
}

/// Give `node` a Noise key unless it has one, and serve `state` as a
/// coordinator that knows that key. Returns the peer entry that names the
/// coordinator.
async fn serve(node: &NodeConfig, state: Arc<Coordinator>) -> Result<(Peer, JoinHandle<Result>)> {
    tokio::fs::create_dir_all(node.data_dir()).await?;
    // A test that stands up the node's own peers saves the node's key first,
    // so that those peers can derive its pre-shared key.
    let keys = crate::noise::load_or_generate_keypair(node.key_file_path()).await?;

    let coordinator_keys = NoiseKeypair::generate();
    let psk = *coordinator_keys.derive_psk(&keys.public_key);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let coordinator = Peer {
        participant_id: CantonId::parse(COORDINATOR)?,
        name: "Scripted coordinator".into(),
        address: "127.0.0.1".into(),
        port: listener.local_addr()?.port(),
        public_key: coordinator_keys.public_key_hex(),
        party: None,
    };
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await?;
            let served = state.clone();
            hyper_noise::server::serve_http(
                socket,
                Responder::new(move |_: &[u8]| Some(psk)),
                move |_: &[u8], request: hyper::Request<Body>| {
                    let served = served.clone();
                    async move {
                        let bytes = hyper::body::to_bytes(request.into_body()).await?;
                        let message = Message::from_bytes(&bytes)?;
                        if message.msg_type == MessageType::Health {
                            let reply = Message::new(MessageType::HealthResponse, serde_json::to_vec(&serde_json::json!({"participant_id":"test", "in_workflow":false, "workflow":null, "version":"1.17.1", "features":[crate::consts::ADD_PARTY_DISCONNECT_ACK]}))?);
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        if message.msg_type == MessageType::AddPartyReceipt {
                            let reply = if let Some(path) = served.receipt_path.as_ref() {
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
                        {
                            let mut active_route = served.route.lock().await;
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
                                let reply = if terminal && served.receipt_path.is_some() {
                                    assert_eq!(reply.msg_type, MessageType::Ack);
                                    active_route.take();
                                    Message::new_empty(MessageType::Error)
                                } else {
                                    reply
                                };
                                return Ok::<_, anyhow::Error>(Response::new(Body::from(
                                    reply.to_bytes(),
                                )));
                            }
                        }
                        if served.receipt_path.is_some()
                            && message.msg_type == MessageType::GetNextCommand
                        {
                            return Ok::<_, anyhow::Error>(
                                Response::builder().status(503).body(Body::empty())?,
                            );
                        }
                        let dar_request = message.msg_type == MessageType::RequestDar;
                        let dar_chunk = message.msg_type == MessageType::GetChunk
                            && message.instance.is_empty();
                        let mut reply = served.answer(message)?;
                        if let DarReply::ChunkPadded { extra } = served.dar_reply
                            && dar_chunk
                        {
                            reply.payload.extend(std::iter::repeat_n(b'x', extra));
                        }
                        if dar_request {
                            tokio::time::sleep(served.dar_hold).await;
                        }
                        let refused = match served.dar_reply {
                            DarReply::Refused { pad } if dar_request => Some(pad),
                            DarReply::ChunkRefused { pad } if dar_chunk => Some(pad),
                            _ => None,
                        };
                        if let Some(pad) = refused {
                            let reason =
                                format!("refused\nERROR forged\u{202e}{filler}", filler = "x".repeat(pad));
                            let refusal = Message::new(MessageType::Error, reason.into_bytes());
                            return Ok(Response::builder()
                                .status(hyper::StatusCode::SERVICE_UNAVAILABLE)
                                .body(Body::from(refusal.to_bytes()))?);
                        }
                        if dar_request && served.dar_reply == DarReply::Stalled {
                            let (sender, body) = Body::channel();
                            tokio::spawn(async move {
                                let _open = sender;
                                std::future::pending::<()>().await;
                            });
                            return Ok(Response::new(body));
                        }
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
    Ok((coordinator, server))
}

/// A peer node and a scripted coordinator that serves DARs, for tests that
/// fetch DARs without the peer loop.
pub(in crate::workflow) struct DarServer {
    pub(in crate::workflow) node: NodeConfig,
    pub(in crate::workflow) coordinator: Peer,
    state: Arc<Coordinator>,
    server: JoinHandle<Result>,
    _root: tempfile::TempDir,
}

impl DarServer {
    /// Serve `dars` by index. Each `RequestDar` answer waits `hold` after
    /// the coordinator cached the DAR, so a second request can replace the
    /// cache before the first reads its chunks.
    pub(in crate::workflow) async fn start(
        dars: Vec<(String, Vec<u8>)>,
        hold: Duration,
    ) -> Result<Self> {
        Self::with(Coordinator {
            dars,
            dar_hold: hold,
            ..Coordinator::default()
        })
        .await
    }

    /// Serve `dars` by index, each `RequestDar` answered as `reply` says.
    pub(in crate::workflow) async fn replying(
        dars: Vec<(String, Vec<u8>)>,
        reply: DarReply,
    ) -> Result<Self> {
        Self::with(Coordinator {
            dars,
            dar_reply: reply,
            ..Coordinator::default()
        })
        .await
    }

    async fn with(state: Coordinator) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut node = NodeConfig::default().with_root_dir(root.path());
        node.node.participant_id = Some(CantonId::parse(&format!(
            "peer::1220{digest}",
            digest = "a".repeat(64)
        ))?);
        let state = Arc::new(state);
        let (coordinator, server) = serve(&node, state.clone()).await?;
        Ok(Self {
            node,
            coordinator,
            state,
            server,
            _root: root,
        })
    }

    /// The DARs asked for so far, in order.
    pub(in crate::workflow) fn requests(&self) -> Result<Vec<RequestDarPayload>> {
        Ok(lock(&self.state.dar_requests)?.clone())
    }

    /// How many chunks of a DAR the coordinator served.
    pub(in crate::workflow) fn dar_chunks_served(&self) -> usize {
        self.state.dar_chunks_served.load(Ordering::Relaxed)
    }
}

impl Drop for DarServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Drive the real peer loop through `commands` from a scripted coordinator.
async fn run_commands(kind: WorkflowKind, commands: Vec<Message>) -> Result<PeerRun> {
    run_script(
        kind,
        Script {
            commands,
            ..Script::default()
        },
    )
    .await
}

/// Drive the real peer loop through `script`, with a participant that accepts
/// every upload.
///
/// Each run opens its own database, so concurrent runs never wait on one
/// SQLite write lock.
pub(in crate::workflow) async fn run_script(kind: WorkflowKind, script: Script) -> Result<PeerRun> {
    let root = tempfile::tempdir()?;
    let participant = Participant::start().await?;
    let mut node = NodeConfig::default().with_root_dir(root.path());
    node.node.participant_id = Some(CantonId::parse(&format!(
        "peer::1220{digest}",
        digest = "a".repeat(64)
    ))?);
    node.canton.admin_api_host = "127.0.0.1".into();
    node.canton.admin_api_port = participant.port;
    let row = PeerRow {
        config_json: serde_json::json!({
            "dar_filenames": script.dar_filenames,
            "dar_hashes": script.dar_hashes,
        })
        .to_string(),
        ..PeerRow::in_progress(kind)
    };
    let run = run_script_on(node, row, script).await;
    participant.server.abort();
    let mut run = run?;
    run.uploads = lock(&participant.uploads)?.clone();
    Ok(run)
}

/// The participant id of the scripted coordinator.
const COORDINATOR: &str =
    "coordinator::1220bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The peer's own `workflow_runs` row, as its operator left it.
struct PeerRow {
    kind: WorkflowKind,
    status: &'static str,
    dec_party_id: Option<String>,
    /// The accepted invitation, as `insert_peer_run` stores it.
    config_json: String,
}

impl PeerRow {
    fn in_progress(kind: WorkflowKind) -> Self {
        Self {
            kind,
            status: "inprogress",
            dec_party_id: None,
            config_json: "{}".to_string(),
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
    let script = Script {
        commands,
        route,
        receipt_path,
        ..Script::default()
    };
    run_script_on(node, row, script).await
}

/// Drive the real peer loop on `node` through `script`, from a peer row in
/// the state `row`.
async fn run_script_on(node: NodeConfig, row: PeerRow, script: Script) -> Result<PeerRun> {
    let kind = row.kind;
    let db = crate::db::connect(&node.db_path()).await?;
    crate::db::MIGRATOR.run(&db).await?;
    let state = Arc::new(Coordinator {
        commands: Mutex::new(script.commands.into()),
        command_payload: script.command_payload,
        dars: script.dars,
        route: tokio::sync::Mutex::new(script.route),
        receipt_path: script.receipt_path,
        ..Coordinator::default()
    });
    let (coordinator, server) = serve(&node, state.clone()).await?;
    let instance = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at,
          dec_party_id)
         VALUES (?, ?, 'Peer', ?, 'Active', 0, 1, ?, '[]', '[]', 0, 0, ?)",
    )
    .bind(&instance)
    .bind(kind.as_str())
    .bind(row.status)
    .bind(row.config_json)
    .bind(row.dec_party_id)
    .execute(&db)
    .await?;

    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        start_peer(
            node,
            coordinator,
            db.clone(),
            instance,
            COORDINATOR_RUN.into(),
            None,
        ),
    )
    .await;
    if matches!(outcome, Ok(Err(_))) {
        // The peer reports its failure from a background task.
        let reported = async {
            while lock(&state.reports).map_or(true, |reports| reports.is_empty()) {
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
    Ok(PeerRun {
        result: outcome?,
        polls: lock(&state.polls)?.clone(),
        completions: state.completions.load(Ordering::Relaxed),
        reports: lock(&state.reports)?.clone(),
        dar_requests: lock(&state.dar_requests)?.clone(),
        command_chunks: state.command_chunks.load(Ordering::Relaxed),
        uploads: Vec::new(),
    })
}

/// Check that a peer which gave up told the coordinator, once, and why.
pub(in crate::workflow) fn assert_reported(run: &PeerRun, kind: WorkflowKind) {
    let [report] = run.reports.as_slice() else {
        panic!(
            "expected one failure report, got {len}",
            len = run.reports.len()
        );
    };
    let error = run.result.as_ref().err().map(|e| format!("{e:#}"));
    assert!(report.abandoned, "the report was sent as a plain decline");
    assert_eq!(report.kind, kind);
    assert_eq!(report.workflow_instance.as_deref(), Some(COORDINATOR_RUN));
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
        anyhow::bail!(
            "expected one failure report, got {len}",
            len = run.reports.len()
        );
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
async fn awaiting_retirement(status: &'static str) -> Result<(FakeAdminApi, TestNode, PeerRow)> {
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
        config_json: "{}".to_string(),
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
        anyhow::bail!(
            "expected one Authorize request, got {len}",
            len = sent.len()
        );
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
    let peer = CantonId::parse(&format!("peer::1220{digest}", digest = "a".repeat(64)))?;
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
    let peer = CantonId::parse(&format!("peer::1220{digest}", digest = "a".repeat(64)))?;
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

/// The members, keys and chain state of a party on a fake Canton node, for
/// peer runs that check owner keys.
mod owner_keys {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use canton_proto_rs::com::digitalasset::canton::{
        crypto::v30::{SigningKeyUsage, SigningKeysWithThreshold, SigningPublicKey},
        protocol::v30::{
            DecentralizedNamespaceDefinition, PartyToParticipant, SignedTopologyTransaction,
            TopologyMapping, TopologyTransaction, enums, party_to_participant::HostingParticipant,
            topology_mapping,
        },
        version::v1::{UntypedVersionedMessage, untyped_versioned_message},
    };

    use super::*;
    use crate::{
        db::{
            rows::{DecPartyParticipantRow, DecPartyRow},
            schema::{Commitable, SchemaRead, SchemaWrite},
        },
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode, VaultKey},
        },
        workflow::{
            onboarding::steps::generate_keys::encode_keys_payload, storage::identity_kinds,
        },
    };

    pub(super) fn member(name: &str, digit: char) -> Result<CantonId> {
        CantonId::parse(&format!(
            "{name}::1220{digest}",
            digest = digit.to_string().repeat(64)
        ))
    }

    /// A namespace key, as the vault reports one.
    fn namespace_key(seed: u8) -> SigningPublicKey {
        SigningPublicKey {
            usage: vec![SigningKeyUsage::Namespace as i32],
            ..VaultKey::software("namespace", seed).public_key
        }
    }

    fn daml_key(seed: u8) -> SigningPublicKey {
        VaultKey::software("daml", seed).public_key
    }

    /// The owner fingerprint of member `seed`.
    pub(super) fn owner(seed: u8) -> String {
        utils::compute_fingerprint(&namespace_key(seed)).to_string()
    }

    pub(super) fn party() -> Result<CantonId> {
        CantonId::parse(&format!("party::1220{digest}", digest = "7".repeat(64)))
    }

    pub(super) fn dns(
        serial: u32,
        threshold: u32,
        owners: &[u8],
    ) -> Result<(u32, DecentralizedNamespaceDefinition)> {
        Ok((
            serial,
            DecentralizedNamespaceDefinition {
                decentralized_namespace: party()?.namespace.to_hex(),
                threshold: i32::try_from(threshold)?,
                owners: owners.iter().map(|seed| owner(*seed)).collect(),
            },
        ))
    }

    /// The party hosted by `hosts`, with member `seed + 10`'s Daml key for
    /// each `(host, seed)`.
    pub(super) fn p2p(threshold: u32, hosts: &[(&CantonId, u8)]) -> Result<PartyToParticipant> {
        Ok(PartyToParticipant {
            party: party()?.to_string(),
            threshold,
            participants: hosts
                .iter()
                .map(|(uid, _)| HostingParticipant {
                    participant_uid: uid.to_string(),
                    permission: enums::ParticipantPermission::Confirmation as i32,
                    onboarding: None,
                })
                .collect(),
            party_signing_keys: Some(SigningKeysWithThreshold {
                keys: hosts.iter().map(|(_, seed)| daml_key(seed + 10)).collect(),
                threshold,
            }),
        })
    }

    /// A proposal at `serial`, as the coordinator ships it.
    pub(super) fn proposal(serial: u32, mapping: topology_mapping::Mapping) -> Vec<u8> {
        let transaction = TopologyTransaction {
            operation: enums::TopologyChangeOp::AddReplace as i32,
            serial,
            mapping: Some(TopologyMapping {
                mapping: Some(mapping),
            }),
        };
        utils::encode_length_prefixed_message(&SignedTopologyTransaction {
            transaction: UntypedVersionedMessage {
                version: 30,
                wrapper: Some(untyped_versioned_message::Wrapper::Data(
                    transaction.encode_to_vec(),
                )),
            }
            .encode_to_vec(),
            ..Default::default()
        })
    }

    /// A node on `fake`, its database migrated and its Noise key saved.
    pub(super) async fn node(fake: &FakeAdminApi) -> Result<(TestNode, SqlitePool, NoiseKeypair)> {
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        let db = crate::db::connect(&node.config.db_path()).await?;
        crate::db::MIGRATOR.run(&db).await?;
        tokio::fs::create_dir_all(node.config.data_dir()).await?;
        let keys = NoiseKeypair::generate();
        keys.save_to_file(node.config.key_file_path()).await?;
        Ok((node, db, keys))
    }

    /// Cache the party with `hosts` as `(participant, owner key on record)`
    /// and `owners` as its owner set, and record this node's own keys as
    /// member `own_seed`.
    pub(super) async fn cache_party(
        db: &SqlitePool,
        self_id: &CantonId,
        own_seed: u8,
        owners: &[u8],
        hosts: &[(&CantonId, Option<u8>)],
    ) -> Result {
        let party = party()?;
        let mut tx = db.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            party_id: party.to_string(),
            prefix: party.prefix.clone(),
            threshold: 2,
            updated_at: 0,
            my_owner_key: None,
            confirmation_threshold: None,
        })
        .await?;
        let owners: Vec<String> = owners.iter().map(|seed| owner(*seed)).collect();
        tx.replace_dec_party_owners(&party, &owners).await?;
        let rows: Vec<DecPartyParticipantRow> = hosts
            .iter()
            .map(|(uid, seed)| DecPartyParticipantRow {
                dec_party_id: party.to_string(),
                participant_uid: uid.to_string(),
                permission: "confirmation".to_string(),
                owner_key: seed.map(owner),
                signing_key: None,
            })
            .collect();
        tx.replace_dec_party_participants(&party, &rows).await?;
        Commitable::commit(tx).await?;
        record_keys(db, self_id, own_seed).await
    }

    /// Record member `seed`'s key bundle as `member`'s identity row.
    pub(super) async fn record_keys(db: &SqlitePool, member: &CantonId, seed: u8) -> Result {
        db.write_identity(
            &party()?,
            identity_kinds::PEER_PUBLIC_KEYS,
            &member.to_string(),
            &encode_keys_payload(&namespace_key(seed), &daml_key(seed + 10)),
        )
        .await
    }

    /// A peer of this node that answers each owner-key request with
    /// `owner_keys`, listed in the node's peer table as `participant`.
    pub(super) async fn answering_peer(
        db: &SqlitePool,
        node_keys: &NoiseKeypair,
        participant: &CantonId,
        owner_keys: serde_json::Value,
    ) -> Result<(Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let peer_keys = NoiseKeypair::generate();
        let psk = *peer_keys.derive_psk(&node_keys.public_key);
        let answer =
            Message::new(MessageType::OwnerKeys, serde_json::to_vec(&owner_keys)?).to_bytes();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let counter = counter.clone();
                let answer = answer.clone();
                tokio::spawn(async move {
                    let respond = move |_: &[u8], _: hyper::Request<Body>| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let response = Response::new(Body::from(answer.clone()));
                        async move { Ok::<_, hyper::Error>(response) }
                    };
                    let responder = Responder::new(move |_: &[u8]| Some(psk));
                    let _ = hyper_noise::server::serve_http(socket, responder, respond, None).await;
                });
            }
        });
        let mut tx = db.begin_transaction().await?;
        tx.insert_peer(&Peer {
            participant_id: participant.clone(),
            name: "answering peer".into(),
            address: "127.0.0.1".into(),
            port,
            public_key: peer_keys.public_key_hex(),
            party: None,
        })
        .await?;
        Commitable::commit(tx).await?;
        Ok((asked, server))
    }

    pub(super) fn asked(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }

    /// The owner key on record for `participant`, read from the node's
    /// database after its run closed it.
    pub(super) async fn recorded_key(
        node: &TestNode,
        participant: &CantonId,
    ) -> Result<Option<String>> {
        let db = crate::db::connect(&node.config.db_path()).await?;
        let key = db
            .get_dec_party_participants(&party()?)
            .await?
            .into_iter()
            .find(|row| row.participant_uid == participant.to_string())
            .and_then(|row| row.owner_key);
        db.close().await;
        Ok(key)
    }
}

/// A kick of node2 (member 3) from a party of this node (member 1), the
/// coordinator (member 2), node2 and node3 (member 4). This node has no
/// owner key on record for node3, so its check refuses until a refresh
/// fills one in. node3 answers owner-key requests with `node3_answers`.
struct KickFixture {
    _fake: FakeAdminApi,
    node: TestNode,
    node3: CantonId,
    asked: Arc<AtomicUsize>,
    _peer: tokio::task::JoinHandle<()>,
    row: PeerRow,
    sign_kick: Message,
}

async fn kick_fixture(node3_answers: serde_json::Value) -> Result<KickFixture> {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::topology_mapping::Mapping;
    use owner_keys::*;

    let fake = FakeAdminApi::start(vec![]).await?;
    let (node, db, keys) = node(&fake).await?;
    let me = node.config.participant_id().clone();
    let coordinator = CantonId::parse(COORDINATOR)?;
    let (node2, node3) = (member("node2", '2')?, member("node3", '3')?);
    let party = party()?;

    let (serial, head_dns) = dns(2, 3, &[1, 2, 3, 4])?;
    fake.publish_namespace(i32::try_from(serial)?, head_dns);
    fake.publish_p2p(
        5,
        p2p(3, &[(&me, 1), (&coordinator, 2), (&node2, 3), (&node3, 4)])?,
    );
    cache_party(
        &db,
        &me,
        1,
        &[1, 2, 3, 4],
        &[
            (&me, Some(1)),
            (&coordinator, Some(2)),
            (&node2, None),
            (&node3, None),
        ],
    )
    .await?;
    let (asked, peer) = answering_peer(&db, &keys, &node3, node3_answers).await?;
    db.close().await;

    let row = PeerRow {
        kind: WorkflowKind::Kick,
        status: "inprogress",
        dec_party_id: Some(party.to_string()),
        config_json: serde_json::json!({
            "participants": [me.to_string(), node3.to_string()],
            "participant_id": node2.to_string(),
            "namespace_fingerprint": owner(3),
            "new_threshold": 2,
        })
        .to_string(),
    };
    let config = serde_json::to_vec(&kick::KickConfig::new(
        party,
        Some(node2),
        owner(3),
        2,
        None,
        3,
        "coordinator-run".to_string(),
    ))?;
    let (serial, kick_dns) = dns(3, 2, &[1, 2, 4])?;
    let dns_proposal = proposal(serial, Mapping::DecentralizedNamespaceDefinition(kick_dns));
    let p2p_proposal = proposal(
        6,
        Mapping::PartyToParticipant(p2p(2, &[(&me, 1), (&coordinator, 2), (&node3, 4)])?),
    );
    let sign_kick = Message::new(
        MessageType::SignKick,
        utils::encode_length_prefixed(&[&config, &dns_proposal, &p2p_proposal]),
    );
    Ok(KickFixture {
        _fake: fake,
        node,
        node3,
        asked,
        _peer: peer,
        row,
        sign_kick,
    })
}

/// The kick check of the real peer loop, on stale owner records. A refresh
/// that cannot fill the missing record leaves the refusal in place. The
/// peer asks its peers once in the whole run, however often the
/// coordinator retries. Its refusal names this node first and ends with
/// what the operator should do.
#[tokio::test]
async fn a_kick_refused_on_owner_records_refreshes_once_per_run() -> Result {
    let fixture = kick_fixture(serde_json::json!([])).await?;
    let me = fixture.node.config.participant_id().clone();

    let run = run_commands_on(
        fixture.node.config.clone(),
        fixture.row,
        vec![fixture.sign_kick; MAX_CONSECUTIVE_STEP_FAILURES],
    )
    .await?;

    let error = run
        .result
        .as_ref()
        .err()
        .map(|e| format!("{e:#}"))
        .ok_or_else(|| anyhow::anyhow!("the peer signed a kick it cannot check"))?;
    let owner = owner_keys::owner(3);
    let node3 = &fixture.node3;
    assert!(
        error.contains(&format!(
            "(SignKick): {me} refuses the coordinator's kick proposals: Cannot tell whether \
             owner key {owner} belongs to host {node3}"
        )),
        "{error}"
    );
    assert!(
        error.ends_with(". Refresh /decentralized-parties on this node and retry"),
        "{error}"
    );
    assert_eq!(
        owner_keys::asked(&fixture.asked),
        1,
        "the peer must ask its peers for owner keys exactly once per run"
    );
    assert_eq!(run.polls.len(), MAX_CONSECUTIVE_STEP_FAILURES);
    assert_reported(&run, WorkflowKind::Kick);
    Ok(())
}

/// The refresh fills the missing record from node3's answer. The check that
/// follows passes, and the peer signs the kick in the same attempt.
#[tokio::test]
async fn a_refresh_that_fills_the_record_lets_the_kick_check_pass() -> Result {
    let party = owner_keys::party()?.to_string();
    let node3_key = owner_keys::owner(4);
    let fixture =
        kick_fixture(serde_json::json!([{ "party_id": party, "owner_key": node3_key }])).await?;

    let run = run_commands_on(
        fixture.node.config.clone(),
        fixture.row,
        vec![fixture.sign_kick],
    )
    .await?;

    run.result?;
    assert_eq!(
        run.completions, 1,
        "the peer did not send its kick signatures"
    );
    assert_eq!(owner_keys::asked(&fixture.asked), 1);
    assert_eq!(
        owner_keys::recorded_key(&fixture.node, &fixture.node3).await?,
        Some(node3_key)
    );
    Ok(())
}

/// `sign_kick` with a DNS proposal that lists one owner twice. The peer
/// refuses it on its shape, before any owner record counts.
fn with_a_repeated_owner(sign_kick: &Message) -> Result<Message> {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::topology_mapping::Mapping;

    let (serial, mut repeated) = owner_keys::dns(3, 2, &[1, 2, 4])?;
    repeated.owners[2] = repeated.owners[0].clone();
    let items = utils::decode_length_prefixed(&sign_kick.payload, 3)?;
    Ok(Message::new(
        MessageType::SignKick,
        utils::encode_length_prefixed(&[
            &items[0],
            &owner_keys::proposal(serial, Mapping::DecentralizedNamespaceDefinition(repeated)),
            &items[2],
        ]),
    ))
}

/// A refusal that does not rest on the owner records asks no peer.
#[tokio::test]
async fn a_kick_refused_on_its_shape_asks_no_peer() -> Result {
    let fixture = kick_fixture(serde_json::json!([])).await?;
    let me = fixture.node.config.participant_id().clone();
    let malformed = with_a_repeated_owner(&fixture.sign_kick)?;

    let run = run_commands_on(
        fixture.node.config.clone(),
        fixture.row,
        vec![malformed; MAX_CONSECUTIVE_STEP_FAILURES],
    )
    .await?;

    let error = run
        .result
        .as_ref()
        .err()
        .map(|e| format!("{e:#}"))
        .ok_or_else(|| anyhow::anyhow!("the peer signed a DNS that repeats an owner"))?;
    assert!(
        error.contains(&format!(
            "{me} refuses the coordinator's kick proposals: DNS proposal repeats an owner \
             namespace"
        )),
        "{error}"
    );
    assert_eq!(owner_keys::asked(&fixture.asked), 0);
    Ok(())
}

/// A shape refusal early in a run does not use up the run's one refresh.
/// When the coordinator then sends a kick that refuses on the records, the
/// peer still asks its peers, once, and gives up on the record refusal.
#[tokio::test]
async fn a_shape_refusal_keeps_the_runs_refresh_for_a_record_refusal() -> Result {
    let fixture = kick_fixture(serde_json::json!([])).await?;
    let me = fixture.node.config.participant_id().clone();
    let mut commands = vec![with_a_repeated_owner(&fixture.sign_kick)?];
    commands.extend(vec![
        fixture.sign_kick.clone();
        MAX_CONSECUTIVE_STEP_FAILURES - 1
    ]);

    let run = run_commands_on(fixture.node.config.clone(), fixture.row, commands).await?;

    let error = run
        .result
        .as_ref()
        .err()
        .map(|e| format!("{e:#}"))
        .ok_or_else(|| anyhow::anyhow!("the peer signed a kick it cannot check"))?;
    assert!(
        error.contains(&format!(
            "{me} refuses the coordinator's kick proposals: Cannot tell whether owner key"
        )),
        "{error}"
    );
    assert_eq!(
        owner_keys::asked(&fixture.asked),
        1,
        "the shape refusal used up the run's refresh, or the run refreshed twice"
    );
    assert_eq!(run.polls.len(), MAX_CONSECUTIVE_STEP_FAILURES);
    Ok(())
}
