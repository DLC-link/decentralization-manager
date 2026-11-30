//! DecMan against a Canton Admin API that requires a bearer token.
//!
//! Splice lets a participant require a JWT on its Admin API, and Splice
//! 0.11.0 turns that on by default. Before DecMan could send a token, every
//! Admin API call failed with `UNAUTHENTICATED`. The first such call is the
//! participant-id lookup at startup, so the node never came up at all.
//!
//! The localnet stack serves its Admin API without auth. This phase puts an
//! auth gate (`common::admin_auth_gate`) in front of P3's Canton Admin port,
//! with a fake IdP that issues short-lived tokens. It first shows that the gate
//! refuses a call without a token and a call with an expired token. It then
//! restarts P3 with Admin API credentials and pointed at the gate. P3 must come
//! up, make its Admin API calls through the gate, and send a new token once
//! the old one is due.
//!
//! P3 is put back on the plain Admin port before the phase returns, pass or
//! fail, so later phases see the node they expect.

use std::time::Duration;

use anyhow::{Context, Result};
use canton_proto_rs::com::digitalasset::canton::admin::participant::v30::{
    ParticipantStatusRequest, participant_status_service_client::ParticipantStatusServiceClient,
};
use common::api::DecentralizedPartiesResponse;
use serde::Deserialize;
use serde_json::Value;
use tracing::info;

use crate::common::{
    Fixture,
    admin_auth_gate::{self, AuthGate, FakeIdp},
    processes::{self, NodeSpawn},
};

#[derive(Debug, Deserialize)]
struct NodeSection {
    participant_id: String,
}

#[derive(Debug, Deserialize)]
struct NodeConfigResponse {
    node: NodeSection,
}

pub async fn run(f: &mut Fixture) -> Result<()> {
    info!("Phase: canton_admin_auth");

    let plain_spawn = f.node_spawn(3)?;
    let before: NodeConfigResponse = f
        .get_json(f.p3.http, "/node-config")
        .await
        .context("GET /node-config on P3 before putting its Admin API behind auth")?;

    let idp = FakeIdp::start().await;
    let gate = AuthGate::start(plain_spawn.canton_admin_port, &idp)
        .await
        .context("starting the auth gate in front of P3's Canton Admin API")?;

    gate_refuses_a_call_without_a_valid_token(&gate, &idp).await?;

    let mut auth_spawn = plain_spawn.clone();
    auth_spawn.canton_admin_port = gate.port;
    auth_spawn.extra_env = vec![
        (
            "DECPM_CANTON_ADMIN_AUTH_URL".to_string(),
            idp.well_known_url(),
        ),
        (
            "DECPM_CANTON_ADMIN_AUTH_CLIENT_ID".to_string(),
            admin_auth_gate::CLIENT_ID.to_string(),
        ),
        (
            "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET".to_string(),
            admin_auth_gate::CLIENT_SECRET.to_string(),
        ),
        (
            "DECPM_CANTON_ADMIN_AUTH_AUDIENCE".to_string(),
            admin_auth_gate::AUDIENCE.to_string(),
        ),
        (
            "DECPM_CANTON_ADMIN_AUTH_SCOPE".to_string(),
            admin_auth_gate::SCOPE.to_string(),
        ),
    ];

    let outcome =
        serves_with_a_token(f, &auth_spawn, &before.node.participant_id, &idp, &gate).await;

    // Restore before propagating: the rest of the suite needs P3 on its
    // normal wiring whether or not the assertions held.
    let restored = restore_plain(f, &plain_spawn).await;
    outcome?;
    restored
}

/// The gate must refuse a call without a token and a call with an expired
/// one, or the rest of the phase proves nothing.
async fn gate_refuses_a_call_without_a_valid_token(gate: &AuthGate, idp: &FakeIdp) -> Result<()> {
    let expired = idp.issue_expired_token()?;
    for (what, authorization) in [
        ("no token", None),
        ("an expired token", Some(format!("Bearer {expired}"))),
    ] {
        let mut client =
            ParticipantStatusServiceClient::connect(format!("http://127.0.0.1:{}", gate.port))
                .await
                .context("connecting to the auth gate")?;
        let mut request = tonic::Request::new(ParticipantStatusRequest {
            synchronizer_id: None,
        });
        if let Some(value) = authorization {
            request
                .metadata_mut()
                .insert("authorization", value.parse().context("token metadata")?);
        }
        let status = client
            .participant_status(request)
            .await
            .err()
            .with_context(|| format!("the auth gate let a call with {what} through"))?;
        anyhow::ensure!(
            status.code() == tonic::Code::Unauthenticated,
            "the auth gate answered a call with {what} with {status:?}"
        );
    }
    Ok(())
}

/// Restart P3 behind the auth gate with Admin API credentials, and require it
/// to serve Admin-API-backed responses.
async fn serves_with_a_token(
    f: &mut Fixture,
    auth_spawn: &NodeSpawn,
    participant_id: &str,
    idp: &FakeIdp,
    gate: &AuthGate,
) -> Result<()> {
    let refused_before = gate.refused();
    let current = current_pid(f)?;
    info!(
        "restarting P3 behind the auth gate on 127.0.0.1:{port}",
        port = auth_spawn.canton_admin_port
    );
    let pid = processes::restart_node_explicit(auth_spawn, current, f)
        .await
        .context(
            "P3 did not come up behind the auth gate. Without a token, the startup \
             participant-id lookup gets UNAUTHENTICATED and the HTTP listener is never bound",
        )?;
    f.current_pids[2] = Some(pid);

    // The participant id is read from the Admin API at startup, so getting
    // the same one back proves an authenticated round trip happened.
    let after: NodeConfigResponse = f
        .get_json(f.p3.http, "/node-config")
        .await
        .context("GET /node-config on P3 behind the auth gate")?;
    anyhow::ensure!(
        after.node.participant_id == participant_id,
        "participant id changed behind the auth gate: expected {participant_id}, got {got}",
        got = after.node.participant_id
    );

    let parties: DecentralizedPartiesResponse = f
        .get_json(f.p3.http, "/decentralized-parties")
        .await
        .context("GET /decentralized-parties on P3 behind the auth gate")?;
    info!(
        "P3 served {count} party/parties over the authenticated Admin channel",
        count = parties.parties.len()
    );
    // The gate's port is the only Admin API address P3 was given, so a call
    // that skipped the gate would mean the test wired P3 wrongly.
    anyhow::ensure!(
        !gate.forwarded_tokens().is_empty(),
        "P3 came up, but none of its Admin API calls went through the auth gate"
    );

    // Outlive the current token, so the next Admin API call needs a new one.
    // The wait also outlives the 5s node-health snapshot, so the health
    // check below probes the Admin API again instead of reading the cache.
    let issued_before_wait = idp.issued_tokens();
    let forwarded_before_wait = gate.forwarded_tokens().len();
    tokio::time::sleep(Duration::from_secs(
        admin_auth_gate::TOKEN_LIFETIME_SECS + 2,
    ))
    .await;
    let _: DecentralizedPartiesResponse = f
        .get_json(f.p3.http, "/decentralized-parties")
        .await
        .context("GET /decentralized-parties on P3 after its first token was due")?;
    admin_api_answers(f).await?;
    let forwarded = gate.forwarded_tokens();
    anyhow::ensure!(
        forwarded[forwarded_before_wait..]
            .iter()
            .any(|token| !issued_before_wait.contains(token)),
        "P3 sent no new token after its first one was due: before the wait the IdP had \
         issued {issued_before_wait:?}, and after it the gate saw {after:?}",
        after = &forwarded[forwarded_before_wait..]
    );

    // The gate refuses a missing, unknown or expired token, so no refusal
    // means P3 never sent a token past its lifetime.
    anyhow::ensure!(
        gate.refused() == refused_before,
        "the auth gate refused {n} of P3's Admin API calls",
        n = gate.refused() - refused_before
    );
    info!(
        "P3 made {calls} Admin API call(s) with {tokens} token(s), none refused",
        calls = forwarded.len(),
        tokens = idp.issued_tokens().len()
    );
    Ok(())
}

/// The node health probe calls `ParticipantStatus` on the Admin API. The
/// `participant` section is present only when that call succeeded.
async fn admin_api_answers(f: &Fixture) -> Result<()> {
    let health: Value = f
        .get_json(f.p3.http, "/node-health")
        .await
        .context("GET /node-health on P3 behind the auth gate")?;
    let admin = &health["admin_api"];
    anyhow::ensure!(
        admin["error"].is_null() && !health["participant"].is_null(),
        "the Admin API probe failed behind the auth gate: {admin}"
    );
    Ok(())
}

async fn restore_plain(f: &mut Fixture, plain_spawn: &NodeSpawn) -> Result<()> {
    let current = current_pid(f)?;
    let pid = processes::restart_node_explicit(plain_spawn, current, f)
        .await
        .context("restoring P3 on the plain Canton Admin port")?;
    f.current_pids[2] = Some(pid);
    tokio::time::sleep(Duration::from_secs(2)).await;
    info!("P3 restored on the plain Canton Admin port");
    Ok(())
}

fn current_pid(f: &Fixture) -> Result<u32> {
    f.current_pids[2].context("no tracked pid for participant-3")
}
