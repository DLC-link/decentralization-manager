//! Reads from a Splice scan API, the one `DECPM_SCAN_URL` names.
//!
//! A paid credential accept pins an open mining round and may name a
//! featured app right. Only the DSO and the app provider see those contracts,
//! so the execute submission must disclose them. Scan serves each contract
//! with its created-event blob.

use std::collections::HashMap;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use serde::Deserialize;

/// `DECPM_SCAN_URL` is not set, so this node cannot read from scan.
#[derive(Debug)]
pub(crate) struct ScanNotConfigured;

impl std::fmt::Display for ScanNotConfigured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "DECPM_SCAN_URL is not set, so this node cannot read from scan. Set it to a \
             Splice scan API to accept a paid credential or to send Canton Coin.",
        )
    }
}

impl std::error::Error for ScanNotConfigured {}

/// `DECPM_SCAN_URL` does not end in `/api/scan`, so this node cannot find
/// scan's token-standard registry. The message leaves the URL out, because
/// an operator may put a login in it.
#[derive(Debug)]
pub(crate) struct ScanUrlNotScanApi;

impl std::fmt::Display for ScanUrlNotScanApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "DECPM_SCAN_URL does not end in /api/scan, so this node cannot find scan's \
             token-standard registry. Set it to a Splice scan API URL that ends in /api/scan.",
        )
    }
}

impl std::error::Error for ScanUrlNotScanApi {}

/// A contract as scan serves it.
#[derive(Debug, Deserialize)]
pub(crate) struct ScanContract {
    pub contract_id: String,
    /// Base64 created-event blob, ready to disclose on a submission.
    pub created_event_blob: String,
}

/// A `Splice.Round:OpenMiningRound` contract from scan.
#[derive(Debug)]
pub(crate) struct OpenMiningRound {
    pub contract: ScanContract,
    pub round: u64,
    pub opens_at: DateTime<Utc>,
    pub target_closes_at: DateTime<Utc>,
}

/// `GetOpenAndIssuingMiningRoundsResponse`. The issuing rounds are not read.
#[derive(Deserialize)]
struct OpenAndIssuingMiningRoundsResponse {
    open_mining_rounds: HashMap<String, MaybeCachedContract>,
}

/// `MaybeCachedContractWithState`. Scan leaves `contract` out for an id the
/// request listed as cached. Decman lists none, but a round without its
/// contract cannot be disclosed, so the parser skips it.
#[derive(Deserialize)]
struct MaybeCachedContract {
    contract: Option<RoundContract>,
}

#[derive(Deserialize)]
struct RoundContract {
    #[serde(flatten)]
    contract: ScanContract,
    payload: RoundPayload,
}

/// The `OpenMiningRound` fields decman reads. Scan encodes `Int64` and `Time`
/// as JSON strings.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoundPayload {
    round: RoundNumber,
    opens_at: String,
    target_closes_at: String,
}

#[derive(Deserialize)]
struct RoundNumber {
    number: String,
}

/// `LookupFeaturedAppRightResponse`.
#[derive(Deserialize)]
struct LookupFeaturedAppRightResponse {
    featured_app_right: Option<ScanContract>,
}

/// `GetExternalPartyAmuletRulesResponse`.
#[derive(Deserialize)]
struct ExternalPartyAmuletRulesResponse {
    external_party_amulet_rules_update: MaybeCachedScanContract,
}

/// `MaybeCachedContractWithState`, for a contract whose payload decman does
/// not read.
#[derive(Deserialize)]
struct MaybeCachedScanContract {
    contract: Option<ScanContract>,
}

/// Parse a `/v0/open-and-issuing-mining-rounds` response into its open rounds.
///
/// # Errors
/// Returns an error when the body is not that response, or a round's number
/// or times do not parse.
pub(crate) fn parse_open_mining_rounds(body: &str) -> anyhow::Result<Vec<OpenMiningRound>> {
    let response: OpenAndIssuingMiningRoundsResponse = serde_json::from_str(body)
        .context("Scan answered with an unexpected open mining rounds response")?;
    let mut rounds = response
        .open_mining_rounds
        .into_values()
        .filter_map(|entry| entry.contract)
        .map(|RoundContract { contract, payload }| {
            let time = |label: &str, value: &str| {
                DateTime::parse_from_rfc3339(value)
                    .map(|t| t.with_timezone(&Utc))
                    .with_context(|| {
                        format!(
                            "Round {} has an invalid {label}: {value}",
                            contract.contract_id
                        )
                    })
            };
            Ok(OpenMiningRound {
                round: payload.round.number.parse().with_context(|| {
                    format!(
                        "Round {} has an invalid number: {}",
                        contract.contract_id, payload.round.number
                    )
                })?,
                opens_at: time("opensAt", &payload.opens_at)?,
                target_closes_at: time("targetClosesAt", &payload.target_closes_at)?,
                contract,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    rounds.sort_by_key(|r| r.round);
    Ok(rounds)
}

/// The newest round that is open at `now`: it has opened, and its target
/// close time has not passed. Scan also lists the next round before it opens,
/// so the highest round number is not always open.
pub(crate) fn newest_open_round(
    rounds: &[OpenMiningRound],
    now: DateTime<Utc>,
) -> Option<&OpenMiningRound> {
    rounds
        .iter()
        .filter(|r| r.opens_at <= now && now < r.target_closes_at)
        .max_by_key(|r| r.round)
}

/// Every open mining round scan lists, oldest first.
///
/// # Errors
/// Returns an error when scan cannot be reached, answers with an error
/// status, or answers with a body that does not parse.
pub(crate) async fn fetch_open_mining_rounds(
    http_client: &reqwest::Client,
    scan_url: &str,
) -> anyhow::Result<Vec<OpenMiningRound>> {
    let res = http_client
        .post(format!("{scan_url}/v0/open-and-issuing-mining-rounds"))
        .json(&serde_json::json!({
            "cached_open_mining_round_contract_ids": [],
            "cached_issuing_round_contract_ids": [],
        }))
        .send()
        .await
        .context("Failed to reach the scan API")?;
    parse_open_mining_rounds(&success_body(res).await?)
}

/// The `FeaturedAppRight` with this contract id, or `None` when scan does not
/// know it as an active contract.
///
/// # Errors
/// As [`fetch_open_mining_rounds`].
pub(crate) async fn fetch_featured_app_right(
    http_client: &reqwest::Client,
    scan_url: &str,
    contract_id: &str,
) -> anyhow::Result<Option<ScanContract>> {
    let res = http_client
        .get(format!(
            "{scan_url}/v0/featured-apps/by-contract-id/{contract_id}"
        ))
        .send()
        .await
        .context("Failed to reach the scan API")?;
    let response: LookupFeaturedAppRightResponse = serde_json::from_str(&success_body(res).await?)
        .context("Scan answered with an unexpected featured app right response")?;
    Ok(response.featured_app_right)
}

/// Scan answered with an error status. A failure shown to the caller keeps
/// the status, which is not internal. The body goes to the log only.
#[derive(Debug, thiserror::Error)]
#[error("Scan API returned {status}: {body}")]
pub(crate) struct ScanRefused {
    pub(crate) status: reqwest::StatusCode,
    pub(crate) body: String,
}

/// The root of scan's token-standard registry. `DECPM_SCAN_URL` names the
/// scan API, which ends in `/api/scan`. Scan serves the registry on the same
/// host under `/registry`.
///
/// # Errors
/// Returns [`ScanUrlNotScanApi`] when `scan_url` does not end in `/api/scan`.
pub(crate) fn scan_registry_root(scan_url: &str) -> Result<&str, ScanUrlNotScanApi> {
    scan_url.strip_suffix("/api/scan").ok_or(ScanUrlNotScanApi)
}

/// The DSO's `ExternalPartyAmuletRules` contract: the token-standard
/// `TransferFactory` of Canton Coin.
///
/// # Errors
/// Returns an error when scan cannot be reached, answers with an error
/// status, or answers without the contract.
pub(crate) async fn fetch_external_party_amulet_rules(
    http_client: &reqwest::Client,
    scan_url: &str,
) -> anyhow::Result<ScanContract> {
    let res = http_client
        .post(format!("{scan_url}/v0/external-party-amulet-rules"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .context("Failed to reach the scan API")?;
    let response: ExternalPartyAmuletRulesResponse =
        serde_json::from_str(&success_body(res).await?)
            .context("Scan answered with an unexpected ExternalPartyAmuletRules response")?;
    response
        .external_party_amulet_rules_update
        .contract
        .context("Scan answered without the ExternalPartyAmuletRules contract")
}

/// Ask scan's token-standard registry for the factory of a Canton Coin
/// transfer, with its choice context and the contracts to disclose.
///
/// # Errors
/// Returns an error when `scan_url` does not end in `/api/scan`, when scan
/// cannot be reached or answers with an error status, or when its answer
/// does not parse.
pub(crate) async fn fetch_transfer_factory(
    http_client: &reqwest::Client,
    scan_url: &str,
    request: &canton_registry::transfer_factory::Request,
) -> anyhow::Result<canton_common::transfer_factory::Response> {
    let res = http_client
        .post(format!(
            "{}/registry/transfer-instruction/v1/transfer-factory",
            scan_registry_root(scan_url)?
        ))
        .json(request)
        .send()
        .await
        .context("Failed to reach the scan registry")?;
    serde_json::from_str(&success_body(res).await?)
        .context("Scan answered with an unexpected transfer factory response")
}

async fn success_body(res: reqwest::Response) -> anyhow::Result<String> {
    let status = res.status();
    let body = res
        .text()
        .await
        .context("Failed to read the scan response")?;
    if !status.is_success() {
        return Err(ScanRefused { status, body }.into());
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, method, path},
    };

    use super::*;

    /// Three `OpenMiningRound` contracts in the shape scan's
    /// `/v0/open-and-issuing-mining-rounds` returns. The contracts are real
    /// DevNet rounds 66343 to 66345, read from the DSO's public `/dso` page.
    const ROUNDS: &str = include_str!("testdata/scan/open_and_issuing_mining_rounds.json");

    /// A `/v0/featured-apps/by-contract-id` answer, in the shape the scan
    /// OpenAPI gives.
    const FEATURED_APP_RIGHT: &str = include_str!("testdata/scan/featured_app_right.json");

    const ROUND_66343: &str = "00daa21cd6810308cb0d541a0f7efba0332eaac91bb1845b98bb918b454c51e89bca12122018a77e59114857735d29eca844e521e734a76d3e5e7e463274d9272602f7f6f8";

    fn at(time: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(time)
            .expect("a valid test time")
            .with_timezone(&Utc)
    }

    fn rounds() -> Vec<OpenMiningRound> {
        parse_open_mining_rounds(ROUNDS).expect("the fixture parses")
    }

    #[test]
    fn parses_every_open_round_with_its_blob_and_times() {
        let rounds = rounds();

        assert_eq!(
            rounds.iter().map(|r| r.round).collect::<Vec<_>>(),
            [66343, 66344, 66345]
        );
        let first = &rounds[0];
        assert_eq!(first.contract.contract_id, ROUND_66343);
        assert!(first.contract.created_event_blob.starts_with("CgMyLjES"));
        assert_eq!(first.opens_at, at("2026-10-21T13:54:17.279730Z"));
        assert_eq!(first.target_closes_at, at("2026-10-21T14:14:17.279730Z"));
    }

    #[test]
    fn the_newest_open_round_skips_the_round_that_has_not_opened() {
        let rounds = rounds();

        // 66343 and 66344 are open; 66345 opens at 14:14:51.
        let picked = newest_open_round(&rounds, at("2026-10-21T14:10:00Z"));
        assert_eq!(picked.map(|r| r.round), Some(66344));
    }

    #[test]
    fn the_newest_open_round_moves_on_once_the_next_round_opens() {
        let rounds = rounds();

        // 66345 opened at 14:14:51, and 66344 is still open.
        let picked = newest_open_round(&rounds, at("2026-10-21T14:20:00Z"));
        assert_eq!(picked.map(|r| r.round), Some(66345));
    }

    #[test]
    fn a_round_past_its_target_close_is_not_open() {
        let rounds = rounds();

        // 66345, the newest round, closes at 14:34:51.
        assert!(newest_open_round(&rounds, at("2026-10-21T14:40:00Z")).is_none());
    }

    #[test]
    fn a_round_opens_at_its_opens_at_and_closes_at_its_target() {
        let rounds = rounds();
        let r66345 = &rounds[2];

        let picked = newest_open_round(&rounds, r66345.opens_at);
        assert_eq!(picked.map(|r| r.round), Some(66345));
        assert!(newest_open_round(&rounds, r66345.target_closes_at).is_none());
    }

    #[test]
    fn no_round_is_open_before_the_first_one_opens() {
        let rounds = rounds();

        assert!(newest_open_round(&rounds, at("2026-10-21T13:50:00Z")).is_none());
    }

    #[test]
    fn a_round_listed_without_its_contract_is_skipped() {
        let body = serde_json::json!({
            "time_to_live_in_microseconds": 60_000_000,
            "open_mining_rounds": { ROUND_66343: { "domain_id": "global-domain::1220" } },
            "issuing_mining_rounds": {},
        });

        let rounds = parse_open_mining_rounds(&body.to_string()).expect("the body parses");
        assert!(rounds.is_empty());
    }

    #[test]
    fn a_body_without_open_rounds_is_an_error() {
        let err = parse_open_mining_rounds(r#"{"error":"not found"}"#)
            .expect_err("the body is not a rounds response");
        assert!(format!("{err:#}").contains("unexpected open mining rounds response"));
    }

    #[tokio::test]
    async fn fetches_the_open_rounds_without_a_cache() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/scan/v0/open-and-issuing-mining-rounds"))
            .and(body_json(serde_json::json!({
                "cached_open_mining_round_contract_ids": [],
                "cached_issuing_round_contract_ids": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_string(ROUNDS))
            .expect(1)
            .mount(&scan)
            .await;

        let rounds =
            fetch_open_mining_rounds(&reqwest::Client::new(), &format!("{}/api/scan", scan.uri()))
                .await
                .expect("scan answers");
        assert_eq!(rounds.len(), 3);
    }

    #[test]
    fn the_registry_root_is_the_scan_host() {
        assert_eq!(
            scan_registry_root("https://scan.example/api/scan").expect("a scan API URL"),
            "https://scan.example"
        );
        let err = scan_registry_root("https://user:secret@scan.example/registry")
            .expect_err("only a scan API URL names the registry");
        let message = err.to_string();
        assert!(message.contains("does not end in /api/scan"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    /// An operator may put a login in `DECPM_SCAN_URL`. reqwest moves it into
    /// the `Authorization` header before it sends, so the URL in its errors
    /// carries no password. Nothing listens on port 1, so the connect fails.
    #[tokio::test]
    async fn a_failed_scan_call_does_not_repeat_a_login_in_the_url() {
        let scan_url = "http://user:secret@127.0.0.1:1/api/scan";
        let client = reqwest::Client::new();

        let factory_err = fetch_transfer_factory(&client, scan_url, &factory_request())
            .await
            .expect_err("nothing listens");
        let rounds_err = fetch_open_mining_rounds(&client, scan_url)
            .await
            .expect_err("nothing listens");

        for err in [factory_err, rounds_err] {
            let message = format!("{err:#}");
            assert!(message.contains("Failed to reach the scan"), "{message}");
            assert!(message.contains("127.0.0.1:1"), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }
    }

    #[tokio::test]
    async fn fetches_the_external_party_amulet_rules() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/scan/v0/external-party-amulet-rules"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "external_party_amulet_rules_update": {
                    "contract": {
                        "template_id": "pkg:Splice.ExternalPartyAmuletRules:ExternalPartyAmuletRules",
                        "contract_id": "00epar",
                        "payload": {},
                        "created_event_blob": "ZXBhcg==",
                        "created_at": "2026-10-21T13:44:17.279730Z"
                    },
                    "domain_id": "global-domain::1220aa"
                }
            })))
            .expect(1)
            .mount(&scan)
            .await;

        let rules = fetch_external_party_amulet_rules(
            &reqwest::Client::new(),
            &format!("{}/api/scan", scan.uri()),
        )
        .await
        .expect("scan answers");
        assert_eq!(rules.contract_id, "00epar");
    }

    #[tokio::test]
    async fn external_party_amulet_rules_without_a_contract_is_an_error() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "external_party_amulet_rules_update": { "domain_id": "global-domain::1220aa" }
            })))
            .mount(&scan)
            .await;

        let err = fetch_external_party_amulet_rules(&reqwest::Client::new(), &scan.uri())
            .await
            .expect_err("a missing contract is an error");
        assert!(
            format!("{err:#}").contains("without the ExternalPartyAmuletRules"),
            "{err:#}"
        );
    }

    fn factory_request() -> canton_registry::transfer_factory::Request {
        serde_json::from_value(serde_json::json!({
            "choiceArguments": {
                "expectedAdmin": "DSO::1220aa",
                "transfer": {
                    "sender": "gov::1220aa",
                    "receiver": "receiver::1220aa",
                    "amount": "1.0",
                    "instrumentId": { "admin": "DSO::1220aa", "id": "Amulet" },
                    "requestedAt": "2026-10-21T14:00:00+00:00",
                    "executeBefore": "2026-10-22T14:00:00+00:00",
                    "inputHoldingCids": ["00holding"],
                    "meta": { "values": {} },
                },
                "extraArgs": { "context": { "values": {} }, "meta": { "values": {} } },
            },
            "excludeDebugFields": true,
        }))
        .expect("a valid transfer-factory request")
    }

    #[tokio::test]
    async fn a_transfer_factory_answer_that_does_not_parse_is_an_error() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/registry/transfer-instruction/v1/transfer-factory"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"error":"nope"}"#))
            .expect(1)
            .mount(&scan)
            .await;

        let err = fetch_transfer_factory(
            &reqwest::Client::new(),
            &format!("{}/api/scan", scan.uri()),
            &factory_request(),
        )
        .await
        .expect_err("the answer has no factory");

        assert!(
            format!("{err:#}").contains("unexpected transfer factory response"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_scan_url_without_the_api_path_reaches_no_registry() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&scan)
            .await;

        let err = fetch_transfer_factory(&reqwest::Client::new(), &scan.uri(), &factory_request())
            .await
            .expect_err("only a scan API URL names the registry");

        assert!(
            format!("{err:#}").contains("does not end in /api/scan"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_scan_error_status_is_reported_with_its_body() {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string("scan is down"))
            .mount(&scan)
            .await;

        let err = fetch_open_mining_rounds(&reqwest::Client::new(), &scan.uri())
            .await
            .expect_err("a 503 is an error");
        let message = format!("{err:#}");
        assert!(message.contains("503"), "{message}");
        assert!(message.contains("scan is down"), "{message}");
    }

    #[tokio::test]
    async fn fetches_a_featured_app_right_by_its_contract_id() {
        let scan = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/scan/v0/featured-apps/by-contract-id/00far"))
            .respond_with(ResponseTemplate::new(200).set_body_string(FEATURED_APP_RIGHT))
            .mount(&scan)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/scan/v0/featured-apps/by-contract-id/00gone"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&scan)
            .await;
        let scan_url = format!("{}/api/scan", scan.uri());
        let client = reqwest::Client::new();

        let right = fetch_featured_app_right(&client, &scan_url, "00far")
            .await
            .expect("scan answers")
            .expect("scan knows the right");
        assert_eq!(right.contract_id, "00far");
        assert_eq!(right.created_event_blob, "ZmFy");

        let gone = fetch_featured_app_right(&client, &scan_url, "00gone")
            .await
            .expect("scan answers");
        assert!(gone.is_none());
    }
}
