use sqlx::SqlitePool;

use crate::{
    auth::WorkflowAuth,
    config::{NodeConfig, Peer},
    consts::{MAX_CONSECUTIVE_NO_WORKFLOW_POLLS, peer_wait_poll_delay_ms},
    db::schema::SchemaRead,
    error::Result,
    noise::{MessageType, NoiseError, client::NoiseClient},
    server::{DeclineInvitationPayload, WorkflowKind, WorkflowProgress},
    utils,
    workflow::{
        dars::peer::{DarPull, PullRefused, in_invitation_order},
        storage::{WorkflowStorage, artifact_kinds},
        validation::PeerExpectations,
    },
};

use crate::workflow::{
    add_party, change_threshold, contracts, ensure_run_in_progress, kick, onboarding,
    party_replication, rotate_key, topology,
};

use super::{
    failure::{
        check_with_one_owner_refresh, record_signature_upload, report_departure, retry_peer_step,
    },
    payload::{
        decode_add_party_config, extract_party_id_from_p2p_payload, is_new_member,
        save_prepared_submissions_from_payload, send_skip_status,
    },
    steps::{command_matches_kind, persist_peer_step},
};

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
                    .send(
                        MessageType::StatusUpdate,
                        topology::RETIRED_LEGACY_KEYS_STATUS.to_vec(),
                    )
                    .await?;
            }
            MessageType::Disconnect => {
                if peer_kind == WorkflowKind::AddParty {
                    loop {
                        match client
                            .send(
                                MessageType::StatusUpdate,
                                add_party::COMPLETION_STATUS.to_vec(),
                            )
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
                if let Err(e) = client
                    .send(MessageType::StatusUpdate, b"UploadDars completed".to_vec())
                    .await
                {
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
                    .send(
                        MessageType::StatusUpdate,
                        rotate_key::RECORDED_KEY_STATUS.to_vec(),
                    )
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
                if let Err(e) = client
                    .send(MessageType::StatusUpdate, b"ImportAcs completed".to_vec())
                    .await
                {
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
                                        .send(MessageType::AddPartyClearProposal, proposal)
                                        .await
                                        .map_err(Into::into),
                                )
                                .await?;
                            }
                            Ok(None) => {
                                // Flag dropped between the poll and the
                                // authoring — report as cleared.
                                consecutive_step_failures = 0;
                                if let Err(e) = client
                                    .send(MessageType::AddPartyClearProposal, Vec::new())
                                    .await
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
                        if let Err(e) = client
                            .send(MessageType::AddPartyClearProposal, Vec::new())
                            .await
                        {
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn insert_peer_run(db: &SqlitePool, status: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES ('run', 'Kick', 'Peer', ?, 'Active', 0, 1, '{}', '[]', '[]', 0, 0)",
        )
        .bind(status)
        .execute(db)
        .await?;
        Ok(())
    }

    /// The peer loop stops quietly when this check says yes. A cancelled run
    /// that reads as live would sign for a run its coordinator dropped. A
    /// failed, finished or idle run that reads as cancelled would stop without
    /// reporting its failure. A missing row is not a cancel.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn only_a_cancelled_row_cancels_a_peer_run(db: SqlitePool) -> Result {
        assert!(
            !peer_run_is_cancelled(&db, "run").await?,
            "a run with no row read as cancelled"
        );
        for (status, cancelled) in [
            ("cancelled", true),
            ("inprogress", false),
            ("failed", false),
            ("completed", false),
            ("idle", false),
        ] {
            sqlx::query("DELETE FROM workflow_runs")
                .execute(&db)
                .await?;
            insert_peer_run(&db, status).await?;
            assert_eq!(
                peer_run_is_cancelled(&db, "run").await?,
                cancelled,
                "a {status} peer run"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod old_add_party_coordinator_tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use hyper::{Body, Response};
    use tokio::net::TcpListener;
    use tokio_noise::handshakes::nn_psk2::Responder;

    use super::add_party::AddPartyStep;
    use super::*;
    use crate::canton_id::CantonId;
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
