//! Pins the checks every wallet flow runs between preparing and signing:
//! the hosts must agree, there must be one hash per transaction, and each
//! hash must decode. When a check fails, no host may receive a bundle. When
//! the hosts disagree or the hash count is wrong, the key is never asked to
//! sign. The flows decode and sign one hash at a time, so a later hash that
//! does not decode stops the flow after the earlier hashes are signed. Those
//! signatures never leave the wallet. The three flows are onboarding, adding
//! hosts and raising the threshold.
//!
//! The key is the one boundary these tests replace: `CountingSigner` wraps a
//! real key and counts how often the flow asks it to sign, the way a KMS
//! would see it.

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use common::api::{HostPermission, TenantThresholdExecuteRequest};
use common::canton_id::CantonId;
use decman_wallet::{
    Error, ExternalKeyPair, Signer, TenantClient, WalletHost, add_hosts, execute_co_validated,
    raise_threshold,
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A real key that counts its signatures.
struct CountingSigner {
    key: ExternalKeyPair,
    calls: AtomicUsize,
}

impl CountingSigner {
    fn new() -> Self {
        Self {
            key: ExternalKeyPair::from_seed([21u8; 32]),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Signer for CountingSigner {
    fn public_key_bytes(&self) -> [u8; 32] {
        self.key.public_key_bytes()
    }

    async fn sign(&self, message: &[u8]) -> decman_wallet::Result<[u8; 64]> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.key.sign(message))
    }
}

/// The party the add-hosts and threshold flows act on.
const PARTY: &str = "alice::1220aa";

/// The two hashes and two transactions every agreeing host prepares.
const TX_HASHES: [&[u8]; 2] = [b"canton-hash-for-tx-one", b"canton-hash-for-tx-two"];
const TXS: [&str; 2] = ["dHgtb25l", "dHgtdHdv"];

fn hashes() -> Vec<String> {
    TX_HASHES.iter().map(|h| STANDARD.encode(h)).collect()
}

fn txs() -> Vec<String> {
    TXS.iter().map(|t| t.to_string()).collect()
}

fn participant_id(tag: u8) -> CantonId {
    let namespace = format!("1220{}", format!("{tag:02x}").repeat(32));
    CantonId::parse(&format!("participant::{namespace}")).expect("test participant id parses")
}

fn host_for(server: &MockServer, tag: u8) -> WalletHost {
    let client = TenantClient::new(server.uri(), "test-tenant-key").expect("client builds");
    WalletHost::new(client, participant_id(tag))
}

/// The base URL a flow reports for `server`.
fn url(server: &MockServer) -> String {
    server.uri().trim_end_matches('/').to_string()
}

#[derive(Clone, Copy, Debug)]
enum Flow {
    Onboard,
    AddHosts,
    Threshold,
}

const FLOWS: [Flow; 3] = [Flow::Onboard, Flow::AddHosts, Flow::Threshold];

impl Flow {
    fn prepare_path(self) -> &'static str {
        match self {
            Flow::Onboard => "/v0/tenant/prepare",
            Flow::AddHosts => "/v0/tenant/add-hosts/prepare",
            Flow::Threshold => "/v0/tenant/threshold/prepare",
        }
    }

    fn execute_path(self) -> &'static str {
        match self {
            Flow::Onboard => "/v0/tenant/execute",
            Flow::AddHosts => "/v0/tenant/add-hosts/execute",
            Flow::Threshold => "/v0/tenant/threshold/execute",
        }
    }

    /// The party id the preparer must return for this flow to go on.
    fn party_id(self, signer: &CountingSigner) -> String {
        match self {
            Flow::Onboard => Signer::party_id(signer, "alice"),
            Flow::AddHosts | Flow::Threshold => PARTY.to_string(),
        }
    }

    /// Run the flow on `servers`. Adding hosts treats the last server as the
    /// joiner and the others as current hosts.
    async fn run(self, servers: &[&MockServer], signer: &CountingSigner) -> Result<(), Error> {
        let hosts: Vec<WalletHost> = servers
            .iter()
            .zip(1u8..)
            .map(|(server, tag)| host_for(server, tag))
            .collect();
        match self {
            Flow::Onboard => execute_co_validated(&hosts, signer, "alice", None)
                .await
                .map(|_| ()),
            Flow::AddHosts => {
                let (joining, current) = hosts.split_last().expect("at least one host");
                add_hosts(
                    current,
                    std::slice::from_ref(joining),
                    signer,
                    PARTY,
                    HostPermission::Confirmation,
                    4,
                )
                .await
                .map(|_| ())
            }
            Flow::Threshold => raise_threshold(&hosts, signer, PARTY, 2, 5)
                .await
                .map(|_| ()),
        }
    }
}

/// What one host prepares.
struct Prepared {
    party_id: String,
    serial: u32,
    hashes: Vec<String>,
    txs: Vec<String>,
}

impl Prepared {
    fn agreed(flow: Flow, signer: &CountingSigner) -> Self {
        Self {
            party_id: flow.party_id(signer),
            serial: 5,
            hashes: hashes(),
            txs: txs(),
        }
    }
}

async fn stub_prepare(flow: Flow, server: &MockServer, prepared: &Prepared) {
    let mut body = json!({
        "party_id": prepared.party_id,
        "transaction_hashes": prepared.hashes,
        "topology_transactions": prepared.txs,
    });
    if !matches!(flow, Flow::Onboard) {
        body["serial"] = json!(prepared.serial);
    }
    Mock::given(method("POST"))
        .and(path(flow.prepare_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// Bodies of the calls `server` received on `path`.
async fn bodies(server: &MockServer, path: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == path)
        .map(|r| serde_json::from_slice(&r.body).expect("request body is JSON"))
        .collect()
}

/// Assert that `flow` signed nothing and sent no bundle to any host.
async fn assert_nothing_signed_or_sent(
    flow: Flow,
    servers: &[&MockServer],
    signer: &CountingSigner,
) {
    assert_eq!(signer.calls(), 0, "{flow:?}: the key was asked to sign");
    for server in servers {
        assert!(
            bodies(server, flow.execute_path()).await.is_empty(),
            "{flow:?}: a bundle reached {}",
            server.uri()
        );
    }
}

/// Hosts that agree on one hash for two transactions are refused before the
/// key signs, in every flow. The error names the preparer and both counts.
#[tokio::test]
async fn every_flow_refuses_fewer_hashes_than_transactions() {
    for flow in FLOWS {
        let signer = CountingSigner::new();
        let (p1, p2) = (MockServer::start().await, MockServer::start().await);
        let prepared = Prepared {
            hashes: vec![STANDARD.encode(TX_HASHES[0])],
            ..Prepared::agreed(flow, &signer)
        };
        for server in [&p1, &p2] {
            stub_prepare(flow, server, &prepared).await;
        }

        let error = flow.run(&[&p1, &p2], &signer).await.expect_err("refused");
        match &error {
            Error::MalformedPreparation { host, detail } => {
                assert_eq!(host, &url(&p1), "{flow:?}");
                assert_eq!(detail, "1 hash(es) for 2 transaction(s)", "{flow:?}");
            }
            other => panic!("{flow:?}: expected MalformedPreparation, got {other:?}"),
        }
        assert_nothing_signed_or_sent(flow, &[&p1, &p2], &signer).await;
    }
}

/// A first hash that is not base64 stops every flow before the key signs
/// anything, and the error names the preparer.
#[tokio::test]
async fn every_flow_refuses_a_hash_that_is_not_base64() {
    for flow in FLOWS {
        let signer = CountingSigner::new();
        let (p1, p2) = (MockServer::start().await, MockServer::start().await);
        let prepared = Prepared {
            hashes: vec!["%%not-base64%%".to_string(), STANDARD.encode(TX_HASHES[1])],
            ..Prepared::agreed(flow, &signer)
        };
        for server in [&p1, &p2] {
            stub_prepare(flow, server, &prepared).await;
        }

        let error = flow.run(&[&p1, &p2], &signer).await.expect_err("refused");
        match &error {
            Error::Base64 { host, field, .. } => {
                assert_eq!(host, &url(&p1), "{flow:?}");
                assert_eq!(*field, "transaction_hash", "{flow:?}");
            }
            other => panic!("{flow:?}: expected Base64, got {other:?}"),
        }
        assert_nothing_signed_or_sent(flow, &[&p1, &p2], &signer).await;
    }
}

/// A later hash that is not base64 stops every flow before any bundle is
/// sent, and the error names the preparer. The key has signed only the valid
/// first hash by then.
#[tokio::test]
async fn every_flow_refuses_a_later_hash_that_is_not_base64() {
    for flow in FLOWS {
        let signer = CountingSigner::new();
        let (p1, p2) = (MockServer::start().await, MockServer::start().await);
        let prepared = Prepared {
            hashes: vec![STANDARD.encode(TX_HASHES[0]), "%%not-base64%%".to_string()],
            ..Prepared::agreed(flow, &signer)
        };
        for server in [&p1, &p2] {
            stub_prepare(flow, server, &prepared).await;
        }

        let error = flow.run(&[&p1, &p2], &signer).await.expect_err("refused");
        match &error {
            Error::Base64 { host, field, .. } => {
                assert_eq!(host, &url(&p1), "{flow:?}");
                assert_eq!(*field, "transaction_hash", "{flow:?}");
            }
            other => panic!("{flow:?}: expected Base64, got {other:?}"),
        }
        assert_eq!(signer.calls(), 1, "{flow:?}: signed beyond the first hash");
        for server in [&p1, &p2] {
            assert!(
                bodies(server, flow.execute_path()).await.is_empty(),
                "{flow:?}: a bundle reached {}",
                server.uri()
            );
        }
    }
}

/// When two later hosts both differ from the first, every flow names the
/// earlier of them against the first host, and signs nothing.
#[tokio::test]
async fn every_flow_names_the_first_host_that_disagrees() {
    for flow in FLOWS {
        let signer = CountingSigner::new();
        let (p1, p2, p3) = (
            MockServer::start().await,
            MockServer::start().await,
            MockServer::start().await,
        );
        stub_prepare(flow, &p1, &Prepared::agreed(flow, &signer)).await;
        for (server, other_tx) in [(&p2, "b3RoZXItb25l"), (&p3, "dGhpcmQtb25l")] {
            let prepared = Prepared {
                txs: vec![other_tx.to_string(), TXS[1].to_string()],
                ..Prepared::agreed(flow, &signer)
            };
            stub_prepare(flow, server, &prepared).await;
        }

        let error = flow
            .run(&[&p1, &p2, &p3], &signer)
            .await
            .expect_err("refused");
        let expected_detail = match flow {
            Flow::Onboard | Flow::AddHosts => "different topology transactions",
            Flow::Threshold => "different threshold-change bytes",
        };
        match &error {
            Error::HostDisagreement {
                host,
                reference,
                detail,
            } => {
                assert_eq!(host, &url(&p2), "{flow:?}");
                assert_eq!(reference, &url(&p1), "{flow:?}");
                assert_eq!(detail, expected_detail, "{flow:?}");
            }
            other => panic!("{flow:?}: expected HostDisagreement, got {other:?}"),
        }
        assert_nothing_signed_or_sent(flow, &[&p1, &p2, &p3], &signer).await;
    }
}

/// Onboarding compares the party id first. A later host that derives another
/// party id is named with both ids, even when its transactions differ too.
#[tokio::test]
async fn onboarding_refuses_a_later_host_that_derives_another_party_id() {
    let other_party = "alice::1220deadbeef";
    for other_txs in [txs(), vec!["b3RoZXI=".to_string(), TXS[1].to_string()]] {
        let signer = CountingSigner::new();
        let (p1, p2) = (MockServer::start().await, MockServer::start().await);
        let agreed = Prepared::agreed(Flow::Onboard, &signer);
        stub_prepare(Flow::Onboard, &p1, &agreed).await;
        let dissent = Prepared {
            party_id: other_party.to_string(),
            txs: other_txs,
            ..Prepared::agreed(Flow::Onboard, &signer)
        };
        stub_prepare(Flow::Onboard, &p2, &dissent).await;

        let error = Flow::Onboard
            .run(&[&p1, &p2], &signer)
            .await
            .expect_err("refused");
        match &error {
            Error::HostDisagreement {
                host,
                reference,
                detail,
            } => {
                assert_eq!(host, &url(&p2));
                assert_eq!(reference, &url(&p1));
                assert_eq!(
                    detail,
                    &format!("party id {other_party} vs {}", agreed.party_id)
                );
            }
            other => panic!("expected HostDisagreement, got {other:?}"),
        }
        assert_nothing_signed_or_sent(Flow::Onboard, &[&p1, &p2], &signer).await;
    }
}

/// Adding hosts compares transactions, then hashes, then the serial, and
/// says which one differed. The dissenting host here is the joiner.
#[tokio::test]
async fn add_hosts_names_what_the_dissenting_host_changed() {
    let flow = Flow::AddHosts;
    let probe = CountingSigner::new();
    let agreed = || Prepared::agreed(flow, &probe);
    let other_txs = || vec!["b3RoZXI=".to_string(), TXS[1].to_string()];
    let other_hashes = || {
        vec![
            STANDARD.encode(b"another-hash"),
            STANDARD.encode(TX_HASHES[1]),
        ]
    };
    let cases = [
        (
            Prepared {
                txs: other_txs(),
                ..agreed()
            },
            "different topology transactions",
        ),
        (
            Prepared {
                hashes: other_hashes(),
                ..agreed()
            },
            "same transactions but different hashes to sign",
        ),
        (
            Prepared {
                serial: 9,
                ..agreed()
            },
            "serial 9 vs 5",
        ),
        (
            Prepared {
                txs: other_txs(),
                serial: 9,
                ..agreed()
            },
            "different topology transactions",
        ),
        (
            Prepared {
                hashes: other_hashes(),
                serial: 9,
                ..agreed()
            },
            "same transactions but different hashes to sign",
        ),
    ];
    for (dissent, expected) in cases {
        let signer = CountingSigner::new();
        let (p1, p2, p3) = (
            MockServer::start().await,
            MockServer::start().await,
            MockServer::start().await,
        );
        for server in [&p1, &p2] {
            stub_prepare(flow, server, &Prepared::agreed(flow, &signer)).await;
        }
        stub_prepare(flow, &p3, &dissent).await;

        let error = flow
            .run(&[&p1, &p2, &p3], &signer)
            .await
            .expect_err("refused");
        match &error {
            Error::HostDisagreement {
                host,
                reference,
                detail,
            } => {
                assert_eq!(host, &url(&p3), "{expected}");
                assert_eq!(reference, &url(&p1), "{expected}");
                assert_eq!(detail, expected);
            }
            other => panic!("{expected}: expected HostDisagreement, got {other:?}"),
        }
        assert_nothing_signed_or_sent(flow, &[&p1, &p2, &p3], &signer).await;
    }
}

/// A threshold change compares the transactions, the hashes and the serial.
/// A difference in any one of them alone stops it.
#[tokio::test]
async fn threshold_refuses_a_difference_in_transactions_hashes_or_serial() {
    let flow = Flow::Threshold;
    let probe = CountingSigner::new();
    let dissents = [
        Prepared {
            txs: vec!["b3RoZXI=".to_string(), TXS[1].to_string()],
            ..Prepared::agreed(flow, &probe)
        },
        Prepared {
            hashes: vec![
                STANDARD.encode(TX_HASHES[0]),
                STANDARD.encode(b"another-hash"),
            ],
            ..Prepared::agreed(flow, &probe)
        },
        Prepared {
            serial: 6,
            ..Prepared::agreed(flow, &probe)
        },
    ];
    for dissent in dissents {
        let signer = CountingSigner::new();
        let (p1, p2) = (MockServer::start().await, MockServer::start().await);
        stub_prepare(flow, &p1, &Prepared::agreed(flow, &signer)).await;
        stub_prepare(flow, &p2, &dissent).await;

        let error = flow.run(&[&p1, &p2], &signer).await.expect_err("refused");
        match &error {
            Error::HostDisagreement {
                host,
                reference,
                detail,
            } => {
                assert_eq!(host, &url(&p2));
                assert_eq!(reference, &url(&p1));
                assert_eq!(detail, "different threshold-change bytes");
            }
            other => panic!("expected HostDisagreement, got {other:?}"),
        }
        assert_nothing_signed_or_sent(flow, &[&p1, &p2], &signer).await;
    }
}

/// A threshold change signs each hash once and sends the same bundle to
/// every host. A host that refuses is reported without stopping the next.
#[tokio::test]
async fn threshold_sends_one_signed_bundle_and_reports_each_host() {
    let signer = CountingSigner::new();
    let (p1, p2, p3) = (
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    );
    for server in [&p1, &p2, &p3] {
        stub_prepare(
            Flow::Threshold,
            server,
            &Prepared::agreed(Flow::Threshold, &signer),
        )
        .await;
    }
    for server in [&p1, &p3] {
        Mock::given(method("POST"))
            .and(path("/v0/tenant/threshold/execute"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "status": "completed", "party_id": PARTY, "serial": 6,
            })))
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v0/tenant/threshold/execute"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({"error": "threshold refused here"})),
        )
        .mount(&p2)
        .await;

    let hosts = [host_for(&p1, 1), host_for(&p2, 2), host_for(&p3, 3)];
    let reports = raise_threshold(&hosts, &signer, PARTY, 2, 5)
        .await
        .expect("one refusing host does not fail the run");

    assert_eq!(signer.calls(), 2, "each hash is signed once, not per host");
    let urls: Vec<_> = reports.iter().map(|r| r.base_url.clone()).collect();
    assert_eq!(urls, vec![url(&p1), url(&p2), url(&p3)]);
    assert!(reports[0].is_hosted());
    assert_eq!(reports[1].status, None);
    assert!(
        reports[1]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("threshold refused here")),
        "{:?}",
        reports[1].error
    );
    assert!(
        reports[2].is_hosted(),
        "the host after the refusal is asked"
    );

    for server in [&p1, &p2, &p3] {
        let prepares = bodies(server, "/v0/tenant/threshold/prepare").await;
        assert_eq!(
            prepares,
            vec![json!({"party_id": PARTY, "new_threshold": 2, "base_serial": 5})]
        );
    }
    let mut sent = Vec::new();
    for server in [&p1, &p2, &p3] {
        let mut received = bodies(server, "/v0/tenant/threshold/execute").await;
        assert_eq!(received.len(), 1, "one bundle per host");
        sent.push(received.remove(0));
    }
    assert_eq!(sent[0], sent[1]);
    assert_eq!(sent[0], sent[2]);

    let bundle: TenantThresholdExecuteRequest =
        serde_json::from_value(sent[0].clone()).expect("bundle matches the wire DTO");
    assert_eq!(bundle.party_id, PARTY);
    assert_eq!(bundle.base_serial, 5);
    assert_eq!(bundle.topology_transactions, txs());
    assert_eq!(bundle.signed_by, Signer::fingerprint(&signer));
    let verifying = VerifyingKey::from_bytes(&signer.public_key_bytes()).expect("valid key");
    assert_eq!(bundle.signatures.len(), 2);
    for (i, encoded) in bundle.signatures.iter().enumerate() {
        let bytes: [u8; 64] = STANDARD
            .decode(encoded)
            .expect("signature is base64")
            .try_into()
            .expect("signature is 64 bytes");
        let signature = Signature::from_bytes(&bytes);
        assert!(
            verifying.verify(TX_HASHES[i], &signature).is_ok(),
            "signature {i}"
        );
        assert!(
            verifying.verify(TX_HASHES[1 - i], &signature).is_err(),
            "signature {i} covers only its own hash"
        );
    }
}
