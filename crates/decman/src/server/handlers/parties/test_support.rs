//! Fixtures shared by the parties tests.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use http::StatusCode;
use tokio::net::TcpListener;
use tokio_noise::handshakes::nn_psk2::Responder as NoiseResponder;

use crate::{
    canton_id::CantonId,
    config::{Network, NodeConfig},
    server::types::{DecentralizedParty, ParticipantInfo, Permission},
};

pub fn a_party() -> anyhow::Result<DecentralizedParty> {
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

pub fn uid(tag: u8) -> anyhow::Result<CantonId> {
    let ns = format!("1220{:0>64}", format!("{tag:02x}"));
    CantonId::parse(&format!("p{tag}::{ns}"))
}

pub fn host(tag: u8, owner_key: Option<&str>) -> anyhow::Result<ParticipantInfo> {
    Ok(ParticipantInfo {
        participant_uid: uid(tag)?,
        permission: Permission::Confirmation,
        owner_key: owner_key.map(str::to_string),
    })
}

pub fn keys(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

/// Nothing can listen on port 1, so any attempt to reach Canton fails
/// instead of finding a participant a developer happens to be running.
pub fn closed_admin_api(network: Network) -> NodeConfig {
    let mut config = NodeConfig::default();
    config.canton.network = network;
    config.canton.admin_api_host = "127.0.0.1".to_string();
    config.canton.admin_api_port = 1;
    config
}

/// A peer listener that answers every request with `status` and `body`
/// over a real Noise session. Returns its port and how many requests it
/// served.
pub async fn stub_peer(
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
