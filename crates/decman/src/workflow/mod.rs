pub mod add_party;
pub mod change_threshold;
pub mod contracts;
pub mod dars;
pub mod external_party;
pub mod kick;
pub mod onboarding;
pub mod party_replication;
pub mod proposal_store;
pub mod rotate_key;
pub(crate) mod signature_pairs;
pub mod signing_keys;
pub mod state;
pub mod storage;
pub mod thresholds;
pub mod topology;
pub mod topology_version;
pub mod validation;

#[cfg(test)]
mod peer_retry_tests;

use std::{future::Future, sync::Arc};

use anyhow::Context;
use canton_proto_rs::com::digitalasset::canton::protocol::v30::{
    SignedTopologyTransaction, topology_mapping,
};
use sqlx::SqlitePool;

use crate::{
    auth::WorkflowAuth,
    canton_id::CantonId,
    config::{NetworkConfig, NodeConfig, Peer},
    consts::{
        MAX_CONSECUTIVE_NO_WORKFLOW_POLLS, MAX_CONSECUTIVE_STEP_FAILURES, PEER_SILENCE_LIMIT,
        peer_wait_poll_delay_ms,
    },
    db::schema::{Commitable, SchemaRead, SchemaWrite},
    error::Result,
    noise::{MessageType, NoiseError, client::NoiseClient, is_transient, server::ActiveWorkflow},
    server::{
        DeclineInvitationPayload, WorkflowInstance, WorkflowKind, WorkflowProgress,
        peer_status::LastSeen,
    },
    utils,
    workflow::{
        dars::peer::{DarPull, PullRefused, in_invitation_order},
        state::WorkflowStep,
        storage::{WorkflowStorage, artifact_kinds},
        validation::PeerExpectations,
    },
};

pub use add_party::{AddPartyConfig, AddPartyStep};
pub use change_threshold::{ChangeThresholdConfig, ChangeThresholdStep};
pub use contracts::{ContractsConfig, ContractsStep};
pub use dars::{DarListing, DarsConfig, DarsStep, bundle_of};
pub use kick::{KickConfig, KickStep};
pub use onboarding::{OnboardingConfig, OnboardingStep};
pub use rotate_key::{RotateKeyConfig, RotateKeyStep};
pub use state::WorkflowState;

/// Workflow types that can be run
#[derive(Clone, Copy, Debug)]
pub enum WorkflowType {
    Onboarding,
    Contracts,
    Dars,
    Kick,
    AddParty,
    ChangeThreshold,
    RotateKey,
}

/// Result from a coordinator workflow, optionally containing the created party ID
pub struct CoordinatorResult {
    /// The created dec party ID (only set for onboarding workflows)
    pub created_party_id: Option<CantonId>,
}

/// Start a coordinator workflow (called when this node initiates the workflow from UI)
#[allow(clippy::too_many_arguments)]
pub async fn start_coordinator(
    node_config: NodeConfig,
    db: SqlitePool,
    workflow_type: WorkflowType,
    onboarding_config: Option<OnboardingConfig>,
    kick_config: Option<KickConfig>,
    contracts_config: Option<ContractsConfig>,
    dars_config: Option<DarsConfig>,
    add_party_config: Option<AddPartyConfig>,
    change_threshold_config: Option<ChangeThresholdConfig>,
    rotate_key_config: Option<RotateKeyConfig>,
    workflow_auth: Option<WorkflowAuth>,
    last_seen: LastSeen,
    instance: Arc<WorkflowInstance>,
) -> Result<CoordinatorResult> {
    tracing::info!("Loading peers from database...");
    let network_config = NetworkConfig::from_peers(db.get_all_peers().await?);

    tracing::info!("Starting {workflow_type:?} workflow as COORDINATOR");

    match workflow_type {
        WorkflowType::Onboarding => {
            let config = onboarding_config.ok_or_else(|| {
                anyhow::anyhow!("OnboardingConfig is required for Onboarding workflow")
            })?;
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
        WorkflowType::Contracts => {
            let config = contracts_config.ok_or_else(|| {
                anyhow::anyhow!("ContractsConfig is required for Contracts workflow")
            })?;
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
        WorkflowType::Dars => {
            let config = dars_config
                .ok_or_else(|| anyhow::anyhow!("DarsConfig is required for Dars workflow"))?;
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
        WorkflowType::Kick => {
            let config = kick_config
                .ok_or_else(|| anyhow::anyhow!("KickConfig is required for Kick workflow"))?;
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
        WorkflowType::AddParty => {
            let config = add_party_config.ok_or_else(|| {
                anyhow::anyhow!("AddPartyConfig is required for AddParty workflow")
            })?;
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
        WorkflowType::ChangeThreshold => {
            let config = change_threshold_config.ok_or_else(|| {
                anyhow::anyhow!("ChangeThresholdConfig is required for ChangeThreshold workflow")
            })?;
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
        WorkflowType::RotateKey => {
            let config = rotate_key_config.ok_or_else(|| {
                anyhow::anyhow!("RotateKeyConfig is required for RotateKey workflow")
            })?;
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
        "Run {instance_name} is {}, not in progress; refusing to write topology",
        run.status
    );
    Ok(())
}

/// Whether this node's own row for a peer run says `Cancelled`. A missing row
/// answers no. Only a coordinator's `CancelInvite` sets this status on a peer.
///
/// # Errors
///
/// Errors when the row cannot be read.
pub(crate) async fn peer_run_is_cancelled(db: &SqlitePool, instance_name: &str) -> Result<bool> {
    let run = SchemaRead::get_workflow_run(db, instance_name).await?;
    Ok(run.is_some_and(|run| run.status == WorkflowProgress::Cancelled))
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

/// Start node in peer mode (client)
/// Called when this node receives a workflow invite from the coordinator.
///
/// `instance_name` is the local peer-side `workflow_runs` row's primary
/// key — accept_invitation creates the row with a synthetic name (e.g.
/// `peer-onboarding-<pubkey>-<ts>`) and we use that same name for every
/// `workflow_artifacts` write, so the FK constraint to `workflow_runs` is
/// satisfied. The coordinator's logical instance_name (carried in
/// OnboardingConfig/ContractsConfig/KickConfig payloads) is the coordinator's
/// own primary key on its DB and is not used for storage on the peer side.
pub async fn start_peer(
    node_config: NodeConfig,
    coordinator: Peer,
    db: SqlitePool,
    instance_name: String,
    coordinator_instance: String,
    workflow_auth: Option<WorkflowAuth>,
) -> Result {
    tracing::info!(
        "Initializing Noise client to connect to coordinator {}...",
        coordinator.participant_id
    );

    // The invitation the operator accepted, read back before the first
    // command arrives. Every payload this loop is asked to act on is checked
    // against it, so a coordinator cannot widen the run beyond what was
    // agreed. Without it the peer cannot tell what it consented to, so the
    // run fails rather than signing blind.
    let coordinator_id = coordinator.participant_id.clone();
    let expectations =
        PeerExpectations::load(&db, &instance_name, &node_config, &coordinator_id).await?;
    let dar_pull = DarPull::new(
        &coordinator,
        &coordinator_instance,
        &expectations.dar_filenames,
        &expectations.dar_hashes,
    );

    let client = NoiseClient::new(
        node_config.clone(),
        coordinator,
        coordinator_instance.clone(),
    )
    .await?;

    tracing::info!("Noise client initialized, entering command polling loop");

    let kind = expectations.kind;
    let reporter = client.clone();
    // A refused pull is reported like any failure of the run.
    let result = match dar_pull {
        Ok(dar_pull) => {
            run_peer(
                node_config,
                client,
                db,
                instance_name,
                expectations,
                dar_pull,
                workflow_auth,
            )
            .await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = &result {
        let report = DeclineInvitationPayload {
            kind,
            reason: Some(format!("{e:#}")),
            workflow_instance: (!coordinator_instance.is_empty()).then_some(coordinator_instance),
            abandoned: true,
        };
        tokio::spawn(report_departure(reporter, report));
    }
    result
}

/// Poll the coordinator and execute its commands until it disconnects this
/// peer, or until a failure ends the run.
async fn run_peer(
    node_config: NodeConfig,
    client: NoiseClient,
    db: SqlitePool,
    instance_name: String,
    expectations: PeerExpectations,
    dar_pull: Option<DarPull>,
    workflow_auth: Option<WorkflowAuth>,
) -> Result {
    let peer_kind = expectations.kind;
    if peer_kind == WorkflowKind::AddParty {
        let mut attempts = 0;
        let response = loop {
            match client
                .send_message(&crate::noise::Message::new_empty(MessageType::Health))
                .await
            {
                Ok(response) => break response,
                Err(error) => {
                    attempts += 1;
                    if attempts >= 3 {
                        return Err(error.into());
                    }
                    tracing::warn!(%error, attempts, "Retrying coordinator capability probe");
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                }
            }
        };
        let health = crate::server::health::classify_health_reply(&response);
        anyhow::ensure!(
            health
                .features
                .iter()
                .any(|feature| feature == crate::consts::ADD_PARTY_DISCONNECT_ACK),
            "Coordinator lacks AddParty completion acknowledgement support"
        );
    }

    // A peer that can read each DAR by index leaves the bundle on the
    // coordinator, so the chunked limit applies to one DAR, not the set.
    let left_on_coordinator = dar_pull.as_ref().map(|_| MessageType::UploadDars);

    // Command polling loop
    let mut consecutive_errors = 0;
    let mut consecutive_no_workflow = 0;
    let mut consecutive_step_failures = 0;
    let mut consecutive_upload_failures = 0;
    // A kick refused on stale owner-key records asks the peers for their keys
    // once per run, then checks again.
    let mut refreshed_owner_keys = false;
    loop {
        // Poll coordinator for next command (with payload for commands that need data)
        let message = match client
            .get_next_command_leaving_chunks(left_on_coordinator)
            .await
        {
            Ok(msg) => {
                consecutive_errors = 0; // Reset error count on success
                consecutive_no_workflow = 0;
                msg
            }
            Err(e) => {
                // A 503 means the coordinator is reachable but has no active
                // workflow registered — either it is still resuming after a
                // restart (transient) or its workflow was cancelled / dismissed
                // while we were offline (permanent). The TCP round-trip
                // succeeded, so reset the connection-error count and instead
                // give the coordinator a bounded number of polls to
                // (re-)register before giving up, so a resumed run doesn't poll
                // a dead coordinator forever. The counter resets on any real
                // reply above, so a slow resume rides through.
                if matches!(&e, NoiseError::BadStatusCode(code, _) if code.as_u16() == 503) {
                    if peer_kind == WorkflowKind::AddParty
                        && client.verify_add_party_receipt().await.is_ok()
                    {
                        tracing::info!("Recovered AddParty completion from its durable receipt");
                        break;
                    }
                    consecutive_errors = 0;
                    consecutive_no_workflow += 1;
                    if consecutive_no_workflow >= MAX_CONSECUTIVE_NO_WORKFLOW_POLLS {
                        tracing::error!(
                            "Coordinator reported no active workflow for \
                             {MAX_CONSECUTIVE_NO_WORKFLOW_POLLS} polls; the workflow was \
                             cancelled or dismissed. Aborting."
                        );
                        anyhow::bail!(
                            "Peer failed: coordinator has no active workflow (cancelled or dismissed)"
                        );
                    }
                    tracing::warn!(
                        "Poll {consecutive_no_workflow}/{MAX_CONSECUTIVE_NO_WORKFLOW_POLLS}: \
                         coordinator has no active workflow yet, retrying"
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    continue;
                }

                // The coordinator serves the same payload on every poll, so
                // one above this node's limit never fits. A retry only delays
                // the report.
                if matches!(e, NoiseError::PayloadTooLarge { .. }) {
                    anyhow::bail!("Peer failed on the coordinator's payload: {e}");
                }

                consecutive_errors += 1;

                // Per-attempt failures are WARN, not ERROR — the loop's design
                // is to tolerate transient blips (e.g. coordinator restarting
                // briefly during peer-config reload). Only the final-strike
                // bail is logged at ERROR. This keeps test logs readable when
                // a known restart cycle produces one or two retries that
                // succeed on the next attempt.
                tracing::warn!("Attempt {consecutive_errors}/3: failed to get next command: {e}");

                // If we get multiple connection refused errors in a row,
                // the coordinator has likely shut down or there's a persistent error
                if consecutive_errors >= 3 {
                    tracing::error!(
                        "Failed to communicate with coordinator after 3 attempts. Aborting."
                    );
                    anyhow::bail!(
                        "Peer failed: persistent communication errors with coordinator: {e}"
                    );
                }

                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                continue;
            }
        };

        let command = message.msg_type;
        let payload = message.payload;

        // Keep every failure path on the same counter and backoff policy.
        macro_rules! fail_step {
            ($($reason:tt)*) => {
                retry_peer_step(&mut consecutive_step_failures, command, format!($($reason)*)).await?
            };
        }

        // A cancelled peer run stops here. The coordinator can keep asking for
        // signatures and topology writes after its own cancel or its teardown
        // after a decline, and this node must not sign for a run that the
        // coordinator cancelled. `Wait` and `Disconnect` change nothing. A
        // status that cannot be read counts as a failed step, so the command
        // does not run on a guess.
        if !matches!(command, MessageType::Wait | MessageType::Disconnect) {
            match peer_run_is_cancelled(&db, &instance_name).await {
                Ok(true) => {
                    tracing::info!(
                        "Peer run {instance_name} is cancelled; ignoring {command:?} and stopping"
                    );
                    break;
                }
                Ok(false) => {}
                Err(e) => {
                    fail_step!("Could not read the run status before {command:?}: {e:#}");
                    continue;
                }
            }
        }

        // Only commands that belong to the accepted workflow kind are
        // executed. A Contracts invitation must not become a licence to sign
        // a kick's topology transactions.
        if !command_matches_kind(peer_kind, command) {
            fail_step!(
                "Refusing {command:?}: the accepted invitation is for a {peer_kind:?} workflow"
            );
            continue;
        }

        persist_peer_step(&db, &instance_name, peer_kind, command).await;

        match command {
            MessageType::Wait => {
                tracing::trace!("Received command: Wait");
                // Coordinator says to wait, poll again after delay
                tokio::time::sleep(tokio::time::Duration::from_millis(peer_wait_poll_delay_ms()))
                    .await;
            }
            MessageType::RetireLegacyKeys => {
                if peer_kind == WorkflowKind::AddParty
                    && let Ok(add_config) = decode_add_party_config(&payload)
                {
                    let record = async {
                        expectations.check_dec_party(&add_config.decentralized_party_id)?;
                        expectations.check_new_participant(&add_config.new_participant_id)?;
                        add_party::owner_proof::record_saved(
                            &node_config,
                            &db,
                            &instance_name,
                            &add_config,
                        )
                        .await
                    }
                    .await;
                    if let Err(error) = record {
                        tracing::warn!(%error, "Owner proof was not recorded at completion; refresh remains available");
                    }
                }
                // The target comes from the accepted invitation, never this command's payload.
                let Some(party) = expectations.dec_party_id.as_ref() else {
                    fail_step!("No accepted party for legacy key retirement");
                    continue;
                };
                // A failure retries like any other step. Ending the run here
                // would skip RecordKey, and this node would keep the old key
                // on record for the coordinator.
                let retired = async {
                    ensure_run_in_progress(&db, &instance_name).await?;
                    let synchronizer_id = utils::get_synchronizer_id(&node_config).await?;
                    // A cancel can land during a retry backoff, so each
                    // signing attempt reads the row again.
                    topology::retire_legacy_keys_while(
                        &node_config,
                        &synchronizer_id,
                        party,
                        || ensure_run_in_progress(&db, &instance_name),
                    )
                    .await
                }
                .await;
                if let Err(e) = retired {
                    // A cancel during a retry backoff is not a step failure:
                    // counting it would end the run as Failed.
                    if peer_run_is_cancelled(&db, &instance_name)
                        .await
                        .unwrap_or(false)
                    {
                        tracing::info!(
                            "Peer run {instance_name} was cancelled during legacy key retirement"
                        );
                        break;
                    }
                    fail_step!("Failed to retire the legacy key mapping: {e:#}");
                    continue;
                }
                consecutive_step_failures = 0;
                client
                    .send_status(topology::RETIRED_LEGACY_KEYS_STATUS.to_vec())
                    .await?;
            }
            MessageType::Disconnect => {
                if peer_kind == WorkflowKind::AddParty {
                    loop {
                        match client
                            .send_status(add_party::COMPLETION_STATUS.to_vec())
                            .await
                        {
                            Ok(()) => break,
                            Err(error) => {
                                if client.verify_add_party_receipt().await.is_ok() {
                                    break;
                                }
                                fail_step!("Failed to acknowledge AddParty completion: {error}");
                            }
                        }
                    }
                }
                tracing::info!("Received disconnect command, shutting down");
                break;
            }
            MessageType::UploadDars => {
                tracing::info!("Executing: Upload DARs");

                // Decode DAR files from payload and upload directly. Without a
                // payload, the peer reads each DAR the invitation names.
                let mut dar_files = match (&dar_pull, payload.is_empty()) {
                    (Some(pull), true) => match pull.fetch_all(&node_config).await {
                        Ok(files) => files,
                        // The coordinator serves the same DARs on every
                        // attempt, so a retry only delays the report.
                        Err(e) if e.downcast_ref::<PullRefused>().is_some() => {
                            anyhow::bail!("Peer failed on the coordinator's DARs: {e:#}");
                        }
                        Err(e) => {
                            fail_step!("Failed to read the DARs from the coordinator: {e:#}");
                            continue;
                        }
                    },
                    // The invitation does not change, so neither does this.
                    (None, true) if !expectations.dar_filenames.is_empty() => {
                        anyhow::bail!(
                            "Peer failed on the coordinator's DARs: {}",
                            PullRefused::NotPullable
                        );
                    }
                    (None, true) => Vec::new(),
                    (_, false) => match utils::decode_files(&payload) {
                        Ok(files) => files,
                        Err(e) => {
                            fail_step!("Failed to decode DARs from coordinator: {e}");
                            continue;
                        }
                    },
                };

                // Vetting a DAR makes this participant willing to execute its
                // code, so the files must be the ones the operator accepted.
                if let Err(e) = expectations.check_dars(&dar_files) {
                    fail_step!("Refusing the coordinator's DARs: {e}");
                    continue;
                }
                in_invitation_order(&mut dar_files, &expectations.dar_filenames);

                if let Err(e) = contracts::upload_dars_from_bytes(&node_config, dar_files).await {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                if let Err(e) = client.send_status(b"UploadDars completed".to_vec()).await {
                    tracing::error!("Failed to send completion status: {e}");
                }
            }
            MessageType::GenerateKeys => {
                tracing::info!("Executing: Generate keys");
                // Deserialize onboarding config from payload (we still need
                // the prefix for namespace_key_name / daml_key_name; the
                // config's `instance_name` is the coordinator's view and is
                // intentionally unused here).
                let onboarding_config: onboarding::OnboardingConfig =
                    match serde_json::from_slice(&payload) {
                        Ok(config) => config,
                        Err(e) => {
                            fail_step!("Failed to deserialize onboarding config: {e}");
                            continue;
                        }
                    };

                // The prefix names the vault keys this step creates or reuses,
                // so it is pinned before any key material is touched.
                if let Err(e) =
                    expectations.check_onboarding_config(&onboarding_config.party_id_prefix)
                {
                    fail_step!("Refusing the coordinator's onboarding config: {e}");
                    continue;
                }

                if let Err(e) =
                    onboarding::generate_keys(&node_config, &db, &instance_name, &onboarding_config)
                        .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                if let Err(e) = onboarding::peer::send_keys_to_coordinator(
                    &client,
                    &db,
                    &instance_name,
                    &node_config,
                )
                .await
                {
                    tracing::error!("Failed to send keys to coordinator: {e}");
                }
            }
            MessageType::SignDns => {
                tracing::info!("Executing: Sign DNS proposal");
                if payload.is_empty() {
                    fail_step!("No DNS proposal payload received from coordinator");
                    continue;
                }
                match expectations
                    .check_onboarding_dns(&node_config, &db, &instance_name, &payload)
                    .await
                {
                    // Remember the namespace we authorized so the P2P
                    // proposal that follows can be pinned to the same party.
                    Ok(namespace) => {
                        // The P2P proposal is pinned to this namespace in the
                        // next step. Signing DNS without recording it would
                        // leave that cross-check silently disabled, so a write
                        // failure fails the step instead.
                        if let Err(e) = db
                            .write_artifact(
                                &instance_name,
                                artifact_kinds::ACCEPTED_DNS_NAMESPACE,
                                None,
                                namespace.as_bytes(),
                            )
                            .await
                        {
                            fail_step!(
                                "Refusing to sign DNS: the accepted namespace could not be \
                                 recorded, so the P2P cross-check would be lost: {e}"
                            );
                            continue;
                        }
                    }
                    Err(e) => {
                        fail_step!("Refusing the coordinator's DNS proposal: {e}");
                        continue;
                    }
                }
                if let Err(e) =
                    onboarding::sign_dns_proposals(&node_config, &db, &instance_name, &payload)
                        .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    onboarding::peer::send_dns_signature_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;
            }
            MessageType::SignP2p => {
                tracing::info!("Executing: Sign P2P proposals");
                if payload.is_empty() {
                    fail_step!("No P2P proposal payload received from coordinator");
                    continue;
                }
                // Absent means the DNS step ran on a build that did not record
                // the namespace yet — the mixed-version case, which degrades to
                // the prefix check with a warning inside check_onboarding_p2p.
                // A read error is different: it hides whether a namespace was
                // recorded at all, so it fails the step rather than skipping
                // the cross-check.
                let signed_namespace = match db
                    .read_artifact(&instance_name, artifact_kinds::ACCEPTED_DNS_NAMESPACE, None)
                    .await
                {
                    // Nothing recorded is the mixed-version case. Bytes that
                    // are not valid UTF-8 are not: something WAS recorded and
                    // cannot be read back, so treating it as absent would drop
                    // the cross-check on corrupt state.
                    Ok(None) => None,
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(namespace) => Some(namespace),
                        Err(e) => {
                            fail_step!(
                                "Refusing to sign P2P: the recorded DNS namespace is not \
                                 readable, so the cross-check cannot be applied: {e}"
                            );
                            continue;
                        }
                    },
                    Err(e) => {
                        fail_step!(
                            "Refusing to sign P2P: cannot read the DNS namespace this run \
                             accepted, so the cross-check cannot be applied: {e}"
                        );
                        continue;
                    }
                };
                if let Err(e) = expectations
                    .check_onboarding_p2p(
                        &node_config,
                        &db,
                        &instance_name,
                        &payload,
                        signed_namespace.as_deref(),
                    )
                    .await
                {
                    fail_step!("Refusing the coordinator's P2P proposal: {e}");
                    continue;
                }
                if let Err(e) =
                    onboarding::file_key_and_sign_p2p(&node_config, &db, &instance_name, &payload)
                        .await
                {
                    fail_step!("{e:#}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    onboarding::peer::send_p2p_signatures_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;

                // Identity hook (peer side): the SignP2p payload is a
                // SignedTopologyTransaction whose PartyToParticipant mapping
                // carries the resolved dec_party_id in its `party` field. By
                // now the namespace has been signed and submitted by the
                // coordinator, so we can persist this peer's keys +
                // participant id under the dec_party_identity table for use
                // by post-onboarding workflows on this node.
                match extract_party_id_from_p2p_payload(&payload) {
                    Ok(dec_party_id) => {
                        if let Err(e) = db.write_run_party_id(&instance_name, &dec_party_id).await {
                            tracing::error!(
                                "Failed to persist party id {dec_party_id} on peer run: {e}"
                            );
                        }
                        if let Err(e) = onboarding::peer::copy_self_identity_for_party(
                            &db,
                            &instance_name,
                            &node_config,
                            &dec_party_id,
                        )
                        .await
                        {
                            tracing::error!("Failed to copy self identity for {dec_party_id}: {e}");
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to extract dec_party_id from P2P payload: {e}");
                    }
                }
            }
            MessageType::SignSubmissions => {
                tracing::info!("Executing: Sign submissions");

                if payload.is_empty() {
                    fail_step!("No submissions payload received from coordinator");
                    continue;
                }

                // Decode config and files from payload: [config_json, files_payload]
                let items = match utils::decode_length_prefixed(&payload, 2) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignSubmissions payload: {e}");
                        continue;
                    }
                };

                let contracts_config: contracts::ContractsConfig =
                    match serde_json::from_slice(&items[0]) {
                        Ok(config) => config,
                        Err(e) => {
                            fail_step!("Failed to deserialize contracts config: {e}");
                            continue;
                        }
                    };

                let dec_party_id = contracts_config.decentralized_party_id.clone();
                if let Err(e) = expectations.check_dec_party(&dec_party_id) {
                    fail_step!("Refusing the coordinator's contracts config: {e}");
                    continue;
                }

                // Persist the prepared submissions sent by the coordinator into
                // this peer's workflow_artifacts so sign_submissions can
                // read them back via list_artifacts.
                if let Err(e) =
                    save_prepared_submissions_from_payload(&items[1], &db, &instance_name).await
                {
                    fail_step!("Failed to save prepared submissions from coordinator: {e}");
                    continue;
                }

                if let Err(e) = contracts::sign_submissions(
                    &node_config,
                    &db,
                    &instance_name,
                    &dec_party_id,
                    &expectations.contract_intents,
                )
                .await
                {
                    fail_step!("Step execution failed: {e:#}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    contracts::peer::send_submission_signatures_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;
            }
            MessageType::SignKick => {
                tracing::info!("Executing: Sign kick proposals");
                if payload.is_empty() {
                    fail_step!("No kick proposals payload received from coordinator");
                    continue;
                }

                let items = match utils::decode_length_prefixed(&payload, 3) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignKick payload: {e}");
                        continue;
                    }
                };

                let _kick_config: kick::KickConfig = match serde_json::from_slice(&items[0]) {
                    Ok(config) => config,
                    Err(e) => {
                        fail_step!("Failed to deserialize kick config: {e}");
                        continue;
                    }
                };

                let checked = check_with_one_owner_refresh(
                    &mut refreshed_owner_keys,
                    || {
                        expectations.check_party_proposals(
                            &node_config,
                            &db,
                            &instance_name,
                            &items[1],
                            &items[2],
                        )
                    },
                    || async {
                        if let Some(party) = &expectations.dec_party_id {
                            crate::server::refresh_cached_owner_keys(&node_config, &db, party)
                                .await;
                        }
                    },
                )
                .await;
                if let Err(e) = checked {
                    fail_step!(
                        "{node} refuses the coordinator's kick proposals: {e}",
                        node = expectations.self_id
                    );
                    continue;
                }

                let kick_data = utils::encode_length_prefixed(&[&items[1], &items[2]]);
                if let Err(e) =
                    kick::sign_proposals(&node_config, &db, &instance_name, &kick_data).await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    kick::peer::send_kick_signatures_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;
            }
            MessageType::SignChangeThreshold => {
                tracing::info!("Executing: Sign change-threshold proposals");
                if payload.is_empty() {
                    fail_step!("No change-threshold proposals payload received from coordinator");
                    continue;
                }

                let items = match utils::decode_length_prefixed(&payload, 3) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignChangeThreshold payload: {e}");
                        continue;
                    }
                };

                let _change_config: change_threshold::ChangeThresholdConfig =
                    match serde_json::from_slice(&items[0]) {
                        Ok(config) => config,
                        Err(e) => {
                            fail_step!("Failed to deserialize change-threshold config: {e}");
                            continue;
                        }
                    };

                if let Err(e) = expectations
                    .check_party_proposals(&node_config, &db, &instance_name, &items[1], &items[2])
                    .await
                {
                    fail_step!("Refusing the coordinator's change-threshold proposals: {e}");
                    continue;
                }

                let proposal_data = utils::encode_length_prefixed(&[&items[1], &items[2]]);
                if let Err(e) = change_threshold::sign_proposals(
                    &node_config,
                    &db,
                    &instance_name,
                    &proposal_data,
                )
                .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    change_threshold::peer::send_change_threshold_signatures_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;
            }
            MessageType::SignRotateKey => {
                tracing::info!("Executing: Sign rotate-key proposal");
                let items = match utils::decode_length_prefixed(&payload, 2) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignRotateKey payload: {e}");
                        continue;
                    }
                };
                if let Err(e) = serde_json::from_slice::<rotate_key::RotateKeyConfig>(&items[0]) {
                    fail_step!("Failed to deserialize rotate-key config: {e}");
                    continue;
                }
                let new_key = match expectations
                    .check_rotation_proposal(&node_config, &db, &instance_name, &items[1])
                    .await
                {
                    Ok(new_key) => new_key,
                    Err(e) => {
                        fail_step!("Refusing the coordinator's rotate-key proposal: {e}");
                        continue;
                    }
                };
                // RecordKey later records only the key checked here.
                if let Err(e) = db
                    .write_artifact(
                        &instance_name,
                        artifact_kinds::ROTATE_KEY_ACCEPTED_NEW_KEY,
                        None,
                        new_key.as_str().as_bytes(),
                    )
                    .await
                {
                    fail_step!("Failed to record the checked rotation key: {e}");
                    continue;
                }
                if let Err(e) =
                    rotate_key::steps::sign_proposal(&node_config, &db, &instance_name, &items[1])
                        .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                if let Err(e) = rotate_key::peer::send_rotate_key_signatures_to_coordinator(
                    &client,
                    &db,
                    &instance_name,
                    &node_config,
                )
                .await
                {
                    tracing::error!("Failed to send rotate-key signatures to coordinator: {e}");
                }
            }
            MessageType::RecordRotatedKey => {
                tracing::info!("Executing: Record the coordinator's new Daml key");
                // The party, the coordinator and the replaced key all come
                // from the accepted invitation. The payload names the new
                // key, which must be the one this node checked in
                // SignProposal, and which the topology must already carry.
                let accepted = db
                    .read_artifact(
                        &instance_name,
                        artifact_kinds::ROTATE_KEY_ACCEPTED_NEW_KEY,
                        None,
                    )
                    .await;
                let recorded = match (
                    expectations.dec_party_id.as_ref(),
                    expectations.rotated_key.as_ref(),
                    accepted,
                ) {
                    (_, _, Err(e)) => Err(e),
                    (_, _, Ok(None)) => Err(anyhow::anyhow!(
                        "this node checked no proposal of this run, so it records no key"
                    )),
                    (Some(party), Some(rotated_key), Ok(Some(accepted))) => {
                        match (
                            rotate_key::steps::decode_recorded_key(&payload),
                            String::from_utf8(accepted)
                                .map_err(anyhow::Error::from)
                                .and_then(|key| key.parse::<crate::canton_id::Fingerprint>()),
                        ) {
                            (Ok(new_key), Ok(accepted)) => {
                                rotate_key::steps::record_peer_key(
                                    &node_config,
                                    &db,
                                    party,
                                    &expectations.coordinator_id,
                                    (rotated_key, &accepted),
                                    new_key,
                                )
                                .await
                            }
                            (Err(e), _) | (_, Err(e)) => Err(e),
                        }
                    }
                    (_, _, Ok(Some(_))) => Err(anyhow::anyhow!(
                        "the accepted rotate-key invitation names no party or no replaced key"
                    )),
                };
                if let Err(e) = recorded {
                    fail_step!("Failed to record the coordinator's new key: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                client
                    .send_status(rotate_key::RECORDED_KEY_STATUS.to_vec())
                    .await?;
            }
            MessageType::GenerateAddPartyKeys => {
                tracing::info!("Executing: Generate add-party keys");
                let add_party_config = match decode_add_party_config(&payload) {
                    Ok(config) => config,
                    Err(e) => {
                        fail_step!("Failed to deserialize add-party config: {e:#}");
                        continue;
                    }
                };
                // Both the party and the new member are pinned before
                // `is_new_member` reads `new_participant_id` to decide this
                // node's role: naming this peer there would otherwise make it
                // take the new member's part in a run it joined as an existing
                // member.
                if let Err(e) = expectations
                    .check_dec_party(&add_party_config.decentralized_party_id)
                    .and_then(|()| {
                        expectations.check_new_participant(&add_party_config.new_participant_id)
                    })
                {
                    fail_step!("Refusing the coordinator's add-party config: {e}");
                    continue;
                }
                if !is_new_member(&node_config, &add_party_config) {
                    consecutive_step_failures = 0;
                    send_skip_status(&client, "GenerateAddPartyKeys").await;
                    continue;
                }

                let ledger_token = add_party::resolve_ledger_token(
                    &workflow_auth,
                    &add_party_config.decentralized_party_id,
                )
                .await;
                if let Err(e) = add_party::generate_keys(
                    &node_config,
                    &db,
                    &instance_name,
                    &add_party_config,
                    ledger_token.as_deref(),
                )
                .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                if let Err(e) = add_party::peer::send_keys_to_coordinator(
                    &client,
                    &db,
                    &instance_name,
                    &node_config,
                )
                .await
                {
                    tracing::error!("Failed to send add-party keys to coordinator: {e}");
                }
            }
            MessageType::SignAddParty => {
                tracing::info!("Executing: Sign add-party proposals");
                if payload.is_empty() {
                    fail_step!("No add-party proposals payload received from coordinator");
                    continue;
                }

                let items = match utils::decode_length_prefixed(&payload, 3) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignAddParty payload: {e}");
                        continue;
                    }
                };
                let add_party_config = match decode_add_party_config(&items[0]) {
                    Ok(config) => config,
                    Err(e) => {
                        fail_step!("Failed to deserialize add-party config: {e:#}");
                        continue;
                    }
                };

                let add_party_check = async {
                    expectations.check_dec_party(&add_party_config.decentralized_party_id)?;
                    expectations.check_new_participant(&add_party_config.new_participant_id)?;
                    expectations
                        .check_party_proposals(
                            &node_config,
                            &db,
                            &instance_name,
                            &items[1],
                            &items[2],
                        )
                        .await
                }
                .await;
                if let Err(e) = add_party_check {
                    fail_step!("Refusing the coordinator's add-party proposals: {e}");
                    continue;
                }

                if is_new_member(&node_config, &add_party_config)
                    && let Err(e) =
                        party_replication::check_vetted_packages_held(&node_config).await
                {
                    fail_step!("Refusing to sign as the new member: {e:#}");
                    continue;
                }

                let proposal_data = utils::encode_length_prefixed(&[&items[1], &items[2]]);
                if let Err(e) =
                    add_party::sign_proposals(&node_config, &db, &instance_name, &proposal_data)
                        .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                // The new member leaves the synchronizer before its signature can
                // let the coordinator authorize the mapping. From the moment the
                // mapping is effective it receives the party's traffic, and it
                // must not journal any of it until the ACS import has landed.
                // Its own store has to hold the proposal first: disconnected, it
                // will not see the mapping take effect, and the import checks for it.
                if is_new_member(&node_config, &add_party_config)
                    && let Err(e) = async {
                        add_party::peer::wait_for_hosting_proposal(
                            &node_config,
                            &add_party_config.decentralized_party_id,
                        )
                        .await?;
                        party_replication::open_import_window(
                            &node_config,
                            &db,
                            &add_party_config.replication_target(&instance_name),
                        )
                        .await
                    }
                    .await
                {
                    fail_step!("Failed to open the ACS import window: {e:#}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    add_party::peer::send_add_party_signatures_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                        &add_party_config,
                    )
                    .await,
                )
                .await?;

                // Identity hook (new member): same point in the protocol
                // where onboarding peers persist their identity — the party
                // id is authoritative from the config, and the keys were
                // written by GenerateAddPartyKeys.
                if is_new_member(&node_config, &add_party_config)
                    && let Err(e) = onboarding::peer::copy_self_identity_for_party(
                        &db,
                        &instance_name,
                        &node_config,
                        &add_party_config.decentralized_party_id,
                    )
                    .await
                {
                    tracing::error!(
                        "Failed to copy self identity for {party}: {e}",
                        party = add_party_config.decentralized_party_id
                    );
                }
            }
            MessageType::ImportAcs => {
                tracing::info!("Executing: Import party ACS");
                // [config, package_ids]. The snapshot is not in the payload: it
                // is pulled block by block straight into Canton's import, so
                // nothing proportional to the ACS is buffered or stored.
                let items = match utils::decode_length_prefixed(&payload, 2) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode ImportAcs payload: {e}");
                        continue;
                    }
                };
                let add_party_config = match decode_add_party_config(&items[0]) {
                    Ok(config) => config,
                    Err(e) => {
                        fail_step!("Failed to deserialize add-party config: {e:#}");
                        continue;
                    }
                };
                // Both the party and the new member are pinned before
                // `is_new_member` reads `new_participant_id` to decide this
                // node's role: naming this peer there would otherwise make it
                // take the new member's part in a run it joined as an existing
                // member.
                if let Err(e) = expectations
                    .check_dec_party(&add_party_config.decentralized_party_id)
                    .and_then(|()| {
                        expectations.check_new_participant(&add_party_config.new_participant_id)
                    })
                {
                    fail_step!("Refusing the coordinator's ACS import: {e}");
                    continue;
                }
                if !is_new_member(&node_config, &add_party_config) {
                    consecutive_step_failures = 0;
                    send_skip_status(&client, "ImportAcs").await;
                    continue;
                }
                // Newline-joined package ids the party's contracts need; the
                // import preflight checks this participant has them all before
                // it disconnects anything.
                let required_package_ids: Vec<String> = String::from_utf8_lossy(&items[1])
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect();

                let step_result = party_replication::import_party_acs(
                    &node_config,
                    &db,
                    &add_party_config.replication_target(&instance_name),
                    &required_package_ids,
                    party_replication::TransferSource::Coordinator,
                    |seq| {
                        let client = &client;
                        async move { client.request_next_acs_block(seq).await.map_err(Into::into) }
                    },
                )
                .await;

                // The import owns its retries and runs them inside one disconnect
                // window. Retrying the step here would reconnect the participant
                // between attempts, which replays the ACS journal — so a failure
                // that reaches this point ends the peer.
                if let Err(e) = step_result {
                    anyhow::bail!("Aborting peer: the ACS import failed: {e:#}");
                }
                consecutive_step_failures = 0;
                if let Err(e) = client.send_status(b"ImportAcs completed".to_vec()).await {
                    tracing::error!("Failed to send completion status: {e}");
                }
            }
            MessageType::ClearOnboardingFlag => {
                tracing::info!("Executing: Clear onboarding flag");
                let add_party_config = match decode_add_party_config(&payload) {
                    Ok(config) => config,
                    Err(e) => {
                        fail_step!("Failed to deserialize add-party config: {e:#}");
                        continue;
                    }
                };
                // Both the party and the new member are pinned before
                // `is_new_member` reads `new_participant_id` to decide this
                // node's role: naming this peer there would otherwise make it
                // take the new member's part in a run it joined as an existing
                // member.
                if let Err(e) = expectations
                    .check_dec_party(&add_party_config.decentralized_party_id)
                    .and_then(|()| {
                        expectations.check_new_participant(&add_party_config.new_participant_id)
                    })
                {
                    fail_step!("Refusing the coordinator's clearing request: {e}");
                    continue;
                }
                if !is_new_member(&node_config, &add_party_config) {
                    consecutive_step_failures = 0;
                    send_skip_status(&client, "ClearOnboardingFlag").await;
                    continue;
                }

                match party_replication::clear_onboarding_flag(
                    &node_config,
                    &db,
                    &add_party_config.replication_target(&instance_name),
                )
                .await
                {
                    Ok(party_replication::ClearOutcome::Proposed) => {
                        // Canton requires the ONBOARDING PARTICIPANT to issue
                        // the flag-clear transaction — author it here and ship
                        // it to the coordinator for the threshold-signing
                        // round (the coordinator lacks an appropriate key).
                        match add_party::author_clear_proposal(&node_config, &add_party_config)
                            .await
                        {
                            Ok(Some(proposal)) => {
                                consecutive_step_failures = 0;
                                record_signature_upload(
                                    &mut consecutive_upload_failures,
                                    command,
                                    client
                                        .send_add_party_clear_proposal(proposal)
                                        .await
                                        .map_err(Into::into),
                                )
                                .await?;
                            }
                            Ok(None) => {
                                // Flag dropped between the poll and the
                                // authoring — report as cleared.
                                consecutive_step_failures = 0;
                                if let Err(e) =
                                    client.send_add_party_clear_proposal(Vec::new()).await
                                {
                                    tracing::error!("Failed to send cleared marker: {e}");
                                }
                            }
                            Err(e) => {
                                fail_step!("Step execution failed: {e}");
                            }
                        }
                    }
                    Ok(party_replication::ClearOutcome::Cleared) => {
                        consecutive_step_failures = 0;
                        if let Err(e) = client.send_add_party_clear_proposal(Vec::new()).await {
                            tracing::error!("Failed to send cleared marker: {e}");
                        }
                    }
                    Err(e) => {
                        fail_step!("Step execution failed: {e}");
                    }
                }
            }
            MessageType::SignClearOnboarding => {
                tracing::info!("Executing: Sign onboarding-flag clearing proposal");
                let items = match utils::decode_length_prefixed(&payload, 2) {
                    Ok(items) => items,
                    Err(e) => {
                        fail_step!("Failed to decode SignClearOnboarding payload: {e}");
                        continue;
                    }
                };
                if let Ok(add_config) = decode_add_party_config(&items[0]) {
                    let record = async {
                        expectations.check_dec_party(&add_config.decentralized_party_id)?;
                        expectations.check_new_participant(&add_config.new_participant_id)?;
                        add_party::owner_proof::record_saved(
                            &node_config,
                            &db,
                            &instance_name,
                            &add_config,
                        )
                        .await
                    }
                    .await;
                    if let Err(error) = record {
                        tracing::warn!(%error, "Owner proof was not recorded; refresh remains available");
                    }
                } else {
                    tracing::warn!("Owner proof config unavailable; refresh remains available");
                }
                if items[1].is_empty() {
                    // Skip marker: the flag already cleared without a
                    // signing round (e.g. a single-owner-threshold party).
                    consecutive_step_failures = 0;
                    send_skip_status(&client, "SignClearOnboarding").await;
                    continue;
                }

                if let Err(e) = expectations.check_clear_onboarding(&items[1]) {
                    fail_step!("Refusing the coordinator's clearing proposal: {e}");
                    continue;
                }

                if let Err(e) =
                    add_party::sign_clear_proposal(&node_config, &db, &instance_name, &items[1])
                        .await
                {
                    fail_step!("Step execution failed: {e}");
                    continue;
                }
                consecutive_step_failures = 0;
                record_signature_upload(
                    &mut consecutive_upload_failures,
                    command,
                    add_party::peer::send_clear_signature_to_coordinator(
                        &client,
                        &db,
                        &instance_name,
                        &node_config,
                    )
                    .await,
                )
                .await?;
            }
            _ => {
                tracing::warn!("Unexpected message type: {command:?}");
            }
        }
    }

    tracing::info!("Peer shutting down");
    Ok(())
}

/// Tell the coordinator this peer gave up on the run, so it stops waiting for a
/// completion that will never come (#442).
///
/// Sent as an abandoned `DeclineInvitation`, which a coordinator that predates
/// the flag still handles by failing the run. Retried for
/// [`PEER_SILENCE_LIMIT`]: a coordinator that cannot hear from this peer for
/// that long counts it out anyway, so only a report lost to a shorter outage
/// needs the retries. A 503 means the coordinator no longer has the run.
async fn report_departure(client: NoiseClient, report: DeclineInvitationPayload) {
    let payload = match serde_json::to_vec(&report) {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!("Could not encode this peer's failure report: {e}");
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + PEER_SILENCE_LIMIT;
    loop {
        match client.report_failure(payload.clone()).await {
            Ok(()) => return,
            Err(NoiseError::BadStatusCode(code, _)) if code.as_u16() == 503 => {
                tracing::info!("Coordinator no longer runs this workflow; nothing to report");
                return;
            }
            Err(e)
                if is_transient(&e)
                    && tokio::time::Instant::now() + FAILURE_REPORT_BACKOFF < deadline =>
            {
                tracing::warn!("Could not report this peer's failure to the coordinator: {e}");
                tokio::time::sleep(FAILURE_REPORT_BACKOFF).await;
            }
            Err(e) => {
                tracing::warn!("Gave up reporting this peer's failure to the coordinator: {e}");
                return;
            }
        }
    }
}

/// Pause between attempts to report a peer's failure.
const FAILURE_REPORT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);

// Five pauses give uploads a sixty-second recovery window before the sixth attempt.
const SIGNATURE_UPLOAD_BACKOFF: std::time::Duration = std::time::Duration::from_secs(12);

const PEER_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Run `check`, and when it refuses on this node's owner-key records, run
/// `refresh` and `check` again. `refreshed` keeps the refresh to once per
/// run, so the refusals of one run cost at most one round of owner-key
/// requests.
async fn check_with_one_owner_refresh<C, CheckFut, R, RefreshFut>(
    refreshed: &mut bool,
    mut check: C,
    refresh: R,
) -> Result
where
    C: FnMut() -> CheckFut,
    CheckFut: Future<Output = Result>,
    R: FnOnce() -> RefreshFut,
    RefreshFut: Future<Output = ()>,
{
    match check().await {
        Err(e) if !*refreshed && validation::is_owner_record_refusal(&e) => {
            *refreshed = true;
            tracing::info!(
                "{e:#}. Asking the peers for their owner keys once, then checking again"
            );
            refresh().await;
            check().await
        }
        outcome => outcome,
    }
}

/// Apply one retry budget to decoding, authorization, and execution failures.
/// Control messages do not reset it; only completing (or legitimately skipping)
/// a step does. The last failure returns immediately without another delay.
async fn retry_peer_step(
    consecutive_failures: &mut usize,
    command: MessageType,
    reason: String,
) -> Result {
    *consecutive_failures += 1;
    // The retry below then resolves the successor synchronizer after an LSU.
    utils::forget_synchronizer_id_on_unknown_store(&reason);
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        error = %reason,
        "Peer step failed"
    );
    if *consecutive_failures >= MAX_CONSECUTIVE_STEP_FAILURES {
        anyhow::bail!(
            "Aborting peer after {MAX_CONSECUTIVE_STEP_FAILURES} consecutive step failures \
             ({command:?}): {reason}"
        );
    }
    tokio::time::sleep(PEER_RETRY_BACKOFF).await;
    Ok(())
}

/// Upload failures have their own budget: successful polling or signing cannot reset it.
async fn record_signature_upload(
    consecutive_failures: &mut usize,
    command: MessageType,
    outcome: Result,
) -> Result {
    let Err(error) = outcome else {
        *consecutive_failures = 0;
        return Ok(());
    };
    *consecutive_failures += 1;
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        error = %error,
        "Signature upload failed"
    );
    if *consecutive_failures >= MAX_CONSECUTIVE_STEP_FAILURES {
        anyhow::bail!(
            "Peer failed: signature upload failed after {} consecutive attempts ({command:?}): {error}",
            *consecutive_failures
        );
    }
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        backoff_seconds = SIGNATURE_UPLOAD_BACKOFF.as_secs(),
        "Retrying signature upload"
    );
    tokio::time::sleep(SIGNATURE_UPLOAD_BACKOFF).await;
    Ok(())
}

fn decode_add_party_config(payload: &[u8]) -> Result<add_party::AddPartyConfig> {
    serde_json::from_slice(payload).context("Failed to deserialize add-party config")
}

/// Whether this node is the member being added by the run.
fn is_new_member(node_config: &NodeConfig, config: &add_party::AddPartyConfig) -> bool {
    node_config.participant_id() == &config.new_participant_id
}

/// Reply with the add-party skip status for a command that only the new
/// member executes. Completes this peer for the step on the coordinator.
async fn send_skip_status(client: &NoiseClient, step: &str) {
    tracing::info!("{step}: not the new member — replying skip");
    if let Err(e) = client
        .send_status(add_party::peer::SKIP_STATUS.to_vec())
        .await
    {
        tracing::error!("Failed to send skip status for {step}: {e}");
    }
}

/// Extract the resolved decentralized party id from a SignP2p command payload.
/// The payload is a `varint(len)||SignedTopologyTransaction` blob whose
/// `transaction.mapping` is a `PartyToParticipant` mapping carrying `party`
/// (i.e. `{prefix}::{namespace_fingerprint}`). We pull that out so the
/// peer's identity hook can key its `dec_party_identity` rows.
pub(crate) fn extract_party_id_from_p2p_payload(payload: &[u8]) -> Result<CantonId> {
    let signed: SignedTopologyTransaction = utils::read_first_message_from_bytes(payload)?;

    let tx = topology_version::decode_transaction(&signed.transaction)
        .context("Failed to decode the TopologyTransaction in the SignedTopologyTransaction")?;
    let mapping = tx
        .mapping
        .and_then(|m| m.mapping)
        .ok_or_else(|| anyhow::anyhow!("TopologyTransaction has no mapping"))?;
    match mapping {
        topology_mapping::Mapping::PartyToParticipant(p2p) => CantonId::parse(&p2p.party),
        other => anyhow::bail!("Expected PartyToParticipant mapping, got {other:?}"),
    }
}

/// Whether a command belongs to the workflow kind the operator accepted.
///
/// `Wait`, `Ping` and `Disconnect` are protocol control messages that carry no
/// payload and drive no step, so they are allowed for every kind. Everything
/// else must map to a real step of `kind`: an accepted invitation authorizes
/// one workflow, not a channel the coordinator can drive anywhere.
fn command_matches_kind(kind: WorkflowKind, command: MessageType) -> bool {
    matches!(
        command,
        MessageType::Wait | MessageType::Ping | MessageType::Disconnect
    ) || peer_step_for_command(kind, command).is_some()
}

/// Map an inbound coordinator command to the peer's view of step
/// progress for the given workflow kind. Returns `(step_name, step_index,
/// step_total)` for commands that correspond to a real step on the peer
/// side; returns `None` for `Wait` (no transition) and any unrelated
/// command.
fn peer_step_for_command(
    kind: WorkflowKind,
    command: MessageType,
) -> Option<(&'static str, i64, i64)> {
    match kind {
        WorkflowKind::Onboarding => {
            let step = match command {
                MessageType::GenerateKeys => OnboardingStep::GenerateKeys,
                MessageType::SignDns => OnboardingStep::SignDns,
                MessageType::SignP2p => OnboardingStep::SignP2p,
                MessageType::Disconnect => OnboardingStep::Complete,
                _ => return None,
            };
            Some((
                step.step_name(),
                step.step_index(),
                OnboardingStep::step_total(),
            ))
        }
        WorkflowKind::Kick => {
            let step = match command {
                MessageType::SignKick => KickStep::SignProposals,
                MessageType::RetireLegacyKeys => KickStep::RetireLegacyKeys,
                MessageType::Disconnect => KickStep::Complete,
                _ => return None,
            };
            Some((step.step_name(), step.step_index(), KickStep::step_total()))
        }
        WorkflowKind::Contracts => {
            let step = match command {
                MessageType::SignSubmissions => ContractsStep::SignSubmissions,
                MessageType::Disconnect => ContractsStep::Complete,
                _ => return None,
            };
            Some((
                step.step_name(),
                step.step_index(),
                ContractsStep::step_total(),
            ))
        }
        WorkflowKind::Dars => {
            let step = match command {
                MessageType::UploadDars => DarsStep::UploadDars,
                MessageType::Disconnect => DarsStep::Complete,
                _ => return None,
            };
            Some((step.step_name(), step.step_index(), DarsStep::step_total()))
        }
        WorkflowKind::AddParty => {
            let step = match command {
                MessageType::GenerateAddPartyKeys => AddPartyStep::GenerateNewMemberKeys,
                MessageType::SignAddParty => AddPartyStep::SignProposals,
                MessageType::RetireLegacyKeys => AddPartyStep::RetireLegacyKeys,
                MessageType::ImportAcs => AddPartyStep::SyncAcs,
                MessageType::ClearOnboardingFlag => AddPartyStep::ProposeClearOnboarding,
                MessageType::SignClearOnboarding => AddPartyStep::SignClearOnboarding,
                MessageType::Disconnect => AddPartyStep::Complete,
                _ => return None,
            };
            Some((
                step.step_name(),
                step.step_index(),
                AddPartyStep::step_total(),
            ))
        }
        WorkflowKind::ChangeThreshold => {
            let step = match command {
                MessageType::SignChangeThreshold => ChangeThresholdStep::SignProposals,
                MessageType::RetireLegacyKeys => ChangeThresholdStep::RetireLegacyKeys,
                MessageType::Disconnect => ChangeThresholdStep::Complete,
                _ => return None,
            };
            Some((
                step.step_name(),
                step.step_index(),
                ChangeThresholdStep::step_total(),
            ))
        }
        WorkflowKind::RotateKey => {
            let step = match command {
                MessageType::SignRotateKey => RotateKeyStep::SignProposal,
                MessageType::RetireLegacyKeys => RotateKeyStep::RetireLegacyKeys,
                MessageType::RecordRotatedKey => RotateKeyStep::RecordKey,
                MessageType::Disconnect => RotateKeyStep::Complete,
                _ => return None,
            };
            Some((
                step.step_name(),
                step.step_index(),
                RotateKeyStep::step_total(),
            ))
        }
    }
}

/// Persist peer-side step progress for a command. Best-effort: any
/// failure is logged at WARN — the workflow itself doesn't depend on this
/// row staying in sync, only the notification feed UI does.
async fn persist_peer_step(
    db: &SqlitePool,
    instance_name: &str,
    kind: WorkflowKind,
    command: MessageType,
) {
    let Some((step_name, step_index, _step_total)) = peer_step_for_command(kind, command) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tx = match db.begin_transaction().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("peer step persist: begin_transaction failed: {e}");
            return;
        }
    };
    if let Err(e) = tx
        .update_workflow_run_step(instance_name, step_name, step_index, &[], now)
        .await
    {
        tracing::warn!("peer step persist: update failed: {e}");
        return;
    }
    if let Err(e) = Commitable::commit(tx).await {
        tracing::warn!("peer step persist: commit failed: {e}");
    }
}

/// Persist the prepared submissions blob received from the coordinator into
/// `workflow_artifacts` keyed by the same zero-padded ordinals the coordinator
/// used. The byte-for-byte payload of each submission is preserved so the
/// peer's sign step decodes them identically to what the coordinator
/// produced.
async fn save_prepared_submissions_from_payload(
    payload: &[u8],
    db: &SqlitePool,
    instance_name: &str,
) -> Result {
    let files = utils::decode_files(payload)?;

    tracing::info!(
        "Received {count} prepared submission artefact(s) from coordinator",
        count = files.len()
    );

    for (ordinal, data) in &files {
        db.write_artifact(
            instance_name,
            artifact_kinds::PREPARED_SUBMISSION,
            Some(ordinal),
            data,
        )
        .await?;
        tracing::debug!("Saved prepared submission ordinal {ordinal}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_retirement_is_limited_to_membership_changes() {
        for kind in [
            WorkflowKind::Kick,
            WorkflowKind::AddParty,
            WorkflowKind::ChangeThreshold,
        ] {
            assert!(command_matches_kind(kind, MessageType::RetireLegacyKeys));
        }
        for kind in [
            WorkflowKind::Onboarding,
            WorkflowKind::Contracts,
            WorkflowKind::Dars,
        ] {
            assert!(!command_matches_kind(kind, MessageType::RetireLegacyKeys));
        }
    }

    /// An accepted invitation authorizes one workflow. A command belonging to
    /// another kind is the coordinator reaching past what the operator agreed
    /// to, and must be refused before any signing step sees its payload.
    #[test]
    fn refuses_commands_from_another_workflow_kind() {
        assert!(!command_matches_kind(
            WorkflowKind::Contracts,
            MessageType::SignKick
        ));
        assert!(!command_matches_kind(
            WorkflowKind::Dars,
            MessageType::SignSubmissions
        ));
        assert!(!command_matches_kind(
            WorkflowKind::Onboarding,
            MessageType::SignAddParty
        ));
        assert!(!command_matches_kind(
            WorkflowKind::ChangeThreshold,
            MessageType::UploadDars
        ));
    }

    #[test]
    fn allows_a_kinds_own_commands_and_the_control_messages() {
        assert!(command_matches_kind(
            WorkflowKind::Onboarding,
            MessageType::SignDns
        ));
        assert!(command_matches_kind(
            WorkflowKind::Kick,
            MessageType::SignKick
        ));
        for kind in [
            WorkflowKind::Onboarding,
            WorkflowKind::Kick,
            WorkflowKind::Contracts,
            WorkflowKind::Dars,
            WorkflowKind::AddParty,
            WorkflowKind::ChangeThreshold,
        ] {
            assert!(command_matches_kind(kind, MessageType::Wait));
            assert!(command_matches_kind(kind, MessageType::Ping));
            assert!(command_matches_kind(kind, MessageType::Disconnect));
        }
    }

    #[test]
    fn peer_step_maps_known_commands_and_rejects_the_rest() {
        // Commands that correspond to a real peer-side step for each kind.
        let mapped = [
            (WorkflowKind::Onboarding, MessageType::GenerateKeys),
            (WorkflowKind::Onboarding, MessageType::SignDns),
            (WorkflowKind::Onboarding, MessageType::SignP2p),
            (WorkflowKind::Onboarding, MessageType::Disconnect),
            (WorkflowKind::Kick, MessageType::SignKick),
            (WorkflowKind::Kick, MessageType::Disconnect),
            (WorkflowKind::Contracts, MessageType::SignSubmissions),
            (WorkflowKind::Contracts, MessageType::Disconnect),
            (WorkflowKind::Dars, MessageType::UploadDars),
            (WorkflowKind::Dars, MessageType::Disconnect),
            (WorkflowKind::AddParty, MessageType::GenerateAddPartyKeys),
            (WorkflowKind::AddParty, MessageType::SignAddParty),
            (WorkflowKind::AddParty, MessageType::ImportAcs),
            (WorkflowKind::AddParty, MessageType::ClearOnboardingFlag),
            (WorkflowKind::AddParty, MessageType::SignClearOnboarding),
            (WorkflowKind::AddParty, MessageType::Disconnect),
            (
                WorkflowKind::ChangeThreshold,
                MessageType::SignChangeThreshold,
            ),
            (WorkflowKind::ChangeThreshold, MessageType::Disconnect),
        ];
        for (kind, command) in mapped {
            assert!(
                peer_step_for_command(kind, command).is_some(),
                "{kind:?}/{command:?} should map to a step"
            );
        }

        // `Wait` (no transition) and an unrelated command never map, on any kind.
        for kind in [
            WorkflowKind::Onboarding,
            WorkflowKind::Kick,
            WorkflowKind::Contracts,
            WorkflowKind::Dars,
            WorkflowKind::AddParty,
            WorkflowKind::ChangeThreshold,
        ] {
            assert!(peer_step_for_command(kind, MessageType::Wait).is_none());
            assert!(peer_step_for_command(kind, MessageType::Ping).is_none());
        }

        // A command belonging to a different kind must not cross over.
        assert!(peer_step_for_command(WorkflowKind::Onboarding, MessageType::SignKick).is_none());
        assert!(peer_step_for_command(WorkflowKind::Kick, MessageType::GenerateKeys).is_none());
        assert!(peer_step_for_command(WorkflowKind::Contracts, MessageType::UploadDars).is_none());
        assert!(peer_step_for_command(WorkflowKind::Dars, MessageType::SignSubmissions).is_none());
        assert!(peer_step_for_command(WorkflowKind::AddParty, MessageType::GenerateKeys).is_none());
        assert!(peer_step_for_command(WorkflowKind::Kick, MessageType::SignAddParty).is_none());
        assert!(
            peer_step_for_command(WorkflowKind::ChangeThreshold, MessageType::SignKick).is_none()
        );
        assert!(
            peer_step_for_command(WorkflowKind::Kick, MessageType::SignChangeThreshold).is_none()
        );
    }

    #[test]
    fn peer_step_distinguishes_steps_within_a_kind() {
        // GenerateKeys and SignDns are different onboarding steps: distinct
        // indices, identical totals.
        match (
            peer_step_for_command(WorkflowKind::Onboarding, MessageType::GenerateKeys),
            peer_step_for_command(WorkflowKind::Onboarding, MessageType::SignDns),
        ) {
            (Some((_, gen_idx, total_a)), Some((_, dns_idx, total_b))) => {
                assert_ne!(gen_idx, dns_idx);
                assert_eq!(total_a, total_b);
                assert!(total_a >= 2);
            }
            _ => panic!("onboarding commands should map to steps"),
        }
    }

    #[test]
    fn extract_party_id_rejects_garbage_payload() {
        // Empty and non-proto payloads must error, not panic.
        assert!(extract_party_id_from_p2p_payload(b"").is_err());
        assert!(extract_party_id_from_p2p_payload(b"not-a-valid-proto-blob").is_err());
    }

    #[tokio::test]
    async fn signature_upload_recovers_and_resets_budget() {
        let mut failures = 0;
        let start = tokio::time::Instant::now();
        record_signature_upload(
            &mut failures,
            MessageType::SignAddParty,
            Err(anyhow::anyhow!("temporary storage outage")),
        )
        .await
        .unwrap();
        assert_eq!(failures, 1);
        assert!(start.elapsed() >= SIGNATURE_UPLOAD_BACKOFF);
        record_signature_upload(&mut failures, MessageType::SignAddParty, Ok(()))
            .await
            .unwrap();
        assert_eq!(failures, 0);
        record_signature_upload(
            &mut failures,
            MessageType::SignAddParty,
            Err(anyhow::anyhow!("another outage")),
        )
        .await
        .unwrap();
        assert_eq!(failures, 1);
    }

    #[tokio::test]
    async fn signature_upload_exhaustion_reports_cause() {
        let mut failures = 0;
        let start = tokio::time::Instant::now();
        for attempt in 1..MAX_CONSECUTIVE_STEP_FAILURES {
            record_signature_upload(
                &mut failures,
                MessageType::SignChangeThreshold,
                Err(anyhow::anyhow!("local artifact missing")),
            )
            .await
            .unwrap();
            assert_eq!(failures, attempt);
        }
        let error = record_signature_upload(
            &mut failures,
            MessageType::SignChangeThreshold,
            Err(anyhow::anyhow!("local artifact missing")),
        )
        .await
        .unwrap_err();
        assert_eq!(failures, MAX_CONSECUTIVE_STEP_FAILURES);
        assert!(start.elapsed() >= std::time::Duration::from_secs(60));
        let report = format!("{error:#}");
        assert!(report.contains("SignChangeThreshold"));
        assert!(report.contains(&failures.to_string()));
        assert!(report.contains("local artifact missing"));
    }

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
                "the {} write did not wait for the write lock: {:?}",
                kind.as_str(),
                driver.await?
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
                &crate::signing::fake_admin_api::VaultKey::software("daml", 3).public_key,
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
    async fn node_awaiting_retirement() -> Result<(
        crate::signing::fake_admin_api::FakeAdminApi,
        crate::signing::fake_admin_api::TestNode,
    )> {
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

    fn record_refusal() -> anyhow::Error {
        anyhow::Error::new(validation::OwnerRecordRefusal(
            "no owner key on record".to_string(),
        ))
    }

    /// The case of #624: the first check refuses on a missing record, the
    /// refresh fills it, and the second check passes.
    #[tokio::test]
    async fn a_record_refusal_refreshes_once_and_checks_again() -> Result {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                let refused = refreshes.get() == 0;
                async move {
                    if refused {
                        Err(record_refusal())
                    } else {
                        Ok(())
                    }
                }
            },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await?;
        assert_eq!((checks.get(), refreshes.get()), (2, 1));
        assert!(refreshed);
        Ok(())
    }

    /// A refresh that cannot fill the record leaves the refusal in place.
    /// A later attempt of the same run does not refresh again.
    #[tokio::test]
    async fn a_run_refreshes_its_owner_records_only_once() {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        for expected_checks in [2, 3, 4] {
            let outcome = check_with_one_owner_refresh(
                &mut refreshed,
                || {
                    checks.set(checks.get() + 1);
                    async { Err(record_refusal()) }
                },
                || async { refreshes.set(refreshes.get() + 1) },
            )
            .await;
            let refusal = outcome.expect_err("a record that stays missing still refuses");
            assert!(validation::is_owner_record_refusal(&refusal));
            // The first attempt checks twice around its refresh. Each later
            // attempt checks once, with no refresh.
            assert_eq!(checks.get(), expected_checks);
        }
        assert_eq!(refreshes.get(), 1);
    }

    /// A check that passes costs no refresh and keeps the run's one refresh
    /// for later.
    #[tokio::test]
    async fn a_passing_check_neither_refreshes_nor_checks_twice() -> Result {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                async { Ok(()) }
            },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await?;
        assert_eq!((checks.get(), refreshes.get()), (1, 0));
        assert!(!refreshed);
        Ok(())
    }

    /// After the refresh, the second check decides. A record refusal that
    /// turns into another refusal reports the other refusal, not the stale
    /// first one.
    #[tokio::test]
    async fn the_check_after_the_refresh_decides_the_outcome() {
        let checks = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                let first = checks.get() == 1;
                async move {
                    if first {
                        Err(record_refusal())
                    } else {
                        Err(anyhow::anyhow!("DNS proposal repeats an owner namespace"))
                    }
                }
            },
            || async {},
        )
        .await;
        let error = outcome.expect_err("the second check refused");
        assert_eq!(error.to_string(), "DNS proposal repeats an owner namespace");
        assert!(!validation::is_owner_record_refusal(&error));
        assert_eq!(checks.get(), 2);
    }

    /// A refusal that is not about the records does not use up the run's
    /// one refresh. A record refusal later in the same run still refreshes.
    #[tokio::test]
    async fn another_refusal_keeps_the_runs_refresh_for_a_record_refusal() {
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(anyhow::anyhow!("DNS proposal repeats an owner namespace")) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 0);

        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(record_refusal()) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 1);
        assert!(refreshed);
    }

    /// A refusal that the records do not decide gains nothing from a refresh.
    #[tokio::test]
    async fn another_refusal_does_not_refresh() {
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(anyhow::anyhow!("DNS proposal repeats an owner namespace")) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 0);
        assert!(!refreshed);
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod old_add_party_coordinator_tests {
    use std::{collections::VecDeque, sync::Mutex, time::Duration};

    use hyper::{Body, Response};
    use tokio::net::TcpListener;
    use tokio_noise::handshakes::nn_psk2::Responder;

    use super::add_party::AddPartyStep;
    use super::*;
    use crate::noise::{Message, NoiseKeypair, server::NoiseServer};

    /// What the scripted coordinator saw of one peer run.
    struct PeerRun {
        result: Result,
        polls: Vec<std::time::Instant>,
        completions: usize,
        /// Failure reports the peer sent after giving up.
        reports: Vec<DeclineInvitationPayload>,
    }

    /// Drive the real peer loop through `commands` from a scripted coordinator.
    ///
    /// Each run opens its own database, so concurrent runs never wait on one
    /// SQLite write lock.
    async fn run_commands(kind: WorkflowKind, commands: Vec<Message>) -> Result<PeerRun> {
        let root = tempfile::tempdir()?;
        let mut node = NodeConfig::default().with_root_dir(root.path());
        node.node.participant_id = Some(CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?);
        run_commands_on(node, PeerRow::in_progress(kind), commands).await
    }

    /// The peer's own `workflow_runs` row, as its operator left it.
    struct PeerRow {
        kind: WorkflowKind,
        status: &'static str,
        dec_party_id: Option<String>,
    }

    impl PeerRow {
        fn in_progress(kind: WorkflowKind) -> Self {
            Self {
                kind,
                status: "inprogress",
                dec_party_id: None,
            }
        }
    }

    /// Drive the real peer loop on `node` from a peer row in the state `row`.
    async fn run_commands_on(
        node: NodeConfig,
        row: PeerRow,
        commands: Vec<Message>,
    ) -> Result<PeerRun> {
        run_commands_with_route(node, row, commands, None, None, false).await
    }

    async fn run_commands_with_route(
        node: NodeConfig,
        row: PeerRow,
        commands: Vec<Message>,
        route: Option<Arc<NoiseServer<AddPartyStep>>>,
        receipt_path: Option<std::path::PathBuf>,
        retry_health: bool,
    ) -> Result<PeerRun> {
        let kind = row.kind;
        let db = crate::db::connect(&node.db_path()).await?;
        crate::db::MIGRATOR.run(&db).await?;
        let keys = NoiseKeypair::generate();
        tokio::fs::create_dir_all(node.data_dir()).await?;
        keys.save_to_file(node.key_file_path()).await?;

        let coordinator_keys = NoiseKeypair::generate();
        let psk = *coordinator_keys.derive_psk(&keys.public_key);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let coordinator = Peer {
            participant_id: CantonId::parse(&format!("coordinator::1220{}", "b".repeat(64)))?,
            name: "Scripted coordinator".into(),
            address: "127.0.0.1".into(),
            port: listener.local_addr()?.port(),
            public_key: coordinator_keys.public_key_hex(),
            party: None,
        };
        let instance = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at,
          dec_party_id)
         VALUES (?, ?, 'Peer', ?, 'Active', 0, 1, '{}', '[]', '[]', 0, 0, ?)",
        )
        .bind(&instance)
        .bind(kind.as_str())
        .bind(row.status)
        .bind(row.dec_party_id)
        .execute(&db)
        .await?;

        let polls = Arc::new(Mutex::new(Vec::new()));
        let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::new(Mutex::new(VecDeque::from(commands)));
        let server_polls = polls.clone();
        let server_completions = completions.clone();
        let server_reports = reports.clone();
        let route = Arc::new(tokio::sync::Mutex::new(route));
        let server = tokio::spawn(async move {
            let mut dropped_probe = false;
            loop {
                let (socket, _) = listener.accept().await?;
                if retry_health && !dropped_probe {
                    dropped_probe = true;
                    drop(socket);
                    continue;
                }
                let route = route.clone();
                let receipt_path = receipt_path.clone();
                let commands = commands.clone();
                let polls = server_polls.clone();
                let completions = server_completions.clone();
                let reports = server_reports.clone();
                hyper_noise::server::serve_http(
                socket,
                Responder::new(move |_: &[u8]| Some(psk)),
                move |_: &[u8], request: hyper::Request<Body>| {
                    let route = route.clone();
                    let receipt_path = receipt_path.clone();
                    let commands = commands.clone();
                    let polls = polls.clone();
                    let completions = completions.clone();
                    let reports = reports.clone();
                    async move {
                        let bytes = hyper::body::to_bytes(request.into_body()).await?;
                        let message = Message::from_bytes(&bytes)?;
                        if message.msg_type == MessageType::Health {
                            let reply = Message::new(MessageType::HealthResponse, serde_json::to_vec(&serde_json::json!({"participant_id":"test", "in_workflow":false, "workflow":null, "version":"1.17.1", "features": if retry_health { vec![crate::consts::ADD_PARTY_DISCONNECT_ACK] } else { vec![] }}))?);
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        if message.msg_type == MessageType::AddPartyReceipt {
                            let reply = if let Some(path) = receipt_path.as_ref() {
                                let db = crate::db::connect(path).await?;
                                let peer = format!("peer::1220{}", "a".repeat(64));
                                let valid = crate::server::validate_add_party_receipt(&db, Some(&peer), &message).await.is_ok();
                                db.close().await;
                                Message::new_empty(if valid { MessageType::Ack } else { MessageType::Error })
                            } else {
                                Message::new_empty(MessageType::Error)
                            };
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())));
                        }
                        let mut active_route = route.lock().await;
                        if let Some(route) = active_route.as_ref() {
                            if message.msg_type == MessageType::GetNextCommand {
                                tokio::time::sleep(Duration::from_secs(3)).await;
                            }
                            let terminal = message.msg_type == MessageType::StatusUpdate
                                && message.payload == add_party::COMPLETION_STATUS;
                            let reply = route
                                .handle_command(
                                    CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?,
                                    message,
                                )
                                .await?;
                            let reply = if terminal && receipt_path.is_some() {
                                assert_eq!(reply.msg_type, MessageType::Ack);
                                active_route.take();
                                Message::new_empty(MessageType::Error)
                            } else { reply };
                            return Ok::<_, anyhow::Error>(Response::new(Body::from(
                                reply.to_bytes(),
                            )));
                        }
                        let reply = if message.msg_type == MessageType::DeclineInvitation {
                            reports
                                .lock()
                                .map_err(|_| anyhow::anyhow!("report lock poisoned"))?
                                .push(serde_json::from_slice(&message.payload)?);
                            Message::new_empty(MessageType::Ack)
                        } else if message.msg_type == MessageType::GetNextCommand {
                            polls
                                .lock()
                                .map_err(|_| anyhow::anyhow!("poll lock poisoned"))?
                                .push(std::time::Instant::now());
                            commands
                                .lock()
                                .map_err(|_| anyhow::anyhow!("command lock poisoned"))?
                                .pop_front()
                                .unwrap_or_else(|| Message::new_empty(MessageType::Disconnect))
                        } else {
                            let attempt =
                                completions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            // A status update waits for an ack; other reports
                            // take any reply.
                            if message.msg_type == MessageType::StatusUpdate {
                                if message.payload == add_party::COMPLETION_STATUS && attempt == 0 {
                                    Message::new_empty(MessageType::Error)
                                } else {
                                    Message::new_empty(MessageType::Ack)
                                }
                            } else {
                                Message::new_empty(MessageType::Wait)
                            }
                        };
                        Ok::<_, anyhow::Error>(Response::new(Body::from(reply.to_bytes())))
                    }
                },
                Some(Duration::from_secs(5)),
            )
            .await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            start_peer(
                node,
                coordinator,
                db.clone(),
                instance,
                "coordinator-run".into(),
                None,
            ),
        )
        .await;
        if matches!(outcome, Ok(Err(_))) {
            // The peer reports its failure from a background task.
            let reported = async {
                while reports.lock().map_or(true, |reports| reports.is_empty()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(5), reported).await;
        }
        server.abort();
        match server.await {
            Err(error) if error.is_cancelled() => {}
            result => result??,
        }
        db.close().await;
        let polls = polls
            .lock()
            .map_err(|_| anyhow::anyhow!("poll lock poisoned"))?
            .clone();
        let reports = reports
            .lock()
            .map_err(|_| anyhow::anyhow!("report lock poisoned"))?
            .clone();
        Ok(PeerRun {
            result: outcome?,
            polls,
            completions: completions.load(std::sync::atomic::Ordering::Relaxed),
            reports,
        })
    }

    /// Check that a peer which gave up told the coordinator, once, and why.

    #[tokio::test]
    async fn capability_probe_recovers_after_transport_failure() -> Result {
        let dir = tempfile::tempdir()?;
        let mut node = NodeConfig::default().with_root_dir(dir.path());
        node.node.participant_id = Some(CantonId::parse(&format!("peer::1220{}", "a".repeat(64)))?);
        let run = run_commands_with_route(
            node,
            PeerRow::in_progress(WorkflowKind::AddParty),
            vec![Message::new_empty(MessageType::Disconnect)],
            None,
            None,
            true,
        )
        .await?;
        run.result?;
        assert_eq!(run.polls.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn old_coordinator_is_refused_before_any_command_poll() -> Result {
        let run = run_commands(
            WorkflowKind::AddParty,
            vec![Message::new(
                MessageType::GenerateAddPartyKeys,
                b"{}".to_vec(),
            )],
        )
        .await?;
        let error = run.result.expect_err("an old coordinator must be refused");
        assert!(format!("{error:#}").contains("Coordinator lacks AddParty"));
        assert!(
            run.polls.is_empty(),
            "the peer requested an AddParty command"
        );
        assert_eq!(run.completions, 0, "the peer executed a command");
        Ok(())
    }
}
