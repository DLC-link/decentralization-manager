//! Workflow run rows: persistence, status lookups and run metrics.

use std::{
    sync::{Arc, LazyLock},
    time::{SystemTime, UNIX_EPOCH},
};

use actix_web::{HttpResponse, web};
use prometheus::IntCounterVec;
use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    db::schema::{Commitable, SchemaRead, SchemaWrite},
    error::Result,
    server::{
        AppState,
        types::{
            ErrorResponse, WorkflowInstance, WorkflowKind, WorkflowProgress, WorkflowRole,
            WorkflowRun, WorkflowStatusResponse,
        },
    },
    workflow::state::WorkflowStep,
};

// ============================================================================
// Workflow State Types
// ============================================================================

// Per-kind workflow state is now tracked per-instance in
// `AppState.workflows` (`WorkflowRegistry`) rather than via singleton
// `HttpWorkflowState<S>` aliases.

// ============================================================================
// Workflow run persistence helpers
// ============================================================================

pub(super) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// How many later seconds `fresh_instance_name` tries before it gives up.
const INSTANCE_NAME_ATTEMPTS: i64 = 60;

/// The run name `{base}-{seconds}` for a new run, with the current time or
/// the first later second that no stored run uses.
///
/// A peer ignores a DAR invitation for a run name that it already holds, so a
/// reused DAR run name hides the new run from every peer. Two runs that start
/// in the same second would otherwise get the same name.
pub(super) async fn fresh_instance_name(db: &SqlitePool, base: &str) -> Result<String> {
    let now = now_secs();
    for offset in 0..INSTANCE_NAME_ATTEMPTS {
        let name = format!("{base}-{}", now + offset);
        if SchemaRead::get_workflow_run(db, &name).await?.is_none() {
            return Ok(name);
        }
    }
    Err(anyhow::anyhow!("no free run name for {base}"))
}

/// The name of a new rotate-key run of the party with `prefix`.
pub(super) async fn rotate_key_instance_name(db: &SqlitePool, prefix: &str) -> Result<String> {
    fresh_instance_name(db, &format!("{prefix}-rotate-key")).await
}

/// The 500 response for a run name that `fresh_instance_name` cannot pick.
pub(super) fn instance_name_error(e: &impl std::fmt::Display) -> HttpResponse {
    tracing::error!("Failed to pick a run name: {e}");
    HttpResponse::InternalServerError().json(ErrorResponse {
        error: "Failed to pick a run name".to_string(),
    })
}

/// Insert the coordinator-side `workflow_runs` row for a freshly-started run.
/// Duplicate-instance protection lives in the registry insert that precedes
/// this call (migration 000013 dropped the one-InProgress-per-(kind, role)
/// unique index — concurrent same-kind runs are allowed); a failure here is a
/// genuine persistence error and bubbles back as 409.
///
/// The run's shared `artifacts` are written in the same transaction, so a run
/// never exists without them.
#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_coordinator_run<S, C>(
    db: &SqlitePool,
    instance_name: &str,
    kind: WorkflowKind,
    initial_step: S,
    config: &C,
    invitees: &[CantonId],
    dec_party_id: Option<CantonId>,
    artifacts: &[(&str, &[u8])],
) -> Result
where
    S: WorkflowStep,
    C: serde::Serialize,
{
    let now = now_secs();
    let run = WorkflowRun {
        instance_name: instance_name.to_string(),
        kind,
        role: WorkflowRole::Coordinator,
        status: WorkflowProgress::InProgress,
        current_step: initial_step.step_name().to_string(),
        step_index: initial_step.step_index(),
        step_total: S::step_total(),
        config_json: serde_json::to_string(config)
            .map_err(|e| anyhow::anyhow!("encode workflow config: {e}"))?,
        coordinator_pubkey: None,
        coordinator_instance: None,
        coordinator_name: None,
        expected_peers: invitees.to_vec(),
        completed_peers: Vec::new(),
        connected_peers: Vec::new(),
        acs_progress: None,
        invitation_recipients: Vec::new(),
        dec_party_id,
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
        created_at: now,
        updated_at: now,
    };

    let mut tx = db.begin_transaction().await?;
    tx.upsert_workflow_run(&run).await?;
    for (artifact_kind, payload) in artifacts {
        tx.write_workflow_artifact(instance_name, artifact_kind, None, payload)
            .await?;
    }
    Commitable::commit(tx).await
}

/// Register a freshly-built coordinator run in the shared registry and persist
/// its `workflow_runs` row — the register-or-409 / persist-or-unregister
/// contract every `start_*` handler needs, kept in one place so a change to it
/// can't drift between the four handlers.
///
/// The registry insert is the dedup gate: a duplicate `instance_name` is
/// rejected here BEFORE we persist, so a racing same-instance request can't
/// upsert (and clobber) the in-flight run's row. If the persist then fails the
/// registry entry is removed, so a run that never started can't leak and block
/// future starts. On either failure returns the 409 `HttpResponse` the handler
/// should return; on success the run is both registered and persisted.
#[allow(clippy::result_large_err)]
pub(super) async fn register_and_persist<S, C>(
    data: &web::Data<AppState>,
    instance: &Arc<WorkflowInstance>,
    initial_step: S,
    config: &C,
    invitees: &[CantonId],
    dec_party_id: Option<CantonId>,
) -> std::result::Result<(), HttpResponse>
where
    S: WorkflowStep,
    C: serde::Serialize,
{
    register_and_persist_with_artifacts(
        data,
        instance,
        initial_step,
        config,
        invitees,
        dec_party_id,
        &[],
    )
    .await
}

/// [`register_and_persist`], persisting the run's shared `artifacts` with its row.
#[allow(clippy::result_large_err)]
pub(super) async fn register_and_persist_with_artifacts<S, C>(
    data: &web::Data<AppState>,
    instance: &Arc<WorkflowInstance>,
    initial_step: S,
    config: &C,
    invitees: &[CantonId],
    dec_party_id: Option<CantonId>,
    artifacts: &[(&str, &[u8])],
) -> std::result::Result<(), HttpResponse>
where
    S: WorkflowStep,
    C: serde::Serialize,
{
    let kind = instance.kind;
    let instance_name = &instance.instance_name;
    let label = match kind {
        WorkflowKind::Onboarding => "onboarding",
        WorkflowKind::Kick => "kick",
        WorkflowKind::Contracts => "contracts",
        WorkflowKind::Dars => "DARs",
        WorkflowKind::AddParty => "add-party",
        WorkflowKind::ChangeThreshold => "change-threshold",
        WorkflowKind::RotateKey => "rotate-key",
    };

    if !data.workflows.insert(instance.clone()) {
        return Err(HttpResponse::Conflict().json(ErrorResponse {
            error: format!("A workflow with instance {instance_name} is already running"),
        }));
    }

    if let Err(e) = insert_coordinator_run(
        &data.db,
        instance_name,
        kind,
        initial_step,
        config,
        invitees,
        dec_party_id,
        artifacts,
    )
    .await
    {
        data.workflows.remove(instance_name);
        tracing::warn!("Failed to persist {label} workflow run: {e:#}");
        return Err(HttpResponse::Conflict().json(ErrorResponse {
            error: format!("Failed to start {label} workflow: {e}"),
        }));
    }

    count_run_started(kind);
    Ok(())
}

/// Flip the persisted run's status to Completed. Errors are logged and
/// swallowed — the spawned task can't usefully react to a DB error here.
pub(crate) async fn mark_run_completed(db: &SqlitePool, kind: WorkflowKind, instance_name: &str) {
    match finish_run(db, instance_name, WorkflowProgress::Completed, None).await {
        Ok(true) => count_run_finished(kind, RunOutcome::Completed),
        Ok(false) => {}
        Err(e) => tracing::warn!("Failed to mark run {instance_name} completed: {e:#}"),
    }
}

/// Flip the persisted run's status to Failed with a message.
pub(crate) async fn mark_run_failed(
    db: &SqlitePool,
    kind: WorkflowKind,
    instance_name: &str,
    error: &str,
) {
    match finish_run(db, instance_name, WorkflowProgress::Failed, Some(error)).await {
        Ok(true) => count_run_finished(kind, RunOutcome::Failed),
        Ok(false) => {}
        Err(e) => tracing::warn!("Failed to mark run {instance_name} failed: {e:#}"),
    }
}

/// Flip the persisted run's status to Cancelled. `Ok(false)` means the run
/// had already ended, so nothing was cancelled.
pub(super) async fn mark_run_cancelled(
    db: &SqlitePool,
    kind: WorkflowKind,
    instance_name: &str,
) -> Result<bool> {
    let cancelled = finish_run(db, instance_name, WorkflowProgress::Cancelled, None).await?;
    if cancelled {
        count_run_finished(kind, RunOutcome::Cancelled);
    }
    Ok(cancelled)
}

/// Record a terminal status on a run that has not ended yet. The first terminal
/// write wins, so a run counts under one outcome only. A failed write counts
/// nothing and leaves the row in progress, which recovery resumes on restart.
pub(super) async fn finish_run(
    db: &SqlitePool,
    instance_name: &str,
    status: WorkflowProgress,
    error: Option<&str>,
) -> Result<bool> {
    let mut tx = db.begin_transaction().await?;
    let finished = tx
        .finish_workflow_run(instance_name, status, error, now_secs())
        .await?;
    Commitable::commit(tx).await?;
    if !finished {
        tracing::warn!(
            instance_name,
            %status,
            "run already has a terminal status; this status was not recorded"
        );
    }
    Ok(finished)
}

// ============================================================================
// Workflow run metrics
// ============================================================================

// Coordinator runs only. A peer row can read Cancelled and then Failed for the
// same run, so peer runs have no single point that sees one outcome per run.
// A peer's decline records Failed through `mark_run_failed`, so the run's later
// end records and counts nothing.

static RUNS_STARTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        "decman_workflow_runs_started_total",
        "Workflow runs this node started as coordinator. A retry counts as a new start. A run resumed after a restart does not.",
        &["kind"]
    )
    .expect("metric name is a unique literal")
});

static RUNS_FINISHED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        "decman_workflow_runs_finished_total",
        "Workflow runs this node coordinated that ended, by outcome: completed, failed or cancelled.",
        &["kind", "outcome"]
    )
    .expect("metric name is a unique literal")
});

/// Every kind, for exporting each series at zero. Extend it with
/// [`run_kind_label`], whose match fails to compile for a new kind.
const RUN_KINDS: [WorkflowKind; 7] = [
    WorkflowKind::Onboarding,
    WorkflowKind::Kick,
    WorkflowKind::Contracts,
    WorkflowKind::Dars,
    WorkflowKind::AddParty,
    WorkflowKind::ChangeThreshold,
    WorkflowKind::RotateKey,
];

/// The `kind` label, fixed per variant so the series stay bounded.
fn run_kind_label(kind: WorkflowKind) -> &'static str {
    match kind {
        WorkflowKind::Onboarding => "onboarding",
        WorkflowKind::Kick => "kick",
        WorkflowKind::Contracts => "contracts",
        WorkflowKind::Dars => "dars",
        WorkflowKind::AddParty => "add_party",
        WorkflowKind::ChangeThreshold => "change_threshold",
        WorkflowKind::RotateKey => "rotate_key",
    }
}

#[derive(Clone, Copy)]
enum RunOutcome {
    Completed,
    Failed,
    Cancelled,
}

impl RunOutcome {
    const ALL: [Self; 3] = [Self::Completed, Self::Failed, Self::Cancelled];

    fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

pub(super) fn count_run_started(kind: WorkflowKind) {
    RUNS_STARTED
        .with_label_values(&[run_kind_label(kind)])
        .inc();
}

fn count_run_finished(kind: WorkflowKind, outcome: RunOutcome) {
    RUNS_FINISHED
        .with_label_values(&[run_kind_label(kind), outcome.label()])
        .inc();
}

/// Registers both families at startup and exports every kind and outcome at
/// zero, so a dashboard reads zero rather than no data before the first run.
pub(crate) fn register_run_metrics() {
    for kind in RUN_KINDS {
        RUNS_STARTED
            .with_label_values(&[run_kind_label(kind)])
            .inc_by(0);
        for outcome in RunOutcome::ALL {
            RUNS_FINISHED
                .with_label_values(&[run_kind_label(kind), outcome.label()])
                .inc_by(0);
        }
    }
}

/// Pick the coordinator run of `kind` that the legacy per-kind `/{kind}/status`
/// and `/{kind}/cancel` endpoints act on. `snapshot()` is HashMap-ordered, so we
/// sort by `instance_name` and take the lowest — a stable choice so repeated
/// polls and cancels don't flip between concurrent same-kind runs from call to
/// call. Callers that mean a specific run use the per-instance endpoints. Shared
/// by `kind_status` and `cancel_workflow_state` so both always pick the same
/// instance.
pub(super) fn pick_coordinator_run(
    data: &web::Data<AppState>,
    kind: WorkflowKind,
) -> Option<Arc<WorkflowInstance>> {
    let mut runs: Vec<_> = data
        .workflows
        .snapshot()
        .into_iter()
        .filter(|i| i.kind == kind && i.role == WorkflowRole::Coordinator)
        .collect();
    runs.sort_by(|a, b| a.instance_name.cmp(&b.instance_name));
    runs.into_iter().next()
}

/// Summarize the status of a coordinator run of `kind` for the legacy
/// per-kind `/{kind}/status` endpoints.
///
/// While a run is live it is in the registry, so report its in-memory status.
/// But the registry entry is removed the moment a run reaches a terminal
/// status (its `WorkflowGuard` drops), so once finished there is nothing in the
/// registry — fall back to the **latest persisted `workflow_runs` row** of this
/// kind, which carries the terminal Completed/Failed/Cancelled status (and is
/// the same source the `/workflows` feed uses). Without this fallback a poller
/// watching `/{kind}/status` would never observe completion. With concurrent
/// runs of one kind these endpoints are necessarily coarse — callers wanting
/// per-instance detail should use `GET /workflows`.
pub(super) async fn kind_status(
    data: &web::Data<AppState>,
    kind: WorkflowKind,
) -> WorkflowStatusResponse {
    if let Some(inst) = pick_coordinator_run(data, kind) {
        return WorkflowStatusResponse {
            status: *inst.http.status.read().await,
            error: inst.http.error.read().await.clone(),
        };
    }
    // No live run registered — report the latest persisted coordinator run of
    // this kind (terminal status survives in the DB after deregistration).
    if let Ok(runs) = SchemaRead::get_visible_workflow_runs(&data.db).await
        && let Some(run) = runs
            .into_iter()
            .filter(|r| r.kind == kind && r.role == WorkflowRole::Coordinator)
            .max_by_key(|r| r.created_at)
    {
        return WorkflowStatusResponse {
            status: run.status,
            error: run.error,
        };
    }
    WorkflowStatusResponse {
        status: WorkflowProgress::default(),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use actix_web::{App, HttpMessage, http::StatusCode, test as actix_test};

    use crate::{
        db::MIGRATOR,
        workflow::{self, AddPartyStep, OnboardingStep},
    };

    use super::super::{
        listing::retry_workflow,
        test_support::{
            admin, in_progress_run, insert_run, pid, post_cancel, register_live_run, state_on,
            status_of,
        },
    };

    fn started(kind: WorkflowKind) -> u64 {
        RUNS_STARTED
            .with_label_values(&[run_kind_label(kind)])
            .get()
    }

    fn finished(kind: WorkflowKind, outcome: RunOutcome) -> u64 {
        RUNS_FINISHED
            .with_label_values(&[run_kind_label(kind), outcome.label()])
            .get()
    }

    // The tests below share one process-wide metrics registry and run in
    // parallel, so each owns the kind and outcome it asserts on.

    #[test]
    fn each_kind_has_a_fixed_snake_case_label() {
        let labels: Vec<&str> = RUN_KINDS.into_iter().map(run_kind_label).collect();
        assert_eq!(
            labels,
            [
                "onboarding",
                "kick",
                "contracts",
                "dars",
                "add_party",
                "change_threshold",
                "rotate_key"
            ]
        );
    }

    #[test]
    fn every_kind_and_outcome_is_exported_before_the_first_run() {
        register_run_metrics();
        let families = prometheus::gather();
        let series = |name: &str| -> HashSet<Vec<String>> {
            families
                .iter()
                .filter(|f| f.name() == name)
                .flat_map(|f| f.get_metric())
                .map(|m| {
                    m.get_label()
                        .iter()
                        .map(|l| l.value().to_string())
                        .collect()
                })
                .collect()
        };
        let started_series = series("decman_workflow_runs_started_total");
        let finished_series = series("decman_workflow_runs_finished_total");

        for kind in RUN_KINDS.map(run_kind_label) {
            assert!(
                started_series.contains(&vec![kind.to_string()]),
                "no started series for {kind}"
            );
            for outcome in RunOutcome::ALL.map(RunOutcome::label) {
                assert!(
                    finished_series.contains(&vec![kind.to_string(), outcome.to_string()]),
                    "no finished series for {kind} {outcome}"
                );
            }
        }
    }

    /// A duplicate instance is refused with 409, so only the first registration
    /// starts a run.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_registered_run_counts_as_started_once(pool: SqlitePool) -> Result {
        let data = state_on(pool).await?;
        let instance = WorkflowInstance::new(
            "onboarding-1".to_string(),
            WorkflowKind::Onboarding,
            WorkflowRole::Coordinator,
        );
        let before = started(WorkflowKind::Onboarding);

        let config = serde_json::json!({});
        let register = || {
            register_and_persist(
                &data,
                &instance,
                OnboardingStep::WaitingForPeers,
                &config,
                &[],
                None,
            )
        };
        let first = register().await;
        let again = register().await;

        assert!(first.is_ok());
        assert!(again.is_err(), "a duplicate instance must be refused");
        assert_eq!(started(WorkflowKind::Onboarding), before + 1);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_completed_run_counts_once(pool: SqlitePool) -> Result {
        insert_run(&pool, &in_progress_run("kick-1", &pid(12)?)).await?;
        let before = finished(WorkflowKind::Kick, RunOutcome::Completed);

        mark_run_completed(&pool, WorkflowKind::Kick, "kick-1").await;

        assert_eq!(
            finished(WorkflowKind::Kick, RunOutcome::Completed),
            before + 1
        );
        Ok(())
    }

    /// A failed write leaves the row in progress, so the outcome is not counted
    /// yet. A database with no tables makes the write fail.
    #[tokio::test]
    async fn a_failed_status_write_counts_nothing() -> Result {
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        let before = finished(WorkflowKind::Dars, RunOutcome::Failed);

        mark_run_failed(&pool, WorkflowKind::Dars, "dars-1", "boom").await;

        assert_eq!(finished(WorkflowKind::Dars, RunOutcome::Failed), before);
        Ok(())
    }

    /// A completion that lands after a cancel loses: the row stays Cancelled
    /// and the run counts as cancelled only.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_that_lands_first_wins(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::Onboarding;
        insert_run(&pool, &in_progress_run("onboarding-2", &pid(15)?)).await?;
        let cancelled = finished(kind, RunOutcome::Cancelled);
        let completed = finished(kind, RunOutcome::Completed);
        let failed = finished(kind, RunOutcome::Failed);

        assert!(mark_run_cancelled(&pool, kind, "onboarding-2").await?);
        mark_run_completed(&pool, kind, "onboarding-2").await;
        mark_run_failed(&pool, kind, "onboarding-2", "late").await;

        assert_eq!(
            status_of(&pool, "onboarding-2").await?,
            Some(WorkflowProgress::Cancelled)
        );
        assert_eq!(finished(kind, RunOutcome::Cancelled), cancelled + 1);
        assert_eq!(finished(kind, RunOutcome::Completed), completed);
        assert_eq!(finished(kind, RunOutcome::Failed), failed);
        Ok(())
    }

    /// A cancel that lands after the run completed loses: the row stays
    /// Completed and the run counts as completed only.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_completion_that_lands_first_wins(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::Dars;
        insert_run(&pool, &in_progress_run("dars-2", &pid(16)?)).await?;
        let completed = finished(kind, RunOutcome::Completed);
        let cancelled = finished(kind, RunOutcome::Cancelled);

        mark_run_completed(&pool, kind, "dars-2").await;
        let cancel_won = mark_run_cancelled(&pool, kind, "dars-2").await?;

        assert!(!cancel_won, "a cancel after completion must not win");
        assert_eq!(
            status_of(&pool, "dars-2").await?,
            Some(WorkflowProgress::Completed)
        );
        assert_eq!(finished(kind, RunOutcome::Completed), completed + 1);
        assert_eq!(finished(kind, RunOutcome::Cancelled), cancelled);
        Ok(())
    }

    /// A failed cancel write leaves the run live, so only a written cancel
    /// counts.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_counts_only_once_it_is_written(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::ChangeThreshold;
        insert_run(&pool, &in_progress_run("change-threshold-2", &pid(13)?)).await?;
        let before = finished(kind, RunOutcome::Cancelled);
        assert!(mark_run_cancelled(&pool, kind, "change-threshold-2").await?);
        assert_eq!(finished(kind, RunOutcome::Cancelled), before + 1);

        let no_tables = SqlitePool::connect("sqlite::memory:").await?;
        let before = finished(WorkflowKind::Kick, RunOutcome::Cancelled);
        assert!(
            mark_run_cancelled(&no_tables, WorkflowKind::Kick, "kick-2")
                .await
                .is_err()
        );
        assert_eq!(finished(WorkflowKind::Kick, RunOutcome::Cancelled), before);
        Ok(())
    }

    /// A retry puts a Failed run back in progress, so it counts as a new start.
    /// This run's config does not parse, so its resume fails at once, through
    /// the same counted helper as every other coordinator run.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_retry_counts_as_a_new_start(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::ChangeThreshold;
        let run = WorkflowRun {
            kind,
            status: WorkflowProgress::Failed,
            config_json: "not json".to_string(),
            ..in_progress_run("change-threshold-1", &pid(14)?)
        };
        insert_run(&pool, &run).await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(state_on(pool).await?)
                .service(retry_workflow),
        )
        .await;
        let started_before = started(kind);
        let failed_before = finished(kind, RunOutcome::Failed);

        let request = actix_test::TestRequest::post()
            .uri("/workflows/change-threshold-1/retry")
            .to_request();
        request.extensions_mut().insert(admin());
        let response = actix_test::call_service(&app, request).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(started(kind), started_before + 1);
        assert_eq!(finished(kind, RunOutcome::Failed), failed_before + 1);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn retry_cannot_bypass_a_start_claim_or_an_active_run(pool: SqlitePool) -> Result {
        let party = pid(65)?;
        let run = WorkflowRun {
            status: WorkflowProgress::Failed,
            ..in_progress_run("blocked-retry", &party)
        };
        insert_run(&pool, &run).await?;
        let data = state_on(pool.clone()).await?;
        let claim = data.workflows.claim_start(&party).expect("fresh party");
        let app =
            actix_test::init_service(App::new().app_data(data.clone()).service(retry_workflow))
                .await;
        for active_run in [false, true] {
            let request = actix_test::TestRequest::post()
                .uri("/workflows/blocked-retry/retry")
                .to_request();
            request.extensions_mut().insert(admin());
            let response = actix_test::call_service(&app, request).await;
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "active={active_run}"
            );
            assert_eq!(
                status_of(&pool, "blocked-retry").await?,
                Some(WorkflowProgress::Failed)
            );
            if !active_run {
                insert_run(&pool, &in_progress_run("other-active-run", &party)).await?;
            }
        }
        drop(claim);
        let request = actix_test::TestRequest::post()
            .uri("/workflows/blocked-retry/retry")
            .to_request();
        request.extensions_mut().insert(admin());
        let response = actix_test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            status_of(&pool, "blocked-retry").await?,
            Some(WorkflowProgress::Failed)
        );
        mark_run_completed(&pool, WorkflowKind::Contracts, "other-active-run").await;
        let request = actix_test::TestRequest::post()
            .uri("/workflows/blocked-retry/retry")
            .to_request();
        request.extensions_mut().insert(admin());
        let response = actix_test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(data.workflows.claim_start(&party).is_some());
        Ok(())
    }

    /// Registers a live run and POSTs the per-instance cancel for it. Returns
    /// the status and the task.
    async fn cancel_live_run(
        pool: SqlitePool,
        instance: &str,
        kind: WorkflowKind,
    ) -> Result<(StatusCode, tokio::task::JoinHandle<()>)> {
        let data = state_on(pool).await?;
        let (_, task) = register_live_run(&data, instance, kind).await?;
        Ok((post_cancel(&data, instance).await, task))
    }

    /// A run whose own outcome landed first keeps it. The cancel still stops
    /// the run's task and answers like a normal cancel.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn cancelling_a_finished_run_stops_its_task_and_keeps_its_outcome(
        pool: SqlitePool,
    ) -> Result {
        let kind = WorkflowKind::Contracts;
        let run = WorkflowRun {
            status: WorkflowProgress::Completed,
            ..in_progress_run("contracts-3", &pid(17)?)
        };
        insert_run(&pool, &run).await?;
        let before = finished(kind, RunOutcome::Cancelled);

        let (status, task) = cancel_live_run(pool.clone(), "contracts-3", kind).await?;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_of(&pool, "contracts-3").await?,
            Some(WorkflowProgress::Completed)
        );
        assert_eq!(finished(kind, RunOutcome::Cancelled), before);
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        Ok(())
    }

    /// A peer's decline records Failed while the run's task idles. The
    /// operator's cancel then reaps the task: it answers 200, keeps the row
    /// Failed and counts nothing more.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_after_a_decline_reaps_the_task_and_keeps_failed(pool: SqlitePool) -> Result {
        let kind = WorkflowKind::AddParty;
        let run = WorkflowRun {
            kind,
            ..in_progress_run("add-party-2", &pid(18)?)
        };
        insert_run(&pool, &run).await?;
        let failed = finished(kind, RunOutcome::Failed);
        let cancelled = finished(kind, RunOutcome::Cancelled);

        let state = workflow::state::WorkflowState::new(
            pool.clone(),
            "add-party-2".to_string(),
            AddPartyStep::WaitingForPeers,
            Vec::new(),
            None,
        );
        state.mark_failed("Peer p3 declined the invitation").await;
        assert_eq!(
            status_of(&pool, "add-party-2").await?,
            Some(WorkflowProgress::Failed)
        );
        assert_eq!(finished(kind, RunOutcome::Failed), failed + 1);

        let (status, task) = cancel_live_run(pool.clone(), "add-party-2", kind).await?;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_of(&pool, "add-party-2").await?,
            Some(WorkflowProgress::Failed)
        );
        assert_eq!(finished(kind, RunOutcome::Failed), failed + 1);
        assert_eq!(finished(kind, RunOutcome::Cancelled), cancelled);
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        Ok(())
    }

    /// A cancelled run keeps its name, so a run that starts in the same
    /// second gets a later one. The peer guard depends on unique names.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_new_run_never_reuses_a_stored_run_name(pool: SqlitePool) -> Result {
        let now = now_secs();
        let mut taken = Vec::new();
        for second in now..now + 3 {
            let name = format!("p-add-party-{second}");
            let run = WorkflowRun {
                status: WorkflowProgress::Cancelled,
                ..in_progress_run(&name, &pid(40)?)
            };
            insert_run(&pool, &run).await?;
            taken.push(name);
        }
        let name = fresh_instance_name(&pool, "p-add-party").await?;
        assert!(!taken.contains(&name), "{name} reuses a stored run name");
        let second: i64 = name
            .strip_prefix("p-add-party-")
            .ok_or_else(|| anyhow::anyhow!("{name} lost its base"))?
            .parse()?;
        assert!(second >= now + 3, "{name} is not after the stored names");
        Ok(())
    }

    /// A rotate-key run that starts in the same second as a cancelled one
    /// gets a later name.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_rotate_key_run_never_reuses_a_cancelled_run_name(pool: SqlitePool) -> Result {
        let now = now_secs();
        let cancelled = format!("p-rotate-key-{now}");
        let run = WorkflowRun {
            kind: WorkflowKind::RotateKey,
            status: WorkflowProgress::Cancelled,
            ..in_progress_run(&cancelled, &pid(42)?)
        };
        insert_run(&pool, &run).await?;

        let name = rotate_key_instance_name(&pool, "p").await?;

        assert_ne!(name, cancelled);
        let second: i64 = name
            .strip_prefix("p-rotate-key-")
            .ok_or_else(|| anyhow::anyhow!("{name} lost its base"))?
            .parse()?;
        assert!(second > now, "{name} is not after the cancelled run");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_start_fails_when_no_run_name_is_free(pool: SqlitePool) -> Result {
        let now = now_secs();
        for second in now..now + INSTANCE_NAME_ATTEMPTS + 5 {
            insert_run(
                &pool,
                &in_progress_run(&format!("p-kick-{second}"), &pid(41)?),
            )
            .await?;
        }
        assert!(fresh_instance_name(&pool, "p-kick").await.is_err());
        Ok(())
    }
}
