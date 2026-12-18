//! Cancelling a workflow run.

use std::sync::Arc;

use actix_web::{HttpRequest, HttpResponse, Responder, post, web};

use super::{
    preflight::send_cancel_invites,
    runs::{mark_run_cancelled, pick_coordinator_run},
};
use crate::{
    db::schema::SchemaRead,
    server::{
        AppState,
        middleware::require_admin,
        types::{
            ErrorResponse, MessageResponse, WorkflowInstance, WorkflowKind, WorkflowProgress,
            WorkflowRole,
        },
    },
};

/// Shared cancel logic for the legacy per-kind endpoints. Picks the coordinator
/// run of `kind` via [`pick_coordinator_run`] (deterministic lowest
/// instance_name), so `/{kind}/status` and `/{kind}/cancel` always act on the
/// same instance. Callers that know which run they mean should use
/// `POST /workflows/{instance}/cancel`. With no in-memory run, falls back to the
/// persisted row (see [`cancel_persisted_run`]) so a stuck run stays cancellable.
pub(super) async fn cancel_workflow_state(
    data: &web::Data<AppState>,
    label: &str,
    kind: WorkflowKind,
) -> HttpResponse {
    if let Some(instance) = pick_coordinator_run(data, kind) {
        return cancel_instance(data, &instance, label).await;
    }
    cancel_persisted_run(data, label, kind).await
}

/// Cancel a run with a persisted `inprogress` row but no in-memory instance
/// (nothing to abort): notify the row's peers, flip it to Cancelled, 409 if none.
async fn cancel_persisted_run(
    data: &web::Data<AppState>,
    label: &str,
    kind: WorkflowKind,
) -> HttpResponse {
    let run = match data
        .db
        .get_active_workflow_run(kind, WorkflowRole::Coordinator)
        .await
    {
        Ok(Some(run)) => run,
        Ok(None) => {
            return HttpResponse::Conflict().json(ErrorResponse {
                error: format!("No {label} workflow in progress"),
            });
        }
        Err(e) => {
            tracing::error!("Failed to load persisted {label} run for cancel: {e:#}");
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to cancel {label} workflow (database error) — try again"),
            });
        }
    };

    if !run.expected_peers.is_empty()
        && let Err(e) = send_cancel_invites(
            &data.config,
            &data.db,
            &run.expected_peers,
            &run.instance_name,
        )
        .await
    {
        tracing::warn!("send_cancel_invites failed during {label} cancel: {e}");
    }

    // On write failure the row stays InProgress (recovery may resume it) — 500.
    match mark_run_cancelled(&data.db, kind, &run.instance_name).await {
        Ok(true) => {}
        // Another write ended the run after it was loaded, and no task is left
        // to stop, so this cancel did nothing.
        Ok(false) => {
            return HttpResponse::Conflict().json(ErrorResponse {
                error: format!("No {label} workflow in progress"),
            });
        }
        Err(e) => {
            tracing::error!(
                "Failed to persist cancel for stuck {label} run {}: {e:#}",
                run.instance_name
            );
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!(
                    "Failed to cancel {label} workflow (database error); the run is still \
                     active — try again"
                ),
            });
        }
    }

    tracing::info!(
        "{label} workflow {} cancelled off the persisted row",
        run.instance_name
    );
    HttpResponse::Ok().json(MessageResponse {
        message: format!("{label} workflow cancelled"),
    })
}

/// Cancel exactly one registered coordinator run: abort its task, notify its
/// invitees with an instance-stamped CancelInvite (sibling runs on the peers
/// survive), and mirror Cancelled onto the persisted row. A row that already
/// records an outcome keeps it, and the task is still stopped. A run that is
/// writing topology answers 409 and keeps running.
async fn cancel_instance(
    data: &web::Data<AppState>,
    instance: &Arc<WorkflowInstance>,
    label: &str,
) -> HttpResponse {
    let state = &instance.http;
    {
        let status = state.status.read().await;
        if *status != WorkflowProgress::InProgress {
            return HttpResponse::Conflict().json(ErrorResponse {
                error: format!("No {label} workflow in progress"),
            });
        }
    }

    // A run that is writing topology cannot be cancelled: stopping a submit
    // between its two transactions leaves the party half-migrated, and a
    // cancelled run never resumes. The guard stays until the task is aborted.
    // A write that starts later then reads the row as Cancelled and sends
    // nothing.
    let Ok(_topology_write) = instance.topology_write.try_lock() else {
        tracing::info!(
            "{label} cancel refused: run {} is writing topology",
            instance.instance_name
        );
        return HttpResponse::Conflict().json(ErrorResponse {
            error: format!(
                "The {label} workflow is writing topology, or another cancel is in progress, so \
                 it cannot be cancelled now. Try again in a moment."
            ),
        });
    };

    // An invitation send or reconciliation for this run finishes first, so
    // the CancelInvite below follows every invitation and none is sent after.
    let _invitation_send = instance.invitation_send.lock().await;

    // Take the abort handle FIRST. If it's None we're racing with a start path that
    // hasn't finished setting itself up yet; refuse the cancel rather than mark the
    // workflow Cancelled while the spawned task is still alive. Start paths always
    // populate abort_handle before they let any await reach this point.
    let Some(handle) = state.abort_handle.lock().await.take() else {
        tracing::warn!(
            "{label} cancel arrived before the workflow finished initializing — refusing"
        );
        return HttpResponse::Conflict().json(ErrorResponse {
            error: format!("{label} workflow is still initializing — try again in a moment"),
        });
    };

    // Persist Cancelled BEFORE aborting. Recovery resumes every InProgress
    // coordinator row on restart, so if we aborted first and this status write
    // then failed transiently, the row would stay InProgress and
    // respawn_coordinator would re-launch — re-sending invites, re-submitting
    // topology — for a run the operator explicitly cancelled. So on a write
    // failure we DON'T abort: restore the handle so the run stays cancellable and
    // live, and surface 500 so the operator retries against consistent state.
    // Once the row is durably Cancelled, a crash before the abort is safe —
    // recovery only resumes InProgress rows.
    match mark_run_cancelled(&data.db, instance.kind, &instance.instance_name).await {
        Ok(true) => {}
        // The row already records an outcome, which it keeps, but the task can
        // still be alive: a declined run idles in WaitingForPeers. Operators reap
        // that task with this cancel, so it stops the task and answers like a
        // normal cancel. Its peers either got the decline's CancelInvite or
        // finished, so none is sent.
        Ok(false) => {
            handle.abort();
            tracing::info!(
                "{label} workflow {} had already ended; stopped its task",
                instance.instance_name
            );
            return HttpResponse::Ok().json(MessageResponse {
                message: format!("{label} workflow had already ended; its task is stopped"),
            });
        }
        Err(e) => {
            tracing::error!(
                "Failed to persist cancel for {}: {e:#}; leaving the run InProgress and \
                 active rather than aborting a run we can't durably mark cancelled",
                instance.instance_name
            );
            *state.abort_handle.lock().await = Some(handle);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!(
                    "Failed to cancel {label} workflow (database error); the run is still \
                     active — try again"
                ),
            });
        }
    }

    // Durably Cancelled — now stop the task and notify invitees.
    // NOTE: an abort landing in the narrow window between the workflow task's
    // Ok(result) and its mark_completed write can leave the row Cancelled for a
    // run that de-facto finished — rare and benign (the work itself is already
    // committed on-ledger; only the feed status differs).
    handle.abort();
    // The row says Cancelled, so a write that starts later refuses itself. A
    // slow peer must not keep a second cancel waiting on this guard.
    drop(_topology_write);

    let invitees = state.invited_peers.read().await.clone();
    if !invitees.is_empty()
        && let Err(e) =
            send_cancel_invites(&data.config, &data.db, &invitees, &instance.instance_name).await
    {
        tracing::warn!("send_cancel_invites failed during {label} cancel: {e}");
    }

    {
        let mut status = state.status.write().await;
        *status = WorkflowProgress::Cancelled;
    }
    {
        let mut error = state.error.write().await;
        *error = None;
    }

    tracing::info!("{label} workflow {} cancelled", instance.instance_name);
    HttpResponse::Ok().json(MessageResponse {
        message: format!("{label} workflow cancelled"),
    })
}

#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "Workflow cancelled", body = MessageResponse),
        (status = 409, description = "No workflow in progress, or the run is writing topology and cannot stop", body = ErrorResponse)
    )
)]
#[post("/onboarding/cancel")]
pub async fn cancel_onboarding(http_req: HttpRequest, data: web::Data<AppState>) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    cancel_workflow_state(&data, "Onboarding", WorkflowKind::Onboarding).await
}

#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "Workflow cancelled", body = MessageResponse),
        (status = 409, description = "No workflow in progress, or the run is writing topology and cannot stop", body = ErrorResponse)
    )
)]
#[post("/kick/cancel")]
pub async fn cancel_kick(http_req: HttpRequest, data: web::Data<AppState>) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    cancel_workflow_state(&data, "Kick", WorkflowKind::Kick).await
}

#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "Workflow cancelled", body = MessageResponse),
        (status = 409, description = "No workflow in progress", body = ErrorResponse)
    )
)]
#[post("/contracts/cancel")]
pub async fn cancel_contracts(http_req: HttpRequest, data: web::Data<AppState>) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    cancel_workflow_state(&data, "Contracts", WorkflowKind::Contracts).await
}

#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "Workflow cancelled", body = MessageResponse),
        (status = 409, description = "No workflow in progress", body = ErrorResponse)
    )
)]
#[post("/dars/cancel")]
pub async fn cancel_dars(http_req: HttpRequest, data: web::Data<AppState>) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    cancel_workflow_state(&data, "DARs", WorkflowKind::Dars).await
}

/// Cancel one specific in-flight coordinator run by its `instance_name`. With
/// concurrent runs of the same kind, this is the only unambiguous cancel — the
/// legacy per-kind `/{kind}/cancel` endpoints pick a run deterministically but
/// cannot target a chosen card.
#[utoipa::path(
    tag = "Workflows",
    responses(
        (status = 200, description = "Workflow cancelled", body = MessageResponse),
        (status = 409, description = "No in-flight run with this instance_name, or the run is writing topology and cannot stop", body = ErrorResponse)
    )
)]
#[post("/workflows/{instance_name}/cancel")]
pub async fn cancel_workflow_instance(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    path: web::Path<String>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let instance_name = path.into_inner();
    let Some(instance) = data.workflows.get(&instance_name) else {
        return HttpResponse::Conflict().json(ErrorResponse {
            error: format!("No in-flight workflow run named {instance_name}"),
        });
    };
    if instance.role != WorkflowRole::Coordinator {
        return HttpResponse::Conflict().json(ErrorResponse {
            error: format!("Run {instance_name} is not coordinated by this node"),
        });
    }
    let label = instance.kind.as_str();
    cancel_instance(&data, &instance, label).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use actix_web::{App, HttpMessage, http::StatusCode, test as actix_test};
    use sqlx::SqlitePool;

    use super::{
        super::{
            add_party::cancel_add_party,
            change_threshold::cancel_change_threshold,
            rotate_key::cancel_rotate_key,
            test_support::{
                admin, in_progress_run, insert_run, pid, post_cancel, register_live_run, state_on,
                state_with_node, status_of,
            },
        },
        *,
    };
    use crate::{
        canton_id::CantonId,
        db::MIGRATOR,
        error::Result,
        server::{respawn_coordinator, types::WorkflowRun},
        workflow::{self},
    };

    /// A rotate-key row for a coordinator that waits at the legacy key
    /// retirement, the first step that writes topology, and a fake Canton node
    /// whose party still has its legacy mapping.
    async fn seed_rotate_key_at_retirement(
        pool: &SqlitePool,
        status: &str,
        instance: &str,
    ) -> Result<(
        crate::signing::fake_admin_api::FakeAdminApi,
        crate::signing::fake_admin_api::TestNode,
    )> {
        use crate::{
            canton_id::{NAMESPACE_LENGTH, Namespace},
            noise::NoiseKeypair,
            signing::{
                custody::SoftwareKeys,
                fake_admin_api::{FakeAdminApi, VaultKey},
            },
            workflow::{rotate_key::RotateKeyStep, state::WorkflowStep},
        };

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = CantonId::new("party".to_string(), Namespace::new([7; NAMESPACE_LENGTH]));
        fake.publish_party_awaiting_key_retirement(&party);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        tokio::fs::create_dir_all(node.config.data_dir()).await?;
        NoiseKeypair::generate()
            .save_to_file(node.config.key_file_path())
            .await?;
        let rotate_config = workflow::RotateKeyConfig {
            decentralized_party_id: party,
            rotated_key: crate::utils::compute_fingerprint(
                &VaultKey::software("daml", 3).public_key,
            ),
            threshold: 2,
            confirmation_threshold: 2,
            instance_name: instance.to_string(),
        };
        let step = RotateKeyStep::RetireLegacyKeys;
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES (?, ?, 'Coordinator', ?, ?, ?, ?, ?, '[]', '[]', 0, 0)",
        )
        .bind(instance)
        .bind(WorkflowKind::RotateKey.as_str())
        .bind(status)
        .bind(step.step_name())
        .bind(step.step_index())
        .bind(RotateKeyStep::step_total())
        .bind(serde_json::to_string(&rotate_config)?)
        .execute(pool)
        .await?;
        Ok((fake, node))
    }

    /// What the boot does with the runs an earlier process left behind.
    async fn restart(data: &web::Data<AppState>) {
        crate::server::recover_in_progress_workflows(
            data.db.clone(),
            data.config.clone(),
            data.workflows.clone(),
            data.peer_job_sender.clone(),
            data.auth.clone(),
            data.last_seen.clone(),
        )
        .await;
    }

    /// A cancel that arrives while the run writes topology would stop a submit
    /// between its two transactions. It answers 409, and the run, its row and
    /// its task stay as they were. The same cancel works once the write ends.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_during_a_topology_write_answers_409_and_changes_nothing(
        pool: SqlitePool,
    ) -> Result {
        use tokio::sync::oneshot;

        let kind = WorkflowKind::RotateKey;
        let row = WorkflowRun {
            kind,
            ..in_progress_run("rotate-write-1", &pid(30)?)
        };
        insert_run(&pool, &row).await?;
        let data = state_on(pool.clone()).await?;
        let (run, task) = register_live_run(&data, "rotate-write-1", kind).await?;
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let write = {
            let (pool, run) = (pool.clone(), run.clone());
            tokio::spawn(async move {
                workflow::write_topology(&pool, &run, async {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(())
                })
                .await
            })
        };
        started_rx.await?;

        assert_eq!(
            post_cancel(&data, "rotate-write-1").await,
            StatusCode::CONFLICT
        );

        assert_eq!(
            status_of(&pool, "rotate-write-1").await?,
            Some(WorkflowProgress::InProgress)
        );
        assert_eq!(*run.http.status.read().await, WorkflowProgress::InProgress);
        assert!(!task.is_finished(), "the refused cancel stopped the task");
        assert!(
            run.http.abort_handle.lock().await.is_some(),
            "the refused cancel took the abort handle"
        );

        release_tx
            .send(())
            .map_err(|()| anyhow::anyhow!("the write ended early"))?;
        write.await??;
        assert_eq!(post_cancel(&data, "rotate-write-1").await, StatusCode::OK);
        assert_eq!(
            status_of(&pool, "rotate-write-1").await?,
            Some(WorkflowProgress::Cancelled)
        );
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        Ok(())
    }

    /// The per-kind cancel endpoints reach the same run, so they must refuse
    /// too while the run writes topology. Each answers 409 and leaves the row
    /// and the task alone, then cancels once the write ends.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn each_kind_cancel_during_a_topology_write_answers_409(pool: SqlitePool) -> Result {
        let data = state_on(pool.clone()).await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(data.clone())
                .service(cancel_kick)
                .service(cancel_add_party)
                .service(cancel_change_threshold)
                .service(cancel_rotate_key),
        )
        .await;
        for (tag, kind, uri) in [
            (40, WorkflowKind::Kick, "/kick/cancel"),
            (41, WorkflowKind::AddParty, "/add-party/cancel"),
            (
                42,
                WorkflowKind::ChangeThreshold,
                "/change-threshold/cancel",
            ),
            (43, WorkflowKind::RotateKey, "/rotate-key/cancel"),
        ] {
            let name = format!("{}-write", kind.as_str());
            let row = WorkflowRun {
                kind,
                ..in_progress_run(&name, &pid(tag)?)
            };
            insert_run(&pool, &row).await?;
            let (run, task) = register_live_run(&data, &name, kind).await?;
            let post = || {
                let request = actix_test::TestRequest::post().uri(uri).to_request();
                request.extensions_mut().insert(admin());
                actix_test::call_service(&app, request)
            };

            let writing = run.topology_write.lock().await;
            assert_eq!(post().await.status(), StatusCode::CONFLICT, "{uri}");
            assert_eq!(
                status_of(&pool, &name).await?,
                Some(WorkflowProgress::InProgress),
                "{uri} changed the row"
            );
            assert_eq!(
                *run.http.status.read().await,
                WorkflowProgress::InProgress,
                "{uri} changed the in-memory status"
            );
            assert!(!task.is_finished(), "{uri} stopped the task");
            assert!(
                run.http.abort_handle.lock().await.is_some(),
                "{uri} took the abort handle"
            );
            drop(writing);

            assert_eq!(post().await.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                status_of(&pool, &name).await?,
                Some(WorkflowProgress::Cancelled),
                "{uri}"
            );
            assert!(task.await.is_err_and(|e| e.is_cancelled()), "{uri}");
            data.workflows.remove(&name);
        }
        Ok(())
    }

    /// A write that starts after a cancel finds the row cancelled and sends
    /// nothing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_topology_write_that_starts_after_a_cancel_sends_nothing(pool: SqlitePool) -> Result {
        use std::sync::atomic::{AtomicBool, Ordering};

        let kind = WorkflowKind::RotateKey;
        let row = WorkflowRun {
            kind,
            ..in_progress_run("rotate-write-2", &pid(32)?)
        };
        insert_run(&pool, &row).await?;
        let data = state_on(pool.clone()).await?;
        let (run, _task) = register_live_run(&data, "rotate-write-2", kind).await?;
        assert_eq!(post_cancel(&data, "rotate-write-2").await, StatusCode::OK);

        let started = AtomicBool::new(false);
        let error = workflow::write_topology(&pool, &run, async {
            started.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await
        .expect_err("a write went ahead after its run was cancelled");

        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(!started.load(Ordering::SeqCst), "the write started");
        Ok(())
    }

    /// A cancel and a write that start together must not both win. The cancel
    /// wins and the write sends nothing, or the write finishes and the cancel
    /// answers 409 and changes nothing. The yields move the start of the
    /// cancel across the write's steps.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_and_a_topology_write_that_start_together_never_both_win(
        pool: SqlitePool,
    ) -> Result {
        use std::sync::atomic::{AtomicBool, Ordering};

        let kind = WorkflowKind::RotateKey;
        let data = state_on(pool.clone()).await?;
        for round in 0..60usize {
            let name = format!("rotate-race-{round}");
            let row = WorkflowRun {
                kind,
                ..in_progress_run(&name, &pid(33)?)
            };
            insert_run(&pool, &row).await?;
            let (run, _task) = register_live_run(&data, &name, kind).await?;
            let started = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));
            let write = {
                let (pool, run) = (pool.clone(), run.clone());
                let (started, finished) = (started.clone(), finished.clone());
                tokio::spawn(async move {
                    workflow::write_topology(&pool, &run, async move {
                        started.store(true, Ordering::SeqCst);
                        for _ in 0..4 {
                            tokio::task::yield_now().await;
                        }
                        finished.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
                })
            };
            for _ in 0..round % 6 {
                tokio::task::yield_now().await;
            }

            let cancel = post_cancel(&data, &name).await;
            // Read at once: a cancel that wins must not return in the middle of
            // a write.
            let started_at_cancel = started.load(Ordering::SeqCst);
            let finished_at_cancel = finished.load(Ordering::SeqCst);
            let write = write.await?;

            match cancel {
                // The cancel won the lock, or the write had already ended.
                StatusCode::OK => {
                    assert!(
                        !started_at_cancel || finished_at_cancel,
                        "round {round}: the cancel won in the middle of a write"
                    );
                    if started_at_cancel {
                        assert!(write.is_ok(), "round {round}: a finished write failed");
                    } else {
                        assert!(write.is_err(), "round {round}: a cancelled run wrote");
                    }
                    assert_eq!(
                        status_of(&pool, &name).await?,
                        Some(WorkflowProgress::Cancelled)
                    );
                }
                StatusCode::CONFLICT => {
                    assert!(
                        write.is_ok(),
                        "round {round}: the write lost to a refused cancel"
                    );
                    assert!(
                        finished.load(Ordering::SeqCst),
                        "round {round}: the write stopped early"
                    );
                    assert_eq!(
                        status_of(&pool, &name).await?,
                        Some(WorkflowProgress::InProgress),
                        "round {round}: a refused cancel changed the row"
                    );
                    assert_eq!(post_cancel(&data, &name).await, StatusCode::OK);
                }
                other => anyhow::bail!("round {round}: the cancel answered {other}"),
            }
        }
        Ok(())
    }

    /// Restart, issue #660: a row that an operator cancelled stays cancelled.
    /// Recovery reads only `InProgress` rows, and the resume path reads the
    /// row again, so a cancel that lands between the two stops the resume.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_run_cancelled_before_a_restart_is_not_resumed(pool: SqlitePool) -> Result {
        let (fake, node) =
            seed_rotate_key_at_retirement(&pool, "cancelled", "rotate-restart-1").await?;
        let data = state_with_node(pool.clone(), node.config.clone()).await?;

        restart(&data).await;

        assert!(data.workflows.get("rotate-restart-1").is_none());
        assert!(fake.authorized().is_empty());

        // A cancel that lands after recovery loaded the row, before it resumes.
        sqlx::query("UPDATE workflow_runs SET status = 'inprogress'")
            .execute(&pool)
            .await?;
        let loaded = pool
            .get_workflow_run("rotate-restart-1")
            .await?
            .ok_or_else(|| anyhow::anyhow!("the seeded run is missing"))?;
        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&pool)
            .await?;
        respawn_coordinator(
            pool.clone(),
            node.config.clone(),
            &loaded,
            data.workflows.clone(),
            data.auth.clone(),
            data.last_seen.clone(),
        )
        .await;

        assert!(data.workflows.get("rotate-restart-1").is_none());
        assert!(fake.authorized().is_empty());
        Ok(())
    }

    /// Restart: a run that was in progress resumes at its step and signs. The
    /// write lock does not survive the restart, and it is free again once the
    /// signing ends, so the operator can cancel the resumed run while it waits
    /// for the other members.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_run_in_progress_at_a_restart_resumes_and_can_then_be_cancelled(
        pool: SqlitePool,
    ) -> Result {
        let (fake, node) =
            seed_rotate_key_at_retirement(&pool, "inprogress", "rotate-restart-3").await?;
        let data = state_with_node(pool.clone(), node.config.clone()).await?;

        restart(&data).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        tokio::time::timeout_at(deadline, fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the resumed run never signed the removal"))?;
        // The signing holds the lock until it returns. Wait for the release,
        // so the cancel below does not race the end of the signing.
        let run = data
            .workflows
            .get("rotate-restart-3")
            .ok_or_else(|| anyhow::anyhow!("the resumed run is not registered"))?;
        drop(
            tokio::time::timeout_at(deadline, run.topology_write.lock())
                .await
                .map_err(|_| anyhow::anyhow!("the signing kept the write lock"))?,
        );
        let status = post_cancel(&data, "rotate-restart-3").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_of(&pool, "rotate-restart-3").await?,
            Some(WorkflowProgress::Cancelled)
        );
        while data.workflows.get("rotate-restart-3").is_some() {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "the cancelled run kept its task"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fake.authorized().len(), 1);
        Ok(())
    }

    /// A real coordinator that resumes at the legacy key retirement holds the
    /// write lock while the node handles its signing. A cancel then answers
    /// 409 and changes nothing. Once the signing ends, the same cancel
    /// succeeds, and the driver and the coordinator loop both stop.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_while_a_real_coordinator_signs_answers_409_and_later_stops_the_loop(
        pool: SqlitePool,
    ) -> Result {
        const NAME: &str = "rotate-hold-1";
        let fail_after = Duration::from_secs(10);
        let (fake, node) = seed_rotate_key_at_retirement(&pool, "inprogress", NAME).await?;
        fake.hold_authorizations();
        let data = state_with_node(pool.clone(), node.config.clone()).await?;
        restart(&data).await;
        let run = data
            .workflows
            .get(NAME)
            .ok_or_else(|| anyhow::anyhow!("the in-progress run did not resume"))?;

        tokio::time::timeout(fail_after, fake.wait_for_authorize_arrivals(1))
            .await
            .map_err(|_| anyhow::anyhow!("the resumed run never asked to sign"))?;
        assert_eq!(post_cancel(&data, NAME).await, StatusCode::CONFLICT);

        assert_eq!(
            status_of(&pool, NAME).await?,
            Some(WorkflowProgress::InProgress)
        );
        assert_eq!(*run.http.status.read().await, WorkflowProgress::InProgress);
        let handle = run
            .http
            .abort_handle
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the refused cancel took the abort handle"))?;
        assert!(!handle.is_finished(), "the refused cancel stopped the run");
        assert!(data.workflows.get(NAME).is_some());

        fake.release_authorizations();
        tokio::time::timeout(fail_after, fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the held signing never ended"))?;
        drop(
            tokio::time::timeout(fail_after, run.topology_write.lock())
                .await
                .map_err(|_| anyhow::anyhow!("the signing kept the write lock"))?,
        );
        assert_eq!(post_cancel(&data, NAME).await, StatusCode::OK);
        assert_eq!(
            status_of(&pool, NAME).await?,
            Some(WorkflowProgress::Cancelled)
        );

        // The driver, the registry and the coordinator loop each hold the run.
        // Only this test's handle may remain once the run has stopped.
        tokio::time::timeout(fail_after, async {
            while Arc::strong_count(&run) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("a task of the cancelled run kept running"))?;
        assert_eq!(fake.authorized().len(), 1, "the run signed more than once");
        Ok(())
    }

    /// A cancel that wins the write lock keeps it until the row says
    /// Cancelled. If it let go earlier, a write could take the lock in between
    /// and still read the run as in progress.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_winning_cancel_keeps_the_write_lock_until_the_row_says_cancelled(
        pool: SqlitePool,
    ) -> Result {
        const NAME: &str = "rotate-window-1";
        let kind = WorkflowKind::RotateKey;
        let row = WorkflowRun {
            kind,
            ..in_progress_run(NAME, &pid(34)?)
        };
        insert_run(&pool, &row).await?;
        let data = state_on(pool.clone()).await?;
        let (run, task) = register_live_run(&data, NAME, kind).await?;
        // The cancel takes the write lock, then waits here for the abort handle.
        let handle_guard = run.http.abort_handle.lock().await;
        let mut writer = pool.acquire().await?;

        let observe = async {
            while run.topology_write.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
            // The open transaction holds back the cancel's write of the row.
            sqlx::query("BEGIN IMMEDIATE").execute(&mut *writer).await?;
            drop(handle_guard);
            while run.http.abort_handle.lock().await.is_some() {
                tokio::task::yield_now().await;
            }
            // The cancel took the handle and now waits to mark the row.
            let held = run.topology_write.try_lock().is_err();
            let row = status_of(&pool, NAME).await?;
            sqlx::query("ROLLBACK").execute(&mut *writer).await?;
            Ok::<_, anyhow::Error>((held, row))
        };
        // The timeout only bounds a failing run: a cancel that never takes the
        // write lock leaves `observe` waiting for it.
        let (status, observed) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(post_cancel(&data, NAME), observe)
        })
        .await
        .map_err(|_| anyhow::anyhow!("the cancel never took the topology write lock"))?;
        let (held, row_in_window) = observed?;

        assert_eq!(row_in_window, Some(WorkflowProgress::InProgress));
        assert!(
            held,
            "the cancel let go of the write lock before the row said Cancelled"
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_of(&pool, NAME).await?,
            Some(WorkflowProgress::Cancelled)
        );
        assert!(run.topology_write.try_lock().is_ok());
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        Ok(())
    }

    /// A restart resumes a coordinator run only when its row is in progress.
    /// The in-progress row is the control: it shows that the restart resumes
    /// runs at all.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_restart_resumes_only_the_runs_in_progress(pool: SqlitePool) -> Result {
        const STATUSES: [&str; 5] = ["cancelled", "failed", "completed", "idle", "inprogress"];
        // Each seed starts its own fake node. The restart runs on the last one.
        let mut seeded = Vec::new();
        for status in STATUSES {
            seeded.push(
                seed_rotate_key_at_retirement(&pool, status, &format!("rotate-{status}")).await?,
            );
        }
        let config = seeded
            .last()
            .map(|(_, node)| node.config.clone())
            .ok_or_else(|| anyhow::anyhow!("no node was seeded"))?;
        let data = state_with_node(pool.clone(), config).await?;

        restart(&data).await;

        for status in STATUSES {
            let name = format!("rotate-{status}");
            let resumed = data.workflows.get(&name).is_some();
            assert_eq!(
                resumed,
                status == "inprogress",
                "a {status} run resumed: {resumed}"
            );
            if status != "inprogress" {
                assert_eq!(
                    status_of(&pool, &name).await?.map(|s| s.to_string()),
                    Some(status.to_string()),
                    "the restart changed the {status} row"
                );
            }
        }
        if let Some(run) = data.workflows.get("rotate-inprogress")
            && let Some(handle) = run.http.abort_handle.lock().await.take()
        {
            handle.abort();
        }
        Ok(())
    }

    /// The OpenAPI document must tell a client that each cancel endpoint can
    /// answer 409 while the run writes topology.
    #[test]
    fn the_openapi_document_lists_the_409_for_a_run_that_writes_topology() -> Result {
        use utoipa_actix_web::AppExt;

        let (_, api) = App::new()
            .into_utoipa_app()
            .service(cancel_onboarding)
            .service(cancel_kick)
            .service(cancel_add_party)
            .service(cancel_change_threshold)
            .service(cancel_rotate_key)
            .service(cancel_workflow_instance)
            .split_for_parts();
        let document: serde_json::Value = serde_json::from_str(&api.to_json()?)?;

        for path in [
            "/onboarding/cancel",
            "/kick/cancel",
            "/add-party/cancel",
            "/change-threshold/cancel",
            "/rotate-key/cancel",
            "/workflows/{instance_name}/cancel",
        ] {
            let description = document["paths"][path]["post"]["responses"]["409"]["description"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("{path} documents no 409"))?;
            assert!(
                description.contains("writing topology"),
                "{path}: {description}"
            );
        }
        Ok(())
    }

    /// An operator cancel waits for an invitation send of the run, so the
    /// CancelInvite follows every invitation.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_waits_for_an_invitation_send(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::Dars;
        let name = "dars-distribute-7";
        insert_run(
            &pool,
            &WorkflowRun {
                kind,
                ..in_progress_run(name, &pid(42)?)
            },
        )
        .await?;
        let data = state_on(pool.clone()).await?;
        let (run, task) = register_live_run(&data, name, kind).await?;

        let sending = run.invitation_send.lock().await;
        let cancel = post_cancel(&data, name);
        tokio::pin!(cancel);
        let early = tokio::time::timeout(Duration::from_millis(200), &mut cancel).await;
        assert!(early.is_err(), "the cancel did not wait for the send");
        assert_eq!(
            status_of(&pool, name).await?,
            Some(WorkflowProgress::InProgress)
        );

        drop(sending);
        assert_eq!(cancel.await, StatusCode::OK);
        assert_eq!(
            status_of(&pool, name).await?,
            Some(WorkflowProgress::Cancelled)
        );
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        Ok(())
    }
}
