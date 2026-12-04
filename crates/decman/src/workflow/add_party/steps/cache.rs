use canton_proto_rs::com::digitalasset::canton::protocol::v30::{
    DecentralizedNamespaceDefinition, PartyToParticipant, enums::ParticipantPermission,
};
use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    config::NodeConfig,
    db::{
        rows::AddedMemberRecord,
        schema::{Commitable, SchemaWrite},
    },
    error::Result,
    utils,
    workflow::{
        onboarding::steps::proposals::create::decode_keys_payload,
        storage::{WorkflowStorage, artifact_kinds},
        topology,
    },
};

/// Record the new member's owner key in this node's party cache once the
/// add-party is in force.
///
/// A kick checks the owner key it removes against these records. Without
/// this step, a peer learns the new member's key only from a later refresh,
/// and a member that runs no reachable DecMan never reports it.
///
/// Only the coordinator calls this, with the namespace key that the new
/// member uploaded to it. The chain head must host the new member and list
/// `owner_key` as an owner, or nothing is written. A run that never took
/// effect therefore leaves no record.
///
/// A peer records nothing here. Its DNS proposal comes from the coordinator,
/// and the new member's signature does not bind that DNS (#716).
///
/// # Errors
///
/// Errors when the chain head cannot be read, when it does not confirm the
/// key, or when the write fails.
pub async fn record_new_member_owner_key(
    config: &NodeConfig,
    db: &SqlitePool,
    party_id: &CantonId,
    new_member: &CantonId,
    owner_key: &str,
) -> Result<AddedMemberRecord> {
    let synchronizer_id = utils::get_synchronizer_id(config).await?;
    let (_, namespace_def) = topology::fetch_namespace_definition_at_head(
        config,
        &synchronizer_id,
        &party_id.namespace.to_hex(),
    )
    .await?;
    let (_, mapping) =
        topology::fetch_p2p_mapping_at_head(config, &synchronizer_id, party_id).await?;
    record_against_head(
        db,
        party_id,
        (&mapping, &namespace_def.owners),
        new_member,
        owner_key,
    )
    .await
}

/// The part of [`record_new_member_owner_key`] that follows the chain read.
async fn record_against_head(
    db: &SqlitePool,
    party_id: &CantonId,
    (mapping, owners): (&PartyToParticipant, &[String]),
    new_member: &CantonId,
    owner_key: &str,
) -> Result<AddedMemberRecord> {
    let new_member = new_member.to_string();
    let host = mapping
        .participants
        .iter()
        .find(|host| host.participant_uid == new_member)
        .ok_or_else(|| {
            anyhow::anyhow!("the topology of {party_id} does not host {new_member} yet")
        })?;
    if !owners.iter().any(|owner| owner == owner_key) {
        anyhow::bail!("the topology of {party_id} does not list {owner_key} as an owner");
    }

    let mut tx = db.begin_transaction().await?;
    let recorded = tx
        .record_added_member(
            party_id,
            &new_member,
            permission_label(host.permission),
            owner_key,
        )
        .await?;
    Commitable::commit(tx).await?;
    match &recorded {
        AddedMemberRecord::Recorded => tracing::info!(
            "Recorded owner key {owner_key} for new member {new_member} of {party_id}"
        ),
        AddedMemberRecord::PartyNotCached => tracing::info!(
            "{party_id} is not in this node's party cache, so the owner key of new member \
             {new_member} is left to the next refresh"
        ),
        AddedMemberRecord::Refused(refusal) => tracing::warn!(
            "Kept owner key {owner_key} of new member {new_member} off the record of \
             {party_id}: {refusal:?}"
        ),
    }
    Ok(recorded)
}

/// The cached form of a hosting permission, as the party refresh writes it.
fn permission_label(permission: i32) -> &'static str {
    match ParticipantPermission::try_from(permission) {
        Ok(ParticipantPermission::Submission) => "submission",
        Ok(ParticipantPermission::Confirmation) => "confirmation",
        Ok(ParticipantPermission::Observation) => "observation",
        _ => "unknown",
    }
}

/// The new member's namespace fingerprint, from the key bundle it uploaded
/// to this coordinator. The namespace key is the first key of the bundle.
///
/// # Errors
///
/// Errors when the upload is missing or does not decode.
async fn new_member_namespace(
    db: &SqlitePool,
    instance_name: &str,
    new_member: &CantonId,
) -> Result<String> {
    let payload = db
        .read_artifact(
            instance_name,
            artifact_kinds::PEER_PUBLIC_KEYS,
            Some(&new_member.to_string()),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("PEER_PUBLIC_KEYS artifact missing for {new_member}"))?;
    let keys = decode_keys_payload(&payload)?;
    let namespace = keys
        .first()
        .ok_or_else(|| anyhow::anyhow!("the key upload of {new_member} holds no key"))?;
    Ok(utils::compute_fingerprint(namespace).to_string())
}

/// The owner key the coordinator records for the new member: the namespace
/// key from its upload, when this run's DNS proposal adds that key.
///
/// Canton makes an added owner sign the DNS that adds it. So a run in force
/// shows that the holder of the key signed this DNS, and that the new member
/// sent that key to the coordinator over authenticated Noise. The new member
/// does not prove that it holds the key (#716).
///
/// A key that was an owner before the run is not added by it, so its holder
/// never signs in this run and the key stays off the record. A re-host is
/// one such run.
///
/// # Errors
///
/// Errors when an artifact cannot be read or does not decode.
pub async fn coordinator_owner_key(
    db: &SqlitePool,
    instance_name: &str,
    new_member: &CantonId,
) -> Result<Option<String>> {
    if db
        .read_artifact(instance_name, artifact_kinds::ADD_PARTY_REHOST, None)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let namespace = new_member_namespace(db, instance_name, new_member).await?;
    let starting_def = db
        .read_artifact(instance_name, artifact_kinds::ADD_PARTY_NAMESPACE_DEF, None)
        .await?
        .ok_or_else(|| anyhow::anyhow!("ADD_PARTY_NAMESPACE_DEF artifact missing"))?;
    let starting_def: DecentralizedNamespaceDefinition =
        utils::read_first_message_from_bytes(&starting_def)?;
    if starting_def.owners.contains(&namespace) {
        return Ok(None);
    }
    Ok(Some(namespace))
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::{
        crypto::v30::SigningPublicKey,
        protocol::v30::{
            DecentralizedNamespaceDefinition, party_to_participant::HostingParticipant,
        },
    };
    use prost::Message;

    use super::*;
    use crate::{
        db::{
            MIGRATOR,
            rows::{DecPartyParticipantRow, DecPartyRow, OwnerKeyRefusal},
            schema::SchemaRead,
        },
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode},
        },
    };

    const TEST_NS: &str = "1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NODE1: &str =
        "node1::12201111111111111111111111111111111111111111111111111111111111111111";
    const NODE2: &str =
        "node2::12202222222222222222222222222222222222222222222222222222222222222222";
    const NEW: &str = "node3::12203333333333333333333333333333333333333333333333333333333333333333";

    /// A cached party hosted by NODE1 and NODE2, as a refresh before the
    /// add-party left it: their keys on record, no row for the new member.
    async fn seed(pool: &SqlitePool) -> Result<CantonId> {
        let party_id = CantonId::parse(&format!("net-a::{TEST_NS}"))?;
        let host = |uid: &str, key: &str| DecPartyParticipantRow {
            dec_party_id: party_id.to_string(),
            participant_uid: uid.to_string(),
            permission: "confirmation".to_string(),
            owner_key: Some(key.to_string()),
            signing_key: None,
        };
        let mut tx = pool.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            party_id: party_id.to_string(),
            prefix: "net-a".to_string(),
            threshold: 2,
            updated_at: 1000,
            my_owner_key: None,
            confirmation_threshold: None,
        })
        .await?;
        tx.replace_dec_party_owners(&party_id, &["k1".to_string(), "k2".to_string()])
            .await?;
        tx.replace_dec_party_participants(&party_id, &[host(NODE1, "k1"), host(NODE2, "k2")])
            .await?;
        Commitable::commit(tx).await?;
        Ok(party_id)
    }

    fn hosting(uids: &[&str]) -> PartyToParticipant {
        PartyToParticipant {
            participants: uids
                .iter()
                .map(|uid| HostingParticipant {
                    participant_uid: (*uid).to_string(),
                    permission: ParticipantPermission::Confirmation as i32,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn owners(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| (*key).to_string()).collect()
    }

    async fn new_member_row(
        pool: &SqlitePool,
        party_id: &CantonId,
    ) -> Result<Option<DecPartyParticipantRow>> {
        Ok(pool
            .get_dec_party_participants(party_id)
            .await?
            .into_iter()
            .find(|row| row.participant_uid == NEW))
    }

    /// The bug of #624: after an add-party, a node had no owner key on
    /// record for the new member until a refresh reached that member.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_completed_add_records_the_new_members_key(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;

        let recorded = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2, NEW]), &owners(&["k1", "k2", "k3"])),
            &CantonId::parse(NEW)?,
            "k3",
        )
        .await?;

        assert_eq!(recorded, AddedMemberRecord::Recorded);
        let row = new_member_row(&pool, &party_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no row for the new member"))?;
        assert_eq!(row.owner_key.as_deref(), Some("k3"));
        assert_eq!(row.permission, "confirmation");
        let claim = pool
            .get_dec_party_owners(&party_id)
            .await?
            .into_iter()
            .find(|owner| owner.owner_key == "k3")
            .and_then(|owner| owner.participant_uid);
        assert_eq!(claim.as_deref(), Some(NEW));
        Ok(())
    }

    /// A run that never put the new host in force records nothing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_add_that_is_not_in_force_records_nothing(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;

        let err = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2]), &owners(&["k1", "k2", "k3"])),
            &CantonId::parse(NEW)?,
            "k3",
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("an unhosted member was recorded"))?;

        assert!(format!("{err}").contains("does not host"), "{err}");
        assert!(new_member_row(&pool, &party_id).await?.is_none());
        Ok(())
    }

    /// The key must be an owner in force, so a key the DNS change never
    /// added stays off the record.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_key_that_is_not_an_owner_records_nothing(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;

        let err = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2, NEW]), &owners(&["k1", "k2"])),
            &CantonId::parse(NEW)?,
            "k3",
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a key that is not an owner was recorded"))?;

        assert!(format!("{err}").contains("as an owner"), "{err}");
        assert!(new_member_row(&pool, &party_id).await?.is_none());
        Ok(())
    }

    /// A staying host's key stays with that host, even when a run names it
    /// for the new member.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_staying_hosts_key_is_not_given_to_the_new_member(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;

        let recorded = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2, NEW]), &owners(&["k1", "k2"])),
            &CantonId::parse(NEW)?,
            "k2",
        )
        .await?;

        assert_eq!(
            recorded,
            AddedMemberRecord::Refused(OwnerKeyRefusal::HeldBy(NODE2.to_string()))
        );
        assert!(new_member_row(&pool, &party_id).await?.is_none());
        Ok(())
    }

    /// A resumed run records the same key twice. The second record gives the
    /// same result and the same rows.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_repeated_record_is_idempotent(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;
        let head = (hosting(&[NODE1, NODE2, NEW]), owners(&["k1", "k2", "k3"]));

        for _ in 0..2 {
            let recorded = record_against_head(
                &pool,
                &party_id,
                (&head.0, &head.1),
                &CantonId::parse(NEW)?,
                "k3",
            )
            .await?;
            assert_eq!(recorded, AddedMemberRecord::Recorded);
        }

        let rows = pool.get_dec_party_participants(&party_id).await?;
        assert_eq!(rows.len(), 3);
        let keys: Vec<(String, Option<String>)> = rows
            .into_iter()
            .map(|row| (row.participant_uid, row.owner_key))
            .collect();
        assert!(keys.contains(&(NEW.to_string(), Some("k3".to_string()))));
        let claims: Vec<(String, Option<String>)> = pool
            .get_dec_party_owners(&party_id)
            .await?
            .into_iter()
            .map(|owner| (owner.owner_key, owner.participant_uid))
            .collect();
        assert_eq!(
            claims
                .iter()
                .filter(|(key, _)| key == "k3")
                .collect::<Vec<_>>(),
            vec![&("k3".to_string(), Some(NEW.to_string()))]
        );
        Ok(())
    }

    /// A node that never cached the party has no rows to add to. The step
    /// reports that and writes nothing, so the next refresh fills the cache.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_uncached_party_is_left_to_the_next_refresh(pool: SqlitePool) -> Result {
        let party_id = CantonId::parse(&format!("net-b::{TEST_NS}"))?;

        let recorded = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2, NEW]), &owners(&["k1", "k2", "k3"])),
            &CantonId::parse(NEW)?,
            "k3",
        )
        .await?;

        assert_eq!(recorded, AddedMemberRecord::PartyNotCached);
        assert!(pool.get_dec_party_participants(&party_id).await?.is_empty());
        assert!(pool.get_dec_party_owners(&party_id).await?.is_empty());
        Ok(())
    }

    /// A key that another participant claimed, as an owner that hosts
    /// nothing, stays with that claimant.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_claimed_key_is_not_given_to_the_new_member(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;
        let claimant =
            "node9::12209999999999999999999999999999999999999999999999999999999999999999";
        let mut tx = pool.begin_transaction().await?;
        tx.replace_dec_party_owners(&party_id, &owners(&["k1", "k2", "k3"]))
            .await?;
        tx.update_owner_claim(&party_id, "k3", claimant).await?;
        Commitable::commit(tx).await?;

        let recorded = record_against_head(
            &pool,
            &party_id,
            (&hosting(&[NODE1, NODE2, NEW]), &owners(&["k1", "k2", "k3"])),
            &CantonId::parse(NEW)?,
            "k3",
        )
        .await?;

        assert_eq!(
            recorded,
            AddedMemberRecord::Refused(OwnerKeyRefusal::HeldBy(claimant.to_string()))
        );
        assert!(new_member_row(&pool, &party_id).await?.is_none());
        Ok(())
    }

    /// Add a workflow run row, so that artifacts of `instance` can be
    /// stored.
    async fn insert_run(pool: &SqlitePool, instance: &str) -> Result {
        sqlx::query(
            "INSERT INTO workflow_runs \
             (instance_name, kind, role, status, current_step, step_index, step_total, \
              config_json, expected_peers_json, completed_peers_json, created_at, updated_at) \
             VALUES (?, 'AddParty', 'Coordinator', 'inprogress', 'Complete', 0, 1, \
                     '{}', '[]', '[]', 0, 0)",
        )
        .bind(instance)
        .execute(pool)
        .await?;
        Ok(())
    }

    fn signing_key(seed: u8) -> SigningPublicKey {
        SigningPublicKey {
            public_key: vec![seed; 32],
            ..Default::default()
        }
    }

    /// The coordinator records the fingerprint of the first key in the new
    /// member's upload, its namespace key. The second key is its Daml key.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_new_members_namespace_is_its_first_uploaded_key(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        let (namespace, daml) = (signing_key(1), signing_key(2));
        let mut payload = namespace.encode_length_delimited_to_vec();
        payload.extend(daml.encode_length_delimited_to_vec());
        pool.write_artifact(
            "add-1",
            artifact_kinds::PEER_PUBLIC_KEYS,
            Some(NEW),
            &payload,
        )
        .await?;

        let found = new_member_namespace(&pool, "add-1", &CantonId::parse(NEW)?).await?;

        assert_eq!(found, utils::compute_fingerprint(&namespace).to_string());
        assert_ne!(found, utils::compute_fingerprint(&daml).to_string());
        Ok(())
    }

    /// Without an upload from the new member, or with an empty one, there is
    /// no key to record.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_missing_or_empty_upload_gives_no_namespace(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        let new_member = CantonId::parse(NEW)?;

        let missing = new_member_namespace(&pool, "add-1", &new_member)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("a missing upload gave a namespace"))?;
        assert!(format!("{missing}").contains("missing"), "{missing}");

        pool.write_artifact("add-1", artifact_kinds::PEER_PUBLIC_KEYS, Some(NEW), &[])
            .await?;
        let empty = new_member_namespace(&pool, "add-1", &new_member)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("an empty upload gave a namespace"))?;
        assert!(format!("{empty}").contains("holds no key"), "{empty}");
        Ok(())
    }

    /// A plain add records the uploaded namespace key. A re-host adds no
    /// owner, so the new member never signs with that key, and the
    /// coordinator records nothing.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_rehost_gives_the_coordinator_no_key_to_record(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        let new_member = CantonId::parse(NEW)?;
        let namespace = signing_key(1);
        pool.write_artifact(
            "add-1",
            artifact_kinds::PEER_PUBLIC_KEYS,
            Some(NEW),
            &namespace.encode_length_delimited_to_vec(),
        )
        .await?;
        write_starting_owners(&pool, &["k1", "k2"]).await?;

        assert_eq!(
            coordinator_owner_key(&pool, "add-1", &new_member).await?,
            Some(utils::compute_fingerprint(&namespace).to_string())
        );

        pool.write_artifact("add-1", artifact_kinds::ADD_PARTY_REHOST, None, b"1")
            .await?;
        assert_eq!(
            coordinator_owner_key(&pool, "add-1", &new_member).await?,
            None
        );
        Ok(())
    }

    /// The DNS the run started from, with `owners`.
    async fn write_starting_owners(pool: &SqlitePool, owners_list: &[&str]) -> Result {
        let def = DecentralizedNamespaceDefinition {
            decentralized_namespace: TEST_NS.to_string(),
            threshold: 1,
            owners: owners(owners_list),
        };
        pool.write_artifact(
            "add-1",
            artifact_kinds::ADD_PARTY_NAMESPACE_DEF,
            None,
            &utils::encode_length_prefixed_message(&def),
        )
        .await
    }

    /// A key that was an owner before the run is not added by it, so its
    /// holder never signs in this run. The coordinator records nothing, even
    /// when no re-host marker was written.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_key_that_was_an_owner_before_the_run_is_not_recorded(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        let new_member = CantonId::parse(NEW)?;
        let namespace = signing_key(1);
        pool.write_artifact(
            "add-1",
            artifact_kinds::PEER_PUBLIC_KEYS,
            Some(NEW),
            &namespace.encode_length_delimited_to_vec(),
        )
        .await?;
        let fingerprint = utils::compute_fingerprint(&namespace).to_string();
        write_starting_owners(&pool, &["k1", &fingerprint]).await?;

        let key = coordinator_owner_key(&pool, "add-1", &new_member).await?;

        assert_eq!(key, None);
        Ok(())
    }

    /// Without the starting DNS, the coordinator cannot tell whether the run
    /// added the key, so it records nothing and reports why.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_missing_starting_dns_gives_no_key(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        pool.write_artifact(
            "add-1",
            artifact_kinds::PEER_PUBLIC_KEYS,
            Some(NEW),
            &signing_key(1).encode_length_delimited_to_vec(),
        )
        .await?;

        let err = coordinator_owner_key(&pool, "add-1", &CantonId::parse(NEW)?)
            .await
            .expect_err("no starting DNS");

        assert!(
            err.to_string().contains("ADD_PARTY_NAMESPACE_DEF"),
            "{err:#}"
        );
        Ok(())
    }

    /// A re-host never reads the new member's upload. A re-host whose
    /// upload is missing is still a plain "no key", not a failure that the
    /// coordinator would log as a failed record.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_rehost_without_an_upload_gives_no_key_and_no_error(pool: SqlitePool) -> Result {
        insert_run(&pool, "add-1").await?;
        pool.write_artifact("add-1", artifact_kinds::ADD_PARTY_REHOST, None, b"1")
            .await?;

        let key = coordinator_owner_key(&pool, "add-1", &CantonId::parse(NEW)?).await?;

        assert_eq!(key, None);
        Ok(())
    }

    /// The party mapping of the seeded party, hosted by `hosts` at
    /// `permission`.
    fn mapping_of(
        party_id: &CantonId,
        hosts: &[&str],
        permission: ParticipantPermission,
    ) -> PartyToParticipant {
        PartyToParticipant {
            party: party_id.to_string(),
            threshold: 2,
            participants: hosts
                .iter()
                .map(|uid| HostingParticipant {
                    participant_uid: (*uid).to_string(),
                    permission: permission as i32,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A fake participant whose head state holds the seeded party with the
    /// owners k1, k2 and k3, hosted by `mapping`.
    async fn participant_with(
        party_id: &CantonId,
        mapping: PartyToParticipant,
    ) -> Result<(FakeAdminApi, TestNode)> {
        let fake = FakeAdminApi::start(vec![]).await?;
        fake.publish_namespace(
            2,
            DecentralizedNamespaceDefinition {
                decentralized_namespace: party_id.namespace.to_hex(),
                threshold: 2,
                owners: owners(&["k1", "k2", "k3"]),
            },
        );
        fake.publish_p2p(5, mapping);
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        Ok((fake, node))
    }

    /// The whole step, with the chain read from a participant. The new host
    /// row takes the permission that the chain head gives the new member.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_step_records_what_the_participants_head_confirms(pool: SqlitePool) -> Result {
        let party_id = seed(&pool).await?;
        let new_member = CantonId::parse(NEW)?;

        let (_fake, node) = participant_with(
            &party_id,
            mapping_of(
                &party_id,
                &[NODE1, NODE2, NEW],
                ParticipantPermission::Observation,
            ),
        )
        .await?;
        let recorded =
            record_new_member_owner_key(&node.config, &pool, &party_id, &new_member, "k3").await?;

        assert_eq!(recorded, AddedMemberRecord::Recorded);
        let row = new_member_row(&pool, &party_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no row for the new member"))?;
        assert_eq!(row.owner_key.as_deref(), Some("k3"));
        assert_eq!(row.permission, "observation");
        Ok(())
    }

    /// The same step against a participant whose head does not host the new
    /// member yet. The step fails, so the coordinator logs a warning, and
    /// nothing is written.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_step_records_nothing_the_participants_head_does_not_confirm(
        pool: SqlitePool,
    ) -> Result {
        let party_id = seed(&pool).await?;
        let new_member = CantonId::parse(NEW)?;

        let (_fake, node) = participant_with(
            &party_id,
            mapping_of(
                &party_id,
                &[NODE1, NODE2],
                ParticipantPermission::Confirmation,
            ),
        )
        .await?;
        let error = record_new_member_owner_key(&node.config, &pool, &party_id, &new_member, "k3")
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("a member the head does not host was recorded"))?;

        assert!(format!("{error:#}").contains("does not host"), "{error:#}");
        assert!(new_member_row(&pool, &party_id).await?.is_none());
        let claim = pool
            .get_dec_party_owners(&party_id)
            .await?
            .into_iter()
            .find(|owner| owner.owner_key == "k3");
        assert!(claim.is_none(), "an owner row was written: {claim:?}");
        Ok(())
    }

    #[test]
    fn permissions_use_the_refreshs_labels() {
        assert_eq!(
            permission_label(ParticipantPermission::Submission as i32),
            "submission"
        );
        assert_eq!(
            permission_label(ParticipantPermission::Confirmation as i32),
            "confirmation"
        );
        assert_eq!(
            permission_label(ParticipantPermission::Observation as i32),
            "observation"
        );
        assert_eq!(permission_label(-1), "unknown");
    }
}
