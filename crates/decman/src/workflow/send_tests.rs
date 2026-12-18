//! Each membership send puts its own message type and its own payload on the
//! wire. The callers pick the message type for `NoiseClient::send`, so these
//! tests drive the workflow send functions against a coordinator that records
//! what arrives over a real Noise session.

use std::sync::{Arc, Mutex};

use hyper::{Body, Request, Response};
use sqlx::SqlitePool;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_noise::handshakes::nn_psk2::Responder;

use crate::{
    canton_id::CantonId,
    config::{NodeConfig, Peer},
    db::MIGRATOR,
    error::Result,
    noise::{Message, MessageType, NoiseKeypair, client::NoiseClient},
    workflow::{
        add_party::{self, AddPartyConfig},
        change_threshold, kick,
        storage::{WorkflowStorage, artifact_kinds},
        topology::DnsP2pArtifactKinds,
    },
};

const RUN: &str = "run-1";

/// `workflow_artifacts.instance_name` is a foreign key onto `workflow_runs`,
/// so an artefact needs its run row first.
const INSERT_RUN: &str = "INSERT INTO workflow_runs (
         instance_name, kind, role, status, current_step, step_index, step_total,
         config_json, expected_peers_json, completed_peers_json,
         created_at, updated_at
     ) VALUES (?1, 'Kick', 'Peer', 'inprogress', 'SendSignatures',
               0, 1, '{}', '[]', '[]', 0, 0)";

/// The messages the coordinator received, as (type, payload), in order.
type Received = Arc<Mutex<Vec<(MessageType, Vec<u8>)>>>;

fn participant(digit: char) -> Result<CantonId> {
    let hex = digit.to_string().repeat(64);
    CantonId::parse(&format!("peer::1220{hex}"))
}

/// A member node with its database and a client that reaches a recording
/// coordinator.
struct Member {
    node: NodeConfig,
    db: SqlitePool,
    client: NoiseClient,
    received: Received,
    server: JoinHandle<()>,
    _root: tempfile::TempDir,
}

impl Member {
    async fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut node = NodeConfig::default().with_root_dir(root.path());
        node.node.participant_id = Some(participant('a')?);
        tokio::fs::create_dir_all(node.data_dir()).await?;
        let keys = NoiseKeypair::generate();
        keys.save_to_file(node.key_file_path()).await?;

        let db = SqlitePool::connect("sqlite::memory:").await?;
        MIGRATOR.run(&db).await?;
        sqlx::query(INSERT_RUN).bind(RUN).execute(&db).await?;

        let (coordinator, received, server) = recording_coordinator(&keys).await?;
        let client = NoiseClient::new(node.clone(), coordinator, RUN.into()).await?;
        Ok(Self {
            node,
            db,
            client,
            received,
            server,
            _root: root,
        })
    }

    fn node_id(&self) -> String {
        self.node.participant_id().to_string()
    }

    /// Store this member's signed DNS and P2P artefacts of `kinds`, each with
    /// bytes that name its kind. Returns the payload the coordinator expects:
    /// the two artefacts back to back.
    async fn store_signed_pair(&self, kinds: DnsP2pArtifactKinds<'_>) -> Result<Vec<u8>> {
        let node_id = self.node_id();
        let mut payload = Vec::new();
        for kind in [kinds.signed_dns, kinds.signed_p2p] {
            let bytes = format!("{kind}-bytes").into_bytes();
            self.db
                .write_artifact(RUN, kind, Some(&node_id), &bytes)
                .await?;
            payload.extend_from_slice(&bytes);
        }
        Ok(payload)
    }

    fn received(&self) -> Vec<(MessageType, Vec<u8>)> {
        match self.received.lock() {
            Ok(seen) => seen.clone(),
            Err(e) => panic!("the recorded messages lock must not be poisoned: {e}"),
        }
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A coordinator that records every message it gets over a real Noise session
/// and answers each one with an Ack.
async fn recording_coordinator(
    member_keys: &NoiseKeypair,
) -> Result<(Peer, Received, JoinHandle<()>)> {
    let coordinator_keys = NoiseKeypair::generate();
    let psk = *coordinator_keys.derive_psk(&member_keys.public_key);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let coordinator = Peer {
        participant_id: participant('b')?,
        name: "Recording coordinator".into(),
        address: "127.0.0.1".into(),
        port: listener.local_addr()?.port(),
        public_key: coordinator_keys.public_key_hex(),
        party: None,
    };
    let received = Received::default();
    let recorded = received.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let recorded = recorded.clone();
            let respond = move |_: &[u8], request: Request<Body>| {
                let recorded = recorded.clone();
                async move {
                    let bytes = hyper::body::to_bytes(request.into_body()).await?;
                    let message = Message::from_bytes(&bytes)?;
                    match recorded.lock() {
                        Ok(mut seen) => seen.push((message.msg_type, message.payload)),
                        Err(e) => anyhow::bail!("the recorded messages lock is poisoned: {e}"),
                    }
                    let ack = Message::new_empty(MessageType::Ack);
                    Ok::<_, anyhow::Error>(Response::new(Body::from(ack.to_bytes())))
                }
            };
            let responder = Responder::new(move |_: &[u8]| Some(psk));
            if let Err(e) = hyper_noise::server::serve_http(socket, responder, respond, None).await
            {
                tracing::warn!("recording coordinator connection failed: {e}");
            }
        }
    });
    Ok((coordinator, received, server))
}

#[tokio::test]
async fn kick_sends_its_signed_pair_as_kick_signatures() -> Result {
    let member = Member::new().await?;
    let pair = member.store_signed_pair(kick::ARTIFACTS).await?;

    kick::peer::send_kick_signatures_to_coordinator(&member.client, &member.db, RUN, &member.node)
        .await?;

    assert_eq!(member.received(), [(MessageType::KickSignatures, pair)]);
    Ok(())
}

#[tokio::test]
async fn change_threshold_sends_its_signed_pair_as_change_threshold_signatures() -> Result {
    let member = Member::new().await?;
    let pair = member
        .store_signed_pair(change_threshold::ARTIFACTS)
        .await?;

    change_threshold::peer::send_change_threshold_signatures_to_coordinator(
        &member.client,
        &member.db,
        RUN,
        &member.node,
    )
    .await?;

    assert_eq!(
        member.received(),
        [(MessageType::ChangeThresholdSignatures, pair)]
    );
    Ok(())
}

/// An existing member sends its plain signed pair. Only the new member may
/// wrap the pair with an owner proof.
#[tokio::test]
async fn add_party_sends_its_signed_pair_as_add_party_signatures() -> Result {
    let member = Member::new().await?;
    let pair = member.store_signed_pair(add_party::ARTIFACTS).await?;
    let config = AddPartyConfig::new(participant('c')?, participant('d')?, 2, None, 1, RUN.into());

    add_party::peer::send_add_party_signatures_to_coordinator(
        &member.client,
        &member.db,
        RUN,
        &member.node,
        &config,
    )
    .await?;

    assert_eq!(member.received(), [(MessageType::AddPartySignatures, pair)]);
    Ok(())
}

#[tokio::test]
async fn add_party_sends_its_clear_signature_as_add_party_clear_signatures() -> Result {
    let member = Member::new().await?;
    let signed = b"signed-clear-proposal".to_vec();
    member
        .db
        .write_artifact(
            RUN,
            artifact_kinds::SIGNED_ADD_PARTY_CLEAR,
            Some(&member.node_id()),
            &signed,
        )
        .await?;

    add_party::peer::send_clear_signature_to_coordinator(
        &member.client,
        &member.db,
        RUN,
        &member.node,
    )
    .await?;

    assert_eq!(
        member.received(),
        [(MessageType::AddPartyClearSignatures, signed)]
    );
    Ok(())
}
