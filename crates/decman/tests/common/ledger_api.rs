use anyhow::Context;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use super::Fixture;

/// JSON Ledger API HTTP ports for the three localnet participants (fixed by the
/// Splice localnet bundle; also used by `deploy_gov_core` for party/rights setup).
pub const P1_JSON_API: u16 = 3975;
pub const P2_JSON_API: u16 = 2975;
pub const P3_JSON_API: u16 = 4975;

/// `RewardCouponV2` addressed by package-NAME (`#splice-amulet`) so Canton
/// resolves whatever version the localnet bundle has vetted.
pub const REWARD_COUPON_V2_TEMPLATE: &str = "#splice-amulet:Splice.Amulet:RewardCouponV2";

/// Parameters for one seeded unassigned coupon.
pub struct SeedCoupon {
    pub dso: String,
    pub provider: String,
    pub amount: String,
    pub expires_at: String,
    pub round: i64,
}

/// Build the `/v2/commands/submit-and-wait` body creating one or more UNASSIGNED
/// `RewardCouponV2` contracts (beneficiary = null, providerIsObserver = true so
/// the provider/decparty can see and reassign them). Submitted as
/// `ledger-api-user` acting as the coupons' sole signatory, `dso`.
///
/// `coupons` must be non-empty and share a `dso` (one `actAs`, one transaction).
pub fn reward_coupon_create_command(coupons: &[SeedCoupon], command_id: &str) -> Value {
    let dso = &coupons
        .first()
        .expect("at least one coupon to seed")
        .dso
        .clone();
    let creates: Vec<Value> = coupons
        .iter()
        .map(|c| {
            json!({
                "CreateCommand": {
                    "templateId": REWARD_COUPON_V2_TEMPLATE,
                    "createArguments": {
                        "dso": c.dso,
                        "provider": c.provider,
                        "round": { "number": c.round.to_string() },
                        "amount": c.amount,
                        "expiresAt": c.expires_at,
                        "providerIsObserver": true,
                        "beneficiary": Value::Null,
                    }
                }
            })
        })
        .collect();
    json!({
        "commands": creates,
        "commandId": command_id,
        "userId": "ledger-api-user",
        "actAs": [dso],
        "readAs": [dso],
    })
}

/// Build the `/v2/commands/submit-and-wait` body archiving one contract of
/// `template_id`, submitted as `ledger-api-user` acting as its signatory `actor`.
pub fn archive_command(
    template_id: &str,
    contract_id: &str,
    actor: &str,
    command_id: &str,
) -> Value {
    json!({
        "commands": [{
            "ExerciseCommand": {
                "templateId": template_id,
                "contractId": contract_id,
                "choice": "Archive",
                "choiceArgument": {},
            }
        }],
        "commandId": command_id,
        "userId": "ledger-api-user",
        "actAs": [actor],
        "readAs": [actor],
    })
}

/// Build the `/v2/state/active-contracts` body for every active contract
/// visible to `party`, whatever its template, as of `offset`.
///
/// Not verbose, unlike [`active_contracts_request`]. Its only parser reads
/// event metadata and never the payload, so field labels do not matter here.
pub fn active_contracts_request_all(party: &str, offset: i64) -> Value {
    json!({
        "eventFormat": {
            "filtersByParty": {
                party: {
                    "cumulative": [{
                        "identifierFilter": {
                            "WildcardFilter": {
                                "value": { "includeCreatedEventBlob": false }
                            }
                        }
                    }]
                }
            },
            "verbose": false
        },
        "verbose": false,
        "activeAtOffset": offset,
    })
}

/// `(contract_id, round)` of every active `RewardCouponV2` in an ACS response.
/// `round` is `-1` when the payload carries none.
pub fn parse_coupon_ids(acs_response: &Value) -> Vec<(String, i64)> {
    acs_response
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let created = entry.pointer("/contractEntry/JsActiveContract/createdEvent")?;
            let contract_id = created.get("contractId")?.as_str()?.to_string();
            let round = created
                .pointer("/createArgument/round/number")
                .and_then(|n| n.as_str())
                .and_then(|n| n.parse::<i64>().ok())
                .unwrap_or(-1);
            Some((contract_id, round))
        })
        .collect()
}

/// One contract in an ACS response.
pub struct ActiveContract {
    pub contract_id: String,
    pub template_id: String,
    /// Signatories and observers.
    pub stakeholders: Vec<String>,
}

/// Every contract in an ACS response, whatever its template.
pub fn parse_active_contracts(acs_response: &Value) -> Vec<ActiveContract> {
    acs_response
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let created = entry.pointer("/contractEntry/JsActiveContract/createdEvent")?;
            let stakeholders = ["signatories", "observers"]
                .into_iter()
                .filter_map(|field| created.get(field)?.as_array())
                .flatten()
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect();
            Some(ActiveContract {
                contract_id: created.get("contractId")?.as_str()?.to_string(),
                template_id: created.get("templateId")?.as_str()?.to_string(),
                stakeholders,
            })
        })
        .collect()
}

/// Build the `/v2/state/active-contracts` body: active `template_id`
/// contracts visible to `party`, as of `offset`.
///
/// The event format is verbose because the parsers read the payload by field
/// label. The localnet Canton labels the payload either way. Other Canton
/// versions may drop the labels from a non-verbose read. The top-level
/// `verbose` is a legacy flag and must stay `false`. Canton rejects a request
/// that sets it together with `eventFormat`.
pub fn active_contracts_request(party: &str, template_id: &str, offset: i64) -> Value {
    json!({
        "eventFormat": {
            "filtersByParty": {
                party: {
                    "cumulative": [{
                        "identifierFilter": {
                            "TemplateFilter": {
                                "value": {
                                    "templateId": template_id,
                                    "includeCreatedEventBlob": false,
                                }
                            }
                        }
                    }]
                }
            },
            "verbose": true
        },
        "verbose": false,
        "activeAtOffset": offset,
    })
}

/// The decoded fields of one active `RewardCouponV2`.
pub struct ActiveCoupon {
    pub contract_id: String,
    pub dso: String,
    /// `None` for an unassigned coupon.
    pub beneficiary: Option<String>,
    pub amount: String,
}

/// Decode each active `RewardCouponV2` in an ACS response.
pub fn parse_active_coupons(acs_response: &Value) -> Vec<ActiveCoupon> {
    acs_response
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let created = entry.pointer("/contractEntry/JsActiveContract/createdEvent")?;
            let payload = created.get("createArgument")?;
            Some(ActiveCoupon {
                contract_id: created.get("contractId")?.as_str()?.to_string(),
                dso: payload.get("dso")?.as_str()?.to_string(),
                beneficiary: payload
                    .get("beneficiary")
                    .and_then(|b| b.as_str())
                    .map(|s| s.to_string()),
                amount: payload.get("amount")?.as_str()?.to_string(),
            })
        })
        .collect()
}

/// True when `beneficiary_total` is ~4x `operator_total` (the 0.8 / 0.2 split),
/// within `tolerance` (absolute, on the ratio).
pub fn split_ok(beneficiary_total: f64, operator_total: f64, tolerance: f64) -> bool {
    if operator_total <= 0.0 {
        return false;
    }
    (beneficiary_total / operator_total - 4.0).abs() <= tolerance
}

/// Normalize the `/v2/state/active-contracts` response body into a JSON array.
/// The endpoint may return a JSON array or newline-delimited JSON objects
/// depending on the Canton version; both become a `Value::Array` here so
/// `parse_active_coupons` has one shape to read.
fn normalize_acs_body(text: &str) -> anyhow::Result<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Array(vec![]));
    }
    if trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).context("parse ACS array body");
    }
    let items = trimmed
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).context("parse ACS ndjson line"))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Value::Array(items))
}

/// Reads an `/v2/state/active-contracts` body as the dApp in the browser
/// reads it: the whole body parses as one JSON value, and that value is an
/// array. `normalize_acs_body` also takes newline-delimited objects, which
/// the browser refuses, so a test of the dApp's reads must use this one.
pub fn browser_acs_body(text: &str) -> anyhow::Result<Value> {
    let value: Value = serde_json::from_str(text).context(
        "the active contracts body is not one JSON value, so the browser cannot parse it",
    )?;
    anyhow::ensure!(
        value.is_array(),
        "the active contracts body is not a JSON array, so the browser refuses it"
    );
    Ok(value)
}

impl Fixture {
    /// POST a create/exercise command to a participant's JSON Ledger API,
    /// returning the raw JSON response. Uses the same bearer as the other
    /// harness calls (localnet MOCK_TOKEN).
    pub async fn submit_create(&self, port: u16, body: &Value) -> anyhow::Result<Value> {
        self.post_json(port, "/v2/commands/submit-and-wait", body)
            .await
            .context("POST /v2/commands/submit-and-wait")
    }

    /// GET the participant's current ledger-end offset.
    pub async fn ledger_end(&self, port: u16) -> anyhow::Result<i64> {
        let r: Value = self
            .get_json(port, "/v2/state/ledger-end")
            .await
            .context("GET /v2/state/ledger-end")?;
        r.get("offset")
            .and_then(|o| o.as_i64())
            .context("ledger-end response missing integer offset")
    }

    /// Uploads a DAR through `POST /v2/packages`. The participant vets its
    /// packages on its synchronizer before it answers.
    pub async fn upload_dar(&self, port: u16, dar: Vec<u8>) -> anyhow::Result<()> {
        let jwt = self.refresher.token().await.context("acquire bearer")?;
        let url = self.url(port, "/v2/packages");
        let res = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(AUTHORIZATION, format!("Bearer {jwt}"))
            .body(dar)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            anyhow::bail!("POST {url} returned {status}: {body}");
        }
        Ok(())
    }

    /// The raw body of a successful `POST /v2/state/active-contracts` with
    /// `body`.
    pub async fn active_contracts_text(&self, port: u16, body: &Value) -> anyhow::Result<String> {
        let (status, text) = self
            .post_expect_status(port, "/v2/state/active-contracts", body)
            .await
            .context("POST /v2/state/active-contracts")?;
        if !status.is_success() {
            anyhow::bail!("POST /v2/state/active-contracts returned {status}: {text}");
        }
        Ok(text)
    }

    /// The answer to a `POST /v2/state/active-contracts` with `body`, as one
    /// JSON array, whether the participant sent an array or
    /// newline-delimited objects.
    pub async fn active_contracts_answer(&self, port: u16, body: &Value) -> anyhow::Result<Value> {
        normalize_acs_body(&self.active_contracts_text(port, body).await?)
    }

    /// Every active contract visible to `party`, whatever the template, as of
    /// the current ledger end.
    pub async fn active_contracts(
        &self,
        port: u16,
        party: &str,
    ) -> anyhow::Result<Vec<ActiveContract>> {
        let offset = self.ledger_end(port).await?;
        let body = active_contracts_request_all(party, offset);
        Ok(parse_active_contracts(
            &self.active_contracts_answer(port, &body).await?,
        ))
    }

    /// `(contract_id, round)` of the active `RewardCouponV2` coupons visible to
    /// `party` as of the current ledger end.
    pub async fn active_coupon_ids(
        &self,
        port: u16,
        party: &str,
    ) -> anyhow::Result<Vec<(String, i64)>> {
        let offset = self.ledger_end(port).await?;
        let body = active_contracts_request(party, REWARD_COUPON_V2_TEMPLATE, offset);
        Ok(parse_coupon_ids(
            &self.active_contracts_answer(port, &body).await?,
        ))
    }

    /// Read the decoded active `RewardCouponV2` coupons visible to `party` as of
    /// the current ledger end. Fetches the raw body and normalizes
    /// array-or-NDJSON before parsing, so a Canton-version difference in the
    /// response framing does not break it.
    pub async fn active_reward_coupons(
        &self,
        port: u16,
        party: &str,
    ) -> anyhow::Result<Vec<ActiveCoupon>> {
        let offset = self.ledger_end(port).await?;
        let body = active_contracts_request(party, REWARD_COUPON_V2_TEMPLATE, offset);
        Ok(parse_active_coupons(
            &self.active_contracts_answer(port, &body).await?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_command_shapes_unassigned_coupon() {
        let c = SeedCoupon {
            dso: "dso::1220".into(),
            provider: "decparty::1220".into(),
            amount: "100.0".into(),
            expires_at: "2026-07-24T20:00:00Z".into(),
            round: 0,
        };
        let v = reward_coupon_create_command(std::slice::from_ref(&c), "seed-1");
        assert_eq!(v["commands"].as_array().expect("commands array").len(), 1);
        let cmd = &v["commands"][0]["CreateCommand"];
        assert_eq!(cmd["templateId"], REWARD_COUPON_V2_TEMPLATE);
        let args = &cmd["createArguments"];
        assert_eq!(args["dso"], "dso::1220");
        assert_eq!(args["provider"], "decparty::1220");
        assert_eq!(args["amount"], "100.0");
        assert_eq!(args["expiresAt"], "2026-07-24T20:00:00Z");
        assert_eq!(args["round"]["number"], "0"); // Int encoded as string
        assert_eq!(args["providerIsObserver"], true);
        assert!(args["beneficiary"].is_null()); // unassigned
        assert_eq!(v["actAs"][0], "dso::1220"); // signatory = dso
        assert_eq!(v["userId"], "ledger-api-user");
        assert_eq!(v["commandId"], "seed-1");
    }

    #[test]
    fn create_command_batches_many_coupons_into_one_transaction() {
        // Seeding a multi-chunk set must not cost one round trip per coupon.
        let seeds: Vec<SeedCoupon> = (0..20)
            .map(|i| SeedCoupon {
                dso: "dso::1220".into(),
                provider: "decparty::1220".into(),
                amount: "100.0".into(),
                expires_at: "2026-07-24T20:00:00Z".into(),
                round: i,
            })
            .collect();
        let v = reward_coupon_create_command(&seeds, "seed-batch");
        assert_eq!(v["commands"].as_array().expect("commands array").len(), 20);
        assert_eq!(
            v["commands"][19]["CreateCommand"]["createArguments"]["round"]["number"],
            "19"
        );
        // One actAs for the whole transaction.
        assert_eq!(v["actAs"].as_array().expect("actAs array").len(), 1);
    }

    #[test]
    fn active_contracts_request_filters_by_party_and_template() {
        // Distinct dummy template id (not REWARD_COUPON_V2_TEMPLATE) so this
        // proves the value is threaded through, not hardcoded.
        let v = active_contracts_request("benef::1220", "#dummy:Mod:Ent", 42);
        assert_eq!(v["activeAtOffset"], 42);
        let f = &v["eventFormat"]["filtersByParty"]["benef::1220"]["cumulative"][0]["identifierFilter"]
            ["TemplateFilter"]["value"];
        assert_eq!(f["templateId"], "#dummy:Mod:Ent");
    }

    #[test]
    fn active_contracts_request_asks_for_labelled_payloads() {
        let v = active_contracts_request("benef::1220", "#dummy:Mod:Ent", 42);
        // The coupon parsers read the payload by field label.
        assert_eq!(v["eventFormat"]["verbose"], true);
        // Canton rejects the legacy top-level flag alongside `eventFormat`.
        assert_eq!(v["verbose"], false);
    }

    /// One `/v2/state/active-contracts` entry for a `RewardCouponV2`, shaped
    /// the way the localnet Canton (Splice 0.6.12) renders a verbose read.
    /// Records are keyed by field label. `Int64` and `Numeric` values are
    /// strings. A `None` in a record's last field is left out of the record.
    fn verbose_coupon_entry(
        contract_id: &str,
        round: &str,
        amount: &str,
        beneficiary: Option<&str>,
    ) -> Value {
        let mut payload = json!({
            "dso": "dso::1220",
            "provider": "decparty::1220",
            "round": {"number": round},
            "amount": amount,
            "expiresAt": "2026-07-24T20:00:00Z",
            "providerIsObserver": true,
        });
        let mut observers = vec!["decparty::1220"];
        if let Some(b) = beneficiary {
            payload["beneficiary"] = json!(b);
            observers.push(b);
        }
        json!({
            "workflowId": "",
            "contractEntry": {"JsActiveContract": {
                "createdEvent": {
                    "offset": 42,
                    "nodeId": 0,
                    "contractId": contract_id,
                    "templateId": "fb10433a:Splice.Amulet:RewardCouponV2",
                    "contractKey": null,
                    "createArgument": payload,
                    "createdEventBlob": "",
                    "interfaceViews": [],
                    "witnessParties": ["decparty::1220"],
                    "signatories": ["dso::1220"],
                    "observers": observers,
                    "createdAt": "2026-07-23T20:00:00Z",
                    "packageName": "splice-amulet",
                    "representativePackageId": "fb10433a",
                    "acsDelta": true,
                },
                "synchronizerId": "global-domain::1220",
                "reassignmentCounter": 0,
            }},
        })
    }

    #[test]
    fn parsers_read_a_verbose_acs_response() {
        let mut resp = json!([
            verbose_coupon_entry("00aa", "7", "80.0000000000", Some("benef::1220")),
            // Unassigned. `beneficiary` is the template's last field, so Canton
            // leaves it out instead of sending null.
            verbose_coupon_entry("00bb", "8", "20.0000000000", None),
        ]);
        let coupons: Vec<_> = parse_active_coupons(&resp)
            .into_iter()
            .map(|c| (c.contract_id, c.dso, c.beneficiary, c.amount))
            .collect();
        assert_eq!(
            coupons,
            vec![
                (
                    "00aa".to_string(),
                    "dso::1220".to_string(),
                    Some("benef::1220".to_string()),
                    "80.0000000000".to_string(),
                ),
                (
                    "00bb".to_string(),
                    "dso::1220".to_string(),
                    None,
                    "20.0000000000".to_string(),
                ),
            ]
        );
        assert_eq!(
            parse_coupon_ids(&resp),
            vec![("00aa".to_string(), 7), ("00bb".to_string(), 8)]
        );
        let all = parse_active_contracts(&resp);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].contract_id, "00aa");
        assert_eq!(all[0].template_id, "fb10433a:Splice.Amulet:RewardCouponV2");
        assert_eq!(
            all[0].stakeholders,
            ["dso::1220", "decparty::1220", "benef::1220"]
        );

        // An explicit null reads as unassigned too.
        resp[1]["contractEntry"]["JsActiveContract"]["createdEvent"]["createArgument"]["beneficiary"] =
            Value::Null;
        assert_eq!(parse_active_coupons(&resp)[1].beneficiary, None);
    }

    #[test]
    fn parse_active_coupons_reads_id_dso_beneficiary_and_amount() {
        // Mirrors the /v2/state/active-contracts POST response: an array of
        // entries, each { contractEntry: { JsActiveContract: { createdEvent:
        // { contractId, createArgument: <payload> } } } }.
        let resp = serde_json::json!([
            {"contractEntry": {"JsActiveContract": {"createdEvent": {
                "contractId": "00a1",
                "createArgument": {"dso": "dso::1220", "beneficiary": "benef::1220", "amount": "80.0"}
            }}}},
            {"contractEntry": {"JsActiveContract": {"createdEvent": {
                "contractId": "00b2",
                "createArgument": {"dso": "other::1220", "beneficiary": null, "amount": "20.0"}
            }}}}
        ]);
        let got: Vec<_> = parse_active_coupons(&resp)
            .into_iter()
            .map(|c| (c.contract_id, c.dso, c.beneficiary, c.amount))
            .collect();
        let want = vec![
            (
                "00a1".to_string(),
                "dso::1220".to_string(),
                Some("benef::1220".to_string()),
                "80.0".to_string(),
            ),
            (
                "00b2".to_string(),
                "other::1220".to_string(),
                None,
                "20.0".to_string(),
            ),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn split_ok_accepts_four_to_one() {
        assert!(split_ok(80.0, 20.0, 0.01));
        assert!(!split_ok(50.0, 50.0, 0.01));
    }

    #[test]
    fn browser_acs_body_takes_only_a_json_array() {
        let entry =
            r#"{"contractEntry":{"JsActiveContract":{"createdEvent":{"contractId":"00a1"}}}}"#;
        let array = browser_acs_body(&format!("[{entry},{entry}]")).unwrap();
        assert_eq!(array.as_array().unwrap().len(), 2);
        assert!(
            browser_acs_body("[]")
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );

        // normalize_acs_body takes these, but the browser refuses them.
        for body in [
            format!("{entry}\n{entry}\n"),
            entry.to_owned(),
            String::new(),
        ] {
            assert!(normalize_acs_body(&body).is_ok());
            assert!(browser_acs_body(&body).is_err(), "{body:?}");
        }
    }

    #[test]
    fn normalize_acs_body_handles_array_and_ndjson() {
        let entry = r#"{"contractEntry":{"JsActiveContract":{"createdEvent":{"contractId":"00a1","createArgument":{"dso":"d::1","beneficiary":"b::1","amount":"80.0"}}}}}"#;
        // JSON array form
        let arr = format!("[{entry}]");
        let v = normalize_acs_body(&arr).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        // newline-delimited form (two objects, one blank line)
        let ndjson = format!("{entry}\n\n{entry}\n");
        let v = normalize_acs_body(&ndjson).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
        // both parse into the same shape parse_active_coupons expects
        assert_eq!(parse_active_coupons(&v).len(), 2);
        // empty / whitespace-only body normalizes to an empty array
        assert!(
            normalize_acs_body("")
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            normalize_acs_body("  \n ")
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
