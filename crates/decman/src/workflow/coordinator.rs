use std::{future::Future, sync::Arc, time::Duration};

use anyhow::Context;
use sqlx::SqlitePool;

use crate::{
    auth::WorkflowAuth,
    canton_id::CantonId,
    config::{NetworkConfig, NodeConfig},
    db::schema::SchemaRead,
    error::Result,
    noise::server::{ActiveWorkflow, NoiseServer},
    server::{CoordinatorRequest, WorkflowInstance, WorkflowProgress, peer_status::LastSeen},
    utils,
    workflow::{
        add_party, change_threshold, contracts, dars, kick, onboarding, rotate_key,
        state::{WorkflowState, WorkflowStep},
    },
};

/// Result from a coordinator workflow, optionally containing the created party ID
pub struct CoordinatorResult {
    /// The created dec party ID (only set for onboarding workflows)
    pub created_party_id: Option<CantonId>,
}

/// The name the start log line gives the workflow of `request`.
fn workflow_name(request: &CoordinatorRequest) -> &'static str {
    match request {
        CoordinatorRequest::Onboarding(_) => "Onboarding",
        CoordinatorRequest::Contracts(_) => "Contracts",
        CoordinatorRequest::Dars(_) => "Dars",
        CoordinatorRequest::Kick(_) => "Kick",
        CoordinatorRequest::AddParty(_) => "AddParty",
        CoordinatorRequest::ChangeThreshold(_) => "ChangeThreshold",
        CoordinatorRequest::RotateKey(_) => "RotateKey",
    }
}

/// Start a coordinator workflow (called when this node initiates the workflow from UI)
///
/// # Errors
///
/// Returns an error if the peers cannot be read from the database. Returns an
/// error if the chosen workflow fails. Causes include an unreadable Noise
/// keypair, a failed step such as a Canton Admin API call, and peers that give
/// up or go silent.
pub(crate) async fn start_coordinator(
    node_config: NodeConfig,
    db: SqlitePool,
    request: CoordinatorRequest,
    workflow_auth: Option<WorkflowAuth>,
    last_seen: LastSeen,
    instance: Arc<WorkflowInstance>,
) -> Result<CoordinatorResult> {
    tracing::info!("Loading peers from database...");
    let network_config = NetworkConfig::from_peers(db.get_all_peers().await?);

    let name = workflow_name(&request);
    tracing::info!("Starting {name} workflow as COORDINATOR");

    match request {
        CoordinatorRequest::Onboarding(config) => {
            let party_id = onboarding::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: Some(party_id),
            })
        }
        CoordinatorRequest::Contracts(config) => {
            contracts::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                workflow_auth,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
        CoordinatorRequest::Dars(config) => {
            dars::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
        CoordinatorRequest::Kick(config) => {
            kick::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
        CoordinatorRequest::AddParty(config) => {
            add_party::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                workflow_auth,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
        CoordinatorRequest::ChangeThreshold(config) => {
            change_threshold::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
        CoordinatorRequest::RotateKey(config) => {
            rotate_key::coordinator::start_coordinator(
                node_config,
                network_config,
                config,
                db,
                last_seen,
                instance,
            )
            .await?;
            Ok(CoordinatorResult {
                created_party_id: None,
            })
        }
    }
}

/// Register the coordinator's Noise handle on its [`WorkflowInstance`] so the
/// always-on listener can route this run's peer command messages to it, then
/// drive the workflow loop to completion. No port is bound here — the single
/// always-on listener already owns port 9000. The instance's registry entry is
/// removed by the caller's [`WorkflowGuard`](crate::server::WorkflowGuard) on
/// return (success, error, or panic), so a finished or failed workflow stops
/// receiving routed commands.
///
/// The run fails, naming the peers and why, once peers it still waits on have
/// given up or gone silent and the rest cannot finish it.
///
/// # Errors
///
/// Errors when the coordinator loop returns an error or panics, or when the
/// peers that the run waits on are stranded.
pub async fn run_workflow_with_handler(
    active: ActiveWorkflow,
    instance: Arc<WorkflowInstance>,
    mut workflow_handle: tokio::task::JoinHandle<Result>,
) -> Result {
    // Dropping a `JoinHandle` detaches its task. Cancelling a run aborts this
    // function, so the guard stops the coordinator loop with it.
    let _stop_loop = AbortOnDrop(workflow_handle.abort_handle());
    instance.set_active(active.clone());
    let outcome = tokio::select! {
        outcome = &mut workflow_handle => outcome,
        reason = active.wait_until_stranded() => {
            workflow_handle.abort();
            utils::forget_synchronizer_id_on_unknown_store(&reason.to_string());
            tracing::error!("Workflow failed: {reason}");
            anyhow::bail!("{reason}");
        }
    };
    match outcome {
        Ok(Ok(())) => {
            tracing::info!("Workflow completed successfully, shutting down");
            Ok(())
        }
        Ok(Err(e)) => {
            // A retried run then resolves the successor synchronizer.
            utils::forget_synchronizer_id_on_unknown_store(&format!("{e:#}"));
            tracing::error!("Workflow failed: {e:#}");
            anyhow::bail!("Coordinator workflow failed: {e:#}");
        }
        Err(e) => {
            tracing::error!("Workflow task panicked: {e}");
            anyhow::bail!("Coordinator workflow task panicked: {e}");
        }
    }
}

/// Aborts its task when dropped. Aborting a finished task does nothing.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Refuse a topology write for a run that no longer is in progress.
///
/// Cancelling a run marks its row `Cancelled` before the coordinator task
/// stops, so a step that writes topology reads the row first. A missing row
/// also refuses: no operator has asked for that run to continue.
///
/// # Errors
///
/// Errors when the run has no row, when the row is not `InProgress`, or when
/// the read fails.
pub(crate) async fn ensure_run_in_progress(db: &SqlitePool, instance_name: &str) -> Result {
    let run = SchemaRead::get_workflow_run(db, instance_name)
        .await?
        .with_context(|| {
            format!("Run {instance_name} has no record; refusing to write topology")
        })?;
    anyhow::ensure!(
        run.status == WorkflowProgress::InProgress,
        "Run {instance_name} is {status}, not in progress; refusing to write topology",
        status = run.status
    );
    Ok(())
}

/// Run a coordinator topology write for `instance`, if its run is still in
/// progress.
///
/// A submit is two transactions with a confirmation wait between them, and a
/// cancelled run never resumes. So a cancel must not stop a submit half-way.
/// The write holds the run's `topology_write` lock from the status check to its
/// end. A cancel that finds the lock held answers 409 and changes nothing. A
/// cancel that wins the lock marks the run `Cancelled` first, so the write
/// finds that status and sends nothing.
///
/// # Errors
///
/// Errors when the run is not `InProgress`, or when the write fails.
pub(crate) async fn write_topology<T>(
    db: &SqlitePool,
    instance: &WorkflowInstance,
    write: impl Future<Output = Result<T>>,
) -> Result<T> {
    let _writing = instance.topology_write.lock().await;
    ensure_run_in_progress(db, &instance.instance_name).await?;
    write.await
}

/// How long the coordinator loop sleeps before it reads the step again, while
/// the peers or the listener move the run on.
const IDLE: Duration = Duration::from_secs(1);

/// What the coordinator loop does after one pass over the current step.
pub(crate) enum StepFlow {
    /// Read the current step again at once.
    Continue,
    /// Sleep one second, then read the current step again.
    Idle,
    /// The run is complete. Sleep this long, so that the peers can still
    /// fetch their Disconnect command, then end the task.
    Finish(Duration),
}

/// One workflow's share of the coordinator loop: the work this node does at
/// each step.
pub(crate) trait CoordinatorSteps<S: WorkflowStep>: Send + 'static {
    /// Do this node's work for `step` and say what the loop does next.
    ///
    /// # Errors
    ///
    /// Returns the error of the step's work. It fails the run.
    fn run_step(
        &mut self,
        workflow_state: &WorkflowState<S>,
        step: S,
    ) -> impl Future<Output = Result<StepFlow>> + Send;
}

/// Run a coordinator: spawn the task that drives `server`'s workflow state
/// through its steps, and wait for the run to end through
/// [`run_workflow_with_handler`].
///
/// The task first awaits `steps`. That future does the work the workflow
/// needs before its first step, such as seeding the first command payload,
/// and yields the workflow's step handler. The task then reads the current
/// step and runs the handler on it, until the handler finishes the run.
///
/// # Errors
///
/// Returns an error if `steps` or a step fails, if the peers the run still
/// waits on give up or go silent, or if the task panics or is cancelled.
pub(crate) async fn run_coordinator<S, C>(
    server: NoiseServer<S>,
    active: fn(Arc<NoiseServer<S>>) -> ActiveWorkflow,
    instance: Arc<WorkflowInstance>,
    steps: impl Future<Output = Result<C>> + Send + 'static,
) -> Result
where
    S: WorkflowStep + 'static,
    C: CoordinatorSteps<S>,
{
    let server = Arc::new(server);
    let workflow_handle = tokio::spawn(drive_steps(server.get_workflow_state(), steps, IDLE));
    run_workflow_with_handler(active(server), instance, workflow_handle).await
}

/// The coordinator task: await `steps`, then run the handler on the current
/// step until it finishes the run. An idle pass sleeps for `idle`.
async fn drive_steps<S, C>(
    workflow_state: Arc<WorkflowState<S>>,
    steps: impl Future<Output = Result<C>>,
    idle: Duration,
) -> Result
where
    S: WorkflowStep + 'static,
    C: CoordinatorSteps<S>,
{
    let mut steps = steps.await?;
    loop {
        let current_step = workflow_state.current_step().await;
        match steps.run_step(&workflow_state, current_step).await? {
            StepFlow::Continue => {}
            StepFlow::Idle => tokio::time::sleep(idle).await,
            StepFlow::Finish(wait) => {
                tokio::time::sleep(wait).await;
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        server::WorkflowKind,
        signing::fake_admin_api::{FakeAdminApi, TestNode, VaultKey},
        workflow::{
            AddPartyConfig, AddPartyStep, ChangeThresholdConfig, ChangeThresholdStep, KickConfig,
            KickStep, RotateKeyConfig, RotateKeyStep,
            state::WorkflowStep,
            storage::{self, WorkflowStorage},
        },
    };

    /// The coordinator loop runs in a task of its own that the run driver
    /// awaits. Cancelling a run aborts the driver, and the loop must stop with
    /// it. A loop that outlives its run keeps writing topology for a run the
    /// operator cancelled.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn aborting_the_driver_stops_the_coordinator_loop(db: SqlitePool) -> Result {
        use std::{collections::HashMap, time::Duration};

        use tokio::sync::{RwLock, oneshot};

        use crate::{
            noise::{NoiseKeypair, server::NoiseServer},
            server::WorkflowRole,
        };

        /// Tells the test when the loop's future is dropped.
        struct LoopStopped(Option<oneshot::Sender<()>>);
        impl Drop for LoopStopped {
            fn drop(&mut self) {
                self.0.take();
            }
        }

        let root = tempfile::tempdir()?;
        let config = NodeConfig::default().with_root_dir(root.path());
        tokio::fs::create_dir_all(config.data_dir()).await?;
        NoiseKeypair::generate()
            .save_to_file(config.key_file_path())
            .await?;
        let server = NoiseServer::new(
            config,
            NetworkConfig::default(),
            db,
            "run".to_string(),
            KickStep::WaitingForPeers,
            None,
            Arc::new(RwLock::new(HashMap::new())),
        )
        .await?;

        let (stopped_tx, stopped_rx) = oneshot::channel::<()>();
        let coordinator = tokio::spawn(async move {
            let _stopped = LoopStopped(Some(stopped_tx));
            std::future::pending::<Result>().await
        });
        let instance = WorkflowInstance::new(
            "run".to_string(),
            WorkflowKind::Kick,
            WorkflowRole::Coordinator,
        );
        let driver = tokio::spawn(run_workflow_with_handler(
            ActiveWorkflow::Kick(Arc::new(server)),
            instance.clone(),
            coordinator,
        ));
        // The driver registers its handle once it holds the loop's abort guard.
        while instance.active.read().is_ok_and(|active| active.is_none()) {
            tokio::task::yield_now().await;
        }

        driver.abort();
        assert!(driver.await.is_err_and(|e| e.is_cancelled()));

        // The loop reports its end by dropping the sender. The timeout only
        // bounds a failing run.
        let stopped = tokio::time::timeout(Duration::from_secs(10), stopped_rx).await;
        assert!(
            stopped.is_ok(),
            "the coordinator loop kept running after its run was aborted"
        );
        Ok(())
    }

    async fn insert_coordinator_run(db: &SqlitePool, status: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES ('run', 'Kick', 'Coordinator', ?, 'SubmitKick', 4, 7, '{}', '[]', '[]', 0, 0)",
        )
        .bind(status)
        .execute(db)
        .await?;
        Ok(())
    }

    fn coordinator_instance() -> Arc<WorkflowInstance> {
        WorkflowInstance::new(
            "run".to_string(),
            WorkflowKind::Kick,
            crate::server::WorkflowRole::Coordinator,
        )
    }

    /// A run that is not in progress writes nothing, and a run in progress
    /// returns what its write returns.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_write_starts_only_for_a_run_in_progress(db: SqlitePool) -> Result {
        use std::sync::atomic::{AtomicBool, Ordering};

        let instance = coordinator_instance();
        for status in ["cancelled", "failed", "completed", "idle"] {
            sqlx::query("DELETE FROM workflow_runs")
                .execute(&db)
                .await?;
            insert_coordinator_run(&db, status).await?;
            let started = AtomicBool::new(false);

            let error = write_topology(&db, &instance, async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("a run that is not in progress wrote topology");

            assert!(format!("{error:#}").contains(status), "{error:#}");
            assert!(
                !started.load(Ordering::SeqCst),
                "{status} run started a write"
            );
        }

        sqlx::query("DELETE FROM workflow_runs")
            .execute(&db)
            .await?;
        let error = write_topology(&db, &instance, async { Ok(()) })
            .await
            .expect_err("a run with no record wrote topology");
        assert!(format!("{error:#}").contains("no record"), "{error:#}");

        insert_coordinator_run(&db, "inprogress").await?;
        assert_eq!(write_topology(&db, &instance, async { Ok(7) }).await?, 7);
        assert!(
            write_topology(&db, &instance, async {
                anyhow::bail!("rejected") as Result<()>
            })
            .await
            .is_err_and(|e| format!("{e:#}").contains("rejected"))
        );
        // A failed write releases the lock for the next one.
        assert!(instance.topology_write.try_lock().is_ok());
        Ok(())
    }

    /// A cancel needs the lock, so it must find it held for the whole write,
    /// and free again once the write ends.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_write_holds_the_lock_until_it_ends(db: SqlitePool) -> Result {
        use tokio::sync::oneshot;

        insert_coordinator_run(&db, "inprogress").await?;
        let instance = coordinator_instance();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let write = {
            let (db, instance) = (db.clone(), instance.clone());
            tokio::spawn(async move {
                write_topology(&db, &instance, async {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(())
                })
                .await
            })
        };
        started_rx.await?;

        assert!(
            instance.topology_write.try_lock().is_err(),
            "a cancel could take the lock in the middle of a write"
        );

        release_tx
            .send(())
            .map_err(|()| anyhow::anyhow!("the write ended early"))?;
        write.await??;
        assert!(instance.topology_write.try_lock().is_ok());
        Ok(())
    }

    /// A cancel that holds the lock marks the run cancelled before it lets go.
    /// A write that was waiting for the lock then finds that status and sends
    /// nothing.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_write_that_waited_for_a_cancel_sends_nothing(db: SqlitePool) -> Result {
        use std::sync::atomic::{AtomicBool, Ordering};

        insert_coordinator_run(&db, "inprogress").await?;
        let instance = coordinator_instance();
        let cancel = instance.topology_write.lock().await;
        let started = Arc::new(AtomicBool::new(false));
        let write = {
            let (db, instance, started) = (db.clone(), instance.clone(), started.clone());
            tokio::spawn(async move {
                write_topology(&db, &instance, async move {
                    started.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
            })
        };

        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&db)
            .await?;
        drop(cancel);

        let error = write
            .await?
            .expect_err("a write went ahead after its run was cancelled");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert!(
            !started.load(Ordering::SeqCst),
            "the write started after the cancel"
        );
        Ok(())
    }

    /// A node config with a Noise key, so a coordinator can start on it.
    async fn coordinator_node(config: NodeConfig) -> Result<NodeConfig> {
        tokio::fs::create_dir_all(config.data_dir()).await?;
        crate::noise::NoiseKeypair::generate()
            .save_to_file(config.key_file_path())
            .await?;
        Ok(config)
    }

    /// Starts a real coordinator of `kind` at `step`, a step that writes
    /// topology, with no peers. The test holds the run's write lock as a
    /// cancel does. The coordinator must wait for the lock, then read the
    /// cancelled row and stop. Returns the coordinator's error.
    async fn write_step_against_a_cancel<S, Start, Run>(
        db: SqlitePool,
        config: NodeConfig,
        kind: WorkflowKind,
        step: S,
        config_json: String,
        start: Start,
    ) -> Result<String>
    where
        S: WorkflowStep + 'static,
        Start: FnOnce(NodeConfig, SqlitePool, Arc<WorkflowInstance>) -> Run,
        Run: Future<Output = Result> + Send + 'static,
    {
        use std::time::Duration;

        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES ('run', ?, 'Coordinator', 'inprogress', ?, ?, ?, ?, '[]', '[]', 0, 0)",
        )
        .bind(kind.as_str())
        .bind(step.step_name())
        .bind(step.step_index())
        .bind(S::step_total())
        .bind(config_json)
        .execute(&db)
        .await?;
        let instance = WorkflowInstance::new(
            "run".to_string(),
            kind,
            crate::server::WorkflowRole::Coordinator,
        );

        let cancel = instance.topology_write.lock().await;
        let driver = tokio::spawn(start(config, db.clone(), instance.clone()));
        // A step that skips the lock fails or signs within this time.
        tokio::time::sleep(Duration::from_millis(500)).await;
        if driver.is_finished() {
            anyhow::bail!(
                "the {kind} write did not wait for the write lock: {outcome:?}",
                kind = kind.as_str(),
                outcome = driver.await?
            );
        }
        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&db)
            .await?;
        drop(cancel);

        let outcome = tokio::time::timeout(Duration::from_secs(10), driver).await??;
        let error = outcome.expect_err("a cancelled run went on to write topology");
        Ok(format!("{error:#}"))
    }

    fn party(byte: u8) -> CantonId {
        CantonId::new(
            "party".to_string(),
            crate::canton_id::Namespace::new([byte; crate::canton_id::NAMESPACE_LENGTH]),
        )
    }

    fn assert_refused(error: &str) {
        assert!(
            error.contains("is cancelled, not in progress; refusing to write topology"),
            "{error}"
        );
    }

    async fn kick_against_a_cancel(
        db: SqlitePool,
        node: NodeConfig,
        step: KickStep,
    ) -> Result<String> {
        let kick = KickConfig::new(
            party(7),
            None,
            "fingerprint".to_string(),
            1,
            None,
            2,
            "run".to_string(),
        );
        let config_json = serde_json::to_string(&kick)?;
        write_step_against_a_cancel(
            db,
            node,
            WorkflowKind::Kick,
            step,
            config_json,
            |node, db, instance| {
                kick::coordinator::start_coordinator(
                    node,
                    NetworkConfig::default(),
                    kick,
                    db,
                    LastSeen::default(),
                    instance,
                )
            },
        )
        .await
    }

    async fn add_party_against_a_cancel(
        db: SqlitePool,
        node: NodeConfig,
        step: AddPartyStep,
    ) -> Result<String> {
        let add = AddPartyConfig::new(party(7), party(8), 2, None, 1, "run".to_string());
        let config_json = serde_json::to_string(&add)?;
        write_step_against_a_cancel(
            db,
            node,
            WorkflowKind::AddParty,
            step,
            config_json,
            |node, db, instance| {
                add_party::coordinator::start_coordinator(
                    node,
                    NetworkConfig::default(),
                    add,
                    None,
                    db,
                    LastSeen::default(),
                    instance,
                )
            },
        )
        .await
    }

    async fn change_threshold_against_a_cancel(
        db: SqlitePool,
        node: NodeConfig,
        step: ChangeThresholdStep,
    ) -> Result<String> {
        let change = ChangeThresholdConfig::new(party(7), 2, None, 3, "run".to_string());
        let config_json = serde_json::to_string(&change)?;
        write_step_against_a_cancel(
            db,
            node,
            WorkflowKind::ChangeThreshold,
            step,
            config_json,
            |node, db, instance| {
                change_threshold::coordinator::start_coordinator(
                    node,
                    NetworkConfig::default(),
                    change,
                    db,
                    LastSeen::default(),
                    instance,
                )
            },
        )
        .await
    }

    async fn rotate_key_against_a_cancel(
        db: SqlitePool,
        node: NodeConfig,
        step: RotateKeyStep,
    ) -> Result<String> {
        let rotate = RotateKeyConfig {
            decentralized_party_id: party(7),
            rotated_key: crate::utils::compute_fingerprint(
                &VaultKey::software("daml", 3).public_key,
            ),
            threshold: 2,
            confirmation_threshold: 2,
            instance_name: "run".to_string(),
        };
        let config_json = serde_json::to_string(&rotate)?;
        write_step_against_a_cancel(
            db,
            node,
            WorkflowKind::RotateKey,
            step,
            config_json,
            |node, db, instance| {
                rotate_key::coordinator::start_coordinator(
                    node,
                    NetworkConfig::default(),
                    rotate,
                    db,
                    LastSeen::default(),
                    instance,
                )
            },
        )
        .await
    }

    /// A node with no Canton behind it. A submit step fails at once on it,
    /// because the run has no proposals.
    async fn node_without_canton() -> Result<(tempfile::TempDir, NodeConfig)> {
        let root = tempfile::tempdir()?;
        let node = coordinator_node(NodeConfig::default().with_root_dir(root.path())).await?;
        Ok((root, node))
    }

    /// A fake Canton node whose party, `party(7)`, still has its legacy key
    /// mapping, so the retirement step has something to sign.
    async fn node_awaiting_retirement() -> Result<(FakeAdminApi, TestNode)> {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        fake.publish_party_awaiting_key_retirement(&party(7));
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        coordinator_node(node.config.clone()).await?;
        Ok((fake, node))
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_kick_submit_waits_for_a_cancel_and_then_sends_nothing(db: SqlitePool) -> Result {
        let (_root, node) = node_without_canton().await?;
        assert_refused(&kick_against_a_cancel(db, node, KickStep::SubmitKick).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_add_party_submit_waits_for_a_cancel_and_then_sends_nothing(
        db: SqlitePool,
    ) -> Result {
        let (_root, node) = node_without_canton().await?;
        assert_refused(&add_party_against_a_cancel(db, node, AddPartyStep::SubmitProposals).await?);
        Ok(())
    }

    /// The add-party clearing proposal is a second topology write of the same
    /// run, so a cancel must wait for it as well.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_add_party_clear_submit_waits_for_a_cancel_and_then_sends_nothing(
        db: SqlitePool,
    ) -> Result {
        let (_root, node) = node_without_canton().await?;
        let add = AddPartyConfig::new(party(7), party(8), 2, None, 1, "run".to_string());
        let config_json = serde_json::to_string(&add)?;

        let error = write_step_against_a_cancel(
            db,
            node,
            WorkflowKind::AddParty,
            AddPartyStep::SubmitClearOnboarding,
            config_json,
            |node, db, instance| async move {
                // A non-empty proposal is what makes the step submit.
                db.write_artifact(
                    "run",
                    storage::artifact_kinds::ADD_PARTY_CLEAR_PROPOSAL,
                    None,
                    b"proposal",
                )
                .await?;
                add_party::coordinator::start_coordinator(
                    node,
                    NetworkConfig::default(),
                    add,
                    None,
                    db,
                    LastSeen::default(),
                    instance,
                )
                .await
            },
        )
        .await?;

        assert_refused(&error);
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_change_threshold_submit_waits_for_a_cancel_and_then_sends_nothing(
        db: SqlitePool,
    ) -> Result {
        let (_root, node) = node_without_canton().await?;
        let step = ChangeThresholdStep::Submit;
        assert_refused(&change_threshold_against_a_cancel(db, node, step).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_rotate_key_submit_waits_for_a_cancel_and_then_sends_nothing(
        db: SqlitePool,
    ) -> Result {
        let (_root, node) = node_without_canton().await?;
        assert_refused(&rotate_key_against_a_cancel(db, node, RotateKeyStep::Submit).await?);
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_kick_retirement_waits_for_a_cancel_and_then_signs_nothing(
        db: SqlitePool,
    ) -> Result {
        let (fake, node) = node_awaiting_retirement().await?;
        let step = KickStep::RetireLegacyKeys;
        assert_refused(&kick_against_a_cancel(db, node.config.clone(), step).await?);
        assert!(fake.authorized().is_empty(), "a cancelled kick signed");
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_add_party_retirement_waits_for_a_cancel_and_then_signs_nothing(
        db: SqlitePool,
    ) -> Result {
        let (fake, node) = node_awaiting_retirement().await?;
        let step = AddPartyStep::RetireLegacyKeys;
        assert_refused(&add_party_against_a_cancel(db, node.config.clone(), step).await?);
        assert!(fake.authorized().is_empty(), "a cancelled add-party signed");
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_change_threshold_retirement_waits_for_a_cancel_and_then_signs_nothing(
        db: SqlitePool,
    ) -> Result {
        let (fake, node) = node_awaiting_retirement().await?;
        let step = ChangeThresholdStep::RetireLegacyKeys;
        assert_refused(&change_threshold_against_a_cancel(db, node.config.clone(), step).await?);
        assert!(
            fake.authorized().is_empty(),
            "a cancelled change-threshold signed"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_rotate_key_retirement_waits_for_a_cancel_and_then_signs_nothing(
        db: SqlitePool,
    ) -> Result {
        let (fake, node) = node_awaiting_retirement().await?;
        let step = RotateKeyStep::RetireLegacyKeys;
        assert_refused(&rotate_key_against_a_cancel(db, node.config.clone(), step).await?);
        assert!(
            fake.authorized().is_empty(),
            "a cancelled rotate-key signed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod start_line_tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use crate::workflow::{
        AddPartyConfig, ChangeThresholdConfig, ContractsConfig, DarsConfig, KickConfig, KickStep,
        OnboardingConfig, RotateKeyConfig,
    };

    /// The start line names each workflow as the old `WorkflowType` debug
    /// name did.
    #[test]
    fn the_start_line_keeps_each_workflow_name() -> anyhow::Result<()> {
        let party = CantonId::parse(&format!("dec::1220{digest}", digest = "a".repeat(64)))?;
        let run = || "run-1".to_string();
        let requests = [
            CoordinatorRequest::Onboarding(OnboardingConfig::new(
                "newparty".to_string(),
                run(),
                None,
                None,
            )),
            CoordinatorRequest::Contracts(ContractsConfig::new(
                party.clone(),
                Vec::new(),
                Vec::new(),
                party.clone(),
                Vec::new(),
                run(),
            )),
            CoordinatorRequest::Dars(DarsConfig {
                dar_files: Vec::new(),
                instance_name: run(),
                peer_ids: Vec::new(),
            }),
            CoordinatorRequest::Kick(KickConfig::new(
                party.clone(),
                None,
                "k2".to_string(),
                1,
                None,
                2,
                run(),
            )),
            CoordinatorRequest::AddParty(AddPartyConfig::new(
                party.clone(),
                party.clone(),
                2,
                None,
                1,
                run(),
            )),
            CoordinatorRequest::ChangeThreshold(ChangeThresholdConfig::new(
                party.clone(),
                2,
                None,
                1,
                run(),
            )),
            CoordinatorRequest::RotateKey(RotateKeyConfig {
                decentralized_party_id: party,
                rotated_key: format!("1220{digest}", digest = "c".repeat(64)).parse()?,
                threshold: 2,
                confirmation_threshold: 1,
                instance_name: run(),
            }),
        ];
        let names: Vec<&str> = requests.iter().map(workflow_name).collect();
        assert_eq!(
            names,
            [
                "Onboarding",
                "Contracts",
                "Dars",
                "Kick",
                "AddParty",
                "ChangeThreshold",
                "RotateKey"
            ]
        );
        Ok(())
    }

    /// A step handler that answers each pass from a script and records the
    /// steps it was given.
    struct Scripted {
        flows: VecDeque<Result<StepFlow>>,
        seen: Arc<Mutex<Vec<KickStep>>>,
    }

    impl CoordinatorSteps<KickStep> for Scripted {
        async fn run_step(
            &mut self,
            _workflow_state: &WorkflowState<KickStep>,
            step: KickStep,
        ) -> Result<StepFlow> {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(step);
            }
            self.flows
                .pop_front()
                .unwrap_or_else(|| Err(anyhow::anyhow!("the script ran out")))
        }
    }

    fn scripted(flows: Vec<Result<StepFlow>>) -> (Scripted, Arc<Mutex<Vec<KickStep>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let steps = Scripted {
            flows: flows.into(),
            seen: seen.clone(),
        };
        (steps, seen)
    }

    fn seen_steps(seen: &Mutex<Vec<KickStep>>) -> anyhow::Result<Vec<KickStep>> {
        seen.lock()
            .map(|seen| seen.clone())
            .map_err(|_| anyhow::anyhow!("the seen steps lock is poisoned"))
    }

    async fn state_at(step: KickStep) -> anyhow::Result<Arc<WorkflowState<KickStep>>> {
        let db = SqlitePool::connect("sqlite::memory:").await?;
        Ok(WorkflowState::new(
            db,
            "kick-1".to_string(),
            step,
            Vec::new(),
            None,
        ))
    }

    /// The loop hands the handler the current step on every pass and ends
    /// once the handler finishes the run.
    #[tokio::test]
    async fn the_loop_runs_the_current_step_until_the_run_finishes() -> anyhow::Result<()> {
        let (steps, seen) = scripted(vec![
            Ok(StepFlow::Continue),
            Ok(StepFlow::Idle),
            Ok(StepFlow::Finish(Duration::ZERO)),
            Ok(StepFlow::Continue),
        ]);
        let state = state_at(KickStep::SignProposals).await?;

        drive_steps(state, async { Ok(steps) }, Duration::ZERO).await?;

        assert_eq!(seen_steps(&seen)?, vec![KickStep::SignProposals; 3]);
        Ok(())
    }

    /// A failed step ends the loop with that step's error.
    #[tokio::test]
    async fn a_failed_step_ends_the_loop_with_its_error() -> anyhow::Result<()> {
        let (steps, seen) = scripted(vec![
            Ok(StepFlow::Continue),
            Err(anyhow::anyhow!("submit failed")),
            Ok(StepFlow::Finish(Duration::ZERO)),
        ]);
        let state = state_at(KickStep::SubmitKick).await?;

        let result = drive_steps(state, async { Ok(steps) }, Duration::ZERO).await;

        let error = result
            .err()
            .ok_or_else(|| anyhow::anyhow!("the loop succeeded"))?;
        assert_eq!(error.to_string(), "submit failed");
        assert_eq!(seen_steps(&seen)?.len(), 2);
        Ok(())
    }

    /// A failed set-up ends the task with its error.
    #[tokio::test]
    async fn a_failed_setup_ends_the_task_with_its_error() -> anyhow::Result<()> {
        let state = state_at(KickStep::ExportState).await?;
        let steps = async { Err::<Scripted, _>(anyhow::anyhow!("no auth")) };

        let result = drive_steps(state, steps, Duration::ZERO).await;

        let error = result
            .err()
            .ok_or_else(|| anyhow::anyhow!("the loop succeeded"))?;
        assert_eq!(error.to_string(), "no auth");
        Ok(())
    }
}
