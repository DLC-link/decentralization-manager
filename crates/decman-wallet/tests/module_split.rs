//! Pins what moving `flow.rs` into `flow/` must not change.
//!
//! - Every public item still resolves at its old `decman_wallet::flow::`
//!   path. The compile is that check: an item that loses its re-export fails
//!   this file with an unresolved import.
//! - The onboarding flow logs under the module path the split documents. A
//!   `tracing` call without an explicit target logs under its module path,
//!   and log filters match on that target.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use base64::{Engine, engine::general_purpose::STANDARD};
use common::canton_id::CantonId;
use decman_wallet::flow::{WalletHost, execute_co_validated};
use decman_wallet::{ExternalKeyPair, TenantClient};
use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id};
use tracing::{Event, Metadata, Subscriber};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn host_for(server: &MockServer, tag: u8) -> WalletHost {
    let namespace = format!("1220{}", format!("{tag:02x}").repeat(32));
    let participant = CantonId::parse(&format!("participant::{namespace}"))
        .expect("test participant id must parse");
    let client = TenantClient::new(server.uri(), "test-tenant-key").expect("client must build");
    WalletHost::new(client, participant)
}

/// Every public item that `flow.rs` declared before the split.
#[test]
fn every_flow_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use decman_wallet::flow::{
        AddedHosts, HostReport, OnboardedParty, WalletHost, add_hosts, execute_co_validated,
        raise_threshold, statuses,
    };
}

#[tokio::test]
async fn onboarding_logs_each_host_outcome_under_the_onboard_module() {
    let key = ExternalKeyPair::from_seed([7u8; 32]);
    let party_id = key.party_id("alice");
    let (good, bad) = (MockServer::start().await, MockServer::start().await);
    for server in [&good, &bad] {
        Mock::given(method("POST"))
            .and(path("/v0/tenant/prepare"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "party_id": party_id,
                "transaction_hashes": [STANDARD.encode(b"canton-hash")],
                "topology_transactions": ["dHgtb25l"],
            })))
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v0/tenant/execute"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({
            "status": "completed",
            "party_id": party_id,
        })))
        .mount(&good)
        .await;
    Mock::given(method("POST"))
        .and(path("/v0/tenant/execute"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "no room"})))
        .mount(&bad)
        .await;
    let hosts = vec![host_for(&good, 0x11), host_for(&bad, 0x22)];
    let captured = Captured::default();

    let party = execute_co_validated(&hosts, &key, "alice", None)
        .with_subscriber(captured.clone())
        .await
        .expect("one failing host must not fail the run");

    assert!(party.hosts[0].is_hosted());
    assert!(!party.hosts[1].is_hosted());
    assert_eq!(
        captured.targets_of("onboarded external party on host"),
        ["decman_wallet::flow::onboard"]
    );
    assert_eq!(
        captured.targets_of("execute failed"),
        ["decman_wallet::flow::onboard"]
    );
}
