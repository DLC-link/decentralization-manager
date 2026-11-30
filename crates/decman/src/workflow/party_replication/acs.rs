use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::Future,
    time::Duration,
};

use canton_proto_rs::com::{
    daml::ledger::api::v2::{
        CumulativeFilter, EventFormat, Filters, GetActiveContractsRequest, GetLedgerEndRequest,
        WildcardFilter, cumulative_filter, get_active_contracts_response::ContractEntry,
    },
    digitalasset::canton::admin::{
        participant::v30::{
            ContractImportMode, DisconnectSynchronizerRequest, ExportPartyAcsRequest,
            ImportPartyAcsRequest, ListConnectedSynchronizersRequest, ListPackagesRequest,
            ListRegisteredSynchronizersRequest, ModifySynchronizerRequest,
            ReconnectSynchronizersRequest, SynchronizerConnectionConfig,
            list_connected_synchronizers_response, package_service_client::PackageServiceClient,
            party_management_service_client::PartyManagementServiceClient,
            synchronizer_connectivity_service_client::SynchronizerConnectivityServiceClient,
        },
        sequencer::v30::SequencerConnectionValidation,
    },
};
use common::types::{AcsTransferDirection, AcsTransferProgress};
use futures::SinkExt;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::{
    auth::admin_api::AdminChannel,
    config::NodeConfig,
    consts::{
        ACS_BLOCK_FETCH_MAX_DELAY_SECS, acs_block_fetch_attempts, acs_import_attempts_in_window,
        topology_retry_delay_secs, topology_retry_max_attempts,
    },
    db::schema::{SchemaRead, SchemaWrite},
    error::Result,
    server::fetch_vetted_package_ids,
    utils,
    workflow::{
        party_replication::{
            ArtifactStore, ReplicationTarget, now_ms, offset,
            pipe::{ExportSession, PipeBlock, PipeTrailer},
        },
        storage::{WorkflowStorage, artifact_kinds},
    },
};

/// How often a moving transfer records progress for the UI, in bytes. Finer
/// than the log cadence because a readout that only moves every 256 MiB looks
/// stuck: at the rates we see this lands a sample every few seconds, and still
/// only a few dozen writes per gigabyte.
const PROGRESS_ARTIFACT_EVERY_BYTES: u64 = 16 * 1024 * 1024;

/// Record how far a transfer has got, for the UI to read back.
///
/// Best effort by design: this is a readout, and nothing reads it to make a
/// decision, so a failed write warns rather than failing the transfer it is
/// reporting on.
pub async fn record_acs_progress(
    storage: &SqlitePool,
    instance_name: &str,
    direction: AcsTransferDirection,
    bytes: u64,
    block: u64,
    started_at_ms: i64,
) {
    let progress = AcsTransferProgress {
        direction,
        bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
        block: i64::try_from(block).unwrap_or(i64::MAX),
        started_at_ms,
        updated_at_ms: now_ms(),
    };
    let payload = match serde_json::to_vec(&progress) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Could not encode ACS transfer progress: {e}");
            return;
        }
    };
    if let Err(e) = storage
        .write_artifact(
            instance_name,
            artifact_kinds::ADD_PARTY_ACS_PROGRESS,
            None,
            &payload,
        )
        .await
    {
        tracing::warn!("Could not record ACS transfer progress: {e}");
    }
}

/// How long Canton may wait for the party's activation topology transaction
/// when exporting the ACS. The export runs after `SubmitProposals` already
/// confirmed the P2P in head state, so the activation is normally found
/// immediately; the timeout only covers replay lag.
const EXPORT_ACTIVATION_TIMEOUT_SECS: i64 = 120;

/// Size of each `ImportPartyAcsRequest` chunk. Stays comfortably below
/// Canton's default 4 MiB gRPC message cap.
const IMPORT_CHUNK_SIZE: usize = 1024 * 1024;

/// Log import progress every this many bytes. The participant is disconnected
/// from every synchronizer for the whole import, so an operator watching a
/// multi-hour transfer needs to see it moving.
const PROGRESS_EVERY_BYTES: u64 = 256 * 1024 * 1024;

/// How many blocks may sit in the import channel ahead of Canton. Bounds the
/// target's memory to a couple of blocks.
const IMPORT_READAHEAD: usize = 2;

/// Pause before restarting a broken transfer, so a cancelled `ImportPartyAcs`
/// has unwound on the participant before the next one opens. The restart
/// budget itself is [`acs_import_attempts_in_window`]: the whole retry budget
/// of the step, because the participant is reconnected exactly once, after the
/// import succeeded or the last attempt failed, never between attempts. Every
/// reconnect replays the ACS journal, and a participant that has been hosting
/// the party without its ACS has rows in that journal that make the replay
/// fatal. Re-feeding the same snapshot over a partial import is safe because
/// Canton skips contracts that are already active.
const IMPORT_RETRY_DELAY: Duration = Duration::from_secs(10);

/// How many times block 1 is re-requested when a transfer restarts: the source
/// discards its forward-only export on that request and re-opens it on its
/// next step tick, so the first ask normally fails once.
const RESTART_FIRST_BLOCK_ATTEMPTS: u32 = 5;

/// Payload of the in-flight marker when the window was opened before the party
/// was authorized onto this participant, which is the order Canton documents.
/// The single reconnect at the end of the import reads it to hand the
/// synchronizer back to automatic connection.
const DISCONNECT_FIRST_MARKER: &[u8] = b"disconnect-first";

/// How long a re-entered import waits before trusting an empty connection list.
/// A participant that has just restarted reconnects on its own within seconds;
/// importing into it while that happens is refused by Canton.
const REENTRY_GRACE: Duration = Duration::from_secs(5);

/// Where the blocks of a transfer come from, which decides what a failed pull
/// may do about it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferSource {
    /// The coordinator's open export. A block can be asked for again, since the
    /// source replays the one it served last, and asking for block 1 again
    /// makes it re-open the export from the top.
    Coordinator,
    /// A wallet relaying blocks one way. Nothing can be asked for again, so the
    /// first broken pull ends the attempt and the wallet decides about a retry.
    Relay,
}

/// Source side: open an `ExportPartyAcs` stream for the target and wrap it in
/// a [`ExportSession`] the transport can pull blocks from.
///
/// Nothing is read here beyond the handshake: the snapshot is never assembled,
/// so a party of any size costs the source one block of memory. Canton locates
/// the party's activation on the target after `begin_offset_exclusive` (the
/// offset captured BEFORE the topology was submitted) and produces a snapshot
/// consistent with that activation.
///
/// # Errors
/// Returns an error if the export offset was never captured, or if Canton will
/// not open the export.
pub async fn open_export_session(
    config: &NodeConfig,
    storage: &SqlitePool,
    target: &ReplicationTarget,
) -> Result<ExportSession> {
    // Logical synchronizer id — see `current_ledger_offset` for why the
    // physical id is rejected by PartyManagementService.
    let synchronizer_id =
        utils::extract_synchronizer_fingerprint(&utils::get_synchronizer_id(config).await?)?;

    let begin_offset_exclusive = offset::persisted_or_derived_offset(
        config,
        storage,
        target,
        target.artifacts.export_offset,
        None,
    )
    .await?;

    tracing::info!(
        "Opening ACS export of {party} for target {member} (begin offset {begin_offset_exclusive})",
        party = target.party_id,
        member = target.target_participant_id
    );

    let mut client = PartyManagementServiceClient::new(config.admin_channel().await?);

    // Bounded retry on INVALID_STATE: the export locates the party's MOST
    // RECENT activation on the target in this participant's published
    // ledger-API events. When the target hosted the party before (removed,
    // now re-added), an OLD flag-less activation is already published while
    // the re-add's event may still be awaiting publication — Canton then
    // aborts with "must be activated … with the onboarding flag set"
    // instead of waiting. Publication catches up within seconds; retry
    // until the flagged re-add activation becomes the most recent one.
    let max_attempts = topology_retry_max_attempts();
    let retry_delay = Duration::from_secs(topology_retry_delay_secs());
    for attempt in 1..=max_attempts {
        let request = tonic::Request::new(ExportPartyAcsRequest {
            party_id: target.party_id.to_string(),
            synchronizer_id: synchronizer_id.clone(),
            target_participant_uid: target.target_participant_id.to_string(),
            begin_offset_exclusive,
            wait_for_activation_timeout: Some(prost_types::Duration {
                seconds: EXPORT_ACTIVATION_TIMEOUT_SECS,
                nanos: 0,
            }),
        });

        match client.export_party_acs(request).await {
            Ok(response) => return Ok(ExportSession::new(response.into_inner())),
            Err(status)
                if status
                    .message()
                    .contains("INVALID_STATE_PARTY_MANAGEMENT_ERROR")
                    && attempt < max_attempts =>
            {
                tracing::warn!(
                    "ExportPartyAcs not ready (attempt {attempt}/{max_attempts}), \
                     retrying in {retry_delay:?}: {status}"
                );
                tokio::time::sleep(retry_delay).await;
            }
            Err(status) => return Err(status.into()),
        }
    }

    anyhow::bail!("ExportPartyAcs still not ready after {max_attempts} attempts")
}

/// Target side: import the ACS snapshot via the Canton `ImportPartyAcs`
/// admin endpoint. Canton requires the participant to be disconnected from all
/// synchronizers for the duration of the import (refused otherwise with
/// `IMPORT_ACS_ERROR: There are still synchronizers connected`) — the party
/// itself stays suspended here via the Onboarding marker until the
/// flag-clearing round, so the disconnect is the only downtime.
///
/// The disconnect window is the fragile part: if the participant shuts down
/// uncleanly mid-import it can be left with orphan ACS rows that make it
/// FATAL-crash on every reconnect. DecMan can't make Canton's import atomic,
/// but it makes the window crash-safe on its own side:
///
/// - a durable marker is written before disconnecting, so a retry (after a
///   DecMan or participant crash) knows the window was opened by this run; a
///   participant found still disconnected is not reconnected, the import simply
///   continues inside the window it is already in;
/// - a transfer that breaks is restarted from block 1 inside the same
///   disconnect window, up to [`acs_import_attempts_in_window`] times; the
///   participant reconnects exactly once, after the import succeeded or the
///   last attempt failed, never between attempts;
/// - a failed staged tenant import stays disconnected until completion or
///   operator repair; other callers reconnect after either outcome;
/// - a successful tenant import records durable proof before reconnect, so a
///   retry can finish reconnect without importing the ACS again;
/// - a participant that can't be brought back to a healthy connected state
///   yields an actionable error naming the likely orphan-row corruption instead
///   of a cryptic retry-abort.
pub async fn import_party_acs<F, Fut>(
    config: &NodeConfig,
    storage: &SqlitePool,
    target: &ReplicationTarget,
    required_package_ids: &[String],
    source: TransferSource,
    mut next_block: F,
) -> Result
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<PipeBlock>>,
{
    // A durable window marker lets an interrupted import continue while still
    // offline. An unhealthy connected participant must settle without a forced
    // reconnect that could replay incomplete state.
    // Through the target, not the pool: a tenant replication has no workflow
    // run, so its artefacts live in a table without the run foreign key.
    let window_marker = target
        .read_artifact(storage, target.artifacts.import_inflight, None)
        .await?;
    let disconnect_window_opened = window_marker.is_some();
    let opened_before_authorization = window_marker.as_deref() == Some(DISCONNECT_FIRST_MARKER);
    if disconnect_window_opened {
        tracing::warn!(
            "ACS import re-entered with the disconnect-window marker set — a participant \
             found disconnected stays disconnected and the import continues in its window"
        );
    }

    // A previous attempt fed part of the ACS to Canton before failing. Canton
    // offers no way to ask how much landed, and importing the whole snapshot on
    // top of it is not something the proto sanctions, so refuse rather than
    // guess. Checked before anything else so no export is pulled and nothing is
    // disconnected.
    //
    // Keyed by party and participant, not by run: a fresh add-party would
    // otherwise not see it, and that is the operator's most natural next move.
    if let Some(reason) = storage
        .get_acs_import_quarantine(&target.party_id, &target.target_participant_id)
        .await?
    {
        anyhow::bail!(
            "{participant} is quarantined for {party}: {reason}. Repair the participant \
             (RepairCommitmentsUsingAcs, or restore it), then lift the quarantine with \
             DELETE /acs-import-quarantine before replicating again.",
            participant = target.target_participant_id,
            party = target.party_id
        );
    }

    // Pull the first block before touching the participant. It costs one
    // block of memory and answers the only question that decides whether a
    // disconnect is warranted at all: whether the party has any contracts.
    let first = next_block(1).await?;
    if let PipeBlock::End { trailer, .. } = &first
        && trailer.total_len == 0
    {
        tracing::info!("ACS snapshot is empty — nothing to import");
        // A window opened before the authorization is closed all the same: the
        // participant is off the synchronizer and on manual connection.
        if opened_before_authorization {
            record_tenant_imported(storage, target).await?;
            close_import_window(config, true).await?;
        }
        return Ok(());
    }

    // Package preflight: refuse to open the disconnect window if this participant
    // is missing any package the party's contracts need. The offline import
    // re-validates every contract (ContractImportMode::Validation) and fails on a
    // missing package — but only AFTER disconnecting, which is the devnet
    // "onboarded a node without the DARs" failure. Catch it here, before any
    // disconnect, with an actionable error and the participant untouched.
    if !required_package_ids.is_empty() {
        let available = local_package_ids(config).await?;
        let missing: Vec<&str> = required_package_ids
            .iter()
            .map(String::as_str)
            .filter(|id| !available.contains(*id))
            .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "the target participant is missing {n} package(s) required by the party's \
                 contracts — vet the corresponding DAR(s) on it before replicating; the ACS \
                 will not be imported without them. Missing package ids: {missing:?}",
                n = missing.len()
            );
        }
    }

    // Logical synchronizer id (see `current_ledger_offset` for the physical-id
    // pitfall) plus the party being imported.
    let synchronizer_id =
        utils::extract_synchronizer_fingerprint(&utils::get_synchronizer_id(config).await?)?;
    let party_id = target.party_id.to_string();

    let mut connectivity =
        SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);

    // Snapshot the currently-connected synchronizers so we can disconnect them
    // one at a time via `DisconnectSynchronizer` rather than the bulk
    // `DisconnectAllSynchronizers` (behaviourally identical in Canton — same
    // connectQueue — but it keeps the bulk call out of our code).
    let mut connected = connectivity
        .list_connected_synchronizers(tonic::Request::new(ListConnectedSynchronizersRequest {}))
        .await?
        .into_inner()
        .connected_synchronizers;

    // Preflight. A participant left disconnected by an earlier attempt of this
    // run is already where `ImportPartyAcs` needs it, so the import continues
    // without touching the connection. One that is unhealthy for any other
    // reason is given time to settle, never a `ReconnectSynchronizers`: that
    // replays the ACS journal, and a participant in an unknown state is exactly
    // the one whose replay may be fatal.
    let alias = config.synchronizer();
    if !synchronizer_healthy(&connected, alias) {
        let mut still_in_window = disconnect_window_opened && !connected_to(&connected, alias);
        if still_in_window {
            tokio::time::sleep(REENTRY_GRACE).await;
            connected = connectivity
                .list_connected_synchronizers(tonic::Request::new(
                    ListConnectedSynchronizersRequest {},
                ))
                .await?
                .into_inner()
                .connected_synchronizers;
            still_in_window = !connected_to(&connected, alias);
        }
        if still_in_window {
            tracing::warn!(
                "participant is still disconnected from '{alias}' since the previous attempt — \
                 continuing the import inside the open window"
            );
        } else {
            verify_healthy(config).await.map_err(|e| {
                anyhow::anyhow!(
                    "refusing to start ACS import: participant is not connected and healthy \
                     on synchronizer '{}' and did not settle on its own — it is not \
                     reconnected from here; check it before retrying add-party: {e}",
                    config.synchronizer()
                )
            })?;
            connected = connectivity
                .list_connected_synchronizers(tonic::Request::new(
                    ListConnectedSynchronizersRequest {},
                ))
                .await?
                .into_inner()
                .connected_synchronizers;
        }
    }

    // Open the crash-safety window BEFORE disconnecting so a crash between here
    // and a verified reconnect is detected on the next attempt. A window the
    // new member opened before the authorization keeps its own marker.
    target
        .write_artifact_if_absent(storage, target.artifacts.import_inflight, None, b"1")
        .await?;

    tracing::info!(
        "Disconnecting from {} synchronizer(s) for the ACS import...",
        connected.len()
    );
    // A staged tenant failure stays offline: reconnecting before its ACS lands
    // could replay archives whose activation history it does not yet hold.
    let import_result = async {
        for s in &connected {
            connectivity
                .disconnect_synchronizer(tonic::Request::new(DisconnectSynchronizerRequest {
                    synchronizer_alias: s.synchronizer_alias.clone(),
                }))
                .await?;
        }
        let attempts = match source {
            TransferSource::Coordinator => acs_import_attempts_in_window(),
            TransferSource::Relay => 1,
        };
        let mut first = first;
        // Bytes that reached Canton over every attempt so far, not just the
        // last one: the quarantine is about what may sit on the participant.
        let mut any_fed = 0u64;
        let mut attempt = 1;
        loop {
            let params = ImportParams {
                synchronizer_id: &synchronizer_id,
                party_id: &party_id,
                source,
            };
            let (fed, cause) =
                match run_import(config, storage, target, params, first, &mut next_block).await {
                    Ok(()) => return Ok(()),
                    Err(ImportError::Fatal { fed, cause }) => {
                        return Err(
                            give_up_transfer(storage, target, any_fed.max(fed), cause).await
                        );
                    }
                    Err(ImportError::Transfer { fed, cause }) => (fed, cause),
                };
            any_fed = any_fed.max(fed);
            if attempt >= attempts {
                return Err(give_up_transfer(storage, target, any_fed, cause).await);
            }
            tracing::warn!(
                "ACS transfer attempt {attempt}/{attempts} broke after {fed} bytes: {cause}; \
                 restarting it from block 1 without reconnecting"
            );
            tokio::time::sleep(IMPORT_RETRY_DELAY).await;
            first = match pull_first_block(&mut next_block).await {
                Ok(block) => block,
                Err(restart_err) => {
                    return Err(give_up_transfer(storage, target, any_fed, cause)
                        .await
                        .context(format!("the transfer could not restart: {restart_err}")));
                }
            };
            attempt += 1;
        }
    }
    .await;

    if opened_before_authorization
        && matches!(target.store, ArtifactStore::Tenant)
        && let Err(error) = import_result
    {
        return Err(error.context(
            "the staged participant stays disconnected with manual connection enabled; \
             complete this import or repair the participant before reconnecting it",
        ));
    }

    if import_result.is_ok() && opened_before_authorization {
        record_tenant_imported(storage, target).await?;
    }

    // A successful staged tenant import reconnects here. Other callers retain
    // their existing reconnect behavior on both success and failure.
    // Prioritise an unhealthy participant: that's the critical, operator-
    // actionable failure and must not be masked by the import error when both
    // fail. A failed import with a HEALTHY participant is reported after it.
    if let Err(close_err) = close_import_window(config, opened_before_authorization).await {
        let import_note = match &import_result {
            Ok(()) => "the ACS import itself completed".to_string(),
            Err(e) => format!("the ACS import also failed: {e:#}"),
        };
        anyhow::bail!(
            "ACS import did not leave the participant healthy and connected — it may \
             be crash-looping on orphan ACS rows from an unclean shutdown and may need \
             manual repair ({import_note}): {close_err:#}"
        );
    }
    import_result?;

    tracing::info!("ACS snapshot imported successfully");

    Ok(())
}

async fn record_tenant_imported(storage: &SqlitePool, target: &ReplicationTarget) -> Result {
    if matches!(target.store, ArtifactStore::Tenant) {
        target
            .write_artifact_if_absent(
                storage,
                artifact_kinds::TENANT_ADD_HOSTS_ACS_IMPORTED,
                None,
                b"1",
            )
            .await?;
    }
    Ok(())
}

/// Resume reconnect after Canton accepts a tenant ACS without importing it again.
///
/// # Errors
/// Returns a storage or connectivity error and retains the import owner.
pub(crate) async fn resume_tenant_import_window(
    config: &NodeConfig,
    storage: &SqlitePool,
    target: &ReplicationTarget,
) -> Result<bool> {
    if !matches!(target.store, ArtifactStore::Tenant)
        || target
            .read_artifact(storage, artifact_kinds::TENANT_ADD_HOSTS_ACS_IMPORTED, None)
            .await?
            .is_none()
    {
        return Ok(false);
    }
    close_import_window(config, true).await?;
    Ok(true)
}

/// Close the window: reconnect, confirm the synchronizer is healthy, and hand
/// it back to automatic connection when the window had put it on manual.
///
/// Every part runs whatever the others did. Manual connection has to come off
/// before the reconnect, or the reconnect skips the synchronizer; if that
/// fails, the reconnect is attempted anyway and the reset is retried once the
/// participant is connected. A participant left on manual connection stays
/// disconnected after its next restart, so that outcome is an error even when
/// it is connected now.
async fn close_import_window(config: &NodeConfig, manual_connection: bool) -> Result {
    let mut manual_err = if manual_connection {
        set_manual_connect(config, false).await.err()
    } else {
        None
    };
    let reconnect = reconnect_and_verify_healthy(config).await;
    if manual_err.is_some() && reconnect.is_ok() {
        manual_err = set_manual_connect(config, false).await.err();
    }
    match (reconnect, manual_err) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(e)) => Err(e.context(format!(
            "the participant is connected but its synchronizer '{alias}' stays on manual \
             connection, so its next restart leaves it disconnected; set manual_connect to \
             false on it",
            alias = config.synchronizer()
        ))),
        (Err(reconnect_err), None) => Err(reconnect_err),
        (Err(reconnect_err), Some(manual_err)) => Err(reconnect_err.context(format!(
            "and the synchronizer could not be taken off manual connection either: \
             {manual_err:#}"
        ))),
    }
}

/// Open the disconnect window before the party is authorized onto this
/// participant: put the synchronizer on manual connection so a restart cannot
/// reconnect into the window, record the marker, and disconnect.
///
/// Canton's offline party replication keeps the target off the synchronizer
/// from before the onboarding mapping becomes effective until the ACS import
/// has landed. A participant that is connected in between receives the party's
/// traffic and journals every archive of a contract it never activated, and the
/// next replay of that journal is fatal. Idempotent: a window that is already
/// open is left as it is.
///
/// # Errors
/// Returns an error if the synchronizer is not registered, or if Canton
/// refuses the configuration change or a disconnect.
pub async fn open_import_window(
    config: &NodeConfig,
    storage: &SqlitePool,
    target: &ReplicationTarget,
) -> Result {
    set_manual_connect(config, true).await?;
    target
        .write_artifact(
            storage,
            target.artifacts.import_inflight,
            None,
            DISCONNECT_FIRST_MARKER,
        )
        .await?;

    let mut connectivity =
        SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);
    let connected = connectivity
        .list_connected_synchronizers(tonic::Request::new(ListConnectedSynchronizersRequest {}))
        .await?
        .into_inner()
        .connected_synchronizers;
    for s in &connected {
        connectivity
            .disconnect_synchronizer(tonic::Request::new(DisconnectSynchronizerRequest {
                synchronizer_alias: s.synchronizer_alias.clone(),
            }))
            .await?;
    }
    tracing::info!(
        "ACS import window open: {count} synchronizer(s) disconnected, manual connection on",
        count = connected.len()
    );
    Ok(())
}

/// Set `manual_connect` on the registered configuration of this node's
/// synchronizer. The sequencer connections are left untouched, so Canton is
/// told not to validate them.
async fn set_manual_connect(config: &NodeConfig, manual: bool) -> Result {
    let alias = config.synchronizer();
    let mut connectivity =
        SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);
    let mut connection = registered_connection(&mut connectivity, alias).await?;
    if connection.manual_connect == manual {
        return Ok(());
    }
    connection.manual_connect = manual;
    connectivity
        .modify_synchronizer(tonic::Request::new(ModifySynchronizerRequest {
            physical_synchronizer_id: None,
            new_config: Some(connection),
            sequencer_connection_validation: SequencerConnectionValidation::Disabled as i32,
        }))
        .await?;
    tracing::info!("synchronizer '{alias}' manual connection set to {manual}");
    Ok(())
}

/// Whether this node's synchronizer is set to manual connection. DecMan sets
/// that when it keeps the participant off the synchronizer on purpose.
pub(crate) async fn manual_connect_enabled(config: &NodeConfig) -> Result<bool> {
    let mut connectivity =
        SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);
    Ok(
        registered_connection(&mut connectivity, config.synchronizer())
            .await?
            .manual_connect,
    )
}

async fn registered_connection(
    connectivity: &mut SynchronizerConnectivityServiceClient<AdminChannel>,
    alias: &str,
) -> Result<SynchronizerConnectionConfig> {
    connectivity
        .list_registered_synchronizers(tonic::Request::new(ListRegisteredSynchronizersRequest {
            all_statuses: false,
        }))
        .await?
        .into_inner()
        .results
        .into_iter()
        .filter_map(|r| r.config)
        .find(|c| c.synchronizer_alias == alias)
        .ok_or_else(|| {
            anyhow::anyhow!("synchronizer '{alias}' is not registered on this participant")
        })
}

/// Reconnect the participant to all registered synchronizers and confirm the
/// connection is genuinely healthy. `ReconnectSynchronizers` returning `Ok`
/// only means the request was accepted, not that replay succeeded — so we poll
/// `ListConnectedSynchronizers` until the configured synchronizer reports
/// healthy. A participant that reconnects but then crash-loops (or whose admin
/// API is unreachable) is caught here and surfaced as an error rather than
/// reported as a successful import.
async fn reconnect_and_verify_healthy(config: &NodeConfig) -> Result {
    let mut connectivity =
        SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);
    connectivity
        .reconnect_synchronizers(tonic::Request::new(ReconnectSynchronizersRequest {
            ignore_failures: false,
        }))
        .await?;
    verify_healthy(config).await
}

/// Poll `ListConnectedSynchronizers` until the configured synchronizer reports
/// healthy, or give up after the topology retry budget. Never reconnects.
pub(crate) async fn verify_healthy(config: &NodeConfig) -> Result {
    let alias = config.synchronizer();
    let max_attempts = topology_retry_max_attempts();
    let retry_delay = Duration::from_secs(topology_retry_delay_secs());
    // Track the most recent reason we're not yet healthy so the final error
    // carries the actionable root cause (admin API unreachable / RPC error /
    // connected-but-unhealthy) rather than a generic timeout message.
    let mut last_reason = "no successful status poll".to_string();
    for attempt in 1..=max_attempts {
        // Fresh client each poll: a crash-looping participant drops its admin
        // API, so a connect/RPC error is itself the signal recovery has failed.
        let healthy = match config.admin_channel().await {
            Ok(channel) => match SynchronizerConnectivityServiceClient::new(channel)
                .list_connected_synchronizers(tonic::Request::new(
                    ListConnectedSynchronizersRequest {},
                ))
                .await
            {
                Ok(resp) => {
                    let ok =
                        synchronizer_healthy(&resp.into_inner().connected_synchronizers, alias);
                    if !ok {
                        last_reason = format!("'{alias}' not connected or not reporting healthy");
                    }
                    ok
                }
                Err(status) => {
                    tracing::warn!(
                        "ListConnectedSynchronizers failed \
                         (attempt {attempt}/{max_attempts}): {status}"
                    );
                    last_reason = format!("ListConnectedSynchronizers RPC error: {status}");
                    false
                }
            },
            Err(e) => {
                tracing::warn!(
                    "participant admin API unreachable (attempt {attempt}/{max_attempts}): {e}"
                );
                last_reason = format!("admin API unreachable: {e}");
                false
            }
        };
        if healthy {
            return Ok(());
        }
        if attempt < max_attempts {
            tokio::time::sleep(retry_delay).await;
        }
    }
    anyhow::bail!(
        "synchronizer '{alias}' did not become healthy within {max_attempts} attempts \
         (last: {last_reason})"
    )
}

/// True iff the participant reports an active, healthy connection to `alias`.
/// The safety-critical predicate behind `reconnect_and_verify_healthy`: a
/// reconnect only counts as successful when the synchronizer is both present in
/// the connected set AND flagged healthy — never on the mere presence of a row
/// or an accepted `ReconnectSynchronizers` request. Reporting a half-reconnected
/// (or crash-looping) participant as success is exactly the failure this fix
/// exists to prevent.
pub(crate) fn synchronizer_healthy(
    connected: &[list_connected_synchronizers_response::Result],
    alias: &str,
) -> bool {
    connected
        .iter()
        .any(|s| s.synchronizer_alias == alias && s.healthy)
}

/// Coordinator side: the distinct package ids referenced by the party's active
/// contracts. Shipped to the target so its ACS-import preflight can verify
/// it has every package the imported contracts need before disconnecting.
pub async fn collect_party_package_ids(
    config: &NodeConfig,
    party_id: &str,
    ledger_token: Option<&str>,
) -> Result<Vec<String>> {
    let mut state = utils::create_state_client(config, ledger_token.map(str::to_string)).await?;
    let ledger_end = state
        .get_ledger_end(tonic::Request::new(GetLedgerEndRequest {
            synchronizer_id: vec![],
        }))
        .await?
        .into_inner()
        .offset;

    let mut filters_by_party = HashMap::new();
    filters_by_party.insert(
        party_id.to_string(),
        Filters {
            cumulative: vec![CumulativeFilter {
                identifier_filter: Some(cumulative_filter::IdentifierFilter::WildcardFilter(
                    WildcardFilter {
                        include_created_event_blob: false,
                    },
                )),
            }],
        },
    );

    let request = GetActiveContractsRequest {
        include_incomplete_reassignments: false,
        active_at_offset: ledger_end,
        event_format: Some(EventFormat {
            filters_by_party,
            filters_for_any_party: None,
            verbose: false,
        }),
        stream_continuation_token: None,
    };

    let mut stream = state
        .get_active_contracts(tonic::Request::new(request))
        .await?
        .into_inner();

    let mut package_ids = BTreeSet::new();
    while let Some(response) = stream.message().await? {
        if let Some(ContractEntry::ActiveContract(active)) = response.contract_entry
            && let Some(created) = active.created_event
            && let Some(template_id) = created.template_id
        {
            package_ids.insert(template_id.package_id);
        }
    }
    Ok(package_ids.into_iter().collect())
}

/// New-member side: package ids currently known to this participant, via the
/// admin `PackageService.ListPackages`. Backs the ACS-import package preflight.
async fn local_package_ids(config: &NodeConfig) -> Result<HashSet<String>> {
    let mut client = PackageServiceClient::new(config.admin_channel().await?);
    let descriptions = client
        .list_packages(tonic::Request::new(ListPackagesRequest {
            // 0 = no limit (the convention used across the codebase); a finite
            // cap could omit a required package on a participant with many
            // packages and wrongly fail the preflight.
            limit: 0,
            filter_name: String::new(),
        }))
        .await?
        .into_inner()
        .package_descriptions;
    Ok(descriptions.into_iter().map(|p| p.package_id).collect())
}

/// New-member side: refuse to join while this participant has vetted a
/// package it does not hold.
///
/// Vetting is synchronizer topology, but the package store is local, so the
/// two can disagree. An operator can vet a package that was never uploaded,
/// with `FORCE_FLAG_ALLOW_UNKNOWN_PACKAGE`. A restore from a backup taken
/// before a DAR upload brings back the old package store, while the vetting
/// stays on the synchronizer.
///
/// The coordinator checks the party's packages against this participant's
/// vetting only, and the import's own package preflight runs at `SyncAcs`,
/// after this member has left the synchronizer. Holding every vetted package,
/// together with the coordinator's check, puts every package the party needs
/// on this participant before it disconnects.
pub async fn check_vetted_packages_held(config: &NodeConfig) -> Result {
    let vetted = fetch_vetted_package_ids(config, config.participant_id()).await?;
    let held = local_package_ids(config).await?;
    let missing = vetted_not_held(&vetted, &held);
    if !missing.is_empty() {
        anyhow::bail!(
            "this participant has vetted {n} package(s) it does not hold, as after a restore \
             from backup — re-upload the corresponding DAR(s), then retry the add. Missing \
             package ids: {missing:?}",
            n = missing.len()
        );
    }
    Ok(())
}

/// The vetted package ids missing from `held`, in vetting order.
fn vetted_not_held<'a>(vetted: &'a [String], held: &HashSet<String>) -> Vec<&'a str> {
    vetted
        .iter()
        .map(String::as_str)
        .filter(|id| !held.contains(*id))
        .collect()
}

/// Why one `ImportPartyAcs` attempt did not complete. Both carry how many
/// bytes reached Canton, because that is what decides the quarantine.
enum ImportError {
    /// Pulling blocks failed, or Canton answered with a transient status. Worth
    /// another attempt inside the same disconnect window.
    Transfer { fed: u64, cause: anyhow::Error },
    /// Canton rejected the import, or what was fed does not match the export.
    /// Feeding the same bytes again cannot change the answer.
    Fatal { fed: u64, cause: anyhow::Error },
}

impl From<anyhow::Error> for ImportError {
    fn from(cause: anyhow::Error) -> Self {
        Self::Fatal { fed: 0, cause }
    }
}

/// Sort Canton's answer to the whole stream: a status that says "not now" is
/// retried inside the window, anything that judges the content is final.
fn import_rpc_error(status: tonic::Status, fed: u64) -> ImportError {
    use tonic::Code;
    let cause = anyhow::Error::from(status).context("ImportPartyAcs did not complete");
    match cause
        .downcast_ref::<tonic::Status>()
        .map(tonic::Status::code)
    {
        Some(Code::Unavailable | Code::DeadlineExceeded | Code::Aborted | Code::Unknown) => {
            ImportError::Transfer { fed, cause }
        }
        _ => ImportError::Fatal { fed, cause },
    }
}

/// True iff `alias` appears in the connected list at all, healthy or not.
fn connected_to(connected: &[list_connected_synchronizers_response::Result], alias: &str) -> bool {
    connected.iter().any(|s| s.synchronizer_alias == alias)
}

/// Record that a partial ACS may sit on the participant and build the error
/// that ends the step. Nothing is recorded when no byte reached Canton.
async fn give_up_transfer(
    storage: &SqlitePool,
    target: &ReplicationTarget,
    fed: u64,
    cause: anyhow::Error,
) -> anyhow::Error {
    if fed == 0 {
        return cause;
    }
    // Cancelling means Canton was never told the snapshot was complete, but it
    // persists contracts batch by batch as they arrive, so it may hold part of
    // the ACS and there is no way to ask. Record that against the participant
    // so any later run refuses, not just a retry of this one.
    let reason = format!(
        "an ACS transfer failed after {fed} bytes had already reached Canton ({cause:#}); \
         the import was cancelled rather than closed, so Canton was not told the \
         snapshot was complete, but this participant may hold part of the ACS"
    );
    if let Err(e) = storage
        .quarantine_acs_import(
            &target.party_id,
            &target.target_participant_id,
            &reason,
            fed,
        )
        .await
    {
        return cause.context(format!(
            "{reason}; recording the quarantine also failed: {e}"
        ));
    }
    cause.context(format!(
        "{reason}. It needs repair (RepairCommitmentsUsingAcs) or a restore before \
         this party is used, and replication is now refused for this participant \
         until the quarantine is lifted"
    ))
}

/// Block 1 of a restarted transfer. The source discards its forward-only
/// export when block 1 is asked for again and re-opens it on its next step
/// tick, so the first request is expected to fail once.
async fn pull_first_block<F, Fut>(next_block: &mut F) -> Result<PipeBlock>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<PipeBlock>>,
{
    let mut last = None;
    for attempt in 1..=RESTART_FIRST_BLOCK_ATTEMPTS {
        match next_block(1).await {
            Ok(block) => return Ok(block),
            Err(e) => {
                tracing::info!(
                    "block 1 not available yet (attempt {attempt}/{RESTART_FIRST_BLOCK_ATTEMPTS}): {e}"
                );
                last = Some(e);
            }
        }
        if attempt < RESTART_FIRST_BLOCK_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("block 1 was never requested")))
}

/// Block `seq`, re-requested with backoff while the source keeps failing to
/// answer. Safe because the source replays the block it served last.
async fn fetch_block<F, Fut>(
    next_block: &mut F,
    seq: u64,
    source: TransferSource,
) -> Result<PipeBlock>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<PipeBlock>>,
{
    let attempts = match source {
        TransferSource::Coordinator => acs_block_fetch_attempts(),
        TransferSource::Relay => 1,
    };
    let max_delay = Duration::from_secs(ACS_BLOCK_FETCH_MAX_DELAY_SECS);
    let mut delay = Duration::from_secs(2);
    let mut last = None;
    for attempt in 1..=attempts {
        match next_block(seq).await {
            Ok(block) => return Ok(block),
            Err(e) => {
                tracing::warn!("ACS block {seq} failed (attempt {attempt}/{attempts}): {e}");
                last = Some(e);
            }
        }
        if attempt < attempts {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(max_delay);
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("block {seq} was never requested")))
}

/// What one `ImportPartyAcs` attempt is for: the party, the synchronizer its
/// contracts sit on, and where the blocks come from.
#[derive(Clone, Copy)]
struct ImportParams<'a> {
    synchronizer_id: &'a str,
    party_id: &'a str,
    source: TransferSource,
}

/// The streamed `ImportPartyAcs` call, isolated so the caller can pair it
/// with the disconnect/reconnect bracket and restart it on a broken transfer.
async fn run_import<F, Fut>(
    config: &NodeConfig,
    storage: &SqlitePool,
    target: &ReplicationTarget,
    params: ImportParams<'_>,
    first: PipeBlock,
    next_block: &mut F,
) -> Result<(), ImportError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<PipeBlock>>,
{
    tracing::info!("Importing the ACS as it arrives...");

    let mut client = PartyManagementServiceClient::new(config.admin_channel().await?);
    let (mut tx, rx) = futures::channel::mpsc::channel::<ImportPartyAcsRequest>(IMPORT_READAHEAD);

    // Canton consumes the stream while we are still pulling blocks, so the
    // import and the transfer overlap and neither side accumulates. The RPC
    // runs concurrently rather than being awaited first, because the channel
    // is bounded: awaiting it before feeding would deadlock.
    let rpc = tokio::spawn(async move {
        client
            .import_party_acs(tonic::Request::new(rx))
            .await
            .map(|_| ())
    });

    let ImportParams {
        synchronizer_id,
        party_id,
        source,
    } = params;
    let synchronizer_id = synchronizer_id.to_string();
    let party_id = party_id.to_string();
    let build = |bytes: Vec<u8>| ImportPartyAcsRequest {
        acs_snapshot: bytes,
        synchronizer_id: Some(synchronizer_id.clone()),
        workflow_id_prefix: Some("add-party-acs-import".to_string()),
        contract_import_mode: Some(ContractImportMode::Validation as i32),
        representative_package_id_override: None,
        party_id: Some(party_id.clone()),
    };

    // Hash and count what we actually feed Canton, so the source's trailer can
    // be checked against it. Nothing is stored, so this is the only evidence
    // that what arrived is what was exported.
    let mut hasher = Sha256::new();
    let mut fed = 0u64;
    let mut logged = 0u64;
    let mut recorded = 0u64;
    // A broken transfer restarts from block 1, so anchoring the rate here (not
    // at the run's creation) keeps the reported throughput about this attempt.
    let started_at_ms = now_ms();
    record_acs_progress(
        storage,
        &target.instance_name,
        AcsTransferDirection::Import,
        0,
        0,
        started_at_ms,
    )
    .await;

    // The feeding loop's result is captured rather than propagated with `?`.
    // Returning early here would drop the RPC's JoinHandle, and tokio detaches
    // a dropped handle: the import would keep consuming queued requests while
    // the caller's bracket reconnects the synchronizers, which is exactly the
    // state Canton forbids. Every path below closes the sender and joins the
    // task first.
    let feed: Result<Option<PipeTrailer>> = async {
        let mut block = first;
        let mut seq = 1u64;
        loop {
            match block {
                PipeBlock::Data { bytes, .. } => {
                    hasher.update(&bytes);
                    fed += bytes.len() as u64;
                    // Re-chunk into the import stream: a transport block may be
                    // larger than Canton's inbound gRPC message cap (4 MiB by
                    // default), which the block size deliberately can be, since
                    // it is tuned against the Noise handler timeout instead.
                    for chunk in bytes.chunks(IMPORT_CHUNK_SIZE) {
                        // A closed receiver means the RPC already failed; that
                        // error is the informative one, so stop and let it
                        // surface below.
                        if tx.send(build(chunk.to_vec())).await.is_err() {
                            return Ok(None);
                        }
                    }
                    if fed / PROGRESS_EVERY_BYTES != logged {
                        logged = fed / PROGRESS_EVERY_BYTES;
                        tracing::info!(
                            "ACS import progress: {mib} MiB fed to Canton (block {seq})",
                            mib = fed / (1024 * 1024)
                        );
                    }
                    if fed / PROGRESS_ARTIFACT_EVERY_BYTES != recorded {
                        recorded = fed / PROGRESS_ARTIFACT_EVERY_BYTES;
                        record_acs_progress(
                            storage,
                            &target.instance_name,
                            AcsTransferDirection::Import,
                            fed,
                            seq,
                            started_at_ms,
                        )
                        .await;
                    }
                }
                PipeBlock::End { trailer, .. } => {
                    // Final sample, so the readout lands on the true total
                    // rather than the last 16 MiB boundary it crossed.
                    record_acs_progress(
                        storage,
                        &target.instance_name,
                        AcsTransferDirection::Import,
                        fed,
                        seq,
                        started_at_ms,
                    )
                    .await;
                    return Ok(Some(trailer));
                }
            }
            seq += 1;
            block = fetch_block(next_block, seq, source).await?;
        }
    }
    .await;

    // How the stream ENDS is a protocol signal, not just cleanup. ImportPartyAcs
    // "assumes the provided snapshot contains the complete and untampered ACS",
    // so closing the sender says "that was all of it". On a fetch failure that
    // would be a lie, and Canton would commit a partial ACS as though it were
    // whole. Cancel the RPC instead, so the stream breaks rather than ending.
    let trailer = match feed {
        Ok(trailer) => {
            tx.close_channel();
            drop(tx);
            let rpc_result = rpc.await.map_err(|e| ImportError::Fatal {
                fed,
                cause: anyhow::Error::from(e).context("the ACS import task did not finish"),
            })?;
            rpc_result.map_err(|status| import_rpc_error(status, fed))?;
            trailer
        }
        Err(cause) => {
            rpc.abort();
            let _ = rpc.await;
            drop(tx);
            return Err(ImportError::Transfer { fed, cause });
        }
    };

    let Some(trailer) = trailer else {
        return Err(ImportError::Fatal {
            fed,
            cause: anyhow::anyhow!("the ACS import stream closed before the export finished"),
        });
    };
    let digest = hex::encode(hasher.finalize());
    if fed != trailer.total_len || digest != trailer.sha256 {
        return Err(ImportError::Fatal {
            fed,
            cause: anyhow::anyhow!(
                "the imported ACS does not match the source: fed {fed} bytes (sha256 \
                 {digest}), source exported {expected} bytes (sha256 {expected_digest}). \
                 The participant now holds an ACS that may be incomplete and needs \
                 repair before the party is used",
                expected = trailer.total_len,
                expected_digest = trailer.sha256
            ),
        });
    }

    tracing::info!("Imported {fed} bytes, digest verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(alias: &str, healthy: bool) -> list_connected_synchronizers_response::Result {
        list_connected_synchronizers_response::Result {
            synchronizer_alias: alias.to_string(),
            healthy,
            ..Default::default()
        }
    }

    #[test]
    fn healthy_only_when_alias_present_and_flagged_healthy() {
        let alias = "global-domain";

        // Present and healthy → the reconnect is genuinely complete.
        assert!(synchronizer_healthy(&[connected(alias, true)], alias));

        // Present but NOT healthy → reconnect accepted but replay not done yet;
        // must not be reported as success (the crux of the fix).
        assert!(!synchronizer_healthy(&[connected(alias, false)], alias));

        // Absent → participant still disconnected (or connected elsewhere).
        assert!(!synchronizer_healthy(&[connected("other", true)], alias));

        // Empty → fully disconnected / crash-looping.
        assert!(!synchronizer_healthy(&[], alias));

        // The right synchronizer healthy among several → success.
        assert!(synchronizer_healthy(
            &[connected("other", false), connected(alias, true)],
            alias,
        ));
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn vetted_not_held_names_each_missing_package() {
        let vetted = ids(&["a", "b", "c"]);
        let held: HashSet<String> = ids(&["b"]).into_iter().collect();

        assert_eq!(vetted_not_held(&vetted, &held), vec!["a", "c"]);
    }

    #[test]
    fn vetted_not_held_is_empty_when_every_vetted_package_is_held() {
        let vetted = ids(&["a", "b"]);
        let held: HashSet<String> = ids(&["a", "b"]).into_iter().collect();

        assert!(vetted_not_held(&vetted, &held).is_empty());
    }

    #[test]
    fn vetted_not_held_ignores_packages_held_but_not_vetted() {
        let vetted = ids(&["a"]);
        let held: HashSet<String> = ids(&["a", "unvetted"]).into_iter().collect();

        assert!(vetted_not_held(&vetted, &held).is_empty());
    }

    #[test]
    fn vetted_not_held_is_empty_when_nothing_is_vetted() {
        let held: HashSet<String> = ids(&["a"]).into_iter().collect();

        assert!(vetted_not_held(&[], &held).is_empty());
    }
}
