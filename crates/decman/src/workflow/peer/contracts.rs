//! The DARs and contracts commands: upload DARs and sign prepared
//! submissions.

use super::{
    failure::record_signature_upload,
    payload::save_prepared_submissions_from_payload,
    run::{PeerRun, StepError, StepResult},
};
use crate::{
    noise::MessageType,
    utils,
    workflow::{
        contracts,
        dars::peer::{PullRefused, in_invitation_order},
    },
};

impl PeerRun {
    /// UploadDars: upload the coordinator's DARs once they match the invitation.
    pub(super) async fn upload_dars(&mut self, payload: &[u8]) -> StepResult {
        tracing::info!("Executing: Upload DARs");

        // Decode DAR files from payload and upload directly. Without a
        // payload, the peer reads each DAR the invitation names.
        let mut dar_files = match (&self.dar_pull, payload.is_empty()) {
            (Some(pull), true) => match pull.fetch_all(&self.node_config).await {
                Ok(files) => files,
                // The coordinator serves the same DARs on every
                // attempt, so a retry only delays the report.
                Err(e) if e.downcast_ref::<PullRefused>().is_some() => {
                    return Err(StepError::Abort(anyhow::anyhow!(
                        "Peer failed on the coordinator's DARs: {e:#}"
                    )));
                }
                Err(e) => {
                    return Err(StepError::Retry(format!(
                        "Failed to read the DARs from the coordinator: {e:#}"
                    )));
                }
            },
            // The invitation does not change, so neither does this.
            (None, true) if !self.expectations.dar_filenames.is_empty() => {
                return Err(StepError::Abort(anyhow::anyhow!(
                    "Peer failed on the coordinator's DARs: {refusal}",
                    refusal = PullRefused::NotPullable
                )));
            }
            (None, true) => Vec::new(),
            (_, false) => match utils::decode_files(payload) {
                Ok(files) => files,
                Err(e) => {
                    return Err(StepError::Retry(format!(
                        "Failed to decode DARs from coordinator: {e}"
                    )));
                }
            },
        };

        // Vetting a DAR makes this participant willing to execute its
        // code, so the files must be the ones the operator accepted.
        if let Err(e) = self.expectations.check_dars(&dar_files) {
            return Err(StepError::Retry(format!(
                "Refusing the coordinator's DARs: {e}"
            )));
        }
        in_invitation_order(&mut dar_files, &self.expectations.dar_filenames);

        if let Err(e) = contracts::upload_dars_from_bytes(&self.node_config, dar_files).await {
            return Err(StepError::Retry(format!("Step execution failed: {e}")));
        }
        self.consecutive_step_failures = 0;
        if let Err(e) = self
            .client
            .send(MessageType::StatusUpdate, b"UploadDars completed".to_vec())
            .await
        {
            tracing::error!("Failed to send completion status: {e}");
        }
        Ok(())
    }

    /// SignSubmissions: check and sign the contracts the coordinator prepared.
    pub(super) async fn sign_submissions(&mut self, payload: &[u8]) -> StepResult {
        tracing::info!("Executing: Sign submissions");

        if payload.is_empty() {
            return Err(StepError::Retry(
                "No submissions payload received from coordinator".to_string(),
            ));
        }

        // Decode config and files from payload: [config_json, files_payload]
        let items = match utils::decode_length_prefixed(payload, 2) {
            Ok(items) => items,
            Err(e) => {
                return Err(StepError::Retry(format!(
                    "Failed to decode SignSubmissions payload: {e}"
                )));
            }
        };

        let contracts_config: contracts::ContractsConfig = match serde_json::from_slice(&items[0]) {
            Ok(config) => config,
            Err(e) => {
                return Err(StepError::Retry(format!(
                    "Failed to deserialize contracts config: {e}"
                )));
            }
        };

        let dec_party_id = contracts_config.decentralized_party_id.clone();
        if let Err(e) = self.expectations.check_dec_party(&dec_party_id) {
            return Err(StepError::Retry(format!(
                "Refusing the coordinator's contracts config: {e}"
            )));
        }

        // Persist the prepared submissions sent by the coordinator into
        // this peer's workflow_artifacts so sign_submissions can
        // read them back via list_artifacts.
        if let Err(e) =
            save_prepared_submissions_from_payload(&items[1], &self.db, &self.instance_name).await
        {
            return Err(StepError::Retry(format!(
                "Failed to save prepared submissions from coordinator: {e}"
            )));
        }

        if let Err(e) = contracts::sign_submissions(
            &self.node_config,
            &self.db,
            &self.instance_name,
            &dec_party_id,
            &self.expectations.contract_intents,
        )
        .await
        {
            return Err(StepError::Retry(format!("Step execution failed: {e:#}")));
        }
        self.consecutive_step_failures = 0;
        record_signature_upload(
            &mut self.consecutive_upload_failures,
            MessageType::SignSubmissions,
            contracts::peer::send_submission_signatures_to_coordinator(
                &self.client,
                &self.db,
                &self.instance_name,
                &self.node_config,
            )
            .await,
        )
        .await?;
        Ok(())
    }
}
