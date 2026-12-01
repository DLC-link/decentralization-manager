//! Pins what splitting `utils.rs`, `config.rs` and `noise/mod.rs` must not
//! change.
//!
//! - Every public item still resolves at its old path. The compile is that
//!   check: an item that loses its re-export fails this file with an
//!   unresolved import.
//! - A few moved functions keep behaviour that no compile can check: the
//!   fingerprint fallback, the key file round trip, the frame encoder's
//!   length guard and the failed send.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
    CryptoKeyFormat, SigningKeySpec, SigningPublicKey,
};
use common::fingerprint::fingerprint_from_public_key;
use dec_party_manager::config::NoiseRetryConfig;
use dec_party_manager::noise::{Message, MessageType};
use dec_party_manager::noise::{load_or_generate_keypair, send_noise_message_with_retry};
use dec_party_manager::utils::compute_fingerprint;
use tokio::net::TcpSocket;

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

/// Canton hashes the raw key inside an Ed25519 SPKI. When the SPKI does not
/// parse, the fingerprint falls back to hashing the bytes as given.
#[test]
fn a_bad_ed25519_key_falls_back_to_hashing_the_raw_bytes() {
    let key = SigningPublicKey {
        format: CryptoKeyFormat::DerX509SubjectPublicKeyInfo as i32,
        key_spec: SigningKeySpec::EcCurve25519 as i32,
        public_key: b"not a DER key".to_vec(),
        ..Default::default()
    };

    let fingerprint = compute_fingerprint(&key);

    assert_eq!(fingerprint, fingerprint_from_public_key(b"not a DER key"));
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

/// A generated key saves to disk and reloads as the same key.
#[tokio::test]
async fn a_saved_keypair_reloads_as_the_same_key() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("noise.key");

    let generated = load_or_generate_keypair(&path)
        .await
        .expect("a missing key file generates a keypair");
    let loaded = load_or_generate_keypair(&path)
        .await
        .expect("the saved key file loads");

    assert_eq!(loaded.public_key_hex(), generated.public_key_hex());
}

/// Loading a key file left with a looser mode tightens it to 0600. File modes
/// are Unix-only, like the code that sets them.
#[cfg(unix)]
#[tokio::test]
async fn loading_a_loose_key_file_tightens_it_to_0600() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("noise.key");
    let generated = load_or_generate_keypair(&path)
        .await
        .expect("a missing key file generates a keypair");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
        .expect("loosen the key file");

    let loaded = load_or_generate_keypair(&path)
        .await
        .expect("the loose key file still loads");

    assert_eq!(loaded.public_key_hex(), generated.public_key_hex());
    let mode = std::fs::metadata(&path)
        .expect("key file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A routing name too long for the frame's 16-bit length is dropped, so the
/// frame still decodes instead of carrying a truncated length.
#[test]
fn an_oversized_routing_name_still_encodes_a_decodable_frame() {
    let message = Message::new(MessageType::Ping, b"payload".to_vec());
    let instance = "i".repeat(usize::from(u16::MAX) + 1);

    let frame = message.encode_with_instance(&instance);

    let decoded = Message::from_bytes(&frame).expect("the frame stays decodable");
    assert_eq!(decoded.instance, "");
    assert_eq!(decoded.payload, b"payload");
}

/// A send to a port with no listener returns an error. The test holds the
/// port with a socket that is bound but never listens, so no other process
/// can take the port before the send. Depending on the system, the connect is
/// refused or runs into the one-second attempt timeout. Either way the send
/// fails.
#[tokio::test]
async fn a_send_to_a_port_with_no_listener_fails() {
    let socket = TcpSocket::new_v4().expect("create a socket");
    socket
        .bind("127.0.0.1:0".parse().expect("valid address"))
        .expect("bind a free port");
    let port = socket.local_addr().expect("local addr").port();
    let config = NoiseRetryConfig {
        per_attempt_timeout_secs: 1,
        max_attempts: 1,
        backoff_ms: 0,
    };
    let message = Message::new_empty(MessageType::Ping);

    let result =
        send_noise_message_with_retry("127.0.0.1", port, &[7; 32], b"me", &message, &config).await;

    assert!(result.is_err(), "nothing listens on port {port}");
    drop(socket);
}
