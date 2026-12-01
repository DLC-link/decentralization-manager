//! Pins what splitting `utils.rs` and `config.rs` must not change.
//!
//! - Every public item still resolves at its old path. The compile is that
//!   check: an item that loses its re-export fails this file with an
//!   unresolved import.
//! - The moved fingerprint code logs under the module path the split
//!   documents. A `tracing` call without an explicit target logs under its
//!   module path, and log filters match on that target.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
    CryptoKeyFormat, SigningKeySpec, SigningPublicKey,
};
use common::fingerprint::fingerprint_from_public_key;
use dec_party_manager::utils::compute_fingerprint;
use tracing::field::{Field, Visit};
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
        MAX_GRPC_MESSAGE_SIZE, MULTIHASH_SHA256_PREFIX, Round, bounded_ordered,
        compute_fingerprint, decode_files, decode_length_prefixed, decode_versioned, encode_files,
        encode_length_prefixed, encode_length_prefixed_message, encoded_files_len,
        extract_synchronizer_fingerprint, fetch_synchronizer_id, file_slices,
        forget_synchronizer_id_on_unknown_store, get_participant_id, get_synchronizer_id, mib,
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
