use std::{collections::HashSet, sync::Arc};

use anyhow::Context;
use sqlx::SqlitePool;
use tokio::time::Duration;

use super::{
    ChangeThresholdConfig, ChangeThresholdStep,
    steps::{create_proposals, export_state, submit_change},
};
use crate::{
    config::{NetworkConfig, NodeConfig},
    error::Result,
    noise::server::{ActiveWorkflow, NoiseServer},
    server::{WorkflowInstance, peer_status::LastSeen},
    utils,
    workflow::{
        CoordinatorSteps, StepFlow, run_coordinator,
        signature_pairs::{peers_without_artifact, save_signature_pairs},
        state::WorkflowState,
        storage::{WorkflowStorage, artifact_kinds},
        topology::retire_legacy_keys_for_run,
    },
};

/// Run the change-threshold workflow on this node as its coordinator, until the
/// run completes or fails.
///
/// # Errors
///
/// Returns an error if the Noise key file cannot be read, or if a resumed run's
/// saved proposals are missing. Returns an error if a step fails, for example a
/// Canton Admin API call or a read or write of the run's stored artefacts.
/// Returns an error if the requested thresholds do not fit the live topology.
/// Returns an error if the peers the run waits on give up or go silent, or if
/// the workflow task panics.
pub async fn start_coordinator(
    node_config: NodeConfig,
    network_config: NetworkConfig,
    change_config: ChangeThresholdConfig,
    db: SqlitePool,
    last_seen: LastSeen,
    instance: Arc<WorkflowInstance>,
) -> Result {
    tracing::info!("Initializing Noise server...");

    // Every remaining party member signs — no exclusions.
    let server = NoiseServer::new(
        node_config.clone(),
        network_config.clone(),
        db.clone(),
        change_config.instance_name.clone(),
        ChangeThresholdStep::WaitingForPeers,
        None,
        last_seen,
    )
    .await?;

    let steps = ChangeThresholdSteps {
        instance_name: change_config.instance_name.clone(),
        instance: instance.clone(),
        node_config,
        change_config,
        db,
        completed_steps: HashSet::new(),
    };
    run_coordinator(server, ActiveWorkflow::ChangeThreshold, instance, async {
        Ok(steps)
    })
    .await
}

/// The change-threshold coordinator's work at each step.
struct ChangeThresholdSteps {
    node_config: NodeConfig,
    change_config: ChangeThresholdConfig,
    db: SqlitePool,
    instance_name: String,
    instance: Arc<WorkflowInstance>,
    /// The steps this node has run that it must not run again.
    completed_steps: HashSet<ChangeThresholdStep>,
}

impl CoordinatorSteps<ChangeThresholdStep> for ChangeThresholdSteps {
    async fn run_step(
        &mut self,
        workflow_state: &WorkflowState<ChangeThresholdStep>,
        current_step: ChangeThresholdStep,
    ) -> Result<StepFlow> {
        tracing::debug!("Coordinator in step: {current_step:?}");

        match current_step {
            ChangeThresholdStep::WaitingForPeers => Ok(StepFlow::Idle),
            ChangeThresholdStep::ExportState => {
                if !self
                    .completed_steps
                    .contains(&ChangeThresholdStep::ExportState)
                {
                    tracing::info!("Coordinator executing: Export state");
                    export_state(
                        &self.node_config,
                        &self.db,
                        &self.instance_name,
                        &self.change_config,
                    )
                    .await?;
                    self.completed_steps
                        .insert(ChangeThresholdStep::ExportState);
                    workflow_state.advance_step().await;
                }
                Ok(StepFlow::Idle)
            }
            ChangeThresholdStep::CreateProposals => {
                tracing::info!("Coordinator executing: Create proposals");
                create_proposals(
                    &self.node_config,
                    &self.db,
                    &self.instance_name,
                    &self.change_config,
                )
                .await?;

                // Load proposals to send to peers with the
                // SignChangeThreshold command. Combine config + DNS +
                // P2P into a single length-prefixed payload (decoded as
                // 3 items by the peer).
                let dns_data = self
                    .db
                    .read_artifact(
                        &self.instance_name,
                        artifact_kinds::CHANGE_THRESHOLD_DNS_PROPOSAL,
                        None,
                    )
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "CHANGE_THRESHOLD_DNS_PROPOSAL artifact missing after CreateProposals"
                        )
                    })?;
                let p2p_data = self
                    .db
                    .read_artifact(
                        &self.instance_name,
                        artifact_kinds::CHANGE_THRESHOLD_P2P_PROPOSAL,
                        None,
                    )
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "CHANGE_THRESHOLD_P2P_PROPOSAL artifact missing after CreateProposals"
                        )
                    })?;

                let config_data = serde_json::to_vec(&self.change_config)
                    .context("Failed to serialize change-threshold config")?;

                let payload = utils::encode_length_prefixed(&[&config_data, &dns_data, &p2p_data]);
                workflow_state.set_command_payload(payload).await;
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            ChangeThresholdStep::SignProposals => Ok(StepFlow::Idle),
            ChangeThresholdStep::Submit => {
                tracing::info!("Coordinator executing: Submit change-threshold");

                submit_signed_change(
                    workflow_state,
                    &self.instance,
                    &self.node_config,
                    &self.db,
                    &self.instance_name,
                    &self.change_config,
                )
                .await?;
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            ChangeThresholdStep::RetireLegacyKeys => {
                retire_legacy_keys_for_run(
                    &self.node_config,
                    &self.db,
                    &self.instance,
                    &self.change_config.decentralized_party_id,
                )
                .await?;
                workflow_state.advance_step().await;
                Ok(StepFlow::Continue)
            }
            ChangeThresholdStep::Complete => {
                tracing::info!("Change-threshold workflow complete!");
                tracing::debug!("Waiting for peers to receive Disconnect command...");
                Ok(StepFlow::Finish(Duration::from_secs(2)))
            }
        }
    }
}

/// The `Submit` step: check the peer signatures, then submit to the synchronizer.
async fn submit_signed_change(
    workflow_state: &WorkflowState<ChangeThresholdStep>,
    instance: &WorkflowInstance,
    node_config: &NodeConfig,
    storage: &SqlitePool,
    instance_name: &str,
    change_config: &ChangeThresholdConfig,
) -> Result {
    prepare_signatures(workflow_state, storage, instance_name).await?;
    crate::workflow::write_topology(
        storage,
        instance,
        submit_change(node_config, storage, instance_name, change_config),
    )
    .await
}

/// Rebuild the per-peer signature artifacts, then refuse to submit unless every
/// expected peer has both a DNS and a P2P signature.
///
/// Every remaining member signs a change-threshold run. The check uses the
/// expected set because advancing the signing step clears the completed set.
async fn prepare_signatures(
    workflow_state: &WorkflowState<ChangeThresholdStep>,
    storage: &SqlitePool,
    instance_name: &str,
) -> Result {
    save_signature_pairs(
        storage,
        instance_name,
        artifact_kinds::CHANGE_THRESHOLD_SIGNATURE_UPLOAD,
        artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
        artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
    )
    .await?;

    let missing_dns = peers_without_artifact(
        workflow_state,
        storage,
        instance_name,
        artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
    )
    .await?;
    let missing_p2p = peers_without_artifact(
        workflow_state,
        storage,
        instance_name,
        artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
    )
    .await?;
    if !missing_dns.is_empty() || !missing_p2p.is_empty() {
        let show = |peers: &[String]| {
            if peers.is_empty() {
                "none".to_string()
            } else {
                format!("{peers:?}")
            }
        };
        let (missing_dns, missing_p2p) = (show(&missing_dns), show(&missing_p2p));
        anyhow::bail!(
            "Change-threshold cannot submit. Peers without a signed DNS proposal: \
             {missing_dns}. Peers without a signed P2P proposal: {missing_p2p}. \
             A coordinator restart under an older version can lose peer signatures, \
             and the peers do not send them again. Start a fresh change-threshold run."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        canton_id::{CantonId, NAMESPACE_LENGTH, Namespace},
        db::MIGRATOR,
    };

    fn peer(n: u8) -> CantonId {
        CantonId::new(format!("p{n}"), Namespace::new([n; NAMESPACE_LENGTH]))
    }

    async fn insert_run(pool: &SqlitePool, name: &str) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO workflow_runs (
                 instance_name, kind, role, status, current_step, step_index, step_total,
                 config_json, expected_peers_json, completed_peers_json,
                 created_at, updated_at
             ) VALUES (?, 'ChangeThreshold', 'Coordinator', 'inprogress', 'Submit',
                       4, 7, '{}', '[]', '[]', 0, 0)",
        )
        .bind(name)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// A coordinator resumed at `Submit`: advancing cleared the completed set.
    fn resumed_state(
        pool: &SqlitePool,
        expected: Vec<CantonId>,
    ) -> Arc<WorkflowState<ChangeThresholdStep>> {
        WorkflowState::from_persisted(
            pool.clone(),
            "run-1".into(),
            ChangeThresholdStep::Submit,
            expected,
            vec![],
            None,
        )
    }

    async fn write(
        pool: &SqlitePool,
        kind: &str,
        peer: &CantonId,
        data: &[u8],
    ) -> anyhow::Result<()> {
        pool.write_artifact("run-1", kind, Some(&peer.to_string()), data)
            .await?;
        Ok(())
    }

    async fn write_pair(pool: &SqlitePool, peer: &CantonId) -> anyhow::Result<()> {
        write(
            pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            peer,
            b"dns",
        )
        .await?;
        write(
            pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
            peer,
            b"p2p",
        )
        .await
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn missing_artifacts_stop_the_submit_and_name_every_peer(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("a run with no peer signatures must not submit")
            .to_string();

        for p in [peer(1), peer(2)] {
            let p = p.to_string();
            assert_eq!(message.matches(&p).count(), 2, "{message}");
        }
        assert!(message.contains("fresh change-threshold run"), "{message}");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dns_without_its_p2p_stops_the_submit(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);
        write_pair(&pool, &peer(1)).await?;
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(2),
            b"dns",
        )
        .await?;

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("a partial pair must not submit")
            .to_string();

        assert!(
            message.contains("without a signed DNS proposal: none"),
            "{message}"
        );
        assert!(
            message.contains(&format!(
                "without a signed P2P proposal: [\"{peer}\"]",
                peer = peer(2)
            )),
            "{message}"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_p2p_without_its_dns_stops_the_submit(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1)]);
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
            &peer(1),
            b"p2p",
        )
        .await?;

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("a partial pair must not submit")
            .to_string();

        assert!(
            message.contains(&format!(
                "without a signed DNS proposal: [\"{peer}\"]",
                peer = peer(1)
            )),
            "{message}"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_missing_peer_stops_a_run_that_has_other_pairs(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);
        write_pair(&pool, &peer(1)).await?;

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("a peer with no signatures must not submit")
            .to_string();

        assert!(message.contains(&peer(2).to_string()), "{message}");
        assert!(!message.contains(&peer(1).to_string()), "{message}");
        Ok(())
    }

    /// An older binary already wrote the split artifacts and kept no upload.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn complete_legacy_split_artifacts_pass(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);
        for p in [peer(1), peer(2)] {
            write_pair(&pool, &p).await?;
        }

        prepare_signatures(&state, &pool, "run-1").await
    }

    /// The restart can land between the two output writes of the split.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn durable_combined_uploads_rebuild_both_artifacts_after_a_restart(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);
        // varint(len)||bytes twice: the DNS signature, then the P2P signature.
        for (p, combined) in [(peer(1), [1, 11, 1, 22]), (peer(2), [1, 33, 1, 44])] {
            write(
                &pool,
                artifact_kinds::CHANGE_THRESHOLD_SIGNATURE_UPLOAD,
                &p,
                &combined,
            )
            .await?;
        }
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(1),
            &[1, 11],
        )
        .await?;

        prepare_signatures(&state, &pool, "run-1").await?;

        for (p, dns, p2p) in [(peer(1), [1, 11], [1, 22]), (peer(2), [1, 33], [1, 44])] {
            let key = p.to_string();
            let read = |kind| pool.read_artifact("run-1", kind, Some(&key));
            assert_eq!(
                read(artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS).await?,
                Some(dns.to_vec())
            );
            assert_eq!(
                read(artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P).await?,
                Some(p2p.to_vec())
            );
        }
        Ok(())
    }

    /// The `Submit` step must stop on the guard error. A default node config has
    /// no reachable Canton, so a run that got past the guard would fail with a
    /// connection error instead.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_submit_step_stops_on_a_missing_peer_before_reaching_canton(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1)]);
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(1),
            b"dns",
        )
        .await?;
        let change_config = ChangeThresholdConfig::new(peer(9), 2, None, 3, "run-1".into());

        let instance = WorkflowInstance::new(
            "run-1".to_string(),
            crate::server::WorkflowKind::ChangeThreshold,
            crate::server::WorkflowRole::Coordinator,
        );
        let message = submit_signed_change(
            &state,
            &instance,
            &NodeConfig::default(),
            &pool,
            "run-1",
            &change_config,
        )
        .await
        .expect_err("a missing P2P signature must stop the submit")
        .to_string();

        assert!(
            message.contains("Change-threshold cannot submit"),
            "{message}"
        );
        assert!(message.contains(&peer(1).to_string()), "{message}");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn zero_expected_peers_pass_without_artifacts(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![]);

        prepare_signatures(&state, &pool, "run-1").await
    }

    /// A completed peer is no proof of a stored signature.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn completed_peers_without_artifacts_stop_the_submit(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = WorkflowState::from_persisted(
            pool.clone(),
            "run-1".into(),
            ChangeThresholdStep::Submit,
            vec![peer(1), peer(2)],
            vec![peer(1), peer(2)],
            None,
        );

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("completed peers without signatures must not submit")
            .to_string();

        assert!(message.contains(&peer(1).to_string()), "{message}");
        assert!(message.contains(&peer(2).to_string()), "{message}");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_non_expected_peer_pair_does_not_cover_a_missing_peer(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1)]);
        write_pair(&pool, &peer(3)).await?;

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("a stranger's pair must not stand in for an expected peer")
            .to_string();

        let expected = format!("[\"{peer}\"]", peer = peer(1));
        assert!(
            message.contains(&format!("without a signed DNS proposal: {expected}")),
            "{message}"
        );
        assert!(
            message.contains(&format!("without a signed P2P proposal: {expected}")),
            "{message}"
        );
        assert!(!message.contains(&peer(3).to_string()), "{message}");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_pair_from_another_run_does_not_count(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        insert_run(&pool, "run-2").await?;
        let state = resumed_state(&pool, vec![peer(1)]);
        let key = peer(1).to_string();
        for kind in [
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
        ] {
            pool.write_artifact("run-2", kind, Some(&key), b"sig")
                .await?;
        }

        let message = prepare_signatures(&state, &pool, "run-1")
            .await
            .expect_err("another run's signatures must not submit this run")
            .to_string();

        assert_eq!(message.matches(&key).count(), 2, "{message}");
        Ok(())
    }

    /// Complete split artifacts do not excuse a combined upload that cannot split.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_corrupt_combined_upload_stops_the_submit(pool: SqlitePool) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1)]);
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(1),
            &[1, 11],
        )
        .await?;
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
            &peer(1),
            &[1, 22],
        )
        .await?;
        // The DNS length claims five bytes, but only one follows.
        write(
            &pool,
            artifact_kinds::CHANGE_THRESHOLD_SIGNATURE_UPLOAD,
            &peer(1),
            &[5, 11],
        )
        .await?;

        let message = format!(
            "{error:#}",
            error = prepare_signatures(&state, &pool, "run-1")
                .await
                .expect_err("a corrupt upload must not submit")
        );

        assert!(message.contains("Failed to split"), "{message}");
        assert!(message.contains(&peer(1).to_string()), "{message}");
        Ok(())
    }

    /// The durable upload is the source of truth over older split artifacts.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_durable_upload_replaces_stale_split_artifacts(
        pool: SqlitePool,
    ) -> anyhow::Result<()> {
        insert_run(&pool, "run-1").await?;
        let state = resumed_state(&pool, vec![peer(1), peer(2)]);
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(1),
            &[1, 99],
        )
        .await?;
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
            &peer(1),
            &[1, 98],
        )
        .await?;
        write(
            &pool,
            artifact_kinds::CHANGE_THRESHOLD_SIGNATURE_UPLOAD,
            &peer(1),
            &[1, 11, 1, 22],
        )
        .await?;
        // peer(2) is a legacy peer with split artifacts only.
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS,
            &peer(2),
            &[1, 33],
        )
        .await?;
        write(
            &pool,
            artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P,
            &peer(2),
            &[1, 44],
        )
        .await?;

        prepare_signatures(&state, &pool, "run-1").await?;

        for (p, dns, p2p) in [(peer(1), [1, 11], [1, 22]), (peer(2), [1, 33], [1, 44])] {
            let key = p.to_string();
            let read = |kind| pool.read_artifact("run-1", kind, Some(&key));
            assert_eq!(
                read(artifact_kinds::SIGNED_CHANGE_THRESHOLD_DNS).await?,
                Some(dns.to_vec())
            );
            assert_eq!(
                read(artifact_kinds::SIGNED_CHANGE_THRESHOLD_P2P).await?,
                Some(p2p.to_vec())
            );
        }
        Ok(())
    }
}
