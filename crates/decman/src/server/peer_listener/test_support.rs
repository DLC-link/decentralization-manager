//! The DAR run fixtures that the replies and retry tests share.

use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    db::schema::{Commitable, SchemaWrite},
    server::types::{WorkflowKind, WorkflowProgress, WorkflowRole, WorkflowRun},
    workflow::{DarListing, DarsConfig},
};

pub(super) const DAR: &[u8] = b"not really a DAR, but bytes are bytes";

pub(super) fn pid(prefix: &str, tag: u8) -> anyhow::Result<CantonId> {
    CantonId::parse(&format!(
        "{prefix}::1220{}",
        format!("{tag:02x}").repeat(32)
    ))
    .map_err(|e| anyhow::anyhow!("bad test id {prefix}: {e}"))
}

pub(super) fn dars_run(instance: &str, invited: Vec<CantonId>) -> anyhow::Result<WorkflowRun> {
    let config = DarsConfig {
        dar_files: vec![DarListing::of("app.dar", DAR)],
        peer_ids: invited.clone(),
        instance_name: instance.to_string(),
    };
    Ok(WorkflowRun {
        instance_name: instance.to_string(),
        kind: WorkflowKind::Dars,
        role: WorkflowRole::Coordinator,
        status: WorkflowProgress::InProgress,
        current_step: "WaitingForPeers".to_string(),
        step_index: 0,
        step_total: 3,
        config_json: serde_json::to_string(&config)?,
        coordinator_pubkey: None,
        coordinator_instance: None,
        coordinator_name: None,
        expected_peers: invited,
        completed_peers: Vec::new(),
        connected_peers: Vec::new(),
        acs_progress: None,
        invitation_recipients: Vec::new(),
        dec_party_id: None,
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
        created_at: 0,
        updated_at: 0,
    })
}

pub(super) async fn save(pool: &SqlitePool, run: &WorkflowRun) -> anyhow::Result<()> {
    let mut tx = pool.begin_transaction().await?;
    tx.upsert_workflow_run(run).await?;
    Commitable::commit(tx).await?;
    Ok(())
}
