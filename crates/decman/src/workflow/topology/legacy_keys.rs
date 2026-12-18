use std::{
    collections::HashSet,
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use canton_proto_rs::com::digitalasset::canton::{
    protocol::v30::{PartyToKeyMapping, PartyToParticipant, enums, topology_mapping},
    topology::admin::v30::{
        AuthorizeRequest, ListPartyToKeyMappingRequest,
        list_party_to_key_mapping_response::result::Item as PartyToKeyItem,
        topology_manager_read_service_client::TopologyManagerReadServiceClient,
    },
};
use sqlx::SqlitePool;

use super::{
    reads::{fetch_p2p_mapping, fetch_party_to_key_mapping},
    requests::{head_state_query, synchronizer_store_id},
    retry::authorize_while,
};
use crate::{
    canton_id::CantonId,
    config::NodeConfig,
    consts::{topology_retry_delay_secs, topology_retry_max_attempts},
    error::Result,
    server::WorkflowInstance,
    utils,
};

/// The status a member sends once it has signed the legacy mapping's removal.
pub const RETIRED_LEGACY_KEYS_STATUS: &[u8] = b"RetireLegacyKeys completed";

/// Contribute this member's namespace signature to retiring the legacy mapping.
/// Called only after the replacement topology has become effective. Every
/// member reads the same live mapping and signs the same explicit next serial;
/// Canton merges their signatures under the current namespace threshold.
///
/// # Errors
///
/// Returns an error if the Admin API channel cannot be opened, or if the
/// `PartyToKeyMapping` head read fails. Returns an error if the
/// `PartyToParticipant` head read fails or finds no mapping. Returns an error
/// if the `PartyToParticipant` names another party, or if its inline signing
/// keys are missing, repeat a key, or have an unusable threshold. Returns an
/// error if there are fewer inline keys than hosts. Returns an error if the
/// legacy serial is not positive or cannot be advanced. Returns an error if
/// `Authorize` fails and a follow-up read still finds the legacy mapping, or
/// if that read fails.
pub async fn retire_legacy_keys(
    config: &NodeConfig,
    synchronizer_id: &str,
    party: &CantonId,
) -> Result {
    retire_legacy_keys_while(config, synchronizer_id, party, || async { Ok(()) }).await
}

/// [`retire_legacy_keys`] that asks `permit` before each signing attempt. A
/// peer passes a check of its run row, so a cancel that lands during a retry
/// backoff stops the next attempt.
///
/// # Errors
///
/// Errors when `permit` refuses, or as [`retire_legacy_keys`].
pub async fn retire_legacy_keys_while<Permit, PermitFut>(
    config: &NodeConfig,
    synchronizer_id: &str,
    party: &CantonId,
    mut permit: Permit,
) -> Result
where
    Permit: FnMut() -> PermitFut,
    PermitFut: Future<Output = Result>,
{
    let mut reader = TopologyManagerReadServiceClient::new(config.admin_channel().await?);
    let response = reader
        .list_party_to_key_mapping(ListPartyToKeyMappingRequest {
            base_query: Some(head_state_query(synchronizer_id)),
            filter_party: party.to_string(),
        })
        .await?
        .into_inner();
    let Some((serial, mapping)) = response.results.into_iter().find_map(|row| {
        let context = row.context?;
        let PartyToKeyItem::V30(mapping) = row.item?;
        (context.operation == enums::TopologyChangeOp::AddReplace as i32
            && mapping.party == party.to_string())
        .then_some((context.serial, mapping))
    }) else {
        return Ok(());
    };
    let p2p = fetch_p2p_mapping(config, synchronizer_id, party).await?;
    validate_legacy_retirement(&p2p, &mapping)?;
    let request = legacy_retirement_request(synchronizer_id, serial, mapping)?;
    let refused = AtomicBool::new(false);
    let permitted = || {
        let verdict = permit();
        let refused = &refused;
        async move {
            let verdict = verdict.await;
            if verdict.is_err() {
                refused.store(true, Ordering::SeqCst);
            }
            verdict
        }
    };
    if let Err(error) =
        authorize_while(config, request, "retire legacy party keys", permitted).await
    {
        // A refused permit sent nothing, so another member's removal says
        // nothing about this run.
        if refused.load(Ordering::SeqCst) {
            return Err(error);
        }
        // Another member may have completed this exact removal while we signed.
        if fetch_party_to_key_mapping(config, synchronizer_id, party)
            .await?
            .is_some()
        {
            return Err(error);
        }
    }
    Ok(())
}

#[allow(deprecated)] // Removing the deprecated mapping requires its wire variant.
fn legacy_retirement_request(
    synchronizer_id: &str,
    serial: i32,
    mapping: PartyToKeyMapping,
) -> Result<AuthorizeRequest> {
    use canton_proto_rs::com::digitalasset::canton::{
        protocol::v30::TopologyMapping, topology::admin::v30::authorize_request,
    };
    anyhow::ensure!(serial > 0, "Legacy mapping has an invalid serial");
    Ok(AuthorizeRequest {
        r#type: Some(authorize_request::Type::Proposal(
            authorize_request::Proposal {
                protocol_version: None,
                change: enums::TopologyChangeOp::Remove as i32,
                serial: serial
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("Legacy mapping serial overflow"))?
                    .try_into()?,
                mapping: Some(authorize_request::proposal::Mapping::V30(TopologyMapping {
                    mapping: Some(topology_mapping::Mapping::PartyToKeyMapping(mapping)),
                })),
            },
        )),
        store: Some(synchronizer_store_id(synchronizer_id)),
        must_fully_authorize: false,
        ..Default::default()
    })
}

fn validate_legacy_retirement(p2p: &PartyToParticipant, legacy: &PartyToKeyMapping) -> Result {
    anyhow::ensure!(
        p2p.party == legacy.party,
        "Legacy mapping belongs to another party"
    );
    let keys = p2p.party_signing_keys.as_ref().ok_or_else(|| {
        anyhow::anyhow!("Cannot retire legacy keys before inline keys are effective")
    })?;
    let distinct: HashSet<_> = keys.keys.iter().map(utils::compute_fingerprint).collect();
    anyhow::ensure!(
        keys.threshold > 0 && keys.threshold as usize <= distinct.len(),
        "Cannot retire legacy keys without a usable inline signing threshold"
    );
    anyhow::ensure!(
        distinct.len() == keys.keys.len(),
        "Inline signing keys contain duplicates"
    );
    // A partly migrated party still needs the legacy mapping for the hosts
    // whose keys are not inline yet.
    anyhow::ensure!(
        distinct.len() >= p2p.participants.len(),
        "Cannot retire legacy keys while {inline} inline keys cover {hosts} hosts. The party \
         keeps working with its legacy mapping",
        inline = distinct.len(),
        hosts = p2p.participants.len()
    );
    Ok(())
}

/// Coordinator side of the retirement round for `instance`'s run. The signing
/// holds the run's topology write lock and refuses a run that is no longer in
/// progress. The wait for the other members runs without the lock, so an
/// operator can still cancel while the run waits for them.
///
/// # Errors
///
/// Errors when the run is not in progress, when the signing fails, or when the
/// removal does not become visible in time.
pub async fn retire_legacy_keys_for_run(
    config: &NodeConfig,
    db: &SqlitePool,
    instance: &WorkflowInstance,
    party: &CantonId,
) -> Result {
    let synchronizer_id = utils::get_synchronizer_id(config).await?;
    crate::workflow::write_topology(
        db,
        instance,
        retire_legacy_keys(config, &synchronizer_id, party),
    )
    .await?;
    wait_for_legacy_keys_gone(config, &synchronizer_id, party).await
}

/// Coordinator side of the retirement round. Peers contribute while this
/// waits; completing the workflow requires observing the removal on-chain.
///
/// # Errors
///
/// Returns an error if the synchronizer ID cannot be read, or in the cases of
/// [`retire_legacy_keys`]. Returns an error if a `PartyToKeyMapping` read fails
/// while waiting. Returns an error if the legacy mapping is still in force
/// after `topology_retry_max_attempts` checks, as when too few members signed.
pub async fn retire_legacy_keys_and_wait(config: &NodeConfig, party: &CantonId) -> Result {
    let synchronizer_id = utils::get_synchronizer_id(config).await?;
    retire_legacy_keys(config, &synchronizer_id, party).await?;
    wait_for_legacy_keys_gone(config, &synchronizer_id, party).await
}

async fn wait_for_legacy_keys_gone(
    config: &NodeConfig,
    synchronizer_id: &str,
    party: &CantonId,
) -> Result {
    for _ in 0..topology_retry_max_attempts() {
        if fetch_party_to_key_mapping(config, synchronizer_id, party)
            .await?
            .is_none()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(topology_retry_delay_secs())).await;
    }
    anyhow::bail!(
        "Legacy PartyToKeyMapping removal for {party} did not reach the namespace threshold; retry with enough upgraded members online"
    )
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::topology::admin::v30::authorize_request::Type;

    use super::*;

    #[test]
    #[allow(deprecated)]
    fn legacy_retirement_removes_the_exact_mapping_at_the_next_serial() -> Result {
        use canton_proto_rs::com::digitalasset::canton::topology::admin::v30::authorize_request;
        let mapping = PartyToKeyMapping {
            party: "party".into(),
            ..Default::default()
        };
        let request = legacy_retirement_request("sync", 4, mapping.clone())?;
        assert!(!request.must_fully_authorize);
        assert!(request.signed_by.is_empty());
        assert!(request.force_changes.is_empty());
        assert_eq!(request.store, Some(synchronizer_store_id("sync")));
        let Some(authorize_request::Type::Proposal(proposal)) = request.r#type else {
            anyhow::bail!("expected removal proposal");
        };
        assert_eq!(proposal.serial, 5);
        assert_eq!(proposal.change, enums::TopologyChangeOp::Remove as i32);
        let Some(authorize_request::proposal::Mapping::V30(topology)) = proposal.mapping else {
            anyhow::bail!("expected topology mapping");
        };
        assert_eq!(
            topology.mapping,
            Some(topology_mapping::Mapping::PartyToKeyMapping(
                mapping.clone()
            ))
        );
        for serial in [-1, 0, i32::MAX] {
            assert!(legacy_retirement_request("sync", serial, mapping.clone()).is_err());
        }
        Ok(())
    }

    #[test]
    fn legacy_retirement_requires_usable_inline_keys() -> Result {
        use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
            SigningKeysWithThreshold, SigningPublicKey,
        };
        let legacy = PartyToKeyMapping {
            party: "party".into(),
            ..Default::default()
        };
        let mut p2p = PartyToParticipant {
            party: legacy.party.clone(),
            ..Default::default()
        };
        assert!(validate_legacy_retirement(&p2p, &legacy).is_err());
        let key = SigningPublicKey {
            public_key: vec![1; 32],
            ..Default::default()
        };
        p2p.party_signing_keys = Some(SigningKeysWithThreshold {
            keys: vec![key.clone()],
            threshold: 1,
        });
        validate_legacy_retirement(&p2p, &legacy)?;
        for (keys, threshold) in [
            (vec![key.clone()], 0),
            (vec![key.clone()], 2),
            (vec![key.clone(), key], 1),
        ] {
            p2p.party_signing_keys = Some(SigningKeysWithThreshold { keys, threshold });
            assert!(validate_legacy_retirement(&p2p, &legacy).is_err());
        }
        p2p.party = "another-party".into();
        assert!(validate_legacy_retirement(&p2p, &legacy).is_err());
        Ok(())
    }

    /// A partly migrated party still holds some hosts' keys only in the
    /// legacy mapping, so retiring it would erase them.
    #[test]
    fn legacy_retirement_needs_an_inline_key_per_host() -> Result {
        use canton_proto_rs::com::digitalasset::canton::{
            crypto::v30::{SigningKeysWithThreshold, SigningPublicKey},
            protocol::v30::party_to_participant::HostingParticipant,
        };
        let legacy = PartyToKeyMapping {
            party: "party".into(),
            ..Default::default()
        };
        let key = |seed: u8| SigningPublicKey {
            public_key: vec![seed; 32],
            ..Default::default()
        };
        let host = |name: &str| HostingParticipant {
            participant_uid: name.into(),
            ..Default::default()
        };
        let mut p2p = PartyToParticipant {
            party: legacy.party.clone(),
            participants: vec![host("a"), host("b"), host("c")],
            party_signing_keys: Some(SigningKeysWithThreshold {
                keys: vec![key(1)],
                threshold: 1,
            }),
            ..Default::default()
        };
        let error = validate_legacy_retirement(&p2p, &legacy)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(error.contains("1 inline keys cover 3 hosts"), "{error}");

        p2p.party_signing_keys = Some(SigningKeysWithThreshold {
            keys: vec![key(1), key(2), key(3)],
            threshold: 2,
        });
        validate_legacy_retirement(&p2p, &legacy)
    }

    async fn insert_run(db: &SqlitePool, status: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs
             (instance_name, kind, role, status, current_step, step_index, step_total,
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at)
             VALUES ('run', 'Kick', 'Coordinator', ?, 'RetireLegacyKeys', 5, 7, '{}', '[]', '[]', 0, 0)",
        )
        .bind(status)
        .execute(db)
        .await?;
        Ok(())
    }

    fn run_instance() -> std::sync::Arc<WorkflowInstance> {
        WorkflowInstance::new(
            "run".to_string(),
            crate::server::WorkflowKind::Kick,
            crate::server::WorkflowRole::Coordinator,
        )
    }

    fn legacy_party() -> CantonId {
        CantonId::new(
            "party".to_string(),
            crate::canton_id::Namespace::new([7; crate::canton_id::NAMESPACE_LENGTH]),
        )
    }

    /// A run that an operator cancelled must not sign the legacy mapping's
    /// removal, whatever step its task still reaches.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_run_that_is_not_in_progress_retires_no_legacy_keys(db: SqlitePool) -> Result {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = legacy_party();
        fake.publish_party_awaiting_key_retirement(&party);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        for status in ["cancelled", "failed", "completed", "idle"] {
            sqlx::query("DELETE FROM workflow_runs")
                .execute(&db)
                .await?;
            insert_run(&db, status).await?;

            let error = retire_legacy_keys_for_run(&node.config, &db, &run_instance(), &party)
                .await
                .expect_err("a run that is not in progress wrote topology");

            assert!(format!("{error:#}").contains(status), "{error:#}");
            assert!(fake.authorized().is_empty(), "{status} run wrote topology");
        }

        sqlx::query("DELETE FROM workflow_runs")
            .execute(&db)
            .await?;
        let error = retire_legacy_keys_for_run(&node.config, &db, &run_instance(), &party)
            .await
            .expect_err("a run with no record wrote topology");
        assert!(format!("{error:#}").contains("no record"), "{error:#}");
        assert!(fake.authorized().is_empty());
        Ok(())
    }

    /// The guard must not stop a run that is in progress. The removal then
    /// waits for the other members, so the test stops it after the first write.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_run_in_progress_signs_the_legacy_mapping_removal(db: SqlitePool) -> Result {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = legacy_party();
        fake.publish_party_awaiting_key_retirement(&party);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        insert_run(&db, "inprogress").await?;

        let config = node.config.clone();
        let pool = db.clone();
        let task = tokio::spawn(async move {
            retire_legacy_keys_for_run(&config, &pool, &run_instance(), &party).await
        });
        tokio::time::timeout(Duration::from_secs(10), fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the run never signed the removal"))?;
        task.abort();

        let sent = fake.authorized();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].r#type.as_ref().and_then(|t| match t {
                Type::Proposal(p) => Some(p.change),
                _ => None,
            }),
            Some(enums::TopologyChangeOp::Remove as i32)
        );
        Ok(())
    }
    /// A cancel can land while a signing attempt waits for its retry. The next
    /// attempt must read the run row again and send nothing.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_cancel_during_a_retry_backoff_stops_the_next_signing_attempt(
        db: SqlitePool,
    ) -> Result {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = legacy_party();
        fake.publish_party_awaiting_key_retirement(&party);
        fake.reject_authorizations_until_key_ready(1);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        insert_run(&db, "inprogress").await?;
        let synchronizer_id = utils::get_synchronizer_id(&node.config).await?;

        let config = node.config.clone();
        let pool = db.clone();
        let retire = tokio::spawn(async move {
            retire_legacy_keys_while(&config, &synchronizer_id, &party, || {
                crate::workflow::ensure_run_in_progress(&pool, "run")
            })
            .await
        });
        // The first attempt failed, so the retry is now waiting out its delay.
        tokio::time::timeout(Duration::from_secs(10), fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the first signing attempt never reached the node"))?;
        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&db)
            .await?;

        let error = retire.await?.expect_err("a cancelled run went on signing");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(fake.authorized().len(), 1, "a cancelled run signed again");
        Ok(())
    }

    /// A refused permit sent nothing. Another member's completed removal must
    /// not make a cancelled run report the retirement as done.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_refused_permit_is_not_success_when_another_member_removed_the_mapping(
        db: SqlitePool,
    ) -> Result {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = legacy_party();
        fake.publish_party_awaiting_key_retirement(&party);
        fake.reject_authorizations_until_key_ready(1);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        insert_run(&db, "inprogress").await?;
        let synchronizer_id = utils::get_synchronizer_id(&node.config).await?;

        let config = node.config.clone();
        let pool = db.clone();
        let retire = tokio::spawn(async move {
            retire_legacy_keys_while(&config, &synchronizer_id, &party, || {
                crate::workflow::ensure_run_in_progress(&pool, "run")
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), fake.wait_for_authorized(1))
            .await
            .map_err(|_| anyhow::anyhow!("the first signing attempt never reached the node"))?;
        fake.remove_party_to_key();
        sqlx::query("UPDATE workflow_runs SET status = 'cancelled'")
            .execute(&db)
            .await?;

        let error = retire
            .await?
            .expect_err("a cancelled run reported the retirement as done");
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        Ok(())
    }

    /// The same backoff for a run that stays in progress: the retry goes ahead
    /// and signs. Without it the test above could pass for a retry that never
    /// happens.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_run_in_progress_signs_again_after_a_retry_backoff(db: SqlitePool) -> Result {
        use crate::signing::{custody::SoftwareKeys, fake_admin_api::FakeAdminApi};

        let fake = FakeAdminApi::start(vec![]).await?;
        let party = legacy_party();
        fake.publish_party_awaiting_key_retirement(&party);
        fake.reject_authorizations_until_key_ready(1);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        insert_run(&db, "inprogress").await?;
        let synchronizer_id = utils::get_synchronizer_id(&node.config).await?;

        retire_legacy_keys_while(&node.config, &synchronizer_id, &party, || {
            crate::workflow::ensure_run_in_progress(&db, "run")
        })
        .await?;

        assert_eq!(fake.authorized().len(), 2);
        Ok(())
    }
}
