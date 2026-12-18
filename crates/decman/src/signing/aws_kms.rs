//! Signing backend for party keys held in AWS KMS.
//!
//! A KMS-backed participant generates the party's Daml key inside AWS KMS,
//! where the private half is non-exportable. The node cannot sign ledger
//! transactions with it (Canton exposes no vault Sign RPC for Daml hashes),
//! so decman signs by calling the AWS KMS `Sign` API directly with the key id
//! that `VaultService.ListMyKeys` reports for the key.
//!
//! Requirements on the runtime environment:
//! - AWS credentials resolvable through the default provider chain (on EKS:
//!   IRSA on decman's service account).
//! - `kms:Sign` on the party's KMS keys. The keys are created under the
//!   participant's KMS role, so the operator must grant decman's role access
//!   in the key policy. See `docs/KMS_SIGNING.md`.
//!
//! Signature semantics, verified against Canton source
//! (`InteractiveSubmission.verifySignatures` / `JcePureCrypto`):
//! - The prepared-transaction hash is a raw 32-byte digest, signed verbatim
//!   as a *message*: Canton verifies with `SHA256withECDSA`, which hashes the
//!   input again internally. AWS KMS must therefore receive the hash bytes
//!   with `MessageType::Raw` so it applies that same single SHA-256 pass.
//!   Passing them as `Digest` would skip it and fail verification.
//! - Canton accepts ECDSA signatures only in ASN.1/DER
//!   (`SignatureFormat::Der`), which is what AWS KMS returns. No re-encoding.

use async_trait::async_trait;
use aws_sdk_kms::{
    error::{ProvideErrorMetadata, SdkError},
    operation::sign::SignError,
    primitives::Blob,
    types::{MessageType, SigningAlgorithmSpec as KmsSigningAlgorithm},
};
use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
    Signature, SignatureFormat, SigningAlgorithmSpec, SigningKeySpec,
};
use p256::{
    ecdsa::{DerSignature, VerifyingKey, signature::Verifier},
    pkcs8::DecodePublicKey,
};

use crate::signing::{PreparedTransactionHash, SigningError, SigningKeyContext, TransactionSigner};

#[cfg(test)]
use aws_sdk_kms::config::retry::RetryConfig;

/// Signs with a party key held in AWS KMS via the KMS `Sign` API.
pub struct AwsKmsSigner {
    client: aws_sdk_kms::Client,
}

impl AwsKmsSigner {
    /// Build the signer from the default AWS credential/region chain
    /// (environment, profile, or IRSA when running on EKS).
    pub async fn new() -> Self {
        let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        Self {
            client: aws_sdk_kms::Client::new(&config),
        }
    }
}

#[async_trait]
impl TransactionSigner for AwsKmsSigner {
    async fn sign(
        &self,
        hashes: &[PreparedTransactionHash],
        key: &SigningKeyContext,
    ) -> Result<Vec<Signature>, SigningError> {
        let kms = kms_key(key)?;

        tracing::info!(
            "Signing {count} transaction hashes via AWS KMS key {kms_key_id}...",
            kms_key_id = kms.id,
            count = hashes.len()
        );

        let mut signatures: Vec<Signature> = Vec::with_capacity(hashes.len());

        for (idx, hash) in hashes.iter().enumerate() {
            // MessageType::Raw: KMS applies the algorithm's digest (SHA-256)
            // to the hash bytes, matching Canton's message-verify semantics.
            let signature_der = self.sign_raw(&kms, hash.as_bytes()).await?;

            // Verify locally before submission. A signature that fails here is
            // guaranteed to be rejected at ExecuteSubmission, so fail loudly
            // with context instead of producing an opaque ledger error.
            check_kms_signature(&kms.verifying_key, hash.as_bytes(), &signature_der).map_err(
                |failure| match failure {
                    LocalCheck::NotDer(e) => {
                        anyhow::anyhow!("AWS KMS returned a signature that is not valid DER: {e}")
                    }
                    LocalCheck::Mismatch(e) => anyhow::anyhow!(
                        "Signature {index} from KMS key {kms_key_id} failed local \
                         verification against the registered public key \
                         {fingerprint}: {e}",
                        index = idx + 1,
                        kms_key_id = kms.id,
                        fingerprint = key.fingerprint
                    ),
                },
            )?;
            tracing::info!("Signature {index} verified locally", index = idx + 1);

            signatures.push(Signature {
                format: SignatureFormat::Der as i32,
                signature: signature_der,
                signed_by: key.fingerprint.to_string(),
                signing_algorithm_spec: kms.canton_algorithm as i32,
                signature_delegation: None,
            });
        }

        tracing::debug!("Generated {count} signatures", count = signatures.len());
        Ok(signatures)
    }
}

/// The message that [`AwsKmsSigner::check_access`] signs. Canton signs 32-byte
/// transaction hashes and 34-byte topology hashes, so a signature over this
/// longer message can never authorize either.
const ACCESS_CHECK_MESSAGE: &[u8] = b"DecMan checks that its AWS role may sign with this KMS key";

/// Why [`AwsKmsSigner::check_access`] failed, in words any signed-in user may
/// read.
///
/// AWS's own message can name DecMan's role and the AWS account. This reason
/// therefore gives only AWS's error code, and the caller logs the full answer.
pub fn check_failure_reason(error: &SigningError) -> String {
    match (error, kms_error_code(error)) {
        (_, Some(code)) => format!("KMS refused the test signature with {code}"),
        (SigningError::Kms(_), None) => {
            "DecMan could not reach AWS KMS. Check its AWS credentials and region".to_string()
        }
        (other, None) => format!("{other:#}"),
    }
}

/// AWS's error code, such as `AccessDeniedException`, when KMS answered the
/// `Sign` call with an error. A call that never reached KMS has no code.
pub fn kms_error_code(error: &SigningError) -> Option<&str> {
    let SigningError::Kms(source) = error else {
        return None;
    };
    source
        .downcast_ref::<SdkError<SignError>>()
        .and_then(ProvideErrorMetadata::code)
}

impl AwsKmsSigner {
    /// A signer that sends its calls to a fake KMS at `endpoint`.
    #[cfg(test)]
    pub(crate) fn at_endpoint(endpoint: &str) -> Self {
        let config = aws_sdk_kms::Config::builder()
            .behavior_version_latest()
            .region(aws_sdk_kms::config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .retry_config(RetryConfig::disabled())
            .credentials_provider(aws_sdk_kms::config::Credentials::new(
                "AKIDEXAMPLE",
                "secret",
                None,
                None,
                "test",
            ))
            .build();
        Self {
            client: aws_sdk_kms::Client::from_conf(config),
        }
    }

    /// Check that DecMan's AWS role may sign with `key`, and that the KMS key
    /// matches the key's registered public half. A rotation runs this before
    /// it adds a new key to a party.
    ///
    /// # Errors
    ///
    /// Errors when the key is not one this backend signs with, when KMS
    /// refuses the `Sign` call, or when the signature does not verify.
    pub async fn check_access(&self, key: &SigningKeyContext) -> Result<(), SigningError> {
        let kms = kms_key(key)?;
        let signature = self.sign_raw(&kms, ACCESS_CHECK_MESSAGE).await?;
        check_kms_signature(&kms.verifying_key, ACCESS_CHECK_MESSAGE, &signature).map_err(
            |failure| match failure {
                LocalCheck::NotDer(e) => {
                    anyhow::anyhow!("AWS KMS returned a signature that is not valid DER: {e}")
                }
                LocalCheck::Mismatch(e) => anyhow::anyhow!(
                    "KMS key {kms_key_id} does not match the registered public key \
                     {fingerprint}: {e}",
                    kms_key_id = kms.id,
                    fingerprint = key.fingerprint
                ),
            },
        )?;
        tracing::info!(
            "DecMan may sign with KMS key {kms_key_id} ({fingerprint})",
            kms_key_id = kms.id,
            fingerprint = key.fingerprint
        );
        Ok(())
    }

    /// One KMS `Sign` call over `message`, which KMS hashes with SHA-256
    /// (`MessageType::Raw`). Returns the DER signature.
    async fn sign_raw(&self, kms: &KmsKey<'_>, message: &[u8]) -> Result<Vec<u8>, SigningError> {
        let output = self
            .client
            .sign()
            .key_id(kms.id)
            .message(Blob::new(message))
            .message_type(MessageType::Raw)
            .signing_algorithm(kms.kms_algorithm.clone())
            .send()
            .await
            .map_err(|e| SigningError::Kms(Box::new(e)))?;
        Ok(output
            .signature()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "AWS KMS Sign returned no signature for key {kms_key_id}",
                    kms_key_id = kms.id
                )
            })?
            .as_ref()
            .to_vec())
    }
}

/// What signing with one KMS key needs, checked before any KMS call.
struct KmsKey<'a> {
    id: &'a str,
    kms_algorithm: KmsSigningAlgorithm,
    canton_algorithm: SigningAlgorithmSpec,
    verifying_key: VerifyingKey,
}

fn kms_key(key: &SigningKeyContext) -> Result<KmsKey<'_>, SigningError> {
    let kms_key_id = key.kms_key_id.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "AwsKmsSigner selected for key {fingerprint} but the key carries no kms_key_id",
            fingerprint = key.fingerprint
        )
    })?;
    validate_key_id(kms_key_id)?;

    // Only EC-P256 is supported: it is the spec KMS-backed nodes generate
    // (the KMS provider default), and the only one whose Canton signature
    // rules and local verification this backend implements. Other specs
    // are rejected here rather than signed on unverified assumptions.
    let (kms_algorithm, canton_algorithm) =
        algorithms_for(key.public_key.key_spec()).ok_or_else(|| {
            anyhow::anyhow!(
                "AwsKmsSigner does not support key spec {spec:?} \
                 (key {fingerprint}); only EC-P256 is supported",
                spec = key.public_key.key_spec(),
                fingerprint = key.fingerprint
            )
        })?;

    // Local verification key, parsed from the X.509 SPKI public key Canton
    // returned at generation time. Verifying each signature locally before
    // submission catches a wrong key or wrong signing semantics here,
    // instead of as an opaque rejection at ExecuteSubmission.
    let verifying_key =
        VerifyingKey::from_public_key_der(&key.public_key.public_key).map_err(|e| {
            anyhow::anyhow!(
                "Failed to parse P-256 public key for {fingerprint}: {e}",
                fingerprint = key.fingerprint
            )
        })?;
    Ok(KmsKey {
        id: kms_key_id,
        kms_algorithm,
        canton_algorithm,
        verifying_key,
    })
}

/// Why a KMS signature failed the local check.
#[derive(Debug)]
enum LocalCheck {
    /// The bytes are not a DER-encoded ECDSA signature.
    NotDer(String),
    /// The signature does not verify against the registered key.
    Mismatch(String),
}

/// Checks a DER signature over `message` with the party's P-256 key. Canton
/// checks the same signature at ExecuteSubmission, with SHA-256 over the raw
/// message, which is also what KMS signs with `MessageType::Raw`.
fn check_kms_signature(
    verifying_key: &VerifyingKey,
    message: &[u8],
    signature_der: &[u8],
) -> Result<(), LocalCheck> {
    let signature =
        DerSignature::from_bytes(signature_der).map_err(|e| LocalCheck::NotDer(e.to_string()))?;
    verifying_key
        .verify(message, &signature)
        .map_err(|e| LocalCheck::Mismatch(e.to_string()))
}

/// Map a Canton signing key spec to the AWS KMS signing algorithm and the
/// Canton algorithm spec recorded on the produced signature. Returns `None`
/// for every spec except EC-P256 — the spec KMS-backed nodes generate, and the
/// only one this backend's Canton format rules and local verification cover.
fn algorithms_for(key_spec: SigningKeySpec) -> Option<(KmsSigningAlgorithm, SigningAlgorithmSpec)> {
    match key_spec {
        SigningKeySpec::EcP256 => Some((
            KmsSigningAlgorithm::EcdsaSha256,
            SigningAlgorithmSpec::EcDsaSha256,
        )),
        _ => None,
    }
}

/// Accept immutable, account-local key IDs only. ARNs can select another
/// account, and aliases can be retargeted independently of the vault metadata.
/// AWS documents UUID key IDs and `mrk-` followed by 32 hexadecimal digits:
/// https://docs.aws.amazon.com/kms/latest/developerguide/concepts.html#key-id
fn validate_key_id(key_id: &str) -> anyhow::Result<()> {
    let valid = if let Some(id) = key_id.strip_prefix("mrk-") {
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        key_id.len() == 36
            && key_id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
    };
    anyhow::ensure!(
        valid,
        "Invalid kms_key_id: expected a bare AWS KMS key ID (UUID or mrk- followed by \
         32 hex digits); ARNs and aliases are not accepted. Use credentials and a region \
         for the account that owns the participant's key"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use common::fingerprint::fingerprint_from_public_key;
    use p256::{
        ecdsa::{Signature as P256Signature, SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };

    use super::*;

    /// A P-256 key that verifies as the registered key would: parsed back from
    /// its X.509 SPKI encoding, the form Canton stores.
    fn key_pair(seed: u8) -> anyhow::Result<(SigningKey, VerifyingKey)> {
        let signing_key = SigningKey::from_slice(&[seed; 32])?;
        let spki = signing_key.verifying_key().to_public_key_der()?;
        Ok((
            signing_key,
            VerifyingKey::from_public_key_der(spki.as_bytes())?,
        ))
    }

    /// Guards the p256 upgrade: a DER signature over a raw hash, as KMS returns
    /// it, must verify, and anything else must be refused.
    #[test]
    fn a_der_signature_over_the_raw_hash_verifies_and_nothing_else_does() -> anyhow::Result<()> {
        let (signing_key, verifying_key) = key_pair(7)?;
        let hash = [42u8; 32];
        let signature: P256Signature = signing_key.sign(&hash);
        let der = signature.to_der();

        assert!(check_kms_signature(&verifying_key, &hash, der.as_bytes()).is_ok());
        assert!(matches!(
            check_kms_signature(&verifying_key, &[43u8; 32], der.as_bytes()),
            Err(LocalCheck::Mismatch(_))
        ));
        let (_, other_key) = key_pair(9)?;
        assert!(matches!(
            check_kms_signature(&other_key, &hash, der.as_bytes()),
            Err(LocalCheck::Mismatch(_))
        ));
        assert!(matches!(
            check_kms_signature(&verifying_key, &hash, b"not der"),
            Err(LocalCheck::NotDer(_))
        ));
        Ok(())
    }

    #[test]
    fn accepts_account_local_key_ids() -> anyhow::Result<()> {
        for id in [
            "1234abcd-12ab-34cd-56ef-1234567890ab",
            "1234ABCD-12AB-34CD-56EF-1234567890AB",
            "mrk-1234abcd12ab34cd56ef1234567890ab",
        ] {
            validate_key_id(id)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_arns_aliases_and_malformed_key_ids() {
        for id in [
            "",
            "arn:aws:kms:us-east-1:111122223333:key/1234abcd-12ab-34cd-56ef-1234567890ab",
            "arn:aws-us-gov:kms:us-gov-west-1:111122223333:key/mrk-1234abcd12ab34cd56ef1234567890ab",
            "arn:aws:kms:us-east-1:111122223333:alias/party",
            "alias/party",
            "1234abcd12ab34cd56ef1234567890ab",
            "1234abcd_12ab-34cd-56ef-1234567890ab",
            "1234abcd-12ab-34cd-56ef-1234567890ag",
            " 1234abcd-12ab-34cd-56ef-1234567890ab",
            "1234abcd-12ab-34cd-56ef-1234567890ab\n",
            "mrk-1234abcd12ab34cd56ef1234567890a",
            "mrk-1234abcd12ab34cd56ef1234567890abc",
            "mrk-1234abcd12ab34cd56ef1234567890ag",
            "mrk-1234abcd-12ab-34cd-56ef-1234567890ab",
            "mrk-あいうえおかきくけこab",
        ] {
            assert!(validate_key_id(id).is_err(), "accepted {id:?}");
        }
    }

    #[tokio::test]
    async fn rejects_invalid_metadata_before_signing() -> anyhow::Result<()> {
        // No credentials or endpoint: reaching the SDK would fail differently.
        let config = aws_sdk_kms::Config::builder()
            .behavior_version_latest()
            .region(aws_sdk_kms::config::Region::new("us-east-1"))
            .build();
        let signer = AwsKmsSigner {
            client: aws_sdk_kms::Client::from_conf(config),
        };
        let key = SigningKeyContext {
            fingerprint: fingerprint_from_public_key(&[0; 32]),
            public_key: Default::default(),
            kms_key_id: Some("arn:aws:kms:us-east-1:111122223333:key/foreign".into()),
        };
        let result = signer
            .sign(&[PreparedTransactionHash::new(vec![0; 32])], &key)
            .await;
        let error = result
            .err()
            .ok_or_else(|| anyhow::anyhow!("invalid metadata was accepted"))?;
        assert!(error.to_string().contains("Invalid kms_key_id"), "{error}");
        Ok(())
    }

    /// `check_access` against a fake AWS KMS at the HTTP boundary.
    mod check_access {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
            CryptoKeyFormat, SigningPublicKey,
        };
        use wiremock::{
            Mock, MockServer, Request, Respond, ResponseTemplate,
            matchers::{header, method},
        };

        use super::*;

        const KEY_ID: &str = "1234abcd-12ab-34cd-56ef-1234567890ab";

        /// Answers `Sign` as KMS does for a key whose private half it holds:
        /// an ECDSA-SHA256 signature over the raw message, in DER.
        struct SignsWith(SigningKey);

        impl Respond for SignsWith {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let message = sign_request(request)
                    .ok()
                    .and_then(|body| body["Message"].as_str().map(str::to_string))
                    .and_then(|message| STANDARD.decode(message).ok())
                    .unwrap_or_default();
                let signature: P256Signature = self.0.sign(&message);
                ResponseTemplate::new(200).set_body_raw(
                    serde_json::json!({
                        "KeyId": KEY_ID,
                        "Signature": STANDARD.encode(signature.to_der().as_bytes()),
                        "SigningAlgorithm": "ECDSA_SHA_256",
                    })
                    .to_string(),
                    "application/x-amz-json-1.1",
                )
            }
        }

        fn sign_request(request: &Request) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::from_slice(&request.body)?)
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

        fn signer_at(server: &MockServer) -> AwsKmsSigner {
            AwsKmsSigner::at_endpoint(&server.uri())
        }

        /// The registered key: `signing_key`'s public half, held in KMS.
        fn registered(
            signing_key: &SigningKey,
            kms_key_id: Option<&str>,
        ) -> anyhow::Result<SigningKeyContext> {
            let spki = signing_key.verifying_key().to_public_key_der()?;
            Ok(SigningKeyContext {
                fingerprint: fingerprint_from_public_key(spki.as_bytes()),
                public_key: SigningPublicKey {
                    format: CryptoKeyFormat::DerX509SubjectPublicKeyInfo as i32,
                    public_key: spki.as_bytes().to_vec(),
                    key_spec: SigningKeySpec::EcP256 as i32,
                    ..Default::default()
                },
                kms_key_id: kms_key_id.map(str::to_string),
            })
        }

        /// The check signs a fixed message through KMS. The message is longer
        /// than a 32-byte transaction hash, so the signature can never
        /// authorize a transaction.
        #[tokio::test]
        async fn signs_a_message_no_transaction_hash_can_match() -> anyhow::Result<()> {
            let (signing_key, _) = key_pair(7)?;
            let server = kms_answering(SignsWith(signing_key.clone())).await;

            signer_at(&server)
                .check_access(&registered(&signing_key, Some(KEY_ID))?)
                .await?;

            let requests = server.received_requests().await.unwrap_or_default();
            let [request] = requests.as_slice() else {
                anyhow::bail!("expected one Sign call, got {len}", len = requests.len());
            };
            let body = sign_request(request)?;
            assert_eq!(body["KeyId"], KEY_ID);
            assert_eq!(body["MessageType"], "RAW");
            assert_eq!(body["SigningAlgorithm"], "ECDSA_SHA_256");
            let message = STANDARD.decode(body["Message"].as_str().unwrap_or_default())?;
            assert!(
                message.len() > 32,
                "signed {len} bytes",
                len = message.len()
            );
            Ok(())
        }

        #[tokio::test]
        async fn refuses_a_kms_key_that_is_not_the_registered_key() -> anyhow::Result<()> {
            let (registered_key, _) = key_pair(7)?;
            let (kms_key, _) = key_pair(9)?;
            let server = kms_answering(SignsWith(kms_key)).await;

            let error = match signer_at(&server)
                .check_access(&registered(&registered_key, Some(KEY_ID))?)
                .await
            {
                Ok(()) => anyhow::bail!("a signature from another key was accepted"),
                Err(e) => e.to_string(),
            };

            assert!(
                error.contains(&format!(
                    "KMS key {KEY_ID} does not match the registered public key"
                )),
                "{error}"
            );
            Ok(())
        }

        /// The participant creates a new key under its own AWS role, so KMS
        /// refuses DecMan's `Sign` until an operator grants it.
        #[tokio::test]
        async fn fails_when_kms_denies_the_sign_call() -> anyhow::Result<()> {
            let (signing_key, _) = key_pair(7)?;
            let server = kms_answering(
                ResponseTemplate::new(400).set_body_raw(
                    serde_json::json!({
                        "__type": "AccessDeniedException",
                        "message": "User: arn:aws:sts::111122223333:assumed-role/decman is not \
                                    authorized to perform: kms:Sign",
                    })
                    .to_string(),
                    "application/x-amz-json-1.1",
                ),
            )
            .await;

            let error = match signer_at(&server)
                .check_access(&registered(&signing_key, Some(KEY_ID))?)
                .await
            {
                Ok(()) => anyhow::bail!("a denied Sign call passed the check"),
                Err(e) => e,
            };

            let detail = aws_sdk_kms::error::DisplayErrorContext(&error).to_string();
            assert!(matches!(error, SigningError::Kms(_)), "{detail}");
            assert!(detail.contains("AccessDeniedException"), "{detail}");
            assert_eq!(
                check_failure_reason(&error),
                "KMS refused the test signature with AccessDeniedException"
            );
            Ok(())
        }

        /// A call that never reaches KMS has no AWS error code to report.
        #[tokio::test]
        async fn reports_an_unreachable_kms_without_a_code() -> anyhow::Result<()> {
            let (signing_key, _) = key_pair(7)?;
            let closed = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;

            let error = match AwsKmsSigner::at_endpoint(&format!("http://{closed}"))
                .check_access(&registered(&signing_key, Some(KEY_ID))?)
                .await
            {
                Ok(()) => anyhow::bail!("a check against a closed port passed"),
                Err(e) => e,
            };

            assert_eq!(
                check_failure_reason(&error),
                "DecMan could not reach AWS KMS. Check its AWS credentials and region"
            );
            Ok(())
        }

        #[tokio::test]
        async fn needs_a_kms_key_id_before_it_calls_kms() -> anyhow::Result<()> {
            let (signing_key, _) = key_pair(7)?;
            let server = kms_answering(SignsWith(signing_key.clone())).await;

            let result = signer_at(&server)
                .check_access(&registered(&signing_key, None)?)
                .await;

            assert!(result.is_err());
            assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
            Ok(())
        }
    }

    #[test]
    fn p256_maps_to_ecdsa_sha256() {
        let (kms, canton) = algorithms_for(SigningKeySpec::EcP256).unwrap();
        assert_eq!(kms, KmsSigningAlgorithm::EcdsaSha256);
        assert_eq!(canton, SigningAlgorithmSpec::EcDsaSha256);
    }

    #[test]
    fn other_specs_are_unsupported() {
        assert!(algorithms_for(SigningKeySpec::EcCurve25519).is_none());
        assert!(algorithms_for(SigningKeySpec::EcP384).is_none());
        assert!(algorithms_for(SigningKeySpec::EcSecp256k1).is_none());
        assert!(algorithms_for(SigningKeySpec::Unspecified).is_none());
    }
}
