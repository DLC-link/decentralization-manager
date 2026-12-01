//! Pins what splitting `utils.rs`, `config.rs` and `noise/mod.rs` must not
//! change.
//!
//! - Every public item still resolves at its old path. The compile is that
//!   check: an item that loses its re-export fails this file with an
//!   unresolved import.
//! - The moved functions log under the module paths the split documents. A
//!   `tracing` call without an explicit target logs under its module path,
//!   and log filters match on that target.

use std::fmt;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex, PoisonError};

use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
    CryptoKeyFormat, SigningKeySpec, SigningPublicKey,
};
use common::fingerprint::fingerprint_from_public_key;
use dec_party_manager::config::NoiseRetryConfig;
use dec_party_manager::noise::{Message, MessageType};
use dec_party_manager::noise::{load_or_generate_keypair, send_noise_message_with_retry};
use dec_party_manager::utils::compute_fingerprint;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id};
use tracing::{Event, Metadata, Subscriber};

/// A subscriber that keeps the target and message of every event, so a test
/// can read where a function logged.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<(String, String)>>>);

impl Captured {
    /// The targets of the events whose message starts with `prefix`.
    fn targets_of(&self, prefix: &str) -> Vec<String> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events
            .iter()
            .filter(|(_, message)| message.starts_with(prefix))
            .map(|(target, _)| target.clone())
            .collect()
    }
}

struct MessageField<'a>(&'a mut String);

impl Visit for MessageField<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            *self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for Captured {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut message = String::new();
        event.record(&mut MessageField(&mut message));
        let target = event.metadata().target().to_owned();
        let mut events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.push((target, message));
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

/// Every public item that `utils.rs` declared before the split.
#[test]
fn every_utils_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use dec_party_manager::utils::{
        MAX_GRPC_MESSAGE_SIZE, MULTIHASH_SHA256_PREFIX, bounded_ordered, compute_fingerprint,
        decode_files, decode_length_prefixed, decode_versioned, encode_files,
        encode_length_prefixed, encode_length_prefixed_message, encoded_files_len,
        extract_synchronizer_fingerprint, fetch_synchronizer_id,
        forget_synchronizer_id_on_unknown_store, get_participant_id, get_synchronizer_id,
        read_first_message_from_bytes, resolve_participant_id, version_at_least,
    };
}

#[test]
fn a_bad_ed25519_key_logs_under_the_fingerprint_module() {
    let captured = Captured::default();
    let key = SigningPublicKey {
        format: CryptoKeyFormat::DerX509SubjectPublicKeyInfo as i32,
        key_spec: SigningKeySpec::EcCurve25519 as i32,
        public_key: b"not a DER key".to_vec(),
        ..Default::default()
    };

    let fingerprint =
        tracing::subscriber::with_default(captured.clone(), || compute_fingerprint(&key));

    assert_eq!(fingerprint, fingerprint_from_public_key(b"not a DER key"));
    assert_eq!(
        captured.targets_of("Failed to parse Ed25519 X.509 SPKI"),
        ["dec_party_manager::canton::fingerprint"]
    );
}

/// Every public item that `config.rs` declared before the split.
#[test]
fn every_config_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use dec_party_manager::config::{
        Auth0Config, Auth0M2MConfig, CantonConfig, CantonTlsConfig, InsecureAuthConfig,
        KeycloakConfig, KeycloakDefaults, Network, NetworkConfig, NodeConfig, NodeInfo,
        NoiseRetryConfig, PackageConfig, PartyCredentials, Peer, Timeouts, default_package_config,
    };
}

/// Every public item that `noise/mod.rs` declared before the split.
#[test]
fn every_noise_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use dec_party_manager::noise::{
        ACS_BLOCK_SIZE, CHUNK_SIZE, MAX_ACS_BLOCK_SIZE, MAX_CHUNK_COUNT, MAX_CHUNKED_TOTAL_SIZE,
        MAX_PAYLOAD_SIZE, Message, MessageType, NOISE_ACS_BLOCK_TIMEOUT, NOISE_CHUNK_TIMEOUT,
        NOISE_HANDLER_TIMEOUT, NOISE_REQUEST_TIMEOUT, NoiseError, NoiseKeypair, NoiseSecretKey,
        WIRE_VERSION, acs_block_size, client, load_or_generate_keypair, parse_flexible_uri,
        parse_public_key, send_noise_message, send_noise_message_with_chunked_response,
        send_noise_message_with_retry, server,
    };
}

#[tokio::test]
async fn keypair_generation_and_reload_log_under_the_keypair_module() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("noise.key");
    let captured = Captured::default();

    let generated = load_or_generate_keypair(&path)
        .with_subscriber(captured.clone())
        .await
        .expect("a missing key file generates a keypair");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
        .expect("loosen the key file");
    let loaded = load_or_generate_keypair(&path)
        .with_subscriber(captured.clone())
        .await
        .expect("the saved key file loads");

    assert_eq!(loaded.public_key_hex(), generated.public_key_hex());
    let mode = std::fs::metadata(&path)
        .expect("key file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let keypair = ["dec_party_manager::noise::keypair"];
    assert_eq!(captured.targets_of("No Noise keypair found"), keypair);
    assert_eq!(
        captured.targets_of("Loading existing Noise keypair"),
        keypair
    );
    assert_eq!(
        captured.targets_of("Tightening permissions on key file"),
        keypair
    );
}

#[test]
fn an_oversized_instance_logs_under_the_message_module() {
    let captured = Captured::default();
    let message = Message::new(MessageType::Ping, b"payload".to_vec());
    let instance = "i".repeat(usize::from(u16::MAX) + 1);

    let frame = tracing::subscriber::with_default(captured.clone(), || {
        message.encode_with_instance(&instance)
    });

    let decoded = Message::from_bytes(&frame).expect("the frame stays decodable");
    assert_eq!(decoded.instance, "");
    assert_eq!(decoded.payload, b"payload");
    assert_eq!(
        captured.targets_of("Message.instance is"),
        ["dec_party_manager::noise::message"]
    );
}

#[tokio::test]
async fn an_unreachable_peer_logs_under_the_transport_module() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let config = NoiseRetryConfig {
        per_attempt_timeout_secs: 1,
        max_attempts: 1,
        backoff_ms: 0,
    };
    let message = Message::new_empty(MessageType::Ping);
    let captured = Captured::default();

    let result =
        send_noise_message_with_retry("127.0.0.1", port, &[7; 32], b"me", &message, &config)
            .with_subscriber(captured.clone())
            .await;

    assert!(result.is_err(), "nothing listens on port {port}");
    assert_eq!(
        captured.targets_of("noise: peer unreachable after retry exhaustion"),
        ["dec_party_manager::noise::transport"]
    );
}
