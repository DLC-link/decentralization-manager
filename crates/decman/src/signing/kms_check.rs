//! Checks that DecMan can sign through AWS KMS for each party this node hosts.
//!
//! The participant creates each KMS key under its own AWS role. A key policy
//! or a service control policy then decides whether DecMan's role may sign
//! with it. A deploy is the first step that signs with a party's key, so a
//! policy that blocks DecMan otherwise shows only when a deploy fails.
//!
//! The check signs a fixed test message with each key, as a rotation does for
//! its new key. The message can never match a transaction hash, so the
//! signature authorizes nothing.

use common::api::{KmsSignCheck, KmsSignOutcome};
use sqlx::SqlitePool;
use tokio::sync::OnceCell;

use crate::{
    config::NodeConfig,
    error::Result,
    signing::{
        aws_kms::{AwsKmsSigner, check_failure_reason, kms_error_code},
        migration::hosted_parties,
    },
    workflow::contracts::steps::sign::own_daml_key,
};

/// The detail of a party whose key lookup failed. The lookup error can name
/// the node's TLS files and Canton endpoints, so only the log gets it.
const KEY_LOOKUP_FAILED: &str =
    "DecMan could not look up this node's Daml key for the party. The DecMan log has the cause";

/// Check this node's Daml key of each party it hosts, in party id order.
///
/// # Errors
///
/// Errors when the hosted parties cannot be listed. A party whose check
/// fails is reported in its own result.
pub async fn check_hosted_parties(
    config: &NodeConfig,
    db: &SqlitePool,
) -> Result<Vec<KmsSignCheck>> {
    check_with(config, db, AwsKmsSigner::new).await
}

/// [`check_hosted_parties`] with the KMS client that `new_signer` builds. The
/// client is built only for the first key in KMS, because loading the AWS
/// configuration can take seconds on a node outside AWS.
async fn check_with<F, Fut>(
    config: &NodeConfig,
    db: &SqlitePool,
    new_signer: F,
) -> Result<Vec<KmsSignCheck>>
where
    F: Fn() -> Fut,
    Fut: Future<Output = AwsKmsSigner>,
{
    let kms = OnceCell::new();
    let parties = hosted_parties(db, &config.participant_id().to_string()).await?;
    let mut checks = Vec::with_capacity(parties.len());
    for party in parties {
        let key = match own_daml_key(config, db, &party).await {
            Ok(key) => key,
            Err(e) => {
                tracing::warn!("The KMS signing check found no Daml key for {party}: {e:#}");
                checks.push(KmsSignCheck {
                    party_id: party,
                    key_fingerprint: None,
                    kms_key_id: None,
                    outcome: KmsSignOutcome::Failed,
                    detail: Some(KEY_LOOKUP_FAILED.to_string()),
                });
                continue;
            }
        };
        let (outcome, detail) = match &key.kms_key_id {
            None => (KmsSignOutcome::NotInKms, None),
            Some(kms_key_id) => {
                let signer = kms.get_or_init(&new_signer).await;
                match signer.check_access(&key).await {
                    Ok(()) => (KmsSignOutcome::Signed, None),
                    Err(e) => {
                        // AWS's answer can name DecMan's role and the AWS
                        // account, so only the log gets it.
                        tracing::error!(
                            "DecMan cannot sign for {party} with the KMS key {kms_key_id} \
                             ({fingerprint}): {cause}",
                            fingerprint = key.fingerprint,
                            cause = aws_sdk_kms::error::DisplayErrorContext(&e)
                        );
                        let outcome = match kms_error_code(&e) {
                            Some(_) => KmsSignOutcome::Refused,
                            None => KmsSignOutcome::Failed,
                        };
                        (outcome, Some(check_failure_reason(&e)))
                    }
                }
            }
        };
        checks.push(KmsSignCheck {
            party_id: party,
            key_fingerprint: Some(key.fingerprint.to_string()),
            kms_key_id: key.kms_key_id,
            outcome,
            detail,
        });
    }
    Ok(checks)
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use p256::ecdsa::{Signature, SigningKey, signature::Signer};
    use wiremock::{
        Mock, MockServer, Request, Respond, ResponseTemplate,
        matchers::{header, method},
    };

    use super::*;
    use crate::{
        canton_id::CantonId,
        config::CantonTlsConfig,
        db::{
            MIGRATOR,
            rows::{DecPartyParticipantRow, DecPartyRow},
            schema::{Commitable, SchemaWrite},
        },
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode, VaultKey},
        },
    };

    const NS: &str = "1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// Answers `Sign` as KMS does: an ECDSA-SHA256 signature in DER over the
    /// raw message, made with the private half of `VaultKey::kms(_, seed)`.
    struct SignsWith(SigningKey);

    impl Respond for SignsWith {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let message = serde_json::from_slice::<serde_json::Value>(&request.body)
                .ok()
                .and_then(|body| body["Message"].as_str().map(str::to_string))
                .and_then(|message| STANDARD.decode(message).ok())
                .unwrap_or_default();
            let signature: Signature = self.0.sign(&message);
            ResponseTemplate::new(200).set_body_raw(
                serde_json::json!({
                    "Signature": STANDARD.encode(signature.to_der().as_bytes()),
                    "SigningAlgorithm": "ECDSA_SHA_256",
                })
                .to_string(),
                "application/x-amz-json-1.1",
            )
        }
    }

    fn access_denied() -> ResponseTemplate {
        ResponseTemplate::new(400).set_body_raw(
            serde_json::json!({
                "__type": "AccessDeniedException",
                "message": "User: arn:aws:sts::111122223333:assumed-role/decman is not \
                            authorized to perform: kms:Sign with an explicit deny in a \
                            service control policy",
            })
            .to_string(),
            "application/x-amz-json-1.1",
        )
    }

    async fn kms_answering(response: impl Respond + 'static) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "TrentService.Sign"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    /// A party in DecMan's party cache, hosted by `hosts`.
    async fn cache_party(db: &SqlitePool, prefix: &str, hosts: &[&str]) -> Result<CantonId> {
        let party = CantonId::parse(&format!("{prefix}::{NS}"))?;
        let mut tx = db.begin_transaction().await?;
        tx.upsert_dec_party(&DecPartyRow {
            party_id: party.to_string(),
            prefix: prefix.to_string(),
            threshold: 1,
            updated_at: 0,
            my_owner_key: None,
            confirmation_threshold: None,
        })
        .await?;
        let rows: Vec<_> = hosts
            .iter()
            .map(|host| DecPartyParticipantRow {
                dec_party_id: party.to_string(),
                participant_uid: host.to_string(),
                permission: "confirmation".to_string(),
                owner_key: None,
                signing_key: None,
            })
            .collect();
        tx.replace_dec_party_participants(&party, &rows).await?;
        Commitable::commit(tx).await?;
        Ok(party)
    }

    /// A party this node hosts, with `key` as this node's Daml key.
    async fn hosted_party(
        db: &SqlitePool,
        node: &TestNode,
        prefix: &str,
        key: &VaultKey,
    ) -> Result<CantonId> {
        let me = node.config.participant_id().to_string();
        let party = cache_party(db, prefix, &[&me]).await?;
        node.record_daml_key(db, &party, key).await?;
        Ok(party)
    }

    async fn check(
        node: &TestNode,
        db: &SqlitePool,
        kms: &MockServer,
    ) -> Result<Vec<KmsSignCheck>> {
        let uri = kms.uri();
        check_with(&node.config, db, || {
            std::future::ready(AwsKmsSigner::at_endpoint(&uri))
        })
        .await
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_key_kms_signs_with_passes(db: SqlitePool) -> Result {
        let key = VaultKey::kms("ours-daml-transactions", 7)?;
        let fake = FakeAdminApi::start(vec![key.clone()]).await?;
        let node = fake.node(SoftwareKeys::Refused, true).await?;
        let party = hosted_party(&db, &node, "ours", &key).await?;
        let kms = kms_answering(SignsWith(SigningKey::from_slice(&[7; 32])?)).await;

        let checks = check(&node, &db, &kms).await?;

        let [check] = checks.as_slice() else {
            anyhow::bail!("expected one check, got {checks:?}");
        };
        assert_eq!(check.party_id, party);
        assert_eq!(check.outcome, KmsSignOutcome::Signed, "{check:?}");
        assert_eq!(check.kms_key_id, key.kms_key_id);
        assert_eq!(check.key_fingerprint, Some(key.fingerprint().to_string()));
        assert_eq!(check.detail, None);
        Ok(())
    }

    /// A policy that denies DecMan's role reads as a refusal. The detail
    /// names AWS's error code, never the account or role in AWS's message.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_denied_sign_call_is_a_refusal(db: SqlitePool) -> Result {
        let key = VaultKey::kms("ours-daml-transactions", 7)?;
        let fake = FakeAdminApi::start(vec![key.clone()]).await?;
        let node = fake.node(SoftwareKeys::Refused, true).await?;
        hosted_party(&db, &node, "ours", &key).await?;
        let kms = kms_answering(access_denied()).await;

        let checks = check(&node, &db, &kms).await?;

        let [check] = checks.as_slice() else {
            anyhow::bail!("expected one check, got {checks:?}");
        };
        assert_eq!(check.outcome, KmsSignOutcome::Refused, "{check:?}");
        let detail = check.detail.clone().unwrap_or_default();
        assert!(detail.contains("AccessDeniedException"), "{detail}");
        assert!(!detail.contains("111122223333"), "{detail}");
        Ok(())
    }

    /// A key outside KMS signs without KMS, so the check calls no KMS for it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_software_key_is_not_signed_with(db: SqlitePool) -> Result {
        let key = VaultKey::software("ours-daml-transactions", 7);
        let fake = FakeAdminApi::start(vec![key.clone()]).await?;
        let node = fake.node(SoftwareKeys::Stored, true).await?;
        hosted_party(&db, &node, "ours", &key).await?;
        let kms = kms_answering(access_denied()).await;

        let checks = check(&node, &db, &kms).await?;

        let outcomes: Vec<_> = checks.iter().map(|check| check.outcome).collect();
        assert_eq!(outcomes, vec![KmsSignOutcome::NotInKms]);
        assert_eq!(kms.received_requests().await.map(|r| r.len()), Some(0));
        Ok(())
    }

    /// Each hosted party gets its own result, and a party that only other
    /// members host gets none, because this node holds no key for it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn checks_each_hosted_party_on_its_own(db: SqlitePool) -> Result {
        let key = VaultKey::kms("ours-daml-transactions", 7)?;
        let fake = FakeAdminApi::start(vec![key.clone()]).await?;
        let node = fake.node(SoftwareKeys::Refused, true).await?;
        let ours = hosted_party(&db, &node, "ours", &key).await?;
        let me = node.config.participant_id().to_string();
        let keyless = cache_party(&db, "keyless", &[&me]).await?;
        cache_party(&db, "theirs", &["peer::1220cc"]).await?;
        let kms = kms_answering(SignsWith(SigningKey::from_slice(&[7; 32])?)).await;

        let checks = check(&node, &db, &kms).await?;

        let results: Vec<_> = checks
            .iter()
            .map(|check| (check.party_id.clone(), check.outcome))
            .collect();
        assert_eq!(
            results,
            vec![
                (keyless, KmsSignOutcome::Failed),
                (ours, KmsSignOutcome::Signed),
            ]
        );
        Ok(())
    }

    /// A key lookup can fail on the node's own settings, such as a TLS CA file
    /// that DecMan cannot read. Every signed-in user can read the result, so
    /// the result names no file or endpoint.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_key_lookup_hides_the_node_settings(db: SqlitePool) -> Result {
        let key = VaultKey::kms("ours-daml-transactions", 7)?;
        let fake = FakeAdminApi::start(vec![key.clone()]).await?;
        let mut node = fake.node(SoftwareKeys::Refused, true).await?;
        let party = hosted_party(&db, &node, "ours", &key).await?;
        let ca_path = "/nonexistent/decman-admin-ca.pem";
        node.config.canton.admin_api_tls = CantonTlsConfig {
            enabled: true,
            ca_cert: Some(ca_path.to_string()),
            ..Default::default()
        };
        let kms = kms_answering(SignsWith(SigningKey::from_slice(&[7; 32])?)).await;
        let cause = match own_daml_key(&node.config, &db, &party).await {
            Ok(_) => anyhow::bail!("the key lookup passed without its CA file"),
            Err(e) => format!("{e:#}"),
        };
        assert!(cause.contains(ca_path), "{cause}");

        let checks = check(&node, &db, &kms).await?;

        let [check] = checks.as_slice() else {
            anyhow::bail!("expected one check, got {checks:?}");
        };
        assert_eq!(check.outcome, KmsSignOutcome::Failed, "{check:?}");
        assert_eq!(check.detail.as_deref(), Some(KEY_LOOKUP_FAILED));
        assert_eq!(kms.received_requests().await.map(|r| r.len()), Some(0));
        Ok(())
    }
}
