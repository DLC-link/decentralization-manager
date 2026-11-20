//! Local DAR upload and the DAR distribution workflow.

use std::time::Duration;

use actix_web::{HttpRequest, HttpResponse, Responder, get, http::StatusCode, post, web};
use base64::{Engine, engine::general_purpose::STANDARD};
use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    config::NodeConfig,
    consts::{MAX_DAR_PULL_TOTAL, PER_DAR_PULL},
    db::schema::SchemaRead,
    error::Result,
    noise::{MAX_CHUNKED_TOTAL_SIZE, parse_public_key},
    server::{
        AppState, dar_invitations,
        middleware::require_admin,
        package_inventory::fetch_dar_for_package,
        types::{
            DarsRequest, DistributePackageRequest, ErrorResponse, InvitationDelivery,
            InvitationResendResponse, SuccessResponse, WorkflowGuard, WorkflowInstance,
            WorkflowKind, WorkflowProgress, WorkflowResponse, WorkflowRole, WorkflowStatusResponse,
        },
    },
    utils::{self, Round},
    workflow::{
        self, DarsStep,
        contracts::DarFile,
        dars::{DarListing, recipients},
        storage::artifact_kinds,
    },
};

use super::{
    preflight::{
        format_incompatible_peers, incompatible_versions, lacking_feature, probe_invitee_health,
    },
    runs::{
        fresh_instance_name, instance_name_error, kind_status, mark_run_completed, mark_run_failed,
        now_secs, register_and_persist_with_artifacts,
    },
};

// ============================================================================
// DARs Upload (Local)
// ============================================================================

/// Upload DAR files to the current node only (no distribution to peers)
#[utoipa::path(
    tag = "Workflows",
    request_body = DarsRequest,
    responses(
        (status = 200, description = "DARs uploaded to local node", body = SuccessResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 413, description = "The request body is above 100 MiB", body = ErrorResponse),
        (status = 500, description = "Upload failed", body = ErrorResponse)
    )
)]
#[post("/dars/upload")]
pub async fn upload_dars_local(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<DarsRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    match workflow::contracts::upload_dars(&data.config, &body.dar_files).await {
        Ok(()) => {
            tracing::info!(
                "Uploaded {} DAR file(s) to local node",
                body.dar_files.len()
            );
            HttpResponse::Ok().json(SuccessResponse { success: true })
        }
        Err(e) => {
            tracing::error!("Failed to upload DARs to local node: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to upload DARs: {e}"),
            })
        }
    }
}

// ============================================================================
// DARs Distribution Workflow
// ============================================================================

/// Distribute DARs across all participants via Noise protocol
#[utoipa::path(
    tag = "Workflows",
    request_body = DarsRequest,
    responses(
        (status = 202, description = "DARs distribution workflow started", body = WorkflowResponse),
        (status = 400, description = "Bad request (e.g. empty peer_ids, or a peer that is not in the peer list or lacks a valid public key)", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 409, description = "A run in progress already sends one of these DARs to one of these peers, or a peer cannot take a set this large", body = ErrorResponse),
        (status = 413, description = "A DAR is above 16 MiB, the most a peer reads in one transfer; the set is above the 256 MiB one run carries; or the request body is above 100 MiB", body = ErrorResponse),
        (status = 503, description = "Cannot check the DAR runs in progress, or cannot read the peer list", body = ErrorResponse)
    )
)]
#[post("/dars/distribute")]
pub async fn start_dars(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<DarsRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    if body.peer_ids.is_empty() {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "peer_ids must contain at least one peer".to_string(),
        });
    }
    let body = body.into_inner();
    launch_dars(&data, body.dar_files, body.peer_ids).await
}

/// Distribute the DAR on this node that holds a package
///
/// The DAR is read from this participant, so the operator does not upload it
/// again. It then runs the same workflow as `/dars/distribute`: each peer
/// accepts or rejects the invitation as before.
#[utoipa::path(
    tag = "Workflows",
    request_body = DistributePackageRequest,
    responses(
        (status = 202, description = "DARs distribution workflow started", body = WorkflowResponse),
        (status = 400, description = "Bad request (e.g. empty peer_ids, or a peer that is not in the peer list or lacks a valid public key)", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No DAR on this node holds the package", body = ErrorResponse),
        (status = 409, description = "A run in progress already sends this DAR to one of these peers, or a peer cannot take a DAR this large", body = ErrorResponse),
        (status = 413, description = "The DAR is above 16 MiB, the most a peer reads in one transfer", body = ErrorResponse),
        (status = 500, description = "The DAR could not be read", body = ErrorResponse),
        (status = 503, description = "Cannot check the DAR runs in progress, or cannot read the peer list", body = ErrorResponse)
    )
)]
#[post("/dars/distribute-package")]
pub async fn start_dars_for_package(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<DistributePackageRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    if body.peer_ids.is_empty() {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "peer_ids must contain at least one peer".to_string(),
        });
    }
    let dar = match fetch_dar_for_package(&data.config, &body.package_id).await {
        Ok(Some(dar)) => dar,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: format!("No DAR on this node holds package {}", body.package_id),
            });
        }
        Err(e) => {
            tracing::error!(
                "Failed to read the DAR for package {}: {e:#}",
                body.package_id
            );
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to read the DAR: {e}"),
            });
        }
    };
    let body = body.into_inner();
    launch_dars(&data, vec![dar], body.peer_ids).await
}

/// Why a DAR set is refused: the HTTP status and the reason.
type DarsRefusal = (StatusCode, String);

/// Decode a DAR set, refusing a DAR above `dar_limit` bytes or a set whose
/// encoded `UploadDars` bundle exceeds `run_limit` bytes.
///
/// A peer checks the sizes only after it accepts the invitation, so the
/// coordinator checks them first.
fn decode_dars_within(
    files: Vec<DarFile>,
    dar_limit: usize,
    run_limit: usize,
) -> std::result::Result<Vec<(String, Vec<u8>)>, DarsRefusal> {
    let count = files.len();
    let mut decoded = Vec::with_capacity(count);
    for file in files {
        let data = STANDARD.decode(&file.data).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "DAR file {name} is not valid base64: {e}",
                    name = file.filename
                ),
            )
        })?;
        decoded.push((file.filename, data));
    }
    let sizes: Vec<(&str, usize)> = decoded
        .iter()
        .map(|(name, data)| (name.as_str(), data.len()))
        .collect();
    let Some(error) = dar_set_refusal(&sizes, dar_limit, run_limit) else {
        return Ok(decoded);
    };
    tracing::warn!("Refused to distribute {count} DAR file(s): {error}");
    Err((StatusCode::PAYLOAD_TOO_LARGE, error))
}

/// Why the DAR set `files`, each a name and a DAR length, cannot go in one
/// run, or `None` when it can.
///
/// A peer pulls each DAR in one chunked transfer, so one DAR takes at most
/// `dar_limit` bytes. No split helps a larger DAR, so the refusal names it and
/// does not suggest several runs. The bundle frames each file with its name
/// and two lengths, and those bytes count toward `run_limit`.
fn dar_set_refusal(files: &[(&str, usize)], dar_limit: usize, run_limit: usize) -> Option<String> {
    let size_text = |size: usize| format!("{size} bytes ({} MiB)", utils::mib(size, Round::Up));
    let limit_text =
        |limit: usize| format!("{limit} bytes ({} MiB)", utils::mib(limit, Round::Down));
    let oversized: Vec<(&str, usize)> = files
        .iter()
        .copied()
        .filter(|(_, len)| *len > dar_limit)
        .collect();
    match oversized.as_slice() {
        [] => {}
        [(name, len)] => {
            return Some(format!(
                "{name} is too large to distribute. It takes {size}, and one DAR can take at \
                 most {limit}. Upload it to each node separately instead.",
                size = size_text(*len),
                limit = limit_text(dar_limit),
            ));
        }
        several => {
            return Some(format!(
                "These DARs are each too large to distribute: {names}. One DAR can take at most \
                 {limit}. Upload them to each node separately instead.",
                names = several
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", "),
                limit = limit_text(dar_limit),
            ));
        }
    }
    // A size too large to count is over any limit.
    let size = utils::encoded_files_len(files.iter().map(|(name, len)| (name.len(), *len)))
        .unwrap_or(usize::MAX);
    (size > run_limit).then(|| {
        format!(
            "The DAR set is too large for one run. The files and their names take {size_text}. \
             That is {over} bytes over the limit of {limit}. Send the files in several runs, \
             each within the limit.",
            size_text = size_text(size),
            over = size - run_limit,
            limit = limit_text(run_limit),
        )
    })
}

/// Whether an older peer refuses a run whose `UploadDars` bundle takes
/// `bundle_len` bytes. An older peer takes the whole bundle in one chunked
/// transfer. Only a peer that lists [`PER_DAR_PULL`] can take a larger run.
fn older_peers_refuse_bundle(bundle_len: usize) -> bool {
    bundle_len > MAX_CHUNKED_TOTAL_SIZE
}

/// The DARs of `files` that an older peer refuses even in a run of their own.
fn dars_too_large_alone(files: &[(String, Vec<u8>)]) -> Vec<String> {
    files
        .iter()
        .filter(|(name, data)| {
            utils::encoded_files_len([(name.len(), data.len())])
                .is_none_or(older_peers_refuse_bundle)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Operator-facing 409 message naming each peer that cannot take a DAR run
/// whose bundle of `bundle_len` bytes an older peer refuses.
///
/// `too_large_alone` names the DARs that no split brings within an older
/// peer's limit, and `file_count` is the number of DARs in the run. The
/// advice to split covers only the other DARs.
fn format_peers_lacking_per_dar_pull(
    lacking: &[(String, String)],
    bundle_len: usize,
    too_large_alone: &[String],
    file_count: usize,
) -> String {
    let list = lacking
        .iter()
        .map(|(id, reason)| format!("{id} ({reason})"))
        .collect::<Vec<_>>()
        .join("; ");
    let limit_mib = utils::mib(MAX_CHUNKED_TOTAL_SIZE, Round::Down);
    let names = too_large_alone.join(", ");
    let (alone, them) = if too_large_alone.len() == 1 {
        ("in a run of its own", "it")
    } else {
        ("in runs of their own", "them")
    };
    let advice = if too_large_alone.is_empty() {
        format!("Upgrade them, or send the files in several runs, each within {limit_mib} MiB.")
    } else if too_large_alone.len() == file_count {
        format!(
            "An older peer refuses {names} even {alone}. Upgrade those peers, or upload {them} \
             to each node separately."
        )
    } else {
        format!(
            "An older peer refuses {names} even {alone}. Upgrade those peers. Or upload {them} \
             to each node separately, and send the other files in runs of at most \
             {limit_mib} MiB each."
        )
    };
    format!(
        "Cannot start the run: the DARs and their names take {bundle_len} bytes ({} MiB). An \
         older peer takes at most {MAX_CHUNKED_TOTAL_SIZE} bytes ({limit_mib} MiB) in one run. \
         These peers cannot pull each DAR on its own: {list}. {advice}",
        utils::mib(bundle_len, Round::Up)
    )
}

/// The invitees that `send_dars_invites` cannot invite, each with the reason:
/// missing from the peer list, or without a public key that parses.
async fn peers_without_invitation(
    db: &SqlitePool,
    invitees: &[CantonId],
) -> Result<Vec<(String, &'static str)>> {
    let peers = db.get_all_peers().await?;
    Ok(invitees
        .iter()
        .filter_map(|id| {
            let reason = match peers.iter().find(|p| &p.participant_id == id) {
                None => "not in the peer list",
                Some(p) if p.public_key.is_empty() => "no public key",
                Some(p) if parse_public_key(&p.public_key).is_err() => {
                    "a public key that does not parse"
                }
                Some(_) => return None,
            };
            Some((id.to_string(), reason))
        })
        .collect())
}

/// Operator-facing 400 message naming each invitee that cannot get an
/// invitation, and why.
fn format_peers_without_invitation(missing: &[(String, &str)]) -> String {
    let list = missing
        .iter()
        .map(|(id, reason)| format!("{id} ({reason})"))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "Cannot start the run. These peers cannot get an invitation: {list}. Add a missing \
         peer to the peer list, or fix its public key. Or leave these peers out of the run."
    )
}

/// Serializes starting and retrying DAR runs, so the duplicate check sees
/// every run put in progress before it.
pub(super) static DARS_LAUNCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Refuse a DAR run that repeats one still in progress: the same DAR to the
/// same peer.
///
/// A peer that has not accepted the first invitation gains nothing from a
/// second one. Each repeat is one more run that waits on the peer.
#[allow(clippy::result_large_err)]
pub(super) async fn refuse_repeated_dars(
    data: &web::Data<AppState>,
    config: &workflow::DarsConfig,
) -> std::result::Result<(), HttpResponse> {
    let runs = data.db.get_in_progress_workflow_runs().await.map_err(|e| {
        HttpResponse::ServiceUnavailable().json(ErrorResponse {
            error: format!("Cannot check the DAR runs in progress: {e}"),
        })
    })?;
    let mut repeats = Vec::new();
    for run in runs
        .iter()
        .filter(|run| run.kind == WorkflowKind::Dars && run.role == WorkflowRole::Coordinator)
    {
        let Ok(running) = serde_json::from_str::<workflow::DarsConfig>(&run.config_json) else {
            continue;
        };
        for dar in &config.dar_files {
            if !running.dar_files.iter().any(|d| d.hash == dar.hash) {
                continue;
            }
            for peer in config
                .peer_ids
                .iter()
                .filter(|p| running.peer_ids.contains(p))
            {
                repeats.push(format!(
                    "{dar} to {peer} in run {run}",
                    dar = dar.filename,
                    run = run.instance_name
                ));
            }
        }
    }
    if repeats.is_empty() {
        return Ok(());
    }
    Err(HttpResponse::Conflict().json(ErrorResponse {
        error: format!(
            "Runs in progress already send these DARs: {repeats}. Cancel those runs, or wait \
             until they end.",
            repeats = repeats.join("; ")
        ),
    }))
}

/// Start a DARs distribution run: register it, invite the peers and run the
/// coordinator. The caller has checked the admin role and that `peer_ids` is
/// not empty.
async fn launch_dars(
    data: &web::Data<AppState>,
    dar_files: Vec<DarFile>,
    peer_ids: Vec<CantonId>,
) -> HttpResponse {
    let files = match decode_dars_within(dar_files, MAX_CHUNKED_TOTAL_SIZE, MAX_DAR_PULL_TOTAL) {
        Ok(files) => files,
        Err((status, error)) => return HttpResponse::build(status).json(ErrorResponse { error }),
    };

    // Create DARs config from request
    let timestamp = now_secs();
    let instance_name = match fresh_instance_name(&data.db, "dars-distribute").await {
        Ok(name) => name,
        Err(e) => return instance_name_error(&e).into_response(),
    };
    let instance = WorkflowInstance::new(
        instance_name.clone(),
        WorkflowKind::Dars,
        WorkflowRole::Coordinator,
    );
    let dars_state = &instance.http;
    let dars_config = workflow::DarsConfig {
        dar_files: files
            .iter()
            .map(|(filename, data)| DarListing::of(filename, data))
            .collect(),
        instance_name: instance_name.clone(),
        peer_ids: peer_ids.clone(),
    };
    // An invitee without a usable peer record gets no invitation, so the run
    // would wait for it until it times out.
    match peers_without_invitation(&data.db, &peer_ids).await {
        Ok(missing) if missing.is_empty() => {}
        Ok(missing) => {
            return HttpResponse::BadRequest().json(ErrorResponse {
                error: format_peers_without_invitation(&missing),
            });
        }
        Err(e) => {
            return HttpResponse::ServiceUnavailable().json(ErrorResponse {
                error: format!("Cannot read the peer list: {e:#}"),
            });
        }
    }

    let file_count = files.len();
    let too_large_alone = dars_too_large_alone(&files);
    let bundle = workflow::dars::bundle_of(files);

    // Refuse to invite any peer that can't speak the concurrent-workflows wire
    // format — NO invites are sent if even one invitee fails the version gate.
    let health = probe_invitee_health(&data.config, &data.db, &peer_ids).await;
    let incompatible = incompatible_versions(&health);
    if !incompatible.is_empty() {
        return HttpResponse::Conflict().json(ErrorResponse {
            error: format_incompatible_peers(&incompatible),
        });
    }
    // An older peer refuses a large bundle only after it accepts the
    // invitation, so the run would fail on that peer.
    if older_peers_refuse_bundle(bundle.len()) {
        let lacking = lacking_feature(&health, PER_DAR_PULL);
        if !lacking.is_empty() {
            return HttpResponse::Conflict().json(ErrorResponse {
                error: format_peers_lacking_per_dar_pull(
                    &lacking,
                    bundle.len(),
                    &too_large_alone,
                    file_count,
                ),
            });
        }
    }

    // Held from the duplicate check through the insert, so two identical
    // requests cannot both pass the check.
    let launching = DARS_LAUNCH.lock().await;
    if let Err(resp) = refuse_repeated_dars(data, &dars_config).await {
        return resp;
    }
    // Register + persist atomically w.r.t. duplicates (registry insert dedups
    // before the upsert; a persist failure unregisters so nothing leaks).
    if let Err(error) = register_and_persist_with_artifacts(
        data,
        &instance,
        DarsStep::WaitingForPeers,
        &dars_config,
        &peer_ids,
        None,
        &[(artifact_kinds::DARS_BUNDLE, &bundle)],
    )
    .await
    {
        return error.into_response();
    }
    drop(launching);
    // The run reads its DARs back from the database once a peer joins.
    drop(bundle);
    if let Err(e) = recipients::seed(
        &data.db,
        &instance_name,
        &peer_ids,
        InvitationDelivery::NotSent,
        timestamp,
    )
    .await
    {
        tracing::warn!("Could not record the invitation recipients of {instance_name}: {e}");
    }

    let config = data.config.clone();
    let db = data.db.clone();
    let dars_state_clone = instance.http.clone();
    let instance_for_coord = instance.clone();
    let kind = instance.kind;
    let workflows = data.workflows.clone();
    let last_seen = data.last_seen.clone();
    *dars_state.invited_peers.write().await = peer_ids.clone();
    let instance_for_task = instance_name.clone();

    // Acquire abort_handle, status, and error locks BEFORE spawning, then
    // flip all three together. Held simultaneously around the spawn so a
    // concurrent /dars/cancel either runs entirely before us (status !=
    // InProgress → 409 "no workflow in progress") or entirely after us
    // (status InProgress AND abort_handle Some → cancel proceeds). Without
    // this, a cancel arriving between the status flip and the abort_handle
    // assignment would observe "InProgress + None" and bail with the
    // spurious "still initializing" 409 — which leaves dars_state pinned
    // to InProgress and breaks the next /dars/distribute with a stale
    // 409. Holding `status.write()` across the spawn also blocks the
    // spawned task's terminal status write until our InProgress flip
    // lands, so a fast-failing task can't publish its terminal status
    // before we publish InProgress.
    let mut abort_guard = dars_state.abort_handle.lock().await;
    let mut status_guard = dars_state.status.write().await;
    let mut error_guard = dars_state.error.write().await;

    let join_handle = tokio::spawn(async move {
        let _workflow_guard = WorkflowGuard::new(workflows, instance_for_task.clone());

        // Send invites to selected peers before starting coordinator workflow.
        // A cancel waits for the sends, so its CancelInvite follows them.
        let invite_result = {
            let _sending = instance_for_coord.invitation_send.lock().await;
            send_dars_invites(&config, &db, &peer_ids, &dars_config).await
        };
        if let Err(e) = invite_result {
            tracing::error!("Failed to send DARs invites: {e}");
            let mut status = dars_state_clone.status.write().await;
            let mut error = dars_state_clone.error.write().await;
            *status = WorkflowProgress::Failed;
            *error = Some(format!("Failed to send invites: {e}"));
            mark_run_failed(
                &db,
                kind,
                &instance_for_task,
                &format!("Failed to send invites: {e}"),
            )
            .await;
            return;
        }

        // Give peers time to start their peer workflows
        tokio::time::sleep(Duration::from_secs(2)).await;

        let result = workflow::start_coordinator(
            config,
            db.clone(),
            workflow::WorkflowType::Dars,
            None, // No onboarding config
            None, // No kick config
            None, // No contracts config
            Some(dars_config),
            None, // No add-party config
            None, // No change-threshold config
            None, // No rotate-key config
            None, // No auth
            last_seen,
            instance_for_coord,
        )
        .await;

        // Update in-memory state in tight scopes — never hold the RwLock
        // across a DB await (see kick/onboarding/contracts handlers above).
        match result {
            Ok(_) => {
                // The run row is marked terminal BEFORE the in-memory status
                // flips. The two are read by different callers — `/…/status`
                // reads this lock, while the "already has a workflow in flight"
                // guard scans the run rows — so flipping memory first opens a
                // window where the API reports a run finished and refuses the
                // next workflow for that party in the same breath. Doing the
                // durable write first can only report a finished run as still
                // running for an instant, which costs a poll rather than a
                // rejected request.
                mark_run_completed(&db, kind, &instance_for_task).await;
                {
                    let mut status = dars_state_clone.status.write().await;
                    *status = WorkflowProgress::Completed;
                }
                tracing::info!("DARs distribution workflow completed successfully");
            }
            Err(e) => {
                let msg = format!("{e}");
                // Durable row first, in-memory status second — same ordering as the
                // success path above, and for the same reason: a caller that reads
                // Failed from `/…/status` and retries must not be refused by the
                // in-flight guard, which scans the run rows.
                mark_run_failed(&db, kind, &instance_for_task, &msg).await;
                {
                    let mut status = dars_state_clone.status.write().await;
                    let mut error = dars_state_clone.error.write().await;
                    *status = WorkflowProgress::Failed;
                    *error = Some(msg.clone());
                }
                tracing::error!("DARs distribution workflow failed: {e}");
            }
        }
    });
    *abort_guard = Some(join_handle.abort_handle());
    *status_guard = WorkflowProgress::InProgress;
    *error_guard = None;
    drop(error_guard);
    drop(status_guard);
    drop(abort_guard);

    HttpResponse::Accepted().json(WorkflowResponse {
        status: WorkflowProgress::InProgress,
        message: "DARs distribution workflow started".to_string(),
        instance_name,
    })
}

/// Get the current status of the DARs distribution workflow
#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "DARs distribution workflow status", body = WorkflowStatusResponse)
    )
)]
#[get("/dars/distribute/status")]
pub async fn get_dars_status(data: web::Data<AppState>) -> impl Responder {
    HttpResponse::Ok().json(kind_status(&data, WorkflowKind::Dars).await)
}

/// Resend the invitation of a DAR run that waits for its peers
///
/// The coordinator first asks each recipient that has not joined and has not
/// answered for good about the invitation. It resends only to a recipient
/// that reports absence or unknown status. The response says what happened
/// for each recipient. Repeating the call is safe.
#[utoipa::path(
    tag = "Workflows",
    params(
        ("instance_name" = String, Path, description = "Workflow run identifier")
    ),
    responses(
        (status = 200, description = "The outcome for each recipient, and the recipient records after the resend", body = InvitationResendResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "Run not found", body = ErrorResponse),
        (status = 409, description = "The run is not an active DAR run that waits for its peers", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[post("/workflows/{instance_name}/invitations/resend")]
pub async fn resend_workflow_invitations(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    path: web::Path<String>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let instance_name = path.into_inner();
    match dar_invitations::resend(&data.db, &data.config, &data.workflows, &instance_name).await {
        Ok(response) => HttpResponse::Ok().json(response),
        Err(dar_invitations::ResendRefusal::NotFound(error)) => {
            HttpResponse::NotFound().json(ErrorResponse { error })
        }
        Err(dar_invitations::ResendRefusal::Conflict(error)) => {
            HttpResponse::Conflict().json(ErrorResponse { error })
        }
        Err(dar_invitations::ResendRefusal::Internal(error)) => {
            tracing::error!("Failed to resend the invitations of {instance_name}: {error}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to resend the invitations. The node log has the details."
                    .to_string(),
            })
        }
    }
}

/// Send DARs invites to selected peers using Noise protocol, and record each
/// outcome on the run. A failed delivery leaves the run waiting, and its card
/// warns the operator. A busy peer aborts the run before it starts.
async fn send_dars_invites(
    config: &NodeConfig,
    db: &SqlitePool,
    peer_ids: &[CantonId],
    dars_config: &workflow::DarsConfig,
) -> Result {
    let instance_name = &dars_config.instance_name;
    let sender = dar_invitations::Sender::load(config, db).await?;
    let invite = dar_invitations::dars_invite_message(dars_config)?;
    for peer_id in peer_ids {
        if sender.deliver(db, instance_name, peer_id, &invite).await
            == dar_invitations::Delivery::Busy
        {
            anyhow::bail!(
                "Peer {peer_id} is already participating in another workflow; aborting DARs \
                 before it starts"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use actix_web::{App, HttpMessage, test as actix_test};
    use anyhow::Context;

    use crate::{
        auth::Principal,
        consts::ROTATE_KEY,
        db::{
            MIGRATOR,
            schema::{Commitable, SchemaWrite},
        },
        noise::{Message, MessageType, NoiseKeypair},
        server::types::WorkflowRun,
        workflow::storage::WorkflowStorage,
    };

    use super::super::{
        listing::retry_workflow,
        preflight::InviteeHealth,
        runs::{finish_run, insert_coordinator_run},
        test_support::{
            admin, error_body, health_reply, in_progress_run, insert_run, pid, register_live_run,
            state_on, status_and_body, status_of,
        },
    };

    fn dar(filename: &str, len: usize) -> DarFile {
        DarFile {
            filename: filename.to_string(),
            data: STANDARD.encode(vec![0u8; len]),
        }
    }

    /// Each file adds its name and 8 bytes of framing, and the set adds 4.
    /// Two DARs that fit alone but not together can go in two runs.
    #[test]
    fn a_set_above_the_limit_states_its_size_and_excess() -> Result {
        let refusal =
            decode_dars_within(vec![dar("a.dar", 60), dar("b.dar", 60)], 100, 100).map(drop);
        let Err((status, error)) = refusal else {
            anyhow::bail!("a 150-byte bundle must be refused at limit 100");
        };
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(error.contains("their names take 150 bytes"), "{error}");
        assert!(
            error.contains("50 bytes over the limit of 100 bytes"),
            "{error}"
        );
        assert!(error.contains("several runs"), "{error}");
        Ok(())
    }

    /// No split helps a DAR above the limit for one DAR, so the refusal
    /// names it and does not suggest several runs.
    #[test]
    fn a_dar_over_the_dar_limit_is_named_without_advice_to_split() -> Result {
        let refusal =
            decode_dars_within(vec![dar("a.dar", 10), dar("big.dar", 120)], 100, 1000).map(drop);
        let Err((status, error)) = refusal else {
            anyhow::bail!("a DAR over the DAR limit must be refused");
        };
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            error.starts_with("big.dar is too large to distribute"),
            "{error}"
        );
        assert!(error.contains("It takes 120 bytes"), "{error}");
        assert!(
            error.contains("one DAR can take at most 100 bytes"),
            "{error}"
        );
        assert!(!error.contains("several runs"), "{error}");
        Ok(())
    }

    #[test]
    fn every_dar_over_the_dar_limit_is_named() {
        let refusal = dar_set_refusal(&[("x.dar", 120), ("a.dar", 1), ("y.dar", 130)], 100, 1000)
            .unwrap_or_default();
        assert!(refusal.contains(": x.dar, y.dar."), "{refusal}");
        assert!(!refusal.contains("several runs"), "{refusal}");
    }

    /// The peer refuses a DAR above `MAX_CHUNKED_TOTAL_SIZE` by its own
    /// bytes, so the file name does not count toward that limit.
    #[test]
    fn a_dar_of_exactly_the_chunked_limit_passes() {
        let limits = (MAX_CHUNKED_TOTAL_SIZE, MAX_DAR_PULL_TOTAL);
        assert_eq!(
            dar_set_refusal(&[("a.dar", MAX_CHUNKED_TOTAL_SIZE)], limits.0, limits.1),
            None
        );
        assert!(
            dar_set_refusal(&[("a.dar", MAX_CHUNKED_TOTAL_SIZE + 1)], limits.0, limits.1).is_some()
        );
    }

    /// The peer adds up the DAR bytes and refuses a run above
    /// `MAX_DAR_PULL_TOTAL`. The coordinator also counts the names and the
    /// framing, so it never starts a run that a peer refuses. A bundle of
    /// exactly the cap passes, and one byte more is refused.
    #[test]
    fn a_set_within_the_run_cap_passes_and_one_above_it_is_refused() {
        let names: Vec<String> = (0..17).map(|n| format!("package-{n:02}.dar")).collect();
        let framing = 4 + names.iter().map(|name| 8 + name.len()).sum::<usize>();
        // DARs within the chunked limit whose bundle takes `bundle_len` bytes.
        let set = |bundle_len: usize| -> Vec<(&str, usize)> {
            let mut left = bundle_len - framing;
            names
                .iter()
                .map(|name| {
                    let len = left.min(MAX_CHUNKED_TOTAL_SIZE);
                    left -= len;
                    (name.as_str(), len)
                })
                .collect()
        };
        for bundle_len in [MAX_DAR_PULL_TOTAL, MAX_DAR_PULL_TOTAL + 1] {
            let files = set(bundle_len);
            assert_eq!(
                utils::encoded_files_len(files.iter().map(|(name, len)| (name.len(), *len))),
                Some(bundle_len)
            );
        }

        assert_eq!(
            dar_set_refusal(
                &set(MAX_DAR_PULL_TOTAL),
                MAX_CHUNKED_TOTAL_SIZE,
                MAX_DAR_PULL_TOTAL
            ),
            None
        );
        let refusal = dar_set_refusal(
            &set(MAX_DAR_PULL_TOTAL + 1),
            MAX_CHUNKED_TOTAL_SIZE,
            MAX_DAR_PULL_TOTAL,
        )
        .unwrap_or_default();
        assert!(refusal.contains("too large for one run"), "{refusal}");
        assert!(
            refusal.contains(&format!("take {} bytes", MAX_DAR_PULL_TOTAL + 1)),
            "{refusal}"
        );
        assert!(
            refusal.contains(&format!(
                "That is 1 bytes over the limit of {MAX_DAR_PULL_TOTAL} bytes"
            )),
            "{refusal}"
        );
        assert!(refusal.contains("several runs"), "{refusal}");
    }

    /// A size too large to add up is refused, not wrapped to a small one.
    #[test]
    fn a_size_that_overflows_is_refused() {
        assert!(dar_set_refusal(&[("a.dar", usize::MAX)], usize::MAX, 100).is_some());
        assert!(
            dar_set_refusal(
                &[("a.dar", usize::MAX - 20), ("b.dar", 10)],
                usize::MAX,
                100
            )
            .is_some()
        );
    }

    #[test]
    fn framing_bytes_count_toward_the_limit() {
        let refusal =
            decode_dars_within(vec![dar("a.dar", 60), dar("b.dar", 40)], 100, 100).map(drop);
        assert!(
            matches!(refusal, Err((StatusCode::PAYLOAD_TOO_LARGE, _))),
            "100 DAR bytes plus framing must exceed limit 100: {refusal:?}"
        );
    }

    #[test]
    fn a_bundle_at_the_limit_passes() {
        assert_eq!(
            decode_dars_within(vec![dar("a.dar", 83)], 100, 100).map(drop),
            Ok(())
        );
    }

    #[test]
    fn an_undecodable_dar_is_a_bad_request() -> Result {
        let files = [
            dar("good.dar", 10),
            DarFile {
                filename: "broken.dar".to_string(),
                data: "not base64!".to_string(),
            },
        ];
        let Err((status, error)) = decode_dars_within(files.to_vec(), 100, 100).map(drop) else {
            anyhow::bail!("a DAR that is not base64 must be refused");
        };
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.contains("broken.dar"), "{error}");
        Ok(())
    }

    /// One DAR one byte above the chunked limit. The run is refused before it
    /// is registered, so no peer is invited, even one that pulls each DAR.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_oversized_distribute_sends_no_invitation(pool: SqlitePool) -> Result {
        let (data, _root, received) =
            state_with_health_peer(pool.clone(), crate::consts::FEATURES).await?;
        let size = MAX_CHUNKED_TOTAL_SIZE + 1;

        let (status, body) = post_dars(data.clone(), &[dar("big.dar", size)]).await?;

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert!(
            body.contains("big.dar is too large to distribute"),
            "{body}"
        );
        assert!(body.contains(&format!("It takes {size} bytes")), "{body}");
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        assert!(data.workflows.snapshot().is_empty());
        assert_eq!(received.count(&pid(2)?, MessageType::InviteDars), 0);
        Ok(())
    }

    /// Three DARs whose `UploadDars` bundle is `bundle_len` bytes.
    fn three_dars_of_bundle(bundle_len: usize) -> Vec<DarFile> {
        // A 4-byte count, then two 4-byte lengths and a 5-byte name per file.
        let data_len = bundle_len - 4 - 3 * (8 + 5);
        vec![
            dar("a.dar", data_len / 3),
            dar("b.dar", data_len / 3),
            dar("c.dar", data_len - 2 * (data_len / 3)),
        ]
    }

    /// The bundle the peer receives, built the way the coordinator builds it.
    fn bundle_of(files: &[DarFile]) -> anyhow::Result<Vec<u8>> {
        let decoded = files
            .iter()
            .map(|file| Ok((file.filename.clone(), STANDARD.decode(&file.data)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(utils::encode_files(&decoded))
    }

    /// An older peer takes the whole bundle in one chunked transfer. The
    /// coordinator must ask for `per-dar-pull` exactly when such a peer
    /// refuses the bundle. A stricter check blocks runs that would work. A
    /// looser one lets the older peer fail after it accepts.
    #[test]
    fn per_dar_pull_is_needed_exactly_when_an_older_peer_refuses() -> anyhow::Result<()> {
        use crate::noise::{CHUNK_SIZE, check_chunked_metadata};

        for bundle_len in [MAX_CHUNKED_TOTAL_SIZE, MAX_CHUNKED_TOTAL_SIZE + 1] {
            let files = three_dars_of_bundle(bundle_len);
            let bundle = bundle_of(&files)?;
            assert_eq!(bundle.len(), bundle_len);
            let older_peer =
                check_chunked_metadata(bundle.len(), bundle.len().div_ceil(CHUNK_SIZE));
            assert_eq!(
                older_peers_refuse_bundle(bundle.len()),
                older_peer.is_err(),
                "bundle of {bundle_len} bytes: older peer {older_peer:?}"
            );
            assert_eq!(
                decode_dars_within(files, MAX_CHUNKED_TOTAL_SIZE, MAX_DAR_PULL_TOTAL).map(drop),
                Ok(()),
                "a new peer takes a bundle of {bundle_len} bytes"
            );
        }
        Ok(())
    }

    /// A peer that lists `per-dar-pull` passes. A peer on an older build, or
    /// one that did not answer, blocks a large run, and the message names it.
    #[test]
    fn a_large_dar_run_needs_every_peer_to_pull_each_dar() {
        assert!(crate::consts::FEATURES.contains(&PER_DAR_PULL));
        let replies: Vec<InviteeHealth> = vec![
            (
                "p2".to_string(),
                Ok(health_reply("1.15.0", crate::consts::FEATURES)),
            ),
            ("p3".to_string(), Ok(health_reply("1.15.0", &[ROTATE_KEY]))),
            ("p4".to_string(), Err("timed out".to_string())),
        ];
        let lacking = lacking_feature(&replies, PER_DAR_PULL);
        let message =
            format_peers_lacking_per_dar_pull(&lacking, MAX_CHUNKED_TOTAL_SIZE + 1, &[], 2);
        assert!(
            message.contains("p3 (running version 1.15.0)") && message.contains("p4 ("),
            "{message}"
        );
        assert!(!message.contains("p2"), "{message}");
        assert!(
            message.contains(&format!("take {} bytes", MAX_CHUNKED_TOTAL_SIZE + 1)),
            "{message}"
        );
        assert!(message.contains("Upgrade them"), "{message}");
        assert!(message.contains("within 16 MiB"), "{message}");
        assert!(
            message.contains(&format!("{} bytes (16.1 MiB)", MAX_CHUNKED_TOTAL_SIZE + 1)),
            "{message}"
        );
    }

    /// A DAR at the chunked limit fits one transfer, but its name and
    /// framing push its own bundle above the limit. No split brings it
    /// within an older peer's limit.
    #[test]
    fn a_dar_that_no_split_helps_is_named_with_its_own_advice() {
        let files = vec![
            ("big.dar".to_string(), vec![0; MAX_CHUNKED_TOTAL_SIZE]),
            ("small.dar".to_string(), vec![0; 10]),
        ];
        let too_large_alone = dars_too_large_alone(&files);
        assert_eq!(too_large_alone, vec!["big.dar".to_string()]);
        let lacking = [("p3".to_string(), "running version 1.15.0".to_string())];
        let bundle_len = MAX_CHUNKED_TOTAL_SIZE + 64;

        let only_big = format_peers_lacking_per_dar_pull(&lacking, bundle_len, &too_large_alone, 1);
        let with_small =
            format_peers_lacking_per_dar_pull(&lacking, bundle_len, &too_large_alone, 2);

        assert!(
            only_big.contains(
                "An older peer refuses big.dar even in a run of its own. Upgrade those peers, \
                 or upload it to each node separately."
            ),
            "{only_big}"
        );
        assert!(!only_big.contains("several runs"), "{only_big}");
        assert!(
            with_small.contains("send the other files in runs of at most 16 MiB each"),
            "{with_small}"
        );
    }

    /// The name and framing count toward an older peer's limit, so a DAR
    /// one framing short of it still fits a run of its own.
    #[test]
    fn a_dar_whose_bundle_fits_is_not_named() {
        let name = "fits.dar";
        let fits = MAX_CHUNKED_TOTAL_SIZE - 12 - name.len();
        assert!(dars_too_large_alone(&[(name.to_string(), vec![0; fits])]).is_empty());
        assert_eq!(
            dars_too_large_alone(&[(name.to_string(), vec![0; fits + 1])]),
            vec![name.to_string()]
        );
    }

    /// A size one byte above a limit must not read as equal to it.
    #[test]
    fn a_size_just_above_a_limit_reads_above_it() {
        let dar = dar_set_refusal(
            &[("big.dar", MAX_CHUNKED_TOTAL_SIZE + 1)],
            MAX_CHUNKED_TOTAL_SIZE,
            MAX_DAR_PULL_TOTAL,
        )
        .unwrap_or_default();
        assert!(dar.contains("16777217 bytes (16.1 MiB)"), "{dar}");
        assert!(dar.contains("at most 16777216 bytes (16 MiB)"), "{dar}");

        let half = MAX_DAR_PULL_TOTAL / 2;
        let run = dar_set_refusal(
            &[("a.dar", half), ("b.dar", half)],
            MAX_DAR_PULL_TOTAL,
            MAX_DAR_PULL_TOTAL,
        )
        .unwrap_or_default();
        assert!(run.contains("(256.1 MiB)"), "{run}");
        assert!(run.contains("bytes (256 MiB)"), "{run}");
    }

    async fn post_dars(
        data: web::Data<AppState>,
        files: &[DarFile],
    ) -> Result<(StatusCode, String)> {
        post_dars_to(data, files, &[pid(2)?]).await
    }

    /// Ask `data` to distribute `files` to `peers`.
    async fn post_dars_to(
        data: web::Data<AppState>,
        files: &[DarFile],
        peers: &[CantonId],
    ) -> Result<(StatusCode, String)> {
        let app = actix_test::init_service(
            App::new()
                .app_data(crate::server::json_config(crate::server::MAX_REQUEST_BODY))
                .app_data(data)
                .service(start_dars),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri("/dars/distribute")
            .set_json(serde_json::json!({
                "dar_files": files,
                "peer_ids": peers,
            }))
            .to_request();
        request.extensions_mut().insert(admin());
        Ok(status_and_body(actix_test::call_service(&app, request).await).await)
    }

    /// Ask `data` to distribute the DAR on its participant that holds
    /// `package_id` to `peers`.
    async fn post_package(
        data: web::Data<AppState>,
        package_id: &str,
        peers: &[CantonId],
    ) -> Result<(StatusCode, String)> {
        let app =
            actix_test::init_service(App::new().app_data(data).service(start_dars_for_package))
                .await;
        let request = actix_test::TestRequest::post()
            .uri("/dars/distribute-package")
            .set_json(serde_json::json!({
                "package_id": package_id,
                "peer_ids": peers,
            }))
            .to_request();
        request.extensions_mut().insert(admin());
        Ok(status_and_body(actix_test::call_service(&app, request).await).await)
    }

    /// How a test peer answers the coordinator's Noise requests.
    #[derive(Clone, Copy)]
    enum TestPeer {
        /// Every request gets a `Health` reply on this build that lists these
        /// features.
        Lists(&'static [&'static str]),
        /// The peer takes each connection and never answers.
        Silent,
    }

    /// The type of each Noise message the test peers received, with the peer.
    #[derive(Clone, Default)]
    struct Received(Arc<std::sync::Mutex<Vec<(CantonId, MessageType)>>>);

    impl Received {
        fn record(&self, peer: &CantonId, kind: MessageType) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((peer.clone(), kind));
        }

        /// How many messages of `kind` reached `peer`.
        fn count(&self, peer: &CantonId, kind: MessageType) -> usize {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(p, k)| p == peer && *k == kind)
                .count()
        }

        /// Wait until a message of `kind` reaches `peer`. The coordinator
        /// sends its invitations after it answers the start request.
        async fn wait_for(&self, peer: &CantonId, kind: MessageType) -> Result {
            for _ in 0..200 {
                if self.count(peer, kind) > 0 {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::bail!("no {kind:?} reached {peer} within 10 seconds")
        }
    }

    /// A node with `pid(1)` as itself and one peer for each of `peers`, from
    /// `pid(2)` on, served on this host. `admin_api_port` is the port of the
    /// node's participant admin API. The returned directory holds the node's
    /// Noise key.
    async fn state_with_peers(
        pool: SqlitePool,
        peers: &[TestPeer],
        admin_api_port: Option<u16>,
    ) -> Result<(web::Data<AppState>, tempfile::TempDir, Received)> {
        use tokio_noise::handshakes::nn_psk2::Responder;

        let root = tempfile::tempdir()?;
        let state = Arc::try_unwrap(state_on(pool.clone()).await?.into_inner())
            .map_err(|_| anyhow::anyhow!("a fresh test state has one owner"))?;
        let mut config = NodeConfig::default().with_root_dir(root.path());
        config.node.participant_id = Some(pid(1)?);
        if let Some(port) = admin_api_port {
            config.canton.admin_api_host = "127.0.0.1".to_string();
            config.canton.admin_api_port = port;
        }
        if peers.iter().any(|peer| matches!(peer, TestPeer::Silent)) {
            // The probe waits out this timeout on each attempt.
            config.noise_retry.per_attempt_timeout_secs = 1;
        }
        let keys = NoiseKeypair::generate();
        tokio::fs::create_dir_all(config.data_dir()).await?;
        keys.save_to_file(config.key_file_path()).await?;

        let received = Received::default();
        let mut tx = pool.begin_transaction().await?;
        for (tag, peer) in (2..).zip(peers) {
            let id = pid(tag)?;
            let peer_keys = NoiseKeypair::generate();
            let psk = *peer_keys.derive_psk(&keys.public_key);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            match *peer {
                TestPeer::Lists(features) => {
                    let health = crate::server::health::HealthResponse {
                        participant_id: id.to_string(),
                        in_workflow: false,
                        workflow: None,
                        workflow_count: 0,
                        version: crate::build_info::SEMVER.to_string(),
                        build_version: String::new(),
                        features: features.iter().map(ToString::to_string).collect(),
                    }
                    .to_payload();
                    let received = received.clone();
                    let id = id.clone();
                    tokio::spawn(async move {
                        while let Ok((socket, _)) = listener.accept().await {
                            let health = health.clone();
                            let received = received.clone();
                            let id = id.clone();
                            let _ = hyper_noise::server::serve_http(
                                socket,
                                Responder::new(move |_: &[u8]| Some(psk)),
                                move |_: &[u8], request: hyper::Request<hyper::Body>| {
                                    let health = health.clone();
                                    let received = received.clone();
                                    let id = id.clone();
                                    async move {
                                        let bytes =
                                            hyper::body::to_bytes(request.into_body()).await?;
                                        received.record(&id, Message::from_bytes(&bytes)?.msg_type);
                                        let reply =
                                            Message::new(MessageType::HealthResponse, health);
                                        Ok::<_, anyhow::Error>(hyper::Response::new(
                                            hyper::Body::from(reply.to_bytes()),
                                        ))
                                    }
                                },
                                Some(Duration::from_secs(5)),
                            )
                            .await;
                        }
                    });
                }
                TestPeer::Silent => {
                    tokio::spawn(async move {
                        let mut held = Vec::new();
                        while let Ok((socket, _)) = listener.accept().await {
                            held.push(socket);
                        }
                    });
                }
            }
            tx.insert_peer(&crate::config::Peer {
                participant_id: id,
                name: format!("peer-{tag}"),
                address: "127.0.0.1".to_string(),
                port,
                public_key: peer_keys.public_key_hex(),
                party: None,
            })
            .await?;
        }
        Commitable::commit(tx).await?;
        Ok((web::Data::new(AppState { config, ..state }), root, received))
    }

    /// A node with `pid(1)` as itself and one peer, `pid(2)`, that answers
    /// every Noise request with a `Health` reply on this build that lists
    /// `features`.
    async fn state_with_health_peer(
        pool: SqlitePool,
        features: &'static [&'static str],
    ) -> Result<(web::Data<AppState>, tempfile::TempDir, Received)> {
        state_with_peers(pool, &[TestPeer::Lists(features)], None).await
    }

    /// The main package of the one DAR on a test participant.
    const PACKAGE: &str = "test-package";

    /// A participant admin API that holds one DAR, `dar`, whose main package
    /// is [`PACKAGE`]. Returns its port.
    async fn participant_with_dar(dar: Vec<u8>) -> Result<u16> {
        use canton_proto_rs::com::digitalasset::canton::admin::participant::v30::{
            DarDescription, GetDarResponse, GetPackageReferencesResponse,
        };
        use prost::Message as _;

        let description = DarDescription {
            main: PACKAGE.to_string(),
            name: "test-package".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
        };
        let references = GetPackageReferencesResponse {
            dars: vec![description.clone()],
        }
        .encode_to_vec();
        let get_dar = GetDarResponse {
            payload: dar,
            data: Some(description),
        }
        .encode_to_vec();
        let replies = Arc::new((references, get_dar));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let replies = replies.clone();
                let service =
                    hyper::service::service_fn(move |request: hyper::Request<hyper::Body>| {
                        let replies = replies.clone();
                        async move {
                            let reply = match request.uri().path().rsplit_once('/') {
                                Some((_, "GetPackageReferences")) => Some(replies.0.clone()),
                                Some((_, "GetDar")) => Some(replies.1.clone()),
                                _ => None,
                            };
                            grpc_reply(reply)
                        }
                    });
                tokio::spawn(
                    hyper::server::conn::Http::new()
                        .http2_only(true)
                        .serve_connection(socket, service),
                );
            }
        });
        Ok(port)
    }

    /// A unary gRPC answer: `reply` in one frame, or UNIMPLEMENTED without it.
    fn grpc_reply(reply: Option<Vec<u8>>) -> Result<hyper::Response<hyper::Body>> {
        let (mut sender, body) = hyper::Body::channel();
        let frame = match &reply {
            Some(reply) => {
                // A compression flag, a length, then the message.
                let mut frame = vec![0];
                frame.extend_from_slice(&u32::try_from(reply.len())?.to_be_bytes());
                frame.extend_from_slice(reply);
                Some(frame)
            }
            None => None,
        };
        let status = if reply.is_some() { "0" } else { "12" };
        tokio::spawn(async move {
            if let Some(frame) = frame
                && sender.send_data(frame.into()).await.is_err()
            {
                return;
            }
            let mut trailers = hyper::HeaderMap::new();
            trailers.insert(
                "grpc-status",
                hyper::header::HeaderValue::from_static(status),
            );
            sender.send_trailers(trailers).await.ok();
        });
        Ok(hyper::Response::builder()
            .header(hyper::header::CONTENT_TYPE, "application/grpc")
            .body(body)?)
    }

    /// Two DARs, each within the chunked limit, whose bundle is above it.
    fn a_set_above_the_chunked_limit() -> Vec<DarFile> {
        vec![
            dar("package-a.dar", 9 * 1024 * 1024),
            dar("package-b.dar", 8 * 1024 * 1024),
        ]
    }

    /// Issue #616: DARs that each fit one chunked transfer but exceed it
    /// together. An older peer refuses the bundle after it accepts, so the
    /// run is refused before any invitation, and the refusal names the peer.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_large_set_is_refused_when_a_peer_cannot_pull_each_dar(pool: SqlitePool) -> Result {
        let (data, _root, received) = state_with_health_peer(pool.clone(), &[ROTATE_KEY]).await?;

        let (status, body) = post_dars(data.clone(), &a_set_above_the_chunked_limit()).await?;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        // The reason shows that the peer answered the probe, so the check
        // read its feature list.
        assert!(
            body.contains(&format!(
                "{} (running version {})",
                pid(2)?,
                crate::build_info::SEMVER
            )),
            "{body}"
        );
        assert!(body.contains("cannot pull each DAR on its own"), "{body}");
        assert!(body.contains("Upgrade them"), "{body}");
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        assert!(data.workflows.snapshot().is_empty());
        assert_eq!(received.count(&pid(2)?, MessageType::InviteDars), 0);
        Ok(())
    }

    /// Issue #616: the same set starts when every peer pulls each DAR on its
    /// own, because the chunked limit then applies to one DAR.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_large_set_starts_when_every_peer_pulls_each_dar(pool: SqlitePool) -> Result {
        let (data, _root, received) =
            state_with_health_peer(pool.clone(), crate::consts::FEATURES).await?;

        let (status, body) = post_dars(data, &a_set_above_the_chunked_limit()).await?;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .len(),
            1
        );
        received.wait_for(&pid(2)?, MessageType::InviteDars).await
    }

    /// An older peer still takes a set within the chunked limit as one
    /// bundle, so the feature check applies only above it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_set_within_the_chunked_limit_starts_with_an_older_peer(pool: SqlitePool) -> Result {
        let (data, _root, _received) = state_with_health_peer(pool.clone(), &[]).await?;

        let (status, body) = post_dars(data, &[dar("small.dar", 1024)]).await?;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        Ok(())
    }

    /// A peer missing from the peer list gets no invitation, so the run would
    /// wait for it until it times out. The start refuses it at any size,
    /// before it probes or invites any peer.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_run_that_names_a_peer_missing_from_the_peer_list_is_refused(
        pool: SqlitePool,
    ) -> Result {
        let peers = [TestPeer::Lists(crate::consts::FEATURES)];
        let (data, _root, received) = state_with_peers(pool.clone(), &peers, None).await?;
        let (known, unknown) = (pid(2)?, pid(9)?);

        let (status, body) = post_dars_to(
            data,
            &[dar("small.dar", 1024)],
            &[known.clone(), unknown.clone()],
        )
        .await?;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains(&format!("{unknown} (not in the peer list)")),
            "{body}"
        );
        assert!(!body.contains(&known.to_string()), "{body}");
        assert!(
            body.contains("Or leave these peers out of the run."),
            "{body}"
        );
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        assert_eq!(received.count(&known, MessageType::Health), 0);
        assert_eq!(received.count(&known, MessageType::InviteDars), 0);
        Ok(())
    }

    /// The invitation needs the peer's public key. A peer without one, or
    /// with one that does not parse, gets no invitation either.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_run_that_names_a_peer_without_a_usable_key_is_refused(pool: SqlitePool) -> Result {
        let (data, _root, _received) = state_with_peers(pool.clone(), &[], None).await?;
        let (keyless, garbled) = (pid(2)?, pid(3)?);
        let mut tx = pool.begin_transaction().await?;
        for (id, key) in [(&keyless, ""), (&garbled, "not a key")] {
            tx.insert_peer(&crate::config::Peer {
                participant_id: id.clone(),
                name: id.to_string(),
                address: "127.0.0.1".to_string(),
                port: 1,
                public_key: key.to_string(),
                party: None,
            })
            .await?;
        }
        Commitable::commit(tx).await?;

        let (status, body) = post_dars_to(
            data,
            &[dar("small.dar", 1024)],
            &[keyless.clone(), garbled.clone()],
        )
        .await?;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains(&format!("{keyless} (no public key)")),
            "{body}"
        );
        assert!(
            body.contains(&format!("{garbled} (a public key that does not parse)")),
            "{body}"
        );
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// The coordinator compares the bundle with the chunked limit, names and
    /// framing included, because that is what an older peer receives. A
    /// bundle of exactly the limit starts with an older peer. One byte more
    /// needs `per-dar-pull`.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_older_peer_takes_a_bundle_up_to_the_chunked_limit(pool: SqlitePool) -> Result {
        let (data, _root, received) = state_with_health_peer(pool.clone(), &[ROTATE_KEY]).await?;

        let (status, body) = post_dars(
            data.clone(),
            &three_dars_of_bundle(MAX_CHUNKED_TOTAL_SIZE + 1),
        )
        .await?;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body.contains(&format!("take {} bytes", MAX_CHUNKED_TOTAL_SIZE + 1)),
            "{body}"
        );
        assert!(body.contains("cannot pull each DAR on its own"), "{body}");
        assert_eq!(received.count(&pid(2)?, MessageType::InviteDars), 0);

        let (status, body) = post_dars(data, &three_dars_of_bundle(MAX_CHUNKED_TOTAL_SIZE)).await?;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        received.wait_for(&pid(2)?, MessageType::InviteDars).await
    }

    /// The limit for one DAR counts its bytes, not its name. A DAR of exactly
    /// the limit, with a long name, starts on a peer that pulls each DAR.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dar_of_exactly_the_chunked_limit_starts(pool: SqlitePool) -> Result {
        let (data, _root, received) =
            state_with_health_peer(pool.clone(), crate::consts::FEATURES).await?;
        let name = format!("{}.dar", "n".repeat(200));

        let (status, body) = post_dars(data, &[dar(&name, MAX_CHUNKED_TOTAL_SIZE)]).await?;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        received.wait_for(&pid(2)?, MessageType::InviteDars).await
    }

    /// One peer that pulls each DAR does not let an older one through. The
    /// refusal names only the older peer, and neither peer is invited. Each
    /// peer gets one `Health` probe.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_large_set_is_refused_when_one_of_several_peers_cannot_pull_each_dar(
        pool: SqlitePool,
    ) -> Result {
        let peers = [
            TestPeer::Lists(crate::consts::FEATURES),
            TestPeer::Lists(&[ROTATE_KEY]),
        ];
        let (data, _root, received) = state_with_peers(pool.clone(), &peers, None).await?;
        let (new, older) = (pid(2)?, pid(3)?);

        let (status, body) = post_dars_to(
            data.clone(),
            &a_set_above_the_chunked_limit(),
            &[new.clone(), older.clone()],
        )
        .await?;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body.contains(&format!("{older} (running version")),
            "{body}"
        );
        assert!(!body.contains(&new.to_string()), "{body}");
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        for peer in [&new, &older] {
            assert_eq!(received.count(peer, MessageType::InviteDars), 0);
            assert_eq!(received.count(peer, MessageType::Health), 1);
        }
        Ok(())
    }

    /// A peer that does not answer its `Health` probe cannot show that it
    /// pulls each DAR, so a large set is refused before any invitation.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_large_set_is_refused_when_a_peer_does_not_answer(pool: SqlitePool) -> Result {
        let peers = [TestPeer::Lists(crate::consts::FEATURES), TestPeer::Silent];
        let (data, _root, received) = state_with_peers(pool.clone(), &peers, None).await?;
        let (new, silent) = (pid(2)?, pid(3)?);

        let (status, body) = post_dars_to(
            data.clone(),
            &a_set_above_the_chunked_limit(),
            &[new.clone(), silent.clone()],
        )
        .await?;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body.contains(&format!("{silent} (could not verify")),
            "{body}"
        );
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        assert_eq!(received.count(&new, MessageType::InviteDars), 0);
        Ok(())
    }

    /// `/dars/distribute-package` reads the DAR from the participant and
    /// takes the same checks. A DAR of exactly the chunked limit fits one
    /// transfer, but its bundle does not. An older peer cannot take it, and a
    /// peer that pulls each DAR can.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_package_dar_at_the_chunked_limit_needs_a_peer_that_pulls_each_dar(
        pool: SqlitePool,
    ) -> Result {
        let port = participant_with_dar(vec![0; MAX_CHUNKED_TOTAL_SIZE]).await?;
        let peers = [
            TestPeer::Lists(&[ROTATE_KEY]),
            TestPeer::Lists(crate::consts::FEATURES),
        ];
        let (data, _root, received) = state_with_peers(pool.clone(), &peers, Some(port)).await?;
        let (older, new) = (pid(2)?, pid(3)?);

        let (status, body) =
            post_package(data.clone(), PACKAGE, std::slice::from_ref(&older)).await?;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body.contains(&format!("{older} (running version")),
            "{body}"
        );
        assert!(body.contains("cannot pull each DAR on its own"), "{body}");
        assert!(body.contains("upload it to each node separately"), "{body}");
        assert!(!body.contains("several runs"), "{body}");
        assert_eq!(received.count(&older, MessageType::InviteDars), 0);

        let (status, body) = post_package(data, PACKAGE, std::slice::from_ref(&new)).await?;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        received.wait_for(&new, MessageType::InviteDars).await?;
        assert_eq!(received.count(&older, MessageType::InviteDars), 0);
        Ok(())
    }

    /// A package DAR above the chunked limit is refused by name before any
    /// peer hears of it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_package_dar_above_the_chunked_limit_is_refused(pool: SqlitePool) -> Result {
        let size = MAX_CHUNKED_TOTAL_SIZE + 1;
        let port = participant_with_dar(vec![0; size]).await?;
        let peers = [TestPeer::Lists(crate::consts::FEATURES)];
        let (data, _root, received) = state_with_peers(pool.clone(), &peers, Some(port)).await?;

        let (status, body) = post_package(data, PACKAGE, &[pid(2)?]).await?;

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert!(
            body.contains("test-package-1.0.0.dar is too large to distribute"),
            "{body}"
        );
        assert!(body.contains(&format!("It takes {size} bytes")), "{body}");
        assert!(
            pool.get_workflow_runs_by_kind(WorkflowKind::Dars)
                .await?
                .is_empty()
        );
        assert_eq!(received.count(&pid(2)?, MessageType::InviteDars), 0);
        Ok(())
    }

    /// A started run keeps only the names and hashes of its DARs in its row.
    /// Every query that lists runs reads the row, so the bytes go to the
    /// bundle the run loads once a peer joins.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_started_run_keeps_its_dars_out_of_its_row(pool: SqlitePool) -> Result {
        let (data, _root, _received) = state_with_health_peer(pool.clone(), &[]).await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(crate::server::json_config(crate::server::MAX_REQUEST_BODY))
                .app_data(data.clone())
                .service(start_dars),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri("/dars/distribute")
            .set_json(serde_json::json!({
                "dar_files": [dar("b.dar", 30), dar("a.dar", 20)],
                "peer_ids": [pid(2)?],
            }))
            .to_request();
        request.extensions_mut().insert(admin());

        let response = actix_test::call_service(&app, request).await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        let instance = body["instance_name"]
            .as_str()
            .context("the response names no run")?;
        let run = pool
            .get_workflow_run(instance)
            .await?
            .context("the run has no row")?;
        assert!(!run.config_json.contains("\"data\""), "{}", run.config_json);
        let config: workflow::DarsConfig = serde_json::from_str(&run.config_json)?;
        assert_eq!(
            config.dar_files,
            vec![
                DarListing::of("b.dar", &[0; 30]),
                DarListing::of("a.dar", &[0; 20])
            ]
        );
        let bundle = pool
            .read_artifact(instance, artifact_kinds::DARS_BUNDLE, None)
            .await?;
        assert_eq!(
            bundle,
            Some(workflow::bundle_of(vec![
                ("b.dar".to_string(), vec![0; 30]),
                ("a.dar".to_string(), vec![0; 20]),
            ]))
        );
        Ok(())
    }

    /// Store a coordinator DAR run that sends `dars`, each a name and its
    /// bytes, to `peers`.
    async fn store_dars_run(
        pool: &SqlitePool,
        instance: &str,
        dars: &[(&str, &[u8])],
        peers: Vec<CantonId>,
    ) -> Result<workflow::DarsConfig> {
        let config = workflow::DarsConfig {
            dar_files: dars
                .iter()
                .map(|(name, data)| DarListing::of(name, data))
                .collect(),
            instance_name: instance.to_string(),
            peer_ids: peers.clone(),
        };
        insert_coordinator_run(
            pool,
            instance,
            WorkflowKind::Dars,
            DarsStep::WaitingForPeers,
            &config,
            &peers,
            None,
            &[],
        )
        .await?;
        Ok(config)
    }

    /// The incident behind this check: 144 runs, each one DAR to a peer that
    /// never accepted, many of them repeats. The refusal names each DAR, peer
    /// and run that repeats, and nothing that does not.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dar_already_on_its_way_to_a_peer_is_refused(pool: SqlitePool) -> Result {
        let data = state_on(pool.clone()).await?;
        store_dars_run(
            &pool,
            "dars-distribute-1",
            &[("app.dar", b"app")],
            vec![pid(2)?, pid(3)?],
        )
        .await?;
        let repeat = workflow::DarsConfig {
            dar_files: vec![
                DarListing::of("app.dar", b"app"),
                DarListing::of("lib.dar", b"lib"),
            ],
            instance_name: "dars-distribute-2".to_string(),
            peer_ids: vec![pid(3)?, pid(4)?],
        };

        let Err(response) = refuse_repeated_dars(&data, &repeat).await else {
            anyhow::bail!("a DAR already on its way to a peer must be refused");
        };

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let error = error_body(response).await?;
        assert!(
            error.contains(&format!("app.dar to {} in run dars-distribute-1", pid(3)?)),
            "{error}"
        );
        assert!(!error.contains(&pid(4)?.to_string()), "{error}");
        assert!(!error.contains("lib.dar"), "{error}");
        Ok(())
    }

    /// The same DAR to another peer, other bytes under the same name, and a
    /// DAR whose run has ended are not repeats.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn only_a_run_in_progress_with_the_same_dar_and_peer_is_a_repeat(
        pool: SqlitePool,
    ) -> Result {
        let data = state_on(pool.clone()).await?;
        store_dars_run(
            &pool,
            "dars-distribute-1",
            &[("app.dar", b"app")],
            vec![pid(2)?],
        )
        .await?;
        store_dars_run(
            &pool,
            "dars-distribute-2",
            &[("lib.dar", b"lib")],
            vec![pid(3)?],
        )
        .await?;
        assert!(
            finish_run(
                &pool,
                "dars-distribute-2",
                WorkflowProgress::Completed,
                None
            )
            .await?
        );
        let to = |dar: DarListing, peer: CantonId| workflow::DarsConfig {
            dar_files: vec![dar],
            instance_name: "dars-distribute-3".to_string(),
            peer_ids: vec![peer],
        };

        for config in [
            to(DarListing::of("app.dar", b"app"), pid(3)?),
            to(DarListing::of("app.dar", b"app v2"), pid(2)?),
            to(DarListing::of("lib.dar", b"lib"), pid(3)?),
        ] {
            assert!(
                refuse_repeated_dars(&data, &config).await.is_ok(),
                "{config:?} is not a repeat"
            );
        }
        Ok(())
    }

    /// A retry sends the DARs again, so it cannot repeat a run in progress
    /// either. Once that run ends, the retry goes ahead.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_retry_cannot_repeat_a_dar_run_in_progress(pool: SqlitePool) -> Result {
        store_dars_run(
            &pool,
            "dars-distribute-1",
            &[("app.dar", b"app")],
            vec![pid(2)?],
        )
        .await?;
        assert!(
            finish_run(
                &pool,
                "dars-distribute-1",
                WorkflowProgress::Failed,
                Some("the peer did not join")
            )
            .await?
        );
        store_dars_run(
            &pool,
            "dars-distribute-2",
            &[("app.dar", b"app")],
            vec![pid(2)?],
        )
        .await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(state_on(pool.clone()).await?)
                .service(retry_workflow),
        )
        .await;
        let retry = || {
            let request = actix_test::TestRequest::post()
                .uri("/workflows/dars-distribute-1/retry")
                .to_request();
            request.extensions_mut().insert(admin());
            request
        };

        let response = actix_test::call_service(&app, retry()).await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        let error = body["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(&format!("app.dar to {} in run dars-distribute-2", pid(2)?)),
            "{error}"
        );
        assert_eq!(
            status_of(&pool, "dars-distribute-1").await?,
            Some(WorkflowProgress::Failed)
        );

        assert!(
            finish_run(
                &pool,
                "dars-distribute-2",
                WorkflowProgress::Completed,
                None
            )
            .await?
        );
        let response = actix_test::call_service(&app, retry()).await;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(())
    }

    /// POSTs the resend for `instance` as `principal`.
    async fn post_resend(
        data: &web::Data<AppState>,
        instance: &str,
        principal: Principal,
    ) -> StatusCode {
        let app = actix_test::init_service(
            App::new()
                .app_data(data.clone())
                .service(resend_workflow_invitations),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri(&format!("/workflows/{instance}/invitations/resend"))
            .to_request();
        request.extensions_mut().insert(principal);
        actix_test::call_service(&app, request).await.status()
    }

    /// The resend needs the admin role and a DAR run that waits for its
    /// peers.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_resend_needs_the_admin_role_and_a_waiting_run(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::Dars;
        let name = "dars-distribute-8";
        insert_run(
            &pool,
            &WorkflowRun {
                kind,
                ..in_progress_run(name, &pid(43)?)
            },
        )
        .await?;
        let state = Arc::try_unwrap(state_on(pool).await?.into_inner())
            .map_err(|_| anyhow::anyhow!("a fresh test state has one owner"))?;
        let data = web::Data::new(AppState {
            admin_role: Some("decman-admin".to_string()),
            ..state
        });
        let (_run, _task) = register_live_run(&data, name, kind).await?;
        let operator = Principal {
            roles: vec!["decman-admin".to_string()],
            ..admin()
        };

        assert_eq!(
            post_resend(&data, name, admin()).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_resend(&data, name, operator.clone()).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            post_resend(&data, "dars-distribute-9", operator).await,
            StatusCode::NOT_FOUND
        );
        Ok(())
    }
}

#[cfg(test)]
mod dar_handler_tests {
    //! Pins every answer the DAR upload and distribution endpoints give
    //! before they start a run: the status code and the exact JSON body.

    use actix_web::http::StatusCode;
    use serde_json::json;

    use super::super::{
        preflight::{format_incompatible_peers, preflight_incompatible_peers},
        test_support::{
            Answer, TestNode, break_table, closed_port, insert_peers, peer, pid, post_as,
            post_as_admin, test_node,
        },
    };
    use super::*;
    use crate::db::MIGRATOR;

    type Result<T = ()> = anyhow::Result<T>;

    /// This node is `pid(1)`, and its peer `pid(2)` has no usable Noise key
    /// unless `reachable_keys`.
    async fn node_with_a_peer(pool: SqlitePool, reachable_keys: bool) -> Result<TestNode> {
        insert_peers(&pool, &[peer(&pid(2)?, closed_port()?, reachable_keys)]).await?;
        test_node(pool, &pid(1)?).await
    }

    fn dar_file() -> DarFile {
        DarFile {
            filename: "app.dar".to_string(),
            data: STANDARD.encode(b"dar bytes"),
        }
    }

    fn distribute(peer_ids: &[CantonId]) -> serde_json::Value {
        json!({
            "dar_files": [dar_file()],
            "peer_ids": peer_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        })
    }

    fn distribute_package(peer_ids: &[CantonId]) -> serde_json::Value {
        json!({
            "package_id": "0000000000000000000000000000000000000000000000000000000000000001",
            "peer_ids": peer_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        })
    }

    async fn post_distribute(node: &TestNode, request: serde_json::Value) -> Answer {
        post_as_admin(&node.data, start_dars, "/dars/distribute", request).await
    }

    async fn post_distribute_package(node: &TestNode, request: serde_json::Value) -> Answer {
        post_as_admin(
            &node.data,
            start_dars_for_package,
            "/dars/distribute-package",
            request,
        )
        .await
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn anonymous_callers_are_unauthorized(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        let peers = [pid(2)?];
        post_as(
            &node.data,
            upload_dars_local,
            "/dars/upload",
            distribute(&peers),
            None,
        )
        .await
        .assert_error(StatusCode::UNAUTHORIZED, "authentication required");
        post_as(
            &node.data,
            start_dars,
            "/dars/distribute",
            distribute(&peers),
            None,
        )
        .await
        .assert_error(StatusCode::UNAUTHORIZED, "authentication required");
        post_as(
            &node.data,
            start_dars_for_package,
            "/dars/distribute-package",
            distribute_package(&peers),
            None,
        )
        .await
        .assert_error(StatusCode::UNAUTHORIZED, "authentication required");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_empty_local_upload_succeeds(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        let answer = post_as_admin(
            &node.data,
            upload_dars_local,
            "/dars/upload",
            json!({ "dar_files": [] }),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.content_type.as_deref(), Some("application/json"));
        assert_eq!(answer.body, r#"{"success":true}"#);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_local_upload_answers_500(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        let error = workflow::contracts::upload_dars(&node.data.config, &[dar_file()])
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("a closed admin port must refuse the upload"))?;
        post_as_admin(
            &node.data,
            upload_dars_local,
            "/dars/upload",
            distribute(&[]),
        )
        .await
        .assert_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Failed to upload DARs: {error}"),
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_distribution_needs_a_peer(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        post_distribute(&node, distribute(&[])).await.assert_error(
            StatusCode::BAD_REQUEST,
            "peer_ids must contain at least one peer",
        );
        post_distribute_package(&node, distribute_package(&[]))
            .await
            .assert_error(
                StatusCode::BAD_REQUEST,
                "peer_ids must contain at least one peer",
            );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_dar_read_answers_500(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        let error = fetch_dar_for_package(
            &node.data.config,
            "0000000000000000000000000000000000000000000000000000000000000001",
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a closed admin port must refuse the read"))?;
        post_distribute_package(&node, distribute_package(&[pid(2)?]))
            .await
            .assert_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Failed to read the DAR: {error}"),
            );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dar_that_is_not_base64_is_a_bad_request(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool, false).await?;
        let error = STANDARD
            .decode("not base64!")
            .err()
            .ok_or_else(|| anyhow::anyhow!("the text must not decode"))?;
        let request = json!({
            "dar_files": [{ "filename": "broken.dar", "data": "not base64!" }],
            "peer_ids": [pid(2)?.to_string()],
        });
        post_distribute(&node, request).await.assert_error(
            StatusCode::BAD_REQUEST,
            &format!("DAR file broken.dar is not valid base64: {error}"),
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unverifiable_invitee_is_a_conflict(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool.clone(), true).await?;
        let incompatible = preflight_incompatible_peers(&node.data.config, &pool, &[pid(2)?]).await;
        assert_eq!(incompatible.len(), 1, "{incompatible:?}");
        post_distribute(&node, distribute(&[pid(2)?]))
            .await
            .assert_error(
                StatusCode::CONFLICT,
                &format_incompatible_peers(&incompatible),
            );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_broken_run_table_is_an_internal_error_and_leaves_no_run(pool: SqlitePool) -> Result {
        let node = node_with_a_peer(pool.clone(), false).await?;
        break_table(&pool, "workflow_runs").await?;
        post_distribute(&node, distribute(&[pid(2)?]))
            .await
            .assert_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to pick a run name",
            );
        assert!(node.data.workflows.snapshot().is_empty());
        Ok(())
    }
}
