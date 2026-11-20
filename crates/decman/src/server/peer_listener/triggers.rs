//! The workflow triggers the listener shares across connections: invitations, cancel and retry.

use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::{RwLock, mpsc};

use crate::{
    canton_id::CantonId,
    config::{NodeConfig, PartyCredentials},
    db::schema::{Commitable, SchemaRead, SchemaWrite},
    server::{
        AddPartyInvitePayload, ChangeThresholdInvitePayload, ContractsInvitePayload,
        DarsInvitePayload, InvitationType, KickInvitePayload, OnboardingInvitePayload, PeerJob,
        PendingInvitation, RotateKeyInvitePayload, WorkflowProgress, WorkflowRegistry,
        WorkflowRole, refire_peer, state::PeerChunkCache, workflow_exclusion,
    },
};
use common::api::ContractDeploymentIntent;

/// Workflow triggers shared across Noise server handlers
#[derive(Clone)]
pub(in crate::server) struct WorkflowTriggers {
    pub(in crate::server) pending_invitations: Arc<RwLock<Vec<PendingInvitation>>>,
    /// Full node config — read by handler arms that need the participant
    /// identity, admin URL, or synchronizer alias as a bundle (e.g.
    /// `list_my_owner_keys`'s P2P filter, see #149).
    pub(in crate::server) config: NodeConfig,
    /// Cache for chunked `RequestDar` responses, keyed by the requesting
    /// peer's pubkey (hex). Populated when a requested DAR exceeds
    /// `MAX_PAYLOAD_SIZE`; consumed by subsequent GetChunk requests from the
    /// same peer. TTL: 30 seconds. One entry per peer; replaced on the next
    /// `RequestDar` from the same peer.
    pub(in crate::server) peer_chunk_cache: PeerChunkCache,
    pub(in crate::server) db: SqlitePool,
    /// Read by the `RequestMemberParty` listener arm.
    pub(in crate::server) party_credentials: Arc<RwLock<Vec<PartyCredentials>>>,
    /// Every in-flight workflow this node owns, keyed by `instance_name`. The
    /// listener routes a peer's workflow-command (`Message::instance`) to the
    /// matching coordinator run via `workflows.route(..)`.
    pub(in crate::server) workflows: WorkflowRegistry,
    /// Used by the `RetryWorkflow` listener arm to re-enqueue Failed peer runs
    /// as `PeerJob`s.
    pub(in crate::server) peer_job_sender: mpsc::UnboundedSender<PeerJob>,
}

pub(super) enum InvitationMeta {
    None,
    Onboarding(OnboardingInvitePayload),
    Dars(DarsInvitePayload),
    Kick(KickInvitePayload),
    Contracts(ContractsInvitePayload),
    AddParty(AddPartyInvitePayload),
    ChangeThreshold(ChangeThresholdInvitePayload),
    RotateKey(RotateKeyInvitePayload),
}

/// The fields of a pending invitation that its invite payload fills in.
/// What a kind does not carry stays empty.
#[derive(Default)]
struct InvitationFields {
    prefix: Option<String>,
    participants: Vec<CantonId>,
    dar_filenames: Vec<String>,
    dar_hashes: Vec<String>,
    kicked_participant: Option<CantonId>,
    kicked_owner_key: Option<String>,
    rotated_key: Option<String>,
    new_participant: Option<CantonId>,
    new_threshold: Option<i32>,
    previous_threshold: Option<i32>,
    confirmation_threshold: Option<i32>,
    dec_party_id: Option<CantonId>,
    package_names: Vec<String>,
    contract_intents: Vec<ContractDeploymentIntent>,
    workflow_instance: Option<String>,
}

impl From<InvitationMeta> for InvitationFields {
    fn from(meta: InvitationMeta) -> Self {
        match meta {
            InvitationMeta::None => Self::default(),
            InvitationMeta::Onboarding(p) => Self {
                prefix: Some(p.prefix),
                participants: p.participants,
                new_threshold: p.threshold,
                confirmation_threshold: p.confirmation_threshold,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::Dars(p) => Self {
                dar_filenames: p.dar_filenames,
                dar_hashes: p.dar_hashes,
                participants: p.participants,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::Kick(p) => Self {
                kicked_participant: p.kicked_participant,
                kicked_owner_key: p.kicked_owner_key,
                new_threshold: Some(p.new_threshold),
                previous_threshold: Some(p.previous_threshold),
                confirmation_threshold: p.confirmation_threshold,
                dec_party_id: Some(p.dec_party_id),
                participants: p.participants,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::Contracts(p) => Self {
                dec_party_id: Some(p.dec_party_id),
                participants: p.participants,
                package_names: p.package_names,
                contract_intents: p.contract_intents,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::AddParty(p) => Self {
                new_participant: Some(p.new_participant),
                new_threshold: Some(p.new_threshold),
                previous_threshold: Some(p.previous_threshold),
                confirmation_threshold: p.confirmation_threshold,
                dec_party_id: Some(p.dec_party_id),
                participants: p.participants,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::ChangeThreshold(p) => Self {
                new_threshold: Some(p.new_threshold),
                previous_threshold: Some(p.previous_threshold),
                confirmation_threshold: p.confirmation_threshold,
                dec_party_id: Some(p.dec_party_id),
                participants: p.participants,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
            InvitationMeta::RotateKey(p) => Self {
                rotated_key: Some(p.rotated_key),
                new_threshold: Some(p.threshold),
                confirmation_threshold: Some(p.confirmation_threshold),
                dec_party_id: Some(p.dec_party_id),
                participants: p.participants,
                workflow_instance: p.workflow_instance,
                ..Self::default()
            },
        }
    }
}

impl WorkflowTriggers {
    pub(super) async fn record_invitation(
        &self,
        invitation_type: InvitationType,
        coordinator_pubkey: &str,
        meta: InvitationMeta,
    ) {
        let InvitationFields {
            prefix,
            participants,
            dar_filenames,
            dar_hashes,
            kicked_participant,
            kicked_owner_key,
            rotated_key,
            new_participant,
            new_threshold,
            previous_threshold,
            confirmation_threshold,
            dec_party_id,
            package_names,
            contract_intents,
            workflow_instance,
        } = meta.into();
        // Key the id on the coordinator's run instance when available so a
        // NEW run's invite never silently morphs an older card in place — an
        // accept/decline racing the replacement then misses (404) instead of
        // acting on an invitation the user never saw. Re-sends of the SAME
        // run still dedup (same instance → same id). Invites from old
        // coordinators (no instance) keep the legacy type+pubkey id.
        let type_str = invitation_type.as_str().to_lowercase();
        let pubkey_short = &coordinator_pubkey[..16];
        let id = match &workflow_instance {
            Some(instance) => format!("{type_str}-{pubkey_short}-{instance}"),
            None => format!("{type_str}-{pubkey_short}"),
        };
        let invitation = PendingInvitation {
            id,
            invitation_type,
            coordinator_pubkey: coordinator_pubkey.to_string(),
            coordinator_name: None,
            received_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            prefix,
            participants,
            dar_filenames,
            dar_hashes,
            kicked_participant,
            kicked_owner_key,
            rotated_key,
            new_participant,
            new_threshold,
            previous_threshold,
            confirmation_threshold,
            dec_party_id,
            package_names,
            contract_intents,
            workflow_instance,
        };

        // Dedup by `id` (which includes the coordinator's run `instance`), not
        // by (type, coordinator): a coordinator can now run several workflows
        // of the same kind concurrently, so each distinct run must surface as
        // its own card. Only a re-send of the SAME run (same id) replaces the
        // existing card; `upsert_pending_invitation` is keyed on `id`, so the
        // upsert alone dedups same-run re-sends without dropping sibling runs.
        //
        // A coordinator resends a DAR run's invitation when it cannot
        // confirm delivery. If this node already answered that run, the
        // resend changes nothing: an accepted or declined invitation never
        // becomes pending again. Only DAR invitations are resent, and only
        // DAR run names are unique per run. Other kinds keep the plain
        // upsert, because a party creation reuses `{prefix}-creation` for
        // each attempt. Legacy ids carry no run and keep the upsert too.
        let guarded = invitation.invitation_type == InvitationType::Dars
            && invitation.workflow_instance.is_some();
        match self.db.begin_transaction().await {
            Ok(mut tx) => {
                let stored = if guarded {
                    tx.insert_pending_invitation_unless_handled(&invitation)
                        .await
                } else {
                    tx.upsert_pending_invitation(&invitation)
                        .await
                        .map(|()| true)
                };
                match stored {
                    Ok(true) => {
                        if let Err(e) = Commitable::commit(tx).await {
                            tracing::warn!("Failed to commit pending invitation: {e}");
                        }
                    }
                    Ok(false) => {
                        tracing::info!(
                            "Ignored invitation {id}: this node already handled it",
                            id = invitation.id
                        );
                        return;
                    }
                    Err(e) => tracing::warn!("Failed to persist pending invitation: {e}"),
                }
            }
            Err(e) => tracing::warn!("Failed to begin tx for pending invitation: {e}"),
        }

        let mut invitations = self.pending_invitations.write().await;
        invitations.retain(|i| i.id != invitation.id);
        invitations.push(invitation);

        // Bound the per-coordinator backlog: invites are recorded
        // unconditionally now (no busy-gating), so a buggy or hostile —
        // though authenticated — peer could otherwise grow
        // pending_invitations without limit by inventing fresh instances.
        // Keep the newest MAX_PENDING_INVITES_PER_COORDINATOR per sender,
        // evicting the oldest.
        const MAX_PENDING_INVITES_PER_COORDINATOR: usize = 16;
        let coordinator = invitations
            .last()
            .map(|i| i.coordinator_pubkey.clone())
            .unwrap_or_default();
        let mut from_sender: Vec<(i64, String)> = invitations
            .iter()
            .filter(|i| i.coordinator_pubkey == coordinator)
            .map(|i| (i.received_at, i.id.clone()))
            .collect();
        if from_sender.len() > MAX_PENDING_INVITES_PER_COORDINATOR {
            from_sender.sort_by_key(|(at, _)| *at);
            let evict: Vec<String> = from_sender
                [..from_sender.len() - MAX_PENDING_INVITES_PER_COORDINATOR]
                .iter()
                .map(|(_, id)| id.clone())
                .collect();
            tracing::warn!(
                "Pending-invitation cap hit for coordinator {coordinator}: evicting {} \
                 oldest invite(s)",
                evict.len()
            );
            invitations.retain(|i| !evict.contains(&i.id));
            drop(invitations);
            match self.db.begin_transaction().await {
                Ok(mut tx) => {
                    let mut ok = true;
                    for id in &evict {
                        if let Err(e) = tx.delete_pending_invitation(id).await {
                            tracing::warn!("Failed to delete evicted invitation {id}: {e}");
                            ok = false;
                            break;
                        }
                    }
                    if ok && let Err(e) = Commitable::commit(tx).await {
                        tracing::warn!("Failed to commit invitation eviction: {e}");
                    }
                }
                Err(e) => tracing::warn!("Failed to begin tx for invitation eviction: {e}"),
            }
        }
    }

    /// Drop pending invitations from `coordinator_pubkey`. When `instance` is
    /// non-empty (the CancelInvite was stamped with the cancelled run's
    /// `instance_name`), drop only the invitation(s) for that run so a sibling
    /// concurrent run's invite survives. An empty `instance` (legacy
    /// coordinator) keeps the old drop-everything-from-sender behaviour.
    pub(super) async fn drop_invitations_from(&self, coordinator_pubkey: &str, instance: &str) {
        let mut invitations = self.pending_invitations.write().await;
        let matches = |i: &PendingInvitation| {
            i.coordinator_pubkey == coordinator_pubkey
                && (instance.is_empty() || i.workflow_instance.as_deref() == Some(instance))
        };
        let dropped_ids: Vec<String> = invitations
            .iter()
            .filter(|i| matches(i))
            .map(|i| i.id.clone())
            .collect();
        invitations.retain(|i| !matches(i));
        drop(invitations);

        match self.db.begin_transaction().await {
            Ok(mut tx) => {
                let result = if instance.is_empty() {
                    tx.delete_pending_invitations_by_coordinator(coordinator_pubkey)
                        .await
                } else {
                    let mut res = Ok(());
                    for id in &dropped_ids {
                        if let Err(e) = tx.delete_pending_invitation(id).await {
                            res = Err(e);
                            break;
                        }
                    }
                    res
                };
                if let Err(e) = result {
                    tracing::warn!("Failed to delete persisted invitations: {e}");
                } else if let Err(e) = Commitable::commit(tx).await {
                    tracing::warn!("Failed to commit invitation deletion: {e}");
                }
            }
            Err(e) => tracing::warn!("Failed to begin tx for invitation deletion: {e}"),
        }
    }

    /// Cancel peer-side workflow_runs whose coordinator matches the sender of
    /// a CancelInvite. Same authority — the coordinator who started the
    /// workflow is also the one who's allowed to abort it. Used by the
    /// CancelInvite listener arm so a single message covers both un-accepted
    /// invites AND accepted-but-running runs. When `instance` is non-empty,
    /// only the run(s) belonging to that coordinator run are cancelled —
    /// sibling concurrent runs from the same coordinator keep going; empty
    /// (legacy sender) cancels everything from the sender as before.
    pub(super) async fn cancel_peer_runs_from(&self, coordinator_pubkey: &str, instance: &str) {
        let runs = match SchemaRead::get_in_progress_workflow_runs(&self.db).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("cancel_peer_runs_from: load failed: {e}");
                return;
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for run in runs.into_iter().filter(|r| {
            r.role == WorkflowRole::Peer
                && r.coordinator_pubkey.as_deref() == Some(coordinator_pubkey)
                && (instance.is_empty() || r.coordinator_instance.as_deref() == Some(instance))
        }) {
            let mut tx = match self.db.begin_transaction().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("cancel_peer_runs_from: begin_transaction: {e}");
                    continue;
                }
            };
            if let Err(e) = tx
                .set_workflow_run_status(
                    &run.instance_name,
                    WorkflowProgress::Cancelled,
                    Some("Coordinator cancelled the workflow"),
                    now,
                )
                .await
            {
                tracing::warn!(
                    "cancel_peer_runs_from: update failed for {}: {e}",
                    run.instance_name
                );
                continue;
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::warn!(
                    "cancel_peer_runs_from: commit failed for {}: {e}",
                    run.instance_name
                );
            } else {
                tracing::info!(
                    "Cancelled peer workflow run {} (coordinator cancelled)",
                    run.instance_name
                );
            }
        }
    }

    /// Coordinator-initiated retry: find Failed peer rows whose
    /// `coordinator_pubkey` matches the sender, flip them back to InProgress,
    /// and re-enqueue their peer jobs. Same authority model as
    /// `cancel_peer_runs_from` — the coordinator who started the run is also
    /// the one allowed to retry it. When `instance` is non-empty, only the
    /// run(s) belonging to that coordinator run are retried; empty (legacy
    /// sender) retries every Failed run from the sender as before.
    pub(super) async fn retry_peer_runs_from(&self, coordinator_pubkey: &str, instance: &str) {
        let runs = match SchemaRead::get_visible_workflow_runs(&self.db).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("retry_peer_runs_from: load failed: {e}");
                return;
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for run in runs.into_iter().filter(|r| {
            r.role == WorkflowRole::Peer
                && r.status == WorkflowProgress::Failed
                && r.coordinator_pubkey.as_deref() == Some(coordinator_pubkey)
                && (instance.is_empty() || r.coordinator_instance.as_deref() == Some(instance))
        }) {
            let _start = if let Some(party) = &run.dec_party_id {
                match workflow_exclusion::claim_party_for_workflow(&self.workflows, &self.db, party)
                    .await
                {
                    Ok(claim) => Some(claim),
                    Err(refusal) => {
                        if matches!(
                            refusal,
                            workflow_exclusion::PartyStartRefusal::Unavailable { .. }
                        ) {
                            tracing::error!(error = ?refusal, "Cannot retry peer workflow");
                        } else {
                            tracing::warn!(%refusal, "Cannot retry peer workflow");
                        }
                        continue;
                    }
                }
            } else {
                None
            };
            let mut tx = match self.db.begin_transaction().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("retry_peer_runs_from: begin_transaction: {e}");
                    continue;
                }
            };
            // Conditional on Failed: a cancel that landed after the read above
            // keeps its status, and so does a retry that another request won.
            match tx.reopen_failed_workflow_run(&run.instance_name, now).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        "retry_peer_runs_from: {} is no longer Failed; not re-firing it",
                        run.instance_name
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        "retry_peer_runs_from: status flip failed for {}: {e}",
                        run.instance_name
                    );
                    continue;
                }
            }
            if let Err(e) = Commitable::commit(tx).await {
                tracing::warn!(
                    "retry_peer_runs_from: commit failed for {}: {e}",
                    run.instance_name
                );
                continue;
            }
            refire_peer(&run, &self.peer_job_sender);
            tracing::info!(
                "Re-fired peer workflow run {} (coordinator retried)",
                run.instance_name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::MIGRATOR,
        server::{AppState, WorkflowKind},
    };

    use super::super::test_support::{dars_run, pid, save};

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn peer_retry_respects_party_exclusion(pool: SqlitePool) -> anyhow::Result<()> {
        let party = pid("party", 66)?;
        let mut failed = dars_run("peer-retry", Vec::new())?;
        failed.kind = WorkflowKind::AddParty;
        failed.role = WorkflowRole::Peer;
        failed.status = WorkflowProgress::Failed;
        failed.dec_party_id = Some(party.clone());
        failed.coordinator_pubkey = Some("coordinator".to_string());
        failed.coordinator_instance = Some("remote-run".to_string());
        save(&pool, &failed).await?;
        let state = AppState::for_test_on(None, pool.clone());
        let (sender, mut jobs) = tokio::sync::mpsc::unbounded_channel();
        let triggers = WorkflowTriggers {
            pending_invitations: state.pending_invitations.clone(),
            config: state.config.clone(),
            peer_chunk_cache: Default::default(),
            db: pool.clone(),
            party_credentials: state.party_credentials.clone(),
            workflows: state.workflows.clone(),
            peer_job_sender: sender,
        };
        let claim = state.workflows.claim_start(&party).expect("fresh party");
        triggers
            .retry_peer_runs_from("coordinator", "remote-run")
            .await;
        assert!(jobs.try_recv().is_err());
        assert_eq!(
            pool.get_workflow_run("peer-retry").await?.unwrap().status,
            WorkflowProgress::Failed
        );
        drop(claim);
        let mut active = dars_run("active-other", Vec::new())?;
        active.dec_party_id = Some(party);
        save(&pool, &active).await?;
        triggers
            .retry_peer_runs_from("coordinator", "remote-run")
            .await;
        assert!(jobs.try_recv().is_err());
        assert_eq!(
            pool.get_workflow_run("peer-retry").await?.unwrap().status,
            WorkflowProgress::Failed
        );
        active.status = WorkflowProgress::Completed;
        save(&pool, &active).await?;
        triggers
            .retry_peer_runs_from("coordinator", "remote-run")
            .await;
        assert_eq!(jobs.try_recv()?.instance_name, "peer-retry");
        assert_eq!(
            pool.get_workflow_run("peer-retry").await?.unwrap().status,
            WorkflowProgress::InProgress
        );
        Ok(())
    }
}

#[cfg(test)]
mod record_invitation_tests {
    //! Pins the pending invitation each invite kind records: every field the
    //! card shows, in memory and in the database.

    use std::collections::HashMap;

    use serde_json::{Value, json};
    use tokio::sync::Mutex;

    use super::*;
    use crate::db::MIGRATOR;

    type Result<T = ()> = anyhow::Result<T>;

    const PUBKEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn cid(prefix: &str) -> String {
        format!("{prefix}::1220{}", "a".repeat(64))
    }

    fn triggers(db: SqlitePool) -> WorkflowTriggers {
        WorkflowTriggers {
            pending_invitations: Arc::new(RwLock::new(Vec::new())),
            config: NodeConfig::default(),
            peer_chunk_cache: Arc::new(Mutex::new(HashMap::new())),
            db,
            party_credentials: Arc::new(RwLock::new(Vec::new())),
            workflows: WorkflowRegistry::new(),
            peer_job_sender: mpsc::unbounded_channel().0,
        }
    }

    fn payload<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
        Ok(serde_json::from_value(value)?)
    }

    /// Record `meta` as an invitation of `invitation_type`, and return the
    /// recorded invitation as JSON without its receive time. Assert the
    /// database row reads back the same.
    async fn record(
        db: &SqlitePool,
        invitation_type: InvitationType,
        meta: InvitationMeta,
    ) -> Result<Value> {
        let triggers = triggers(db.clone());
        triggers
            .record_invitation(invitation_type, PUBKEY, meta)
            .await;
        let recorded = triggers
            .pending_invitations
            .read()
            .await
            .last()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("nothing was recorded"))?;
        let stored = db
            .get_all_pending_invitations()
            .await?
            .into_iter()
            .find(|i| i.id == recorded.id)
            .ok_or_else(|| anyhow::anyhow!("nothing was stored"))?;
        let mut recorded = serde_json::to_value(recorded)?;
        let mut stored = serde_json::to_value(stored)?;
        for invitation in [&mut recorded, &mut stored] {
            invitation
                .as_object_mut()
                .map(|fields| fields.remove("received_at"));
        }
        assert_eq!(stored, recorded);
        Ok(recorded)
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn each_kind_records_its_fields(db: SqlitePool) -> Result {
        let instance = "run-1";
        let base = |kind: &str, id: &str| {
            json!({
                "id": id,
                "invitation_type": kind,
                "coordinator_pubkey": PUBKEY,
                "coordinator_name": null,
            })
        };
        let with = |mut base: Value, fields: Value| {
            if let (Some(base), Some(fields)) = (base.as_object_mut(), fields.as_object()) {
                base.extend(fields.clone());
            }
            base
        };

        let onboarding = record(
            &db,
            InvitationType::Onboarding,
            InvitationMeta::Onboarding(payload(json!({
                "prefix": "newparty",
                "participants": [cid("p1")],
                "threshold": 2,
                "confirmation_threshold": 1,
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            onboarding,
            with(
                base("Onboarding", "onboarding-0123456789abcdef-run-1"),
                json!({
                    "prefix": "newparty",
                    "participants": [cid("p1")],
                    "new_threshold": 2,
                    "confirmation_threshold": 1,
                    "workflow_instance": instance,
                })
            )
        );

        let dars = record(
            &db,
            InvitationType::Dars,
            InvitationMeta::Dars(payload(json!({
                "dar_filenames": ["app.dar"],
                "dar_hashes": ["hash"],
                "participants": [cid("p1")],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            dars,
            with(
                base("Dars", "dars-0123456789abcdef-run-1"),
                json!({
                    "dar_filenames": ["app.dar"],
                    "dar_hashes": ["hash"],
                    "participants": [cid("p1")],
                    "workflow_instance": instance,
                })
            )
        );

        let kick = record(
            &db,
            InvitationType::Kick,
            InvitationMeta::Kick(payload(json!({
                "dec_party_id": cid("dec"),
                "kicked_participant": cid("p2"),
                "kicked_owner_key": "k2",
                "new_threshold": 1,
                "previous_threshold": 2,
                "confirmation_threshold": 1,
                "participants": [cid("p1")],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            kick,
            with(
                base("Kick", "kick-0123456789abcdef-run-1"),
                json!({
                    "participants": [cid("p1")],
                    "kicked_participant": cid("p2"),
                    "kicked_owner_key": "k2",
                    "new_threshold": 1,
                    "previous_threshold": 2,
                    "confirmation_threshold": 1,
                    "dec_party_id": cid("dec"),
                    "workflow_instance": instance,
                })
            )
        );

        let contracts = record(
            &db,
            InvitationType::Contracts,
            InvitationMeta::Contracts(payload(json!({
                "dec_party_id": cid("dec"),
                "participants": [cid("p1")],
                "package_names": ["Governance Core"],
                "contract_intents": [{
                    "package_id": "pkg",
                    "module_name": "Governance.Rules",
                    "entity_name": "GovernanceRules",
                    "argument_hash": "hash",
                }],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            contracts,
            with(
                base("Contracts", "contracts-0123456789abcdef-run-1"),
                json!({
                    "participants": [cid("p1")],
                    "dec_party_id": cid("dec"),
                    "package_names": ["Governance Core"],
                    "contract_intents": [{
                        "package_id": "pkg",
                        "module_name": "Governance.Rules",
                        "entity_name": "GovernanceRules",
                        "argument_hash": "hash",
                    }],
                    "workflow_instance": instance,
                })
            )
        );

        let add_party = record(
            &db,
            InvitationType::AddParty,
            InvitationMeta::AddParty(payload(json!({
                "dec_party_id": cid("dec"),
                "new_participant": cid("p4"),
                "new_threshold": 2,
                "previous_threshold": 1,
                "confirmation_threshold": 2,
                "participants": [cid("p1")],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            add_party,
            with(
                base("AddParty", "addparty-0123456789abcdef-run-1"),
                json!({
                    "participants": [cid("p1")],
                    "new_threshold": 2,
                    "previous_threshold": 1,
                    "confirmation_threshold": 2,
                    "dec_party_id": cid("dec"),
                    "new_participant": cid("p4"),
                    "workflow_instance": instance,
                })
            )
        );

        let change_threshold = record(
            &db,
            InvitationType::ChangeThreshold,
            InvitationMeta::ChangeThreshold(payload(json!({
                "dec_party_id": cid("dec"),
                "new_threshold": 3,
                "previous_threshold": 2,
                "confirmation_threshold": 2,
                "participants": [cid("p1")],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            change_threshold,
            with(
                base("ChangeThreshold", "changethreshold-0123456789abcdef-run-1"),
                json!({
                    "participants": [cid("p1")],
                    "new_threshold": 3,
                    "previous_threshold": 2,
                    "confirmation_threshold": 2,
                    "dec_party_id": cid("dec"),
                    "workflow_instance": instance,
                })
            )
        );

        let rotate_key = record(
            &db,
            InvitationType::RotateKey,
            InvitationMeta::RotateKey(payload(json!({
                "dec_party_id": cid("dec"),
                "rotated_key": "1220rotated",
                "threshold": 2,
                "confirmation_threshold": 1,
                "participants": [cid("p1")],
                "workflow_instance": instance,
            }))?),
        )
        .await?;
        assert_eq!(
            rotate_key,
            with(
                base("RotateKey", "rotatekey-0123456789abcdef-run-1"),
                json!({
                    "participants": [cid("p1")],
                    "rotated_key": "1220rotated",
                    "new_threshold": 2,
                    "confirmation_threshold": 1,
                    "dec_party_id": cid("dec"),
                    "workflow_instance": instance,
                })
            )
        );

        // An invite whose payload did not decode records only its kind, under
        // the legacy id.
        let bare = record(&db, InvitationType::Kick, InvitationMeta::None).await?;
        assert_eq!(bare, base("Kick", "kick-0123456789abcdef"));
        Ok(())
    }
}
