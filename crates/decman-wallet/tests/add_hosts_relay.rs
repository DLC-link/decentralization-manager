//! Pins what the wallet's add-hosts run sends, and to which host, after the
//! hosts agree: the staging on each joiner, the publication on the source,
//! and the ACS relay from a current host to each joiner. These are the
//! requests a joiner sees, so a split of `add_hosts` into steps must keep
//! them, their order and the source each joiner is served from.
//!
//! Every host is a wiremock stub. A shared [`Journal`] records the writes that
//! every host answers, so the tests also pin the order across hosts.

use base64::{Engine, engine::general_purpose::STANDARD};
use common::api::HostPermission;
use common::canton_id::CantonId;
use decman_wallet::{AddedHosts, ExternalKeyPair, TenantClient, WalletHost, add_hosts};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{body_partial_json, method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const PARTY: &str = "alice::1220aa";
const BASE_SERIAL: u32 = 4;
const TX_HASHES: [&[u8]; 2] = [b"canton-hash-for-tx-one", b"canton-hash-for-tx-two"];
const TXS: [&str; 2] = ["dHgtb25l", "dHgtdHdv"];

fn participant_id(tag: u8) -> CantonId {
    let namespace = format!("1220{}", format!("{tag:02x}").repeat(32));
    CantonId::parse(&format!("participant::{namespace}")).expect("test participant id parses")
}

fn host_for(server: &MockServer, tag: u8) -> WalletHost {
    let client = TenantClient::new(server.uri(), "test-tenant-key").expect("client builds");
    WalletHost::new(client, participant_id(tag))
}

fn url(server: &MockServer) -> String {
    server.uri().trim_end_matches('/').to_string()
}

/// The writes that the stubs answer, across all hosts, in the order the hosts
/// receive them. The flow awaits each answer before it sends the next request,
/// so this is also the order in which the flow sends them.
#[derive(Clone, Default)]
struct Journal(Arc<Mutex<Vec<(String, &'static str)>>>);

impl Journal {
    /// A responder that records `step` on `server`, then answers with `answer`.
    fn answer(&self, server: &MockServer, step: &'static str, answer: ResponseTemplate) -> Logged {
        Logged {
            journal: self.clone(),
            host: server.uri(),
            step,
            answer,
        }
    }

    /// Each recorded write as "<host name> <step>". `names` names every host.
    fn steps(&self, names: &[(&MockServer, &str)]) -> Vec<String> {
        self.0
            .lock()
            .expect("journal lock")
            .iter()
            .map(|(host, step)| {
                let (_, name) = names
                    .iter()
                    .find(|(server, _)| server.uri() == *host)
                    .expect("every host has a name");
                format!("{name} {step}")
            })
            .collect()
    }
}

struct Logged {
    journal: Journal,
    host: String,
    step: &'static str,
    answer: ResponseTemplate,
}

impl Respond for Logged {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.journal
            .0
            .lock()
            .expect("journal lock")
            .push((self.host.clone(), self.step));
        self.answer.clone()
    }
}

/// Every host prepares the same add-hosts topology.
async fn stub_prepare(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v0/tenant/add-hosts/prepare"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "party_id": PARTY,
            "serial": BASE_SERIAL + 1,
            "transaction_hashes": TX_HASHES.map(|h| STANDARD.encode(h)),
            "topology_transactions": TXS,
        })))
        .mount(server)
        .await;
}

/// The source takes the party-signed proposal and publishes the staged
/// signatures.
async fn stub_source_writes(source: &MockServer, journal: &Journal) {
    Mock::given(method("POST"))
        .and(path("/v0/tenant/add-hosts/execute"))
        .respond_with(journal.answer(
            source,
            "execute",
            ResponseTemplate::new(202).set_body_json(json!({
                "status": "completed", "party_id": PARTY, "serial": BASE_SERIAL,
            })),
        ))
        .mount(source)
        .await;
    Mock::given(method("POST"))
        .and(path("/v0/tenant/add-hosts/publish"))
        .respond_with(journal.answer(
            source,
            "publish",
            ResponseTemplate::new(202).set_body_json(json!({
                "status": "completed", "party_id": PARTY, "serial": BASE_SERIAL + 1,
            })),
        ))
        .mount(source)
        .await;
}

/// A joiner that stages and returns `signed` as its signatures.
async fn stub_stage(joiner: &MockServer, journal: &Journal, signed: [&str; 2]) {
    stub_stage_answer(
        joiner,
        journal,
        json!({
            "party_id": PARTY,
            "base_serial": BASE_SERIAL,
            "signed_topology_transactions": signed,
        }),
    )
    .await;
}

async fn stub_stage_answer(joiner: &MockServer, journal: &Journal, answer: Value) {
    Mock::given(method("POST"))
        .and(path("/v0/tenant/add-hosts/stage"))
        .respond_with(journal.answer(
            joiner,
            "stage",
            ResponseTemplate::new(200).set_body_json(answer),
        ))
        .mount(joiner)
        .await;
}

/// The ACS export path for `target`, or for any target.
fn export_path(target: Option<&CantonId>) -> String {
    match target {
        Some(target) => format!("^/v0/tenant/{PARTY}/acs/{target}$"),
        None => format!("^/v0/tenant/{PARTY}/acs/.+$"),
    }
}

/// A current host that serves the ACS in two blocks.
async fn stub_export(source: &MockServer, journal: &Journal, target: Option<&CantonId>) {
    for (seq, chunk, end) in [
        ("1", STANDARD.encode(b"block-one"), false),
        ("2", String::new(), true),
    ] {
        Mock::given(method("GET"))
            .and(path_regex(export_path(target)))
            .and(query_param("seq", seq))
            .respond_with(journal.answer(
                source,
                "export",
                ResponseTemplate::new(200).set_body_json(json!({
                    "party_id": PARTY,
                    "seq": seq.parse::<u64>().expect("seq is a number"),
                    "chunk": chunk,
                    "end": end,
                    "total_len": 9,
                    "sha256": "deadbeef",
                    "package_ids": ["pkg-one"],
                    "package_preflight": true,
                })),
            ))
            .mount(source)
            .await;
    }
}

/// A current host whose export fails.
async fn stub_export_failure(source: &MockServer, journal: &Journal, target: Option<&CantonId>) {
    Mock::given(method("GET"))
        .and(path_regex(export_path(target)))
        .respond_with(journal.answer(
            source,
            "export",
            ResponseTemplate::new(500).set_body_json(json!({"error": "export failed"})),
        ))
        .with_priority(1)
        .mount(source)
        .await;
}

/// A joiner that imports block 1 and completes on block 2.
async fn stub_import(joiner: &MockServer, journal: &Journal) {
    for (seq, complete) in [(1, false), (2, true)] {
        Mock::given(method("POST"))
            .and(path("/v0/tenant/add-hosts/import"))
            .and(body_partial_json(json!({ "seq": seq })))
            .respond_with(journal.answer(
                joiner,
                "import",
                ResponseTemplate::new(200).set_body_json(json!({
                    "party_id": PARTY,
                    "seq": seq,
                    "complete": complete,
                    "imported": complete,
                    "marker_cleared": complete,
                })),
            ))
            .mount(joiner)
            .await;
    }
}

/// The export queries `source` received, in order, for `target` or any.
async fn exports(source: &MockServer, target: Option<&CantonId>) -> Vec<String> {
    let suffix = target.map(|t| format!("/acs/{t}"));
    source
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().contains("/acs/"))
        .filter(|r| suffix.as_ref().is_none_or(|s| r.url.path().ends_with(s)))
        .map(|r| r.url.query().unwrap_or_default().to_string())
        .collect()
}

/// The bodies `server` received on `path`, in order.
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

async fn run(current: &[WalletHost], joining: &[WalletHost]) -> AddedHosts {
    let key = ExternalKeyPair::from_seed([4u8; 32]);
    add_hosts(
        current,
        joining,
        &key,
        PARTY,
        HostPermission::Confirmation,
        BASE_SERIAL,
    )
    .await
    .expect("the topology write succeeds")
}

fn query(seq: u64) -> String {
    format!("base_serial={BASE_SERIAL}&seq={seq}")
}

/// The relay asks the current hosts in their given order. Each host whose
/// export fails is asked once. The first that answers serves every block,
/// and later hosts are never asked. The relay starts after the publication.
#[tokio::test]
async fn the_relay_asks_current_hosts_in_order_and_keeps_the_first_that_answers() {
    for failing in 0..=3usize {
        let current_servers = [
            MockServer::start().await,
            MockServer::start().await,
            MockServer::start().await,
        ];
        let joiner = MockServer::start().await;
        let journal = Journal::default();
        for server in current_servers.iter().chain([&joiner]) {
            stub_prepare(server).await;
        }
        stub_source_writes(&current_servers[0], &journal).await;
        stub_stage(&joiner, &journal, ["c2lnbmVkLW9uZQ==", "c2lnbmVkLXR3bw=="]).await;
        for (i, server) in current_servers.iter().enumerate() {
            if i < failing {
                stub_export_failure(server, &journal, None).await;
            }
            stub_export(server, &journal, None).await;
        }
        stub_import(&joiner, &journal).await;
        let joining = [host_for(&joiner, 9)];
        let current: Vec<_> = current_servers
            .iter()
            .zip(1u8..)
            .map(|(server, tag)| host_for(server, tag))
            .collect();

        let added = run(&current, &joining).await;

        let names = ["p0", "p1", "p2"];
        let mut steps: Vec<String> =
            vec!["p0 execute".into(), "j stage".into(), "p0 publish".into()];
        steps.extend(names[..failing].iter().map(|name| format!("{name} export")));
        if let Some(name) = names.get(failing) {
            for _ in 0..2 {
                steps.extend([format!("{name} export"), "j import".into()]);
            }
        }
        let mut hosts: Vec<(&MockServer, &str)> = current_servers.iter().zip(names).collect();
        hosts.push((&joiner, "j"));
        assert_eq!(journal.steps(&hosts), steps, "{failing} failing");

        let target = participant_id(9);
        for (i, server) in current_servers.iter().enumerate() {
            let expected: Vec<String> = match i.cmp(&failing) {
                std::cmp::Ordering::Less => vec![query(1)],
                std::cmp::Ordering::Equal => vec![query(1), query(2)],
                std::cmp::Ordering::Greater => vec![],
            };
            assert_eq!(
                exports(server, Some(&target)).await,
                expected,
                "{failing} failing: current host {i}"
            );
        }
        let imports = bodies(&joiner, "/v0/tenant/add-hosts/import").await;
        if failing < 3 {
            assert!(added.replicated, "{failing} failing");
            assert_eq!(
                imports,
                vec![
                    json!({"party_id": PARTY, "base_serial": BASE_SERIAL, "seq": 1,
                           "chunk": STANDARD.encode(b"block-one"), "end": false,
                           "total_len": 9, "sha256": "deadbeef",
                           "package_ids": ["pkg-one"]}),
                    json!({"party_id": PARTY, "base_serial": BASE_SERIAL, "seq": 2,
                           "chunk": "", "end": true,
                           "total_len": 9, "sha256": "deadbeef",
                           "package_ids": ["pkg-one"]}),
                ],
                "{failing} failing"
            );
        } else {
            assert!(!added.replicated, "no current host could export");
            assert!(imports.is_empty());
        }
        assert!(
            added.hosts[0].error.is_none(),
            "the topology write succeeded"
        );
    }
}

/// Each joiner looks for its source from the first current host again. One
/// joiner's fallback does not move the next joiner off the first host. The
/// source takes the party-signed proposal before any joiner stages. The
/// joiners are staged, published and relayed in their given order.
#[tokio::test]
async fn each_joiner_looks_for_its_source_from_the_first_current_host() {
    let (p1, p2) = (MockServer::start().await, MockServer::start().await);
    let (j1, j2) = (MockServer::start().await, MockServer::start().await);
    let journal = Journal::default();
    for server in [&p1, &p2, &j1, &j2] {
        stub_prepare(server).await;
    }
    stub_source_writes(&p1, &journal).await;
    stub_stage(&j1, &journal, ["c2lnLWoxLWE=", "c2lnLWoxLWI="]).await;
    stub_stage(&j2, &journal, ["c2lnLWoyLWE=", "c2lnLWoyLWI="]).await;
    let (t1, t2) = (participant_id(11), participant_id(12));
    stub_export_failure(&p1, &journal, Some(&t1)).await;
    stub_export(&p1, &journal, Some(&t2)).await;
    stub_export(&p2, &journal, None).await;
    stub_import(&j1, &journal).await;
    stub_import(&j2, &journal).await;

    let added = run(
        &[host_for(&p1, 1), host_for(&p2, 2)],
        &[host_for(&j1, 11), host_for(&j2, 12)],
    )
    .await;

    assert!(added.replicated);
    assert_eq!(
        journal.steps(&[(&p1, "p1"), (&p2, "p2"), (&j1, "j1"), (&j2, "j2")]),
        [
            "p1 execute",
            "j1 stage",
            "j2 stage",
            "p1 publish",
            "p1 export",
            "p2 export",
            "j1 import",
            "p2 export",
            "j1 import",
            "p1 export",
            "j2 import",
            "p1 export",
            "j2 import",
        ],
        "execute, then stage, then publish, then the relay, across all hosts"
    );
    assert_eq!(exports(&p1, Some(&t1)).await, vec![query(1)]);
    assert_eq!(exports(&p2, Some(&t1)).await, vec![query(1), query(2)]);
    assert_eq!(exports(&p1, Some(&t2)).await, vec![query(1), query(2)]);
    assert!(exports(&p2, Some(&t2)).await.is_empty(), "j2 starts at p1");
    // p1 saw the first joiner's attempt before any of the second's.
    let p1_targets: Vec<String> = p1
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().contains("/acs/"))
        .map(|r| {
            r.url
                .path()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        p1_targets,
        vec![t1.to_string(), t2.to_string(), t2.to_string()]
    );

    let stage = json!({
        "party_id": PARTY,
        "permission": HostPermission::Confirmation,
        "new_hosts": [t1.to_string(), t2.to_string()],
        "base_serial": BASE_SERIAL,
    });
    for joiner in [&j1, &j2] {
        assert_eq!(
            bodies(joiner, "/v0/tenant/add-hosts/stage").await,
            vec![stage.clone()]
        );
    }
    assert_eq!(
        bodies(&p1, "/v0/tenant/add-hosts/publish").await,
        vec![json!({
            "party_id": PARTY,
            "permission": HostPermission::Confirmation,
            "new_hosts": [t1.to_string(), t2.to_string()],
            "base_serial": BASE_SERIAL,
            "signed_topology_transactions": [
                "c2lnLWoxLWE=", "c2lnLWoxLWI=", "c2lnLWoyLWE=", "c2lnLWoyLWI=",
            ],
        })],
        "the source publishes every joiner's signatures, in joiner order"
    );
    assert!(bodies(&p2, "/v0/tenant/add-hosts/publish").await.is_empty());
}

/// A joiner whose import fails is not replicated, and the relay still goes
/// on to the next joiner.
#[tokio::test]
async fn a_failed_relay_does_not_stop_the_next_joiner() {
    let source = MockServer::start().await;
    let (j1, j2) = (MockServer::start().await, MockServer::start().await);
    let journal = Journal::default();
    for server in [&source, &j1, &j2] {
        stub_prepare(server).await;
    }
    stub_source_writes(&source, &journal).await;
    stub_stage(&j1, &journal, ["c2lnLWoxLWE=", "c2lnLWoxLWI="]).await;
    stub_stage(&j2, &journal, ["c2lnLWoyLWE=", "c2lnLWoyLWI="]).await;
    stub_export(&source, &journal, None).await;
    Mock::given(method("POST"))
        .and(path("/v0/tenant/add-hosts/import"))
        .respond_with(journal.answer(
            &j1,
            "import",
            ResponseTemplate::new(500).set_body_json(json!({"error": "import failed"})),
        ))
        .mount(&j1)
        .await;
    stub_import(&j2, &journal).await;

    let added = run(
        &[host_for(&source, 1)],
        &[host_for(&j1, 11), host_for(&j2, 12)],
    )
    .await;

    assert!(!added.replicated);
    assert!(added.hosts.iter().all(|report| report.error.is_none()));
    assert_eq!(
        journal.steps(&[(&source, "source"), (&j1, "j1"), (&j2, "j2")]),
        [
            "source execute",
            "j1 stage",
            "j2 stage",
            "source publish",
            "source export",
            "j1 import",
            "source export",
            "j2 import",
            "source export",
            "j2 import",
        ]
    );
    assert_eq!(
        exports(&source, Some(&participant_id(11))).await,
        vec![query(1)]
    );
    assert_eq!(
        exports(&source, Some(&participant_id(12))).await,
        vec![query(1), query(2)]
    );
    assert_eq!(bodies(&j1, "/v0/tenant/add-hosts/import").await.len(), 1);
    assert_eq!(bodies(&j2, "/v0/tenant/add-hosts/import").await.len(), 2);
    assert!(added.without_package_preflight.is_empty());
}

/// A joiner whose staged answer names another party, another serial or
/// another number of signatures is reported with its own error. The other
/// joiner still stages, but nothing is published or relayed.
#[tokio::test]
async fn a_staged_answer_that_does_not_match_the_request_blocks_publication() {
    let wrong_answers = [
        json!({"party_id": "bob::1220bb", "base_serial": BASE_SERIAL,
               "signed_topology_transactions": ["c2lnLWE=", "c2lnLWI="]}),
        json!({"party_id": PARTY, "base_serial": BASE_SERIAL - 1,
               "signed_topology_transactions": ["c2lnLWE=", "c2lnLWI="]}),
        json!({"party_id": PARTY, "base_serial": BASE_SERIAL,
               "signed_topology_transactions": ["c2lnLWE="]}),
    ];
    for answer in wrong_answers {
        let source = MockServer::start().await;
        let (j1, j2) = (MockServer::start().await, MockServer::start().await);
        let journal = Journal::default();
        for server in [&source, &j1, &j2] {
            stub_prepare(server).await;
        }
        stub_source_writes(&source, &journal).await;
        stub_stage_answer(&j1, &journal, answer.clone()).await;
        stub_stage(&j2, &journal, ["c2lnLWoyLWE=", "c2lnLWoyLWI="]).await;
        stub_export(&source, &journal, None).await;
        stub_import(&j1, &journal).await;
        stub_import(&j2, &journal).await;

        let added = run(
            &[host_for(&source, 1)],
            &[host_for(&j1, 11), host_for(&j2, 12)],
        )
        .await;

        assert!(!added.replicated, "{answer}");
        assert_eq!(
            added.hosts[0].error.as_deref(),
            Some(
                format!(
                    "{} returned a topology this client cannot sign: staged signatures do not \
                     match the requested party, serial, or transaction count",
                    url(&j1)
                )
                .as_str()
            ),
            "{answer}"
        );
        assert!(added.hosts[1].error.is_none(), "{answer}: j2 staged");
        assert_eq!(
            journal.steps(&[(&source, "source"), (&j1, "j1"), (&j2, "j2")]),
            ["source execute", "j1 stage", "j2 stage"],
            "{answer}"
        );
        assert_eq!(bodies(&j2, "/v0/tenant/add-hosts/stage").await.len(), 1);
        assert!(
            bodies(&source, "/v0/tenant/add-hosts/publish")
                .await
                .is_empty()
        );
        assert!(exports(&source, None).await.is_empty(), "{answer}");
        assert_eq!(
            bodies(&source, "/v0/tenant/add-hosts/execute").await.len(),
            1
        );
    }
}
