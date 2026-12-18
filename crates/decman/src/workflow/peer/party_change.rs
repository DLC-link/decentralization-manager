//! The membership-change commands: sign a kick, change-threshold or
//! add-party proposal pair, and retire legacy keys.

use sqlx::SqlitePool;

use anyhow::Context;

use super::{
    failure::{check_with_one_owner_refresh, record_signature_upload},
    payload::{decode_add_party_config, is_new_member},
    run::{Next, PeerRun, StepError, StepResult, peer_run_is_cancelled},
};
use crate::{
    config::NodeConfig,
    error::Result,
    noise::{MessageType, client::NoiseClient},
    server::WorkflowKind,
    utils,
    workflow::{
        add_party, change_threshold, ensure_run_in_progress, kick, onboarding, party_replication,
        topology,
    },
};

impl PeerRun {
    /// RetireLegacyKeys: retire the legacy keys of the accepted party.
    pub(super) async fn retire_legacy_keys(&mut self, payload: &[u8]) -> StepResult<Next> {
        if self.expectations.kind == WorkflowKind::AddParty
            && let Ok(add_config) = decode_add_party_config(payload)
        {
            let record = async {
                self.expectations
                    .check_dec_party(&add_config.decentralized_party_id)?;
                self.expectations
                    .check_new_participant(&add_config.new_participant_id)?;
                add_party::owner_proof::record_saved(
                    &self.node_config,
                    &self.db,
                    &self.instance_name,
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
        let Some(party) = self.expectations.dec_party_id.as_ref() else {
            return Err(StepError::Retry(
                "No accepted party for legacy key retirement".to_string(),
            ));
        };
        // A failure retries like any other step. Ending the run here
        // would skip RecordKey, and this node would keep the old key
        // on record for the coordinator.
        let retired = async {
            ensure_run_in_progress(&self.db, &self.instance_name).await?;
            let synchronizer_id = utils::get_synchronizer_id(&self.node_config).await?;
            // A cancel can land during a retry backoff, so each
            // signing attempt reads the row again.
            topology::retire_legacy_keys_while(&self.node_config, &synchronizer_id, party, || {
                ensure_run_in_progress(&self.db, &self.instance_name)
            })
            .await
        }
        .await;
        if let Err(e) = retired {
            // A cancel during a retry backoff is not a step failure:
            // counting it would end the run as Failed.
            if peer_run_is_cancelled(&self.db, &self.instance_name)
                .await
                .unwrap_or(false)
            {
                tracing::info!(
                    "Peer run {instance_name} was cancelled during legacy key retirement",
                    instance_name = self.instance_name
                );
                return Ok(Next::Stop);
            }
            return Err(StepError::Retry(format!(
                "Failed to retire the legacy key mapping: {e:#}"
            )));
        }
        self.consecutive_step_failures = 0;
        self.client
            .send(
                MessageType::StatusUpdate,
                topology::RETIRED_LEGACY_KEYS_STATUS.to_vec(),
            )
            .await?;
        Ok(Next::Poll)
    }

    /// Sign the DNS + P2P proposal pair of a membership change: the
    /// SignKick, SignChangeThreshold and SignAddParty commands. Only an
    /// add-party run names a new member, and only the new member does more
    /// than sign.
    pub(super) async fn sign_membership(
        &mut self,
        membership: Membership,
        payload: &[u8],
    ) -> StepResult {
        let label = membership.label();
        tracing::info!("Executing: Sign {label} proposals");
        if payload.is_empty() {
            return Err(StepError::Retry(format!(
                "No {label} proposals payload received from coordinator"
            )));
        }

        let items = match utils::decode_length_prefixed(payload, 3) {
            Ok(items) => items,
            Err(e) => {
                return Err(StepError::Retry(format!(
                    "Failed to decode {command} payload: {e}",
                    command = membership.command()
                )));
            }
        };
        let add_party_config = membership.decode_config(&items[0])?;

        if let Membership::Kick = membership {
            let checked = check_with_one_owner_refresh(
                &mut self.refreshed_owner_keys,
                || {
                    self.expectations.check_party_proposals(
                        &self.node_config,
                        &self.db,
                        &self.instance_name,
                        &items[1],
                        &items[2],
                    )
                },
                || async {
                    if let Some(party) = &self.expectations.dec_party_id {
                        crate::server::refresh_cached_owner_keys(
                            &self.node_config,
                            &self.db,
                            party,
                        )
                        .await;
                    }
                },
            )
            .await;
            if let Err(e) = checked {
                return Err(StepError::Retry(format!(
                    "{node} refuses the coordinator's kick proposals: {e}",
                    node = self.expectations.self_id
                )));
            }
        } else {
            let proposals_check = async {
                if let Some(add_party_config) = &add_party_config {
                    self.expectations
                        .check_dec_party(&add_party_config.decentralized_party_id)?;
                    self.expectations
                        .check_new_participant(&add_party_config.new_participant_id)?;
                }
                self.expectations
                    .check_party_proposals(
                        &self.node_config,
                        &self.db,
                        &self.instance_name,
                        &items[1],
                        &items[2],
                    )
                    .await
            }
            .await;
            if let Err(e) = proposals_check {
                return Err(StepError::Retry(format!(
                    "Refusing the coordinator's {label} proposals: {e}"
                )));
            }
        }

        let new_member = add_party_config
            .as_ref()
            .filter(|config| is_new_member(&self.node_config, config));
        if new_member.is_some()
            && let Err(e) = party_replication::check_vetted_packages_held(&self.node_config).await
        {
            return Err(StepError::Retry(format!(
                "Refusing to sign as the new member: {e:#}"
            )));
        }

        let proposal_data = utils::encode_length_prefixed(&[&items[1], &items[2]]);
        if let Err(e) = membership
            .sign_proposals(
                &self.node_config,
                &self.db,
                &self.instance_name,
                &proposal_data,
            )
            .await
        {
            return Err(StepError::Retry(format!("Step execution failed: {e}")));
        }
        // The new member leaves the synchronizer before its signature can
        // let the coordinator authorize the mapping. From the moment the
        // mapping is effective it receives the party's traffic, and it
        // must not journal any of it until the ACS import has landed.
        // Its own store has to hold the proposal first: disconnected, it
        // will not see the mapping take effect, and the import checks for it.
        if let Some(add_party_config) = &new_member
            && let Err(e) = async {
                add_party::peer::wait_for_hosting_proposal(
                    &self.node_config,
                    &add_party_config.decentralized_party_id,
                )
                .await?;
                party_replication::open_import_window(
                    &self.node_config,
                    &self.db,
                    &add_party_config.replication_target(&self.instance_name),
                )
                .await
            }
            .await
        {
            return Err(StepError::Retry(format!(
                "Failed to open the ACS import window: {e:#}"
            )));
        }
        self.consecutive_step_failures = 0;
        record_signature_upload(
            &mut self.consecutive_upload_failures,
            membership.message_type(),
            membership
                .send_signatures(
                    &self.client,
                    &self.db,
                    &self.instance_name,
                    &self.node_config,
                    add_party_config.as_ref(),
                )
                .await,
        )
        .await?;

        // Identity hook (new member): same point in the protocol
        // where onboarding peers persist their identity — the party
        // id is authoritative from the config, and the keys were
        // written by GenerateAddPartyKeys.
        if let Some(add_party_config) = &new_member
            && let Err(e) = onboarding::peer::copy_self_identity_for_party(
                &self.db,
                &self.instance_name,
                &self.node_config,
                &add_party_config.decentralized_party_id,
            )
            .await
        {
            tracing::error!(
                "Failed to copy self identity for {party}: {e}",
                party = add_party_config.decentralized_party_id
            );
        }
        Ok(())
    }
}

/// The membership changes whose peers sign a DNS + P2P proposal pair.
#[derive(Clone, Copy)]
pub(super) enum Membership {
    Kick,
    ChangeThreshold,
    AddParty,
}

impl Membership {
    /// The workflow, as the sign step's log lines and errors name it.
    fn label(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::ChangeThreshold => "change-threshold",
            Self::AddParty => "add-party",
        }
    }

    /// The sign command, as its decode error names it.
    fn command(self) -> &'static str {
        match self {
            Self::Kick => "SignKick",
            Self::ChangeThreshold => "SignChangeThreshold",
            Self::AddParty => "SignAddParty",
        }
    }

    /// The sign command, as the signature upload budget names it.
    fn message_type(self) -> MessageType {
        match self {
            Self::Kick => MessageType::SignKick,
            Self::ChangeThreshold => MessageType::SignChangeThreshold,
            Self::AddParty => MessageType::SignAddParty,
        }
    }

    /// Decode the config the sign command carries. Kick and change-threshold
    /// only check that it parses. Add-party returns it, because the step
    /// checks its party and new member too.
    fn decode_config(self, config: &[u8]) -> StepResult<Option<add_party::AddPartyConfig>> {
        match self {
            Self::Kick => {
                let _kick_config: kick::KickConfig = match serde_json::from_slice(config) {
                    Ok(config) => config,
                    Err(e) => {
                        return Err(StepError::Retry(format!(
                            "Failed to deserialize kick config: {e}"
                        )));
                    }
                };
                Ok(None)
            }
            Self::ChangeThreshold => {
                let _change_config: change_threshold::ChangeThresholdConfig =
                    match serde_json::from_slice(config) {
                        Ok(config) => config,
                        Err(e) => {
                            return Err(StepError::Retry(format!(
                                "Failed to deserialize change-threshold config: {e}"
                            )));
                        }
                    };
                Ok(None)
            }
            Self::AddParty => match decode_add_party_config(config) {
                Ok(config) => Ok(Some(config)),
                Err(e) => Err(StepError::Retry(format!(
                    "Failed to deserialize add-party config: {e:#}"
                ))),
            },
        }
    }

    /// Sign the proposal pair as this workflow.
    async fn sign_proposals(
        self,
        node_config: &NodeConfig,
        db: &SqlitePool,
        instance_name: &str,
        proposal_data: &[u8],
    ) -> Result {
        match self {
            Self::Kick => kick::sign_proposals(node_config, db, instance_name, proposal_data).await,
            Self::ChangeThreshold => {
                change_threshold::sign_proposals(node_config, db, instance_name, proposal_data)
                    .await
            }
            Self::AddParty => {
                add_party::sign_proposals(node_config, db, instance_name, proposal_data).await
            }
        }
    }

    /// Send this node's signed pair to the coordinator as this workflow. An
    /// add-party upload also carries the run's config.
    async fn send_signatures(
        self,
        client: &NoiseClient,
        db: &SqlitePool,
        instance_name: &str,
        node_config: &NodeConfig,
        add_party_config: Option<&add_party::AddPartyConfig>,
    ) -> Result {
        match self {
            Self::Kick => {
                kick::peer::send_kick_signatures_to_coordinator(
                    client,
                    db,
                    instance_name,
                    node_config,
                )
                .await
            }
            Self::ChangeThreshold => {
                change_threshold::peer::send_change_threshold_signatures_to_coordinator(
                    client,
                    db,
                    instance_name,
                    node_config,
                )
                .await
            }
            Self::AddParty => {
                let add_party_config =
                    add_party_config.context("An add-party signature upload needs its config")?;
                add_party::peer::send_add_party_signatures_to_coordinator(
                    client,
                    db,
                    instance_name,
                    node_config,
                    add_party_config,
                )
                .await
            }
        }
    }
}
