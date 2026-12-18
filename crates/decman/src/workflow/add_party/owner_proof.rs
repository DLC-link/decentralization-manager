//! Domain-separated authorization for an add-party owner claim.

use canton_proto_rs::com::digitalasset::canton::{
    crypto::v30::{SigningKeySpec, SigningPublicKey},
    protocol::v30::enums::ParticipantPermission,
};
use p256::{
    ecdsa::{DerSignature, VerifyingKey, signature::Verifier},
    pkcs8::DecodePublicKey,
};
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{error::Result, signing::vault_export::ed25519_public_key, utils::compute_fingerprint};

const DOMAIN: &[u8] = b"decman/add-party-owner-proof/v1";

/// The exact transaction bytes exclude signatures, which peers add independently.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnerProof {
    pub participant_id: String,
    pub party_id: String,
    pub namespace_key: Vec<u8>,
    pub dns_transaction: Vec<u8>,
    pub p2p_transaction: Vec<u8>,
    pub signature: Vec<u8>,
}

impl OwnerProof {
    /// Encode every field unambiguously, including the public key's complete encoding.
    pub fn statement(&self) -> Vec<u8> {
        let dns_digest = Sha256::digest(&self.dns_transaction);
        let p2p_digest = Sha256::digest(&self.p2p_transaction);
        let fields = [
            DOMAIN,
            self.participant_id.as_bytes(),
            self.party_id.as_bytes(),
            &self.namespace_key,
            dns_digest.as_slice(),
            p2p_digest.as_slice(),
        ];
        let mut bytes = Vec::new();
        for field in fields {
            bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
            bytes.extend_from_slice(field);
        }
        bytes
    }

    /// Verify the key holder's authorization for precisely the expected run inputs.
    ///
    /// # Errors
    ///
    /// Returns an error if the proof names another participant, party, DNS or
    /// P2P transaction. Returns an error if the namespace key does not decode
    /// or its fingerprint differs from `owner`. Returns an error if the key is
    /// neither Ed25519 nor P-256. Returns an error if the key or signature is
    /// malformed, or if the signature does not verify.
    pub fn verify(
        &self,
        participant: &str,
        party: &str,
        owner: &str,
        dns: &[u8],
        p2p: &[u8],
    ) -> Result {
        anyhow::ensure!(
            self.participant_id == participant
                && self.party_id == party
                && self.dns_transaction == dns
                && self.p2p_transaction == p2p,
            "owner proof does not authorize this participant and proposal pair"
        );
        let key = SigningPublicKey::decode(self.namespace_key.as_slice())?;
        anyhow::ensure!(
            compute_fingerprint(&key) == owner,
            "owner proof key differs from the claimed owner"
        );
        let statement = self.statement();
        match key.key_spec() {
            SigningKeySpec::EcCurve25519 => {
                let verifying =
                    ed25519_dalek::VerifyingKey::from_bytes(&ed25519_public_key(&key)?)?;
                let signature = ed25519_dalek::Signature::from_slice(&self.signature)?;
                verifying.verify_strict(&statement, &signature)?;
            }
            SigningKeySpec::EcP256 => {
                let verifying = VerifyingKey::from_public_key_der(&key.public_key)?;
                let signature = DerSignature::from_bytes(&self.signature)?;
                verifying.verify(&statement, &signature)?;
            }
            _ => anyhow::bail!("unsupported owner proof signing key"),
        }
        Ok(())
    }
}

/// The envelope is sent only when the coordinator advertises version one.
#[derive(Serialize, Deserialize)]
pub struct SignatureUpload {
    pub version: u32,
    pub signed_pair: Vec<u8>,
    pub proof: OwnerProof,
}

/// Decode a negotiated upload while preserving legacy signature framing.
///
/// # Errors
///
/// Returns an error if `payload` decodes as an upload envelope with a version
/// other than 1.
pub fn signature_pair(payload: &[u8]) -> Result<Vec<u8>> {
    match serde_json::from_slice::<SignatureUpload>(payload) {
        Ok(upload) => {
            anyhow::ensure!(
                upload.version == 1,
                "unsupported owner proof upload version"
            );
            Ok(upload.signed_pair)
        }
        Err(_) => Ok(payload.to_vec()),
    }
}

/// Build this node's owner proof for the signed `dns` and `p2p` proposals,
/// signed with its namespace key.
///
/// # Errors
///
/// Returns an error if this node's `PEER_PUBLIC_KEYS` artefact cannot be read,
/// is missing, does not decode, or holds no namespace key. Returns an error if
/// the Admin API channel cannot be opened or `ListMyKeys` fails. Returns an
/// error if the vault does not hold the namespace private key. Returns an
/// error if `dns` or `p2p` does not decode as a signed topology transaction.
/// Returns an error if no signer can be built, signing fails, or the signer
/// returns no signature. Returns an error if the new proof does not verify.
pub async fn create(
    config: &crate::config::NodeConfig,
    storage: &sqlx::SqlitePool,
    run: &str,
    add: &super::AddPartyConfig,
    dns: &[u8],
    p2p: &[u8],
) -> Result<OwnerProof> {
    use canton_proto_rs::com::digitalasset::canton::{
        crypto::admin::v30::{
            ListKeysFilters, ListMyKeysRequest, vault_service_client::VaultServiceClient,
        },
        protocol::v30::SignedTopologyTransaction,
    };

    use crate::{
        signing::{PreparedTransactionHash, SigningKeyContext, select_signer},
        workflow::{
            onboarding::steps::proposals::create::decode_keys_payload,
            storage::{WorkflowStorage, artifact_kinds},
        },
    };
    let participant = config.participant_id().to_string();
    let keys = storage
        .read_artifact(run, artifact_kinds::PEER_PUBLIC_KEYS, Some(&participant))
        .await?
        .ok_or_else(|| anyhow::anyhow!("new member keys missing"))?;
    let keys = decode_keys_payload(&keys)?;
    let key = keys
        .first()
        .ok_or_else(|| anyhow::anyhow!("namespace key missing"))?;
    let fingerprint = compute_fingerprint(key);
    let mut vault = VaultServiceClient::new(config.admin_channel().await?);
    let response = vault
        .list_my_keys(ListMyKeysRequest {
            filters: Some(ListKeysFilters {
                fingerprint: fingerprint.to_string(),
                ..Default::default()
            }),
            base_request: None,
        })
        .await?
        .into_inner();
    let metadata = response
        .private_keys_metadata
        .first()
        .ok_or_else(|| anyhow::anyhow!("namespace private key missing"))?;
    let context = SigningKeyContext {
        fingerprint,
        public_key: key.clone(),
        kms_key_id: metadata.kms_key_id.clone(),
    };
    let dns = SignedTopologyTransaction::decode_length_delimited(dns)?;
    let p2p = SignedTopologyTransaction::decode_length_delimited(p2p)?;
    let mut proof = OwnerProof {
        participant_id: participant,
        party_id: add.decentralized_party_id.to_string(),
        namespace_key: key.encode_to_vec(),
        dns_transaction: dns.transaction,
        p2p_transaction: p2p.transaction,
        signature: vec![],
    };
    let signer = select_signer(&context, config, None, &add.decentralized_party_id).await?;
    let signatures = signer
        .sign(&[PreparedTransactionHash::new(proof.statement())], &context)
        .await?;
    proof.signature = signatures
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("namespace signer returned no signature"))?
        .signature;
    proof.verify(
        &proof.participant_id,
        &proof.party_id,
        &context.fingerprint.to_string(),
        &proof.dns_transaction,
        &proof.p2p_transaction,
    )?;
    Ok(proof)
}

/// Verify the run's owner proof against `dns` and `p2p`, and record the proven
/// owner key with the party's current topology. Does nothing without a proof.
///
/// # Errors
///
/// Returns an error if the proof's namespace key does not decode, or if the
/// proof fails [`OwnerProof::verify`] for this run. Returns an error if the
/// synchronizer ID cannot be read. Returns an error if the namespace
/// definition or `PartyToParticipant` head read fails or finds nothing.
/// Returns an error if the proven key no longer owns the namespace. Returns an
/// error if the proven participant no longer hosts the party. Returns an error
/// if the system clock reads before the Unix epoch. Returns an error if the
/// database transaction or the owner record write fails.
pub async fn record(
    config: &crate::config::NodeConfig,
    db: &sqlx::SqlitePool,
    add: &super::AddPartyConfig,
    dns: &[u8],
    p2p: &[u8],
) -> Result {
    use crate::{
        db::{
            rows::{DecPartyParticipantRow, DecPartyRow, DecPartyTopologyVersion},
            schema::{Commitable, SchemaWrite},
        },
        utils,
        workflow::topology,
    };
    let Some(proof) = &add.owner_proof else {
        return Ok(());
    };
    let key = SigningPublicKey::decode(proof.namespace_key.as_slice())?;
    let owner = compute_fingerprint(&key).to_string();
    proof.verify(
        &add.new_participant_id.to_string(),
        &add.decentralized_party_id.to_string(),
        &owner,
        dns,
        p2p,
    )?;
    let sync = utils::get_synchronizer_id(config).await?;
    let party = &add.decentralized_party_id;
    let (dns_serial, dns_head) =
        topology::fetch_namespace_definition_at_head(config, &sync, &party.namespace.to_hex())
            .await?;
    let (p2p_serial, p2p_head) = topology::fetch_p2p_mapping_at_head(config, &sync, party).await?;
    anyhow::ensure!(
        dns_head.owners.contains(&owner)
            && p2p_head
                .participants
                .iter()
                .any(|p| p.participant_uid == proof.participant_id),
        "proven owner or host is no longer effective"
    );
    let row = DecPartyRow {
        party_id: party.to_string(),
        prefix: party.prefix.clone(),
        threshold: dns_head.threshold.into(),
        confirmation_threshold: Some(p2p_head.threshold.into()),
        updated_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64,
        my_owner_key: None,
    };
    let participants = p2p_head
        .participants
        .iter()
        .map(|p| DecPartyParticipantRow {
            dec_party_id: party.to_string(),
            participant_uid: p.participant_uid.clone(),
            permission: match ParticipantPermission::try_from(p.permission) {
                Ok(ParticipantPermission::Submission) => "submission",
                Ok(ParticipantPermission::Confirmation) => "confirmation",
                Ok(ParticipantPermission::Observation) => "observation",
                _ => {
                    tracing::warn!(permission = p.permission, "Unknown participant permission");
                    "unknown"
                }
            }
            .into(),
            owner_key: None,
            signing_key: None,
        })
        .collect::<Vec<_>>();
    let mut tx = db.begin_transaction().await?;
    tx.record_dec_party_owner_after_add(
        &row,
        DecPartyTopologyVersion {
            namespace_serial: dns_serial.into(),
            p2p_serial: p2p_serial.into(),
        },
        &dns_head.owners,
        &participants,
        &proof.participant_id,
        &owner,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// [`record`] on the DNS and P2P proposals this node signed for run `run`.
///
/// # Errors
///
/// Returns an error if this node's `SIGNED_ADD_PARTY_DNS` or
/// `SIGNED_ADD_PARTY_P2P` artefact cannot be read, is missing, or does not
/// decode. Returns an error in the cases of [`record`].
pub async fn record_saved(
    config: &crate::config::NodeConfig,
    db: &sqlx::SqlitePool,
    run: &str,
    add: &super::AddPartyConfig,
) -> Result {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::SignedTopologyTransaction;

    use crate::workflow::storage::{WorkflowStorage, artifact_kinds};
    if add.owner_proof.is_none() {
        return Ok(());
    }
    let self_id = config.participant_id().to_string();
    let dns = db
        .read_artifact(run, artifact_kinds::SIGNED_ADD_PARTY_DNS, Some(&self_id))
        .await?
        .ok_or_else(|| anyhow::anyhow!("accepted DNS missing"))?;
    let p2p = db
        .read_artifact(run, artifact_kinds::SIGNED_ADD_PARTY_P2P, Some(&self_id))
        .await?
        .ok_or_else(|| anyhow::anyhow!("accepted P2P missing"))?;
    let dns = SignedTopologyTransaction::decode_length_delimited(dns.as_slice())?;
    let p2p = SignedTopologyTransaction::decode_length_delimited(p2p.as_slice())?;
    record(config, db, add, &dns.transaction, &p2p.transaction).await
}

/// [`record`] on the DNS and P2P proposals the coordinator stored for run
/// `run`.
///
/// # Errors
///
/// Returns an error if the `ADD_PARTY_DNS_PROPOSAL` or
/// `ADD_PARTY_P2P_PROPOSAL` artefact cannot be read, is missing, or does not
/// decode. Returns an error in the cases of [`record`].
pub async fn record_coordinator(
    config: &crate::config::NodeConfig,
    db: &sqlx::SqlitePool,
    run: &str,
    add: &super::AddPartyConfig,
) -> Result {
    use canton_proto_rs::com::digitalasset::canton::protocol::v30::SignedTopologyTransaction;

    use crate::workflow::storage::{WorkflowStorage, artifact_kinds};
    if add.owner_proof.is_none() {
        return Ok(());
    }
    let dns = db
        .read_artifact(run, artifact_kinds::ADD_PARTY_DNS_PROPOSAL, None)
        .await?
        .ok_or_else(|| anyhow::anyhow!("DNS proposal missing"))?;
    let p2p = db
        .read_artifact(run, artifact_kinds::ADD_PARTY_P2P_PROPOSAL, None)
        .await?
        .ok_or_else(|| anyhow::anyhow!("P2P proposal missing"))?;
    let dns = SignedTopologyTransaction::decode_length_delimited(dns.as_slice())?;
    let p2p = SignedTopologyTransaction::decode_length_delimited(p2p.as_slice())?;
    record(config, db, add, &dns.transaction, &p2p.transaction).await
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::signing::vault_export;

    #[test]
    fn large_transactions_keep_statement_below_kms_limit() {
        let (mut proof, _) = proof();
        proof.dns_transaction = vec![1; 100_000];
        proof.p2p_transaction = vec![2; 100_000];
        assert!(proof.statement().len() < 4096);
    }

    fn proof() -> (OwnerProof, String) {
        let signing = SigningKey::from_bytes(&[7; 32]);
        let mut der = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        der.extend_from_slice(signing.verifying_key().as_bytes());
        let key = SigningPublicKey {
            public_key: der,
            key_spec: SigningKeySpec::EcCurve25519 as i32,
            ..Default::default()
        };
        let owner = compute_fingerprint(&key).to_string();
        let mut proof = OwnerProof {
            participant_id: "member::namespace".into(),
            party_id: "party::namespace".into(),
            namespace_key: key.encode_to_vec(),
            dns_transaction: b"dns".to_vec(),
            p2p_transaction: b"p2p".to_vec(),
            signature: vec![],
        };
        proof.signature = signing.sign(&proof.statement()).to_bytes().to_vec();
        (proof, owner)
    }

    #[test]
    fn rejects_a_valid_key_with_another_keys_signature() {
        let (mut claim, _) = proof();
        let signing = SigningKey::from_bytes(&[9; 32]);
        let mut key = SigningPublicKey::decode(claim.namespace_key.as_slice()).unwrap();
        let offset = key.public_key.len() - 32;
        key.public_key[offset..].copy_from_slice(signing.verifying_key().as_bytes());
        let owner = compute_fingerprint(&key).to_string();
        claim.namespace_key = key.encode_to_vec();
        assert!(
            claim
                .verify(
                    &claim.participant_id,
                    &claim.party_id,
                    &owner,
                    b"dns",
                    b"p2p"
                )
                .is_err()
        );
    }

    #[test]
    fn rejects_signed_statement_mutations_even_when_expected_inputs_match() {
        for field in 0..4 {
            let (mut claim, owner) = proof();
            match field {
                0 => claim.participant_id.push('x'),
                1 => claim.party_id.push('x'),
                2 => claim.dns_transaction.push(0),
                _ => claim.p2p_transaction.push(0),
            }
            assert!(
                claim
                    .verify(
                        &claim.participant_id,
                        &claim.party_id,
                        &owner,
                        &claim.dns_transaction,
                        &claim.p2p_transaction
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn upload_negotiation_preserves_legacy_and_rejects_unknown_versions() {
        let legacy = vec![0x0a, 0x7b, 0xff, 0];
        assert_eq!(signature_pair(&legacy).unwrap(), legacy);
        let (proof, _) = proof();
        let mut upload = SignatureUpload {
            version: 1,
            signed_pair: legacy.clone(),
            proof,
        };
        assert_eq!(
            signature_pair(&serde_json::to_vec(&upload).unwrap()).unwrap(),
            legacy
        );
        upload.version = 2;
        assert!(signature_pair(&serde_json::to_vec(&upload).unwrap()).is_err());
        assert_eq!(signature_pair(b"{malformed").unwrap(), b"{malformed");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn attack_proofs_leave_no_owner_record(db: sqlx::SqlitePool) -> Result {
        use crate::{canton_id::CantonId, db::schema::SchemaRead};
        let party = CantonId::parse(&format!("party::{namespace}", namespace = "a".repeat(68)))?;
        let participant =
            CantonId::parse(&format!("member::{namespace}", namespace = "b".repeat(68)))?;
        let mut add = super::super::AddPartyConfig::new(
            party.clone(),
            participant.clone(),
            1,
            None,
            1,
            "attack".into(),
        );
        record(
            &crate::config::NodeConfig::default(),
            &db,
            &add,
            b"dns",
            b"p2p",
        )
        .await?;
        assert!(db.get_dec_party_owners(&party).await?.is_empty());
        let (mut claim, _) = proof();
        claim.participant_id = participant.to_string();
        claim.party_id = party.to_string();
        let signer = SigningKey::from_bytes(&[7; 32]);
        claim.signature = signer.sign(&claim.statement()).to_bytes().to_vec();
        add.owner_proof = Some(claim.clone());
        assert!(
            record(
                &crate::config::NodeConfig::default(),
                &db,
                &add,
                b"split dns",
                b"p2p"
            )
            .await
            .is_err()
        );
        claim.participant_id.push('x');
        add.owner_proof = Some(claim);
        assert!(
            record(
                &crate::config::NodeConfig::default(),
                &db,
                &add,
                b"dns",
                b"p2p"
            )
            .await
            .is_err()
        );
        assert!(db.get_dec_party_owners(&party).await?.is_empty());
        assert!(db.get_dec_party_participants(&party).await?.is_empty());
        Ok(())
    }

    #[test]
    fn accepts_the_production_software_signer_statement() -> Result {
        let (mut proof, owner) = proof();
        let key = SigningPublicKey::decode(proof.namespace_key.as_slice())?;
        let context = crate::signing::SigningKeyContext {
            fingerprint: compute_fingerprint(&key),
            public_key: key,
            kms_key_id: None,
        };
        let signatures = vault_export::sign_with_seed(
            &[7; 32],
            &[crate::signing::PreparedTransactionHash::new(
                proof.statement(),
            )],
            &context,
        )?;
        proof.signature = signatures[0].signature.clone();
        proof.verify(
            &proof.participant_id,
            &proof.party_id,
            &owner,
            b"dns",
            b"p2p",
        )
    }

    #[test]
    fn accepts_the_exact_pair_and_identity() -> Result {
        let (proof, owner) = proof();
        proof.verify(
            &proof.participant_id,
            &proof.party_id,
            &owner,
            b"dns",
            b"p2p",
        )
    }

    #[test]
    fn refuses_split_dns_with_the_same_p2p() {
        let (proof, owner) = proof();
        assert!(
            proof
                .verify(
                    &proof.participant_id,
                    &proof.party_id,
                    &owner,
                    b"different dns",
                    b"p2p"
                )
                .is_err()
        );
    }

    #[test]
    fn refuses_another_holders_key_and_identity_substitution() {
        let (mut proof, owner) = proof();
        proof.participant_id = "attacker::namespace".into();
        assert!(
            proof
                .verify(
                    &proof.participant_id,
                    &proof.party_id,
                    &owner,
                    b"dns",
                    b"p2p"
                )
                .is_err()
        );
    }

    #[test]
    fn refuses_party_p2p_and_owner_substitution() {
        let (proof, owner) = proof();
        assert!(
            proof
                .verify(
                    &proof.participant_id,
                    "another party",
                    &owner,
                    b"dns",
                    b"p2p"
                )
                .is_err()
        );
        assert!(
            proof
                .verify(
                    &proof.participant_id,
                    &proof.party_id,
                    &owner,
                    b"dns",
                    b"other p2p"
                )
                .is_err()
        );
        assert!(
            proof
                .verify(
                    &proof.participant_id,
                    &proof.party_id,
                    "other owner",
                    b"dns",
                    b"p2p"
                )
                .is_err()
        );
    }
}
