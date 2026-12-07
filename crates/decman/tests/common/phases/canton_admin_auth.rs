//! DecMan against a participant that requires a token on its Admin API.
//!
//! The phase turns on the SV participant's Admin API check and restarts
//! Canton. The participant then accepts only HS256 tokens signed with the
//! secret in `integration-tests/env.sh`, for its audience, from a listed user.
//! Each listed user may call the services that Splice's participant image
//! allows.
//!
//! The phase first shows that the check is on: Canton accepts a valid token
//! and refuses a missing, expired, misdirected, forged or unlisted one. P3's
//! DecMan, still without credentials, must see the refusal. P3 then restarts
//! with credentials from a fake IdP. It must start, keep its participant ID,
//! serve Admin-API-backed responses, upload a DAR, and replace its token once
//! the first one is due.
//!
//! It runs last because it restarts Canton and leaves the check on. By then
//! P3 is out of every party, so the restarts touch no workflow. Localnet only.

use std::{path::Path, time::Duration};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use canton_proto_rs::com::digitalasset::canton::admin::participant::v30::{
    ParticipantStatusRequest, participant_status_service_client::ParticipantStatusServiceClient,
};
use common::api::DecentralizedPartiesResponse;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::common::{
    Fixture, TestTarget,
    admin_auth_idp::{self, FakeIdp, LocalnetAdminAuth},
    chaos, processes,
};

/// A DAR that P3 already holds, so the upload changes nothing on the ledger.
const DAR: &str = "orphan-marker-0.1.0.dar";

#[derive(Debug, Deserialize)]
struct NodeSection {
    participant_id: String,
}

#[derive(Debug, Deserialize)]
struct NodeConfigResponse {
    node: NodeSection,
}

pub async fn run(f: &mut Fixture) -> anyhow::Result<()> {
    info!("Phase: canton_admin_auth");
    if !matches!(f.target, TestTarget::Localnet) {
        info!("canton_admin_auth needs a localnet; skipping");
        return Ok(());
    }

    let auth = LocalnetAdminAuth::from_env()?;
    let spawn = f.node_spawn(3)?;
    let admin = format!("http://127.0.0.1:{}", spawn.canton_admin_port);
    let before: NodeConfigResponse = f
        .get_json(f.p3.http, "/node-config")
        .await
        .context("GET /node-config on P3 before the Admin API check is on")?;

    turn_admin_auth_on().await?;
    // The refusals below prove nothing while Canton is still starting, so a
    // valid token must get through first.
    chaos::poll_until(Duration::from_secs(180), || async {
        Ok(participant_status(&admin, Some(&auth.token(60)?))
            .await
            .is_ok())
    })
    .await
    .context("the SV participant did not accept a valid Admin API token after the restart")?;
    the_participant_refuses_bad_tokens(&admin, &auth).await?;
    decman_without_a_token_is_refused(f).await?;

    let idp = FakeIdp::start(&auth).await;
    let mut auth_spawn = spawn.clone();
    auth_spawn.extra_env = idp.decman_env(&auth);
    let current = f.current_pids[2].context("no tracked pid for participant-3")?;
    let pid = processes::restart_node_explicit(&auth_spawn, current, f)
        .await
        .context("P3 did not come up with Admin API credentials")?;
    f.current_pids[2] = Some(pid);

    let after: NodeConfigResponse = f
        .get_json(f.p3.http, "/node-config")
        .await
        .context("GET /node-config on P3 with Admin API credentials")?;
    anyhow::ensure!(
        after.node.participant_id == before.node.participant_id,
        "P3's participant id changed: expected {}, got {}",
        before.node.participant_id,
        after.node.participant_id
    );
    admin_api_answers(f).await?;
    uploads_a_dar(f).await?;
    replaces_its_token(f, &idp).await
}

async fn turn_admin_auth_on() -> anyhow::Result<()> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../integration-tests/localnet-admin-auth-on.sh");
    let status = tokio::process::Command::new("bash")
        .arg(&script)
        .status()
        .await
        .with_context(|| format!("running {}", script.display()))?;
    anyhow::ensure!(status.success(), "{} failed: {status}", script.display());
    Ok(())
}

async fn participant_status(endpoint: &str, token: Option<&str>) -> Result<(), tonic::Status> {
    let mut client = ParticipantStatusServiceClient::connect(endpoint.to_string())
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let mut request = tonic::Request::new(ParticipantStatusRequest {
        synchronizer_id: None,
    });
    if let Some(token) = token {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| tonic::Status::internal("the test token is not a header value"))?;
        request.metadata_mut().insert("authorization", value);
    }
    client.participant_status(request).await.map(drop)
}

async fn the_participant_refuses_bad_tokens(
    admin: &str,
    auth: &LocalnetAdminAuth,
) -> anyhow::Result<()> {
    let user = auth.decman_user.as_str();
    let audience = auth.audience.as_str();
    let secret = auth.secret.as_str();
    let cases = [
        ("no token", None),
        (
            "an expired token",
            Some(admin_auth_idp::mint(user, audience, secret, 0, 0)?),
        ),
        (
            "a token for another audience",
            Some(admin_auth_idp::mint(
                user,
                "another-audience",
                secret,
                60,
                0,
            )?),
        ),
        (
            "a token signed with another secret",
            Some(admin_auth_idp::mint(
                user,
                audience,
                "another-secret",
                60,
                0,
            )?),
        ),
        (
            "a token for an unlisted user",
            Some(admin_auth_idp::mint(
                "unlisted-user",
                audience,
                secret,
                60,
                0,
            )?),
        ),
    ];
    for (case, token) in cases {
        let status = participant_status(admin, token.as_deref())
            .await
            .err()
            .with_context(|| format!("the SV participant accepted {case}"))?;
        anyhow::ensure!(
            matches!(
                status.code(),
                tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            ),
            "the SV participant answered {case} with {status:?}"
        );
    }
    info!("the SV participant refuses Admin API calls without a valid token");
    Ok(())
}

/// P3 still runs without credentials, so its health probe must get Canton's
/// refusal: an answer with an error and no participant status.
async fn decman_without_a_token_is_refused(f: &Fixture) -> anyhow::Result<()> {
    chaos::poll_until(Duration::from_secs(60), || async {
        let Some(health) = f.probe_get_json::<Value>(f.p3.http, "/node-health").await else {
            return Ok(false);
        };
        let admin = &health["admin_api"];
        Ok(admin["reachable"] == Value::Bool(true)
            && !admin["error"].is_null()
            && health["participant"].is_null())
    })
    .await
    .context("P3 without credentials did not report the participant's refusal")
}

/// The node health probe calls `ParticipantStatus` on the Admin API. The
/// `participant` section is present only when that call succeeded. A healthy
/// synchronizer also means the participant has finished starting: Canton adds
/// some Admin API services, such as `PackageService`, only once its Ledger API
/// is up.
async fn admin_api_answers(f: &Fixture) -> anyhow::Result<()> {
    chaos::poll_until(Duration::from_secs(180), || async {
        let Some(health) = f.probe_get_json::<Value>(f.p3.http, "/node-health").await else {
            return Ok(false);
        };
        let synchronized = health["synchronizers"]
            .as_array()
            .is_some_and(|all| all.iter().any(|s| s["healthy"] == Value::Bool(true)));
        Ok(health["admin_api"]["error"].is_null()
            && !health["participant"].is_null()
            && synchronized)
    })
    .await
    .context("P3 with credentials did not report a healthy participant")?;
    let parties: DecentralizedPartiesResponse = f
        .get_json(f.p3.http, "/decentralized-parties")
        .await
        .context("GET /decentralized-parties on P3 with credentials")?;
    info!(
        "P3 served {count} party/parties with an Admin API token",
        count = parties.parties.len()
    );
    Ok(())
}

/// A write under the allowed services: `UploadDar` and the vetting after it.
async fn uploads_a_dar(f: &Fixture) -> anyhow::Result<()> {
    let dar_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../releases/v1")
        .join(DAR);
    let dar_bytes = tokio::fs::read(&dar_path)
        .await
        .with_context(|| format!("reading {}", dar_path.display()))?;
    let _: Value = f
        .post_json(
            f.p3.http,
            "/dars/upload",
            &json!({ "dar_files": [{ "filename": DAR, "data": B64.encode(&dar_bytes) }] }),
        )
        .await
        .context("P3 could not upload a DAR with an Admin API token")?;
    info!("P3 uploaded {DAR} with an Admin API token");
    Ok(())
}

async fn replaces_its_token(f: &Fixture, idp: &FakeIdp) -> anyhow::Result<()> {
    let first = idp.issued();
    anyhow::ensure!(first > 0, "the IdP issued no token to P3");
    // Outlive the current token, so the next Admin API call needs a new one.
    // The wait also outlives the 5s node-health snapshot, so the health check
    // probes the Admin API again instead of reading the cache.
    tokio::time::sleep(Duration::from_secs(admin_auth_idp::TOKEN_LIFETIME_SECS + 2)).await;
    admin_api_answers(f).await?;
    anyhow::ensure!(
        idp.issued() > first,
        "P3 kept using a token past its refresh time: the IdP issued {first} token(s) before \
         the wait and {now} after it",
        now = idp.issued()
    );
    info!(
        "P3 used {tokens} Admin API token(s) and the participant accepted each",
        tokens = idp.issued()
    );
    Ok(())
}
