use std::{collections::HashSet, sync::Arc};

use anyhow::Context;
use tokio::time::Duration;

use super::{
    KickConfig, KickStep,
    steps::{create_proposals, export_state, prune_cached_membership, submit_kick},
};
use crate::{
    config::{NetworkConfig, NodeConfig},
    error::Result,
    noise::server::{ActiveWorkflow, NoiseServer},
    server::{WorkflowInstance, peer_status::LastSeen},
    utils,
    workflow::{
        CoordinatorSteps, StepFlow, run_coordinator,
        signature_pairs::save_signature_pairs,
        state::WorkflowState,
        storage::{WorkflowStorage, artifact_kinds},
        topology::retire_legacy_keys_for_run,
        write_topology,
    },
};

/// Run the kick workflow as the coordinator until it completes or fails.
///
/// # Errors
///
/// Returns an error if the Noise key file cannot be loaded, or if a resumed
/// run's saved proposals are missing. Returns an error if a kick step fails: a
/// Canton Admin API call, an artefact read or write, or a proposal check.
/// Returns an error if the peers it still waits on give up or go silent, or if
/// the workflow task panics. A failed prune of the cached membership is only
/// logged.
pub async fn start_coordinator(
    node_config: NodeConfig,
    network_config: NetworkConfig,
    kick_config: KickConfig,
    db: sqlx::SqlitePool,
    last_seen: LastSeen,
    instance: Arc<WorkflowInstance>,
) -> Result {
    tracing::info!("Initializing Noise server...");

    // Exclude the participant being kicked from peers
    let excluded_participants = kick_config
        .participant_id
        .iter()
        .map(ToString::to_string)
        .collect();

    let server = NoiseServer::new(
        node_config.clone(),
        network_config.clone(),
        db.clone(),
        kick_config.instance_name.clone(),
        KickStep::WaitingForPeers,
        Some(excluded_participants),
        last_seen,
    )
    .await?;

    let steps = KickSteps {
        instance_name: kick_config.instance_name.clone(),
        instance: instance.clone(),
        node_config,
        kick_config,
        db,
        completed_steps: HashSet::new(),
    };
    run_coordinator(server, ActiveWorkflow::Kick, instance, async { Ok(steps) }).await
}

/// The kick coordinator's work at each step.
struct KickSteps {
    node_config: NodeConfig,
    kick_config: KickConfig,
    db: sqlx::SqlitePool,
    instance_name: String,
    instance: Arc<WorkflowInstance>,
    /// The steps this node has run that it must not run again.
    completed_steps: HashSet<KickStep>,
}

impl CoordinatorSteps<KickStep> for KickSteps {
    async fn run_step(
        &mut self,
        workflow_state: &WorkflowState<KickStep>,
        current_step: KickStep,
    ) -> Result<StepFlow> {
        tracing::debug!("Coordinator in step: {current_step:?}");

        match current_step {
            KickStep::WaitingForPeers => Ok(StepFlow::Idle),
            KickStep::ExportState => {
                if !self.completed_steps.contains(&KickStep::ExportState) {
                    tracing::info!("Coordinator executing: Export state");
                    export_state(
                        &self.node_config,
                        &self.db,
                        &self.instance_name,
                        &self.kick_config,
                    )
                    .await?;
                    self.completed_steps.insert(KickStep::ExportState);
                    workflow_state.advance_step().await;
                }
                Ok(StepFlow::Idle)
            }
            KickStep::CreateProposals => {
                tracing::info!("Coordinator executing: Create proposals");
                create_proposals(
                    &self.node_config,
                    &self.db,
                    &self.instance_name,
                    &self.kick_config,
                )
                .await?;

                // Load kick proposals to send to peers with SignKick command.
                // Combine kick config + DNS and P2P kick proposals into a single
                // length-prefixed payload (decoded as 3 items by the peer).
                let dns_data = self
                    .db
                    .read_artifact(&self.instance_name, artifact_kinds::KICK_DNS_PROPOSAL, None)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("KICK_DNS_PROPOSAL artifact missing after CreateProposals")
                    })?;
                let p2p_data = self
                    .db
                    .read_artifact(&self.instance_name, artifact_kinds::KICK_P2P_PROPOSAL, None)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("KICK_P2P_PROPOSAL artifact missing after CreateProposals")
                    })?;

                let config_data = serde_json::to_vec(&self.kick_config)
                    .context("Failed to serialize kick config")?;

                let payload = utils::encode_length_prefixed(&[&config_data, &dns_data, &p2p_data]);
                workflow_state.set_command_payload(payload).await;
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            KickStep::SignProposals => Ok(StepFlow::Idle),
            KickStep::SubmitKick => {
                tracing::info!("Coordinator executing: Submit kick");

                save_signature_pairs(
                    &self.db,
                    &self.instance_name,
                    artifact_kinds::KICK_SIGNATURE_UPLOAD,
                    artifact_kinds::SIGNED_KICK_DNS,
                    artifact_kinds::SIGNED_KICK_P2P,
                )
                .await?;

                let (confirmed_version, confirmed_thresholds) = write_topology(
                    &self.db,
                    &self.instance,
                    submit_kick(&self.node_config, &self.db, &self.instance_name),
                )
                .await?;
                // Deliberately not fatal. The kick is durable at this
                // point, so failing the step would leave the workflow
                // on SubmitKick and a resume would resubmit the same
                // topology transactions. A stale cache is recoverable
                // by the next /decentralized-parties refresh; a
                // rewound kick is not.
                if let Err(e) = prune_cached_membership(
                    &self.db,
                    &self.kick_config.decentralized_party_id,
                    self.kick_config.participant_id.as_ref(),
                    &self.kick_config.namespace_fingerprint,
                    confirmed_version,
                    confirmed_thresholds,
                )
                .await
                {
                    tracing::warn!(
                        "Kick submitted but pruning owner key {fingerprint} ({participant_id:?}) from cached \
                         membership failed: {e}. Refresh /decentralized-parties before \
                         re-adding it.",
                        fingerprint = self.kick_config.namespace_fingerprint,
                        participant_id = self.kick_config.participant_id
                    );
                }
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            KickStep::RetireLegacyKeys => {
                retire_legacy_keys_for_run(
                    &self.node_config,
                    &self.db,
                    &self.instance,
                    &self.kick_config.decentralized_party_id,
                )
                .await?;
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            KickStep::Complete => {
                tracing::info!("Kick workflow complete!");
                tracing::debug!("Waiting for peers to receive Disconnect command...");
                Ok(StepFlow::Finish(Duration::from_secs(2)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Duration};

    use sqlx::SqlitePool;
    use tokio::{sync::RwLock, task::JoinHandle};

    use super::*;
    use crate::{
        canton_id::{CantonId, NAMESPACE_LENGTH, Namespace},
        db::MIGRATOR,
        noise::NoiseKeypair,
        server::{WorkflowKind, WorkflowRole},
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode},
        },
        workflow::state::WorkflowStep,
    };

    const RUN: &str = "kick-run";

    /// Bounds a wait that only a failing run reaches.
    const FAIL_AFTER: Duration = Duration::from_secs(10);

    /// A coordinator for a kick that waits at the legacy key retirement, the
    /// first step that writes topology. `fake` holds the party that retirement
    /// would change.
    struct KickAtRetirement {
        fake: FakeAdminApi,
        _node: TestNode,
        instance: Arc<WorkflowInstance>,
        driver: JoinHandle<Result>,
    }

    async fn start_kick_at_retirement(db: SqlitePool) -> Result<KickAtRetirement> {
        let fake = FakeAdminApi::start(vec![]).await?;
        let party = CantonId::new("party".to_string(), Namespace::new([7; NAMESPACE_LENGTH]));
        fake.publish_party_awaiting_key_retirement(&party);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        tokio::fs::create_dir_all(node.config.data_dir()).await?;
        NoiseKeypair::generate()
            .save_to_file(node.config.key_file_path())
            .await?;

        let kick_config = KickConfig::new(
            party,
            None,
            "fingerprint".to_string(),
            1,
            None,
            2,
            RUN.to_string(),
        );
        let step = KickStep::RetireLegacyKeys;
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES (?, 'Kick', 'Coordinator', 'inprogress', ?, ?, ?, ?, '[]', '[]', 0, 0)",
        )
        .bind(RUN)
        .bind(step.step_name())
        .bind(step.step_index())
        .bind(KickStep::step_total())
        .bind(serde_json::to_string(&kick_config)?)
        .execute(&db)
        .await?;

        let instance = WorkflowInstance::new(
            RUN.to_string(),
            WorkflowKind::Kick,
            WorkflowRole::Coordinator,
        );
        let driver = tokio::spawn(start_coordinator(
            node.config.clone(),
            NetworkConfig::default(),
            kick_config,
            db,
            Arc::new(RwLock::new(HashMap::new())),
            instance.clone(),
        ));
        // The driver registers the run's Noise handle right after it starts
        // the coordinator loop, which is the loop's first moment to run.
        while instance.active.read().is_ok_and(|active| active.is_none()) {
            tokio::task::yield_now().await;
        }
        Ok(KickAtRetirement {
            fake,
            _node: node,
            instance,
            driver,
        })
    }

    /// Cancelling a run aborts the task that drives it. A kick that is at the
    /// legacy key retirement then must write no topology. Before the loop
    /// stopped with its driver, it went on to sign the removal.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_aborted_kick_run_signs_no_topology(db: SqlitePool) -> Result {
        let run = start_kick_at_retirement(db).await?;

        run.driver.abort();
        assert!(run.driver.await.is_err_and(|e| e.is_cancelled()));
        // The loop holds the only other handle on the run. The count drops to
        // one when the loop stops, so after that no signature can come.
        tokio::time::timeout(FAIL_AFTER, async {
            while Arc::strong_count(&run.instance) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the coordinator loop outlived its aborted run"))?;

        assert!(
            run.fake.authorized().is_empty(),
            "the kick signed topology after its run was aborted"
        );
        Ok(())
    }

    /// The control for the test above: the same run, left alone, signs the
    /// removal. Without it, the quiet window could pass for a loop that never
    /// reached the signing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_kick_run_that_is_not_aborted_signs_the_removal(db: SqlitePool) -> Result {
        let run = start_kick_at_retirement(db).await?;

        tokio::time::timeout(FAIL_AFTER, run.fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the kick never signed the removal"))?;
        run.driver.abort();
        Ok(())
    }

    /// The run's topology write lock is free while the coordinator waits for
    /// the other members to finish the retirement, so the operator can still
    /// cancel then.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_write_lock_is_free_while_the_kick_waits_for_the_other_members(
        db: SqlitePool,
    ) -> Result {
        let run = start_kick_at_retirement(db).await?;
        tokio::time::timeout(FAIL_AFTER, run.fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the kick never signed the removal"))?;

        // The fake keeps the legacy mapping, so the coordinator is now waiting
        // for it to go away. A cancel takes the lock without waiting, so the
        // test holds it to show that nothing else does.
        let lock = tokio::time::timeout(FAIL_AFTER, run.instance.topology_write.lock())
            .await
            .map_err(|_| anyhow::anyhow!("the write lock stayed held after the signing"))?;

        assert!(!run.driver.is_finished(), "the run did not keep waiting");
        drop(lock);
        run.driver.abort();
        Ok(())
    }
}
