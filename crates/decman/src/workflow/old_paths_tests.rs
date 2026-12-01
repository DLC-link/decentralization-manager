//! Old module paths that the phase-2 split keeps as `pub use` re-exports.
//!
//! The split moved these items into smaller files. Callers outside a split
//! module already pin most old paths, because they would stop compiling.
//! This file pins the rest. Each test reaches its items by the old path, so a
//! lost re-export fails to compile here.

use sqlx::SqlitePool;

use crate::error::Result;

// Compiling these lines is the whole check for these paths.
#[allow(unused_imports)]
use crate::workflow::external_party::steps::HostedExternalPartyHost;
#[allow(unused_imports)]
use crate::workflow::proposal_store::SignedProposals;

async fn insert_run(db: &SqlitePool, instance_name: &str) -> Result {
    sqlx::query(
        "INSERT INTO workflow_runs
         (instance_name, kind, role, status, current_step, step_index, step_total,
          config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
         VALUES (?, 'AddParty', 'Peer', 'inprogress', 'Active', 0, 1,
                 '{}', '[]', '[]', 0, 0)",
    )
    .bind(instance_name)
    .execute(db)
    .await?;
    Ok(())
}

/// An ACS transfer records its progress where the run card reads it back.
/// A later sample replaces the earlier one, and a counter too large for the
/// column is capped. The record is best effort: a run with no row cannot
/// hold a sample, and the call still returns.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn acs_progress_is_recorded_where_the_run_card_reads_it(db: SqlitePool) -> Result {
    use anyhow::Context;
    use common::types::{AcsTransferDirection, AcsTransferProgress};

    use crate::workflow::{
        party_replication::acs::record_acs_progress,
        storage::{WorkflowStorage, artifact_kinds::ADD_PARTY_ACS_PROGRESS},
    };

    let read = |instance_name: &'static str| {
        let db = db.clone();
        async move {
            db.read_artifact(instance_name, ADD_PARTY_ACS_PROGRESS, None)
                .await?
                .map(|raw| serde_json::from_slice::<AcsTransferProgress>(&raw))
                .transpose()
                .context("the progress sample does not decode")
        }
    };
    insert_run(&db, "run").await?;

    let before = chrono::Utc::now().timestamp_millis();
    record_acs_progress(&db, "run", AcsTransferDirection::Import, 3 << 20, 2, 1_000).await;
    let after = chrono::Utc::now().timestamp_millis();

    let sample = read("run").await?.context("no progress sample")?;
    assert_eq!(sample.direction, AcsTransferDirection::Import);
    assert_eq!((sample.bytes, sample.block), (3 << 20, 2));
    assert_eq!(sample.started_at_ms, 1_000);
    assert!(
        (before..=after).contains(&sample.updated_at_ms),
        "the sample time {} is not the time of the call",
        sample.updated_at_ms
    );

    record_acs_progress(
        &db,
        "run",
        AcsTransferDirection::Export,
        u64::MAX,
        u64::MAX,
        2_000,
    )
    .await;
    let sample = read("run").await?.context("no progress sample")?;
    assert_eq!(sample.direction, AcsTransferDirection::Export);
    assert_eq!((sample.bytes, sample.block), (i64::MAX, i64::MAX));
    assert_eq!(sample.started_at_ms, 2_000);

    record_acs_progress(&db, "gone", AcsTransferDirection::Import, 1, 1, 0).await;
    assert!(read("gone").await?.is_none());
    Ok(())
}

/// A tenant add-hosts keys its captured offsets by the replication's run
/// name, and those rows are never deleted. Every host must derive the same
/// name and artifact keys, or a retry would not find the offsets an earlier
/// attempt captured. A bundle with no transactions is refused.
#[test]
fn add_hosts_replication_keeps_its_run_name_and_keys() -> Result {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::PartyToParticipant;

    // Compiling this line is the whole check for this path.
    #[allow(unused_imports)]
    use crate::workflow::external_party::add_hosts::PreparedAddHosts;
    use crate::{
        canton_id::CantonId,
        config::NodeConfig,
        workflow::{
            external_party::add_hosts::{
                CurrentPartyTopology, ExternalPartyAddHostsPayload, TENANT_ADD_HOSTS_ARTIFACTS,
                instance_is_for_party, replication_instance, replication_target,
                validate_add_hosts_topology,
            },
            party_replication::ArtifactStore,
        },
    };

    let party = format!("alice::1220{}", "a".repeat(64));
    let target = CantonId::parse(&format!("participant3::1220{}", "b".repeat(64)))?;

    let instance = replication_instance(&party, &target, 4);
    assert_eq!(instance, format!("tenant-add-hosts:{party}:{target}:4"));
    assert!(instance_is_for_party(&instance, &party));
    assert_ne!(instance, replication_instance(&party, &target, 5));

    let replication = replication_target(&party, &target, 4)?;
    assert_eq!(replication.party_id.to_string(), party);
    assert_eq!(replication.target_participant_id, target);
    assert_eq!(replication.instance_name, instance);
    assert_eq!(replication.store, ArtifactStore::Tenant);
    let keys = |artifacts: crate::workflow::party_replication::ReplicationArtifacts| {
        (
            artifacts.export_offset,
            artifacts.pre_activation_offset,
            artifacts.import_inflight,
        )
    };
    assert_eq!(
        keys(replication.artifacts),
        keys(TENANT_ADD_HOSTS_ARTIFACTS)
    );

    let current = CurrentPartyTopology {
        serial: 4,
        mapping: PartyToParticipant::default(),
    };
    let empty = ExternalPartyAddHostsPayload {
        party_id: party,
        base_serial: 4,
        topology_transactions: Vec::new(),
        signatures: Vec::new(),
        signed_by: String::new(),
    };
    assert!(validate_add_hosts_topology(&NodeConfig::default(), &current, &empty).is_err());
    Ok(())
}

/// A coordinator publishes a proposal only at the serial after the head, or
/// when the head already is that proposal. Onboarding signs only a proposal
/// that creates its mapping or equals the head.
#[test]
fn topology_proposal_checks_answer_through_the_old_path() -> Result {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::TopologyTransaction;

    use crate::workflow::topology::{Standing, creates_mapping, proposal_standing};

    // Compiling this line is the whole check for these paths.
    #[allow(unused_imports)]
    use crate::workflow::topology::{
        authorize_while, check_proposal_standing, head_state_query_in,
    };

    // A second `change` at one serial stands for another change that took it.
    let at = |serial, change| TopologyTransaction {
        serial,
        operation: change,
        ..Default::default()
    };

    assert_eq!(proposal_standing("DNS", &at(1, 0), None)?, Standing::Next);
    assert_eq!(
        proposal_standing("DNS", &at(5, 0), Some(&at(4, 0)))?,
        Standing::Next
    );
    assert_eq!(
        proposal_standing("DNS", &at(4, 0), Some(&at(4, 0)))?,
        Standing::InForce
    );
    assert!(proposal_standing("DNS", &at(4, 0), Some(&at(4, 1))).is_err());
    assert!(proposal_standing("DNS", &at(5, 0), Some(&at(6, 0))).is_err());

    creates_mapping("DNS", &at(1, 0), None)?;
    creates_mapping("DNS", &at(1, 0), Some(&at(1, 0)))?;
    assert!(creates_mapping("DNS", &at(2, 0), Some(&at(1, 0))).is_err());
    Ok(())
}
