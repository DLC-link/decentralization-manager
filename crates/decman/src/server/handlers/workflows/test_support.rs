//! Runs, party ids, app states, cached parties, kick fixtures and an admin
//! request shared by the workflow handler tests.

use std::{collections::HashSet, sync::Arc};

use actix_web::{App, HttpMessage, HttpResponse, http::StatusCode, test as actix_test, web};
use anyhow::Context;
use canton_proto_rs::com::digitalasset::canton::crypto::v30::{SigningKeyUsage, SigningPublicKey};
use sqlx::SqlitePool;

use crate::{
    auth::Principal,
    canton_id::CantonId,
    config::NodeConfig,
    db::{
        rows::DecPartyParticipantRow,
        schema::{Commitable, SchemaRead, SchemaWrite},
    },
    error::Result,
    server::{
        AppState,
        health::HealthReply,
        types::{WorkflowInstance, WorkflowKind, WorkflowProgress, WorkflowRole, WorkflowRun},
    },
    utils,
};

use super::cancel::cancel_workflow_instance;

/// A minimal coordinator run row for `party`, in progress.
pub(super) fn in_progress_run(instance: &str, party: &CantonId) -> WorkflowRun {
    WorkflowRun {
        instance_name: instance.to_string(),
        kind: WorkflowKind::Contracts,
        role: WorkflowRole::Coordinator,
        status: WorkflowProgress::InProgress,
        current_step: "SubmitProposals".to_string(),
        step_index: 0,
        step_total: 1,
        config_json: "{}".to_string(),
        coordinator_pubkey: None,
        coordinator_instance: None,
        coordinator_name: None,
        expected_peers: Vec::new(),
        completed_peers: Vec::new(),
        connected_peers: Vec::new(),
        acs_progress: None,
        invitation_recipients: Vec::new(),
        dec_party_id: Some(party.clone()),
        prefix: None,
        participants: Vec::new(),
        previous_threshold: None,
        new_threshold: None,
        kicked_participant: None,
        kicked_owner_key: None,
        added_participant: None,
        package_names: Vec::new(),
        dar_filenames: Vec::new(),
        error: None,
        dismissed: false,
        created_at: 0,
        updated_at: 0,
    }
}

pub(super) fn pid(tag: u8) -> anyhow::Result<CantonId> {
    let ns = format!("1220{:0>64}", format!("{tag:02x}"));
    CantonId::parse(&format!("validator-{tag}::{ns}"))
}

pub(super) fn host_row(uid: &CantonId, owner_key: Option<&str>) -> DecPartyParticipantRow {
    DecPartyParticipantRow {
        dec_party_id: "party".to_string(),
        participant_uid: uid.to_string(),
        permission: "confirmation".to_string(),
        owner_key: owner_key.map(str::to_string),
        signing_key: None,
    }
}

pub(super) fn health_reply(version: &str, features: &[&str]) -> HealthReply {
    HealthReply {
        status: crate::server::ConnectionStatus::Connected,
        workflow: None,
        version: Some(version.to_string()),
        build_version: None,
        features: features.iter().map(ToString::to_string).collect(),
    }
}

pub(super) fn ids(tags: &[u8]) -> anyhow::Result<HashSet<CantonId>> {
    tags.iter().map(|tag| pid(*tag)).collect()
}

/// Caches `party` at namespace threshold `threshold`, hosted by `hosts`
/// (this node is `pid(1)`), each under its own owner key `k{tag}`. The
/// keys in `owners_only` own the party without hosting it. Only `peers`
/// are configured peers of this node.
///
/// The party also gets a run in flight. A kick that passes every check
/// then stops at the in-flight guard with a 409, before it probes or
/// invites any peer.
pub(super) async fn cache_kick_party(
    pool: &SqlitePool,
    party: &CantonId,
    threshold: i64,
    hosts: &[u8],
    owners_only: &[&str],
    peers: &[u8],
) -> Result {
    cache_party(pool, party, threshold, None).await?;
    let mut keys: Vec<String> = hosts.iter().map(|tag| format!("k{tag}")).collect();
    let host_rows = hosts
        .iter()
        .zip(&keys)
        .map(|(tag, key)| Ok(host_row(&pid(*tag)?, Some(key))))
        .collect::<anyhow::Result<Vec<_>>>()?;
    keys.extend(owners_only.iter().map(ToString::to_string));
    let mut tx = pool.begin_transaction().await?;
    tx.replace_dec_party_participants(party, &host_rows).await?;
    tx.replace_dec_party_owners(party, &keys).await?;
    for tag in peers {
        tx.insert_peer(&crate::config::Peer {
            participant_id: pid(*tag)?,
            name: format!("peer-{tag}"),
            address: "127.0.0.1".to_string(),
            port: 1,
            public_key: String::new(),
            party: None,
        })
        .await?;
    }
    Commitable::commit(tx).await?;
    insert_run(pool, &in_progress_run("contracts-in-flight", party)).await
}

pub(super) fn kick_public_key(tag: u8) -> SigningPublicKey {
    SigningPublicKey {
        public_key: vec![tag; 32],
        usage: vec![SigningKeyUsage::Protocol as i32],
        ..Default::default()
    }
}

/// Records `kick_public_key(key)` as the signing key of host `pid(host)`.
pub(super) async fn record_signing_keys(
    pool: &SqlitePool,
    party: &CantonId,
    keys: &[(u8, u8)],
) -> Result {
    for (host, key) in keys {
        sqlx::query(
            "UPDATE dec_party_participant SET signing_key = ? \
             WHERE dec_party_id = ? AND participant_uid = ?",
        )
        .bind(utils::compute_fingerprint(&kick_public_key(*key)).to_string())
        .bind(party.to_string())
        .bind(pid(*host)?.to_string())
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub(super) async fn cache_party(
    pool: &SqlitePool,
    party: &CantonId,
    threshold: i64,
    confirmation_threshold: Option<i64>,
) -> Result {
    let mut tx = pool.begin_transaction().await?;
    tx.upsert_dec_party(&crate::db::rows::DecPartyRow {
        party_id: party.to_string(),
        prefix: party.prefix.clone(),
        threshold,
        updated_at: 0,
        my_owner_key: None,
        confirmation_threshold,
    })
    .await?;
    Commitable::commit(tx).await
}

pub(super) fn test_cid(prefix: &str) -> anyhow::Result<CantonId> {
    let ns = format!("1220{:0>64}", "a");
    CantonId::parse(&format!("{prefix}::{ns}"))
}

pub(super) async fn insert_run(pool: &SqlitePool, run: &WorkflowRun) -> Result {
    let mut tx = pool.begin_transaction().await?;
    tx.upsert_workflow_run(run).await?;
    Commitable::commit(tx).await
}

/// `AppState::for_test` on a migrated database.
pub(super) async fn state_on(pool: SqlitePool) -> Result<web::Data<AppState>> {
    let state = Arc::try_unwrap(AppState::for_test(None).await?.into_inner())
        .map_err(|_| anyhow::anyhow!("a fresh test state has one owner"))?;
    Ok(web::Data::new(AppState { db: pool, ..state }))
}

/// `AppState::for_test` on `pool`, with this node's config.
pub(super) async fn state_with_node(
    pool: SqlitePool,
    config: NodeConfig,
) -> Result<web::Data<AppState>> {
    let state = Arc::try_unwrap(AppState::for_test(None).await?.into_inner())
        .map_err(|_| anyhow::anyhow!("a fresh test state has one owner"))?;
    Ok(web::Data::new(AppState {
        db: pool,
        config,
        ..state
    }))
}

pub(super) fn admin() -> Principal {
    Principal {
        sub: "admin".to_string(),
        issuer: "test".to_string(),
        roles: Vec::new(),
        email: None,
    }
}

/// Registers a live coordinator run. Its in-memory status reads InProgress
/// and its task never ends on its own, like a declined run idling in
/// WaitingForPeers.
pub(super) async fn register_live_run(
    data: &web::Data<AppState>,
    instance: &str,
    kind: WorkflowKind,
) -> Result<(Arc<WorkflowInstance>, tokio::task::JoinHandle<()>)> {
    let run = WorkflowInstance::new(instance.to_string(), kind, WorkflowRole::Coordinator);
    *run.http.status.write().await = WorkflowProgress::InProgress;
    let task = tokio::spawn(std::future::pending::<()>());
    *run.http.abort_handle.lock().await = Some(task.abort_handle());
    anyhow::ensure!(
        data.workflows.insert(run.clone()),
        "{instance} is already registered"
    );
    Ok((run, task))
}

/// POSTs the per-instance cancel for the registered run `instance`.
pub(super) async fn post_cancel(data: &web::Data<AppState>, instance: &str) -> StatusCode {
    let app = actix_test::init_service(
        App::new()
            .app_data(data.clone())
            .service(cancel_workflow_instance),
    )
    .await;
    let request = actix_test::TestRequest::post()
        .uri(&format!("/workflows/{instance}/cancel"))
        .to_request();
    request.extensions_mut().insert(admin());
    actix_test::call_service(&app, request).await.status()
}

pub(super) async fn status_and_body(
    response: actix_web::dev::ServiceResponse,
) -> (StatusCode, String) {
    let status = response.status();
    let body = actix_test::read_body(response).await;
    (status, String::from_utf8_lossy(&body).into_owned())
}

pub(super) async fn status_of(
    pool: &SqlitePool,
    instance: &str,
) -> Result<Option<WorkflowProgress>> {
    Ok(pool.get_workflow_run(instance).await?.map(|run| run.status))
}

pub(super) async fn error_body(response: HttpResponse) -> anyhow::Result<String> {
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    body["error"]
        .as_str()
        .map(str::to_string)
        .context("the response has no error text")
}
