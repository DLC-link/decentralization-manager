//! Governance read endpoints: confirmations, proposals, state and known members.

use std::collections::HashSet;

use actix_web::{HttpRequest, HttpResponse, Responder, get, web};
use anyhow::Context;
use base64::Engine;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::server::ledger_paging::AcsCursor;

use crate::server::handlers::token_standard::GovernanceQuery;
use crate::{
    canton_id::CantonId,
    config::NetworkConfig,
    db::{rows::GovernanceMediatorTimeoutRow, schema::SchemaRead},
    error::Result,
    noise::{Message, MessageType, NoiseKeypair, parse_public_key, send_noise_message},
    server::{
        AppState,
        middleware::require_admin,
        queries::{
            ExpireTimeouts, GovernanceQueue, apply_hidden, get_governance_confirmations,
            get_governance_state as query_governance_state, mark_stuck,
        },
        types::{
            DomainGovernanceAction, ErrorResponse, GovernanceResponse, GovernanceStateResponse,
            KnownMember, KnownMembersResponse, ProposalsPageResponse,
        },
    },
};

use super::credentials::{get_member_party_id, get_party_threshold, get_party_token, packages};
// The feed tests use test helpers from the other endpoint groups.
#[cfg(test)]
use super::{
    credentials::get_party_credentials_tests, hiding::hiding_tests, metrics::action_metrics_tests,
    write::mediator_timeout_tests,
};

// ============================================================================
// Read Endpoints
// ============================================================================

/// Drop each proposal's full payload from a confirmations response.
///
/// v1 lets every authenticated caller read any party on the node. Only an
/// admin may confirm or execute, so only an admin needs every field of what
/// they would sign. The summary fields stay for everyone.
fn withhold_payloads(domain_actions: &mut [DomainGovernanceAction]) {
    for action in domain_actions {
        action.proposal_payload = None;
        action.proposal_template_id = None;
    }
}

/// Query parameters for `GET /governance/confirmations`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ConfirmationsQuery {
    pub party_id: CantonId,
    /// Proposals read from the ledger per request. Defaults to 25.
    #[serde(default)]
    pub limit: Option<usize>,
    /// `next_cursor` from the previous batch. Absent starts at the top.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Also return the actions hidden on this node, marked `hidden`.
    #[serde(default)]
    pub include_hidden: bool,
}

/// This node's evidence of what cannot be archived, and what it hid.
async fn read_archival_state(
    db: &SqlitePool,
    party_id: &CantonId,
) -> Result<(ExpireTimeouts, HashSet<String>)> {
    let timeouts = expire_timeouts(
        db.get_mediator_timeouts(party_id)
            .await
            .context("Failed to read governance mediator timeouts")?,
    );
    let hidden = db
        .get_hidden_confirmations(party_id)
        .await
        .context("Failed to read hidden governance confirmations")?
        .into_iter()
        .map(|row| row.contract_id)
        .collect();
    Ok((timeouts, hidden))
}

/// This node's evidence and hidden confirmations for `party_id`. Both come
/// from this node's database. When a read fails, the list goes out with no
/// marks and nothing hidden: showing a hidden action beats an empty list. The
/// error stays in the log, not in the response.
async fn archival_state(db: &SqlitePool, party_id: &CantonId) -> (ExpireTimeouts, HashSet<String>) {
    read_archival_state(db, party_id).await.unwrap_or_else(|e| {
        tracing::error!(%party_id, "Listing governance actions without local marks: {e:#}");
        (ExpireTimeouts::new(), HashSet::new())
    })
}

/// Mark the actions that cannot be archived, then apply this node's hidden
/// confirmations to them.
fn apply_archival_state(
    queue: &mut GovernanceQueue,
    timeouts: &ExpireTimeouts,
    hidden: &HashSet<String>,
    include_hidden: bool,
) {
    // A capped read may have missed a live confirmation, so it marks
    // nothing. Its orphans then stay out, as on `main`.
    let no_timeouts = ExpireTimeouts::new();
    let timeouts = if queue.confirmations_capped {
        &no_timeouts
    } else {
        timeouts
    };
    mark_stuck(
        &mut queue.actions,
        &mut queue.domain_actions,
        timeouts,
        chrono::Utc::now().timestamp(),
    );
    apply_hidden(
        &mut queue.actions,
        &mut queue.domain_actions,
        hidden,
        include_hidden,
    );
}

/// Get governance confirmations with parsed actions
///
/// An action hidden on this node is left out unless `include_hidden` is
/// set.
#[utoipa::path(
    tag = "Governance",
    params(ConfirmationsQuery),
    responses(
        (status = 200, description = "Governance confirmations", body = GovernanceResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/governance/confirmations")]
pub async fn get_governance(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    query: web::Query<ConfirmationsQuery>,
) -> impl Responder {
    let party_id = &query.party_id;
    let may_act = require_admin(&http_req, data.admin_role.as_deref()).is_ok();

    let token = get_party_token(&data, party_id).await;

    let member_party_id = get_member_party_id(&data, party_id).await;
    let packages = packages();

    // Pull `(rules_contract_id, threshold)` off the active GovernanceRules /
    // rules contract. The Daml `ExecuteGovernanceAction`
    // choice gates on THIS threshold ("Enough member confirmations to
    // execute action") — not the decentralized-namespace topology
    // threshold, which is a separate value used for signing
    // PartyToParticipant updates. Falling back to the DNS threshold for
    // historical compatibility only when the gov state isn't reachable.
    let gov_state =
        match query_governance_state(&data.config, party_id, token.clone(), &packages).await {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!("Failed to fetch active rules contract: {e}");
                None
            }
        };
    let threshold = match &gov_state {
        Some(state) => state.threshold as usize,
        None => get_party_threshold(&data, party_id).await.unwrap_or(2),
    };

    let batch = query.limit.unwrap_or(25).clamp(1, 200);
    let from = match &query.cursor {
        Some(raw) if !raw.is_empty() => decode_cursor(raw),
        _ => None,
    };

    let (timeouts, hidden) = archival_state(&data.db, party_id).await;
    let none_left_out = HashSet::new();
    let left_out = if query.include_hidden {
        &none_left_out
    } else {
        &hidden
    };

    match get_governance_confirmations(
        &data.config,
        party_id,
        threshold,
        gov_state.as_ref(),
        token,
        &packages,
        batch,
        from,
        &timeouts,
        left_out,
    )
    .await
    {
        // A read that left cards out would show as a shorter list with no
        // warning. Answer it as the failed read it is.
        Ok(GovernanceQueue {
            complete: false, ..
        }) => HttpResponse::InternalServerError().json(ErrorResponse {
            error: FEED_READ_FAILED.to_string(),
        }),
        Ok(mut queue) => {
            apply_archival_state(&mut queue, &timeouts, &hidden, query.include_hidden);
            let GovernanceQueue {
                actions,
                mut domain_actions,
                next_cursor,
                ..
            } = queue;
            if !may_act {
                withhold_payloads(&mut domain_actions);
            }
            HttpResponse::Ok().json(GovernanceResponse {
                actions,
                next_cursor: next_cursor.as_ref().and_then(encode_cursor),
                domain_actions,
                threshold,
                member_party_id,
                rules_contract_id: gov_state.as_ref().map(|state| state.contract_id.clone()),
                gov_core_out_of_date: gov_state.as_ref().is_some_and(|state| state.out_of_date),
                gov_core_package_ref: gov_state.and_then(|state| state.package_ref),
            })
        }
        Err(e) => {
            tracing::error!("Failed to fetch governance confirmations: {e:#}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: FEED_READ_FAILED.to_string(),
            })
        }
    }
}

/// The answer to a confirmations read that failed. The cause, which can
/// name an address, goes to the server log only.
const FEED_READ_FAILED: &str =
    "Failed to fetch governance confirmations: a ledger read failed. See the DecMan server log.";

/// Get governance state (GovernanceRules contract state)
/// Query parameters for the paged proposals feed.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ProposalsQuery {
    pub party_id: CantonId,
    /// Proposals per batch. Defaults to 50, capped at 200.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Opaque `next_cursor` from the previous batch. Absent starts at the top.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Default and ceiling for one batch. The ceiling is what keeps a client from
/// asking for a party's whole proposal history in one request (#424).
const PROPOSALS_BATCH_DEFAULT: usize = 50;
const PROPOSALS_BATCH_MAX: usize = 200;

/// The stored expire timeouts as the parties each one named. A row whose
/// list does not decode names nobody, so it marks nothing.
fn expire_timeouts(rows: Vec<GovernanceMediatorTimeoutRow>) -> ExpireTimeouts {
    rows.into_iter()
        .map(|row| {
            let unresponsive = serde_json::from_str(&row.unresponsive).unwrap_or_else(|e| {
                tracing::warn!(
                    contract_id = row.contract_id,
                    "Unreadable expire timeout: {e}"
                );
                HashSet::new()
            });
            (row.contract_id, unresponsive)
        })
        .collect()
}

fn encode_cursor(cursor: &AcsCursor) -> Option<String> {
    serde_json::to_vec(cursor)
        .ok()
        .map(|bytes| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_cursor(raw: &str) -> Option<AcsCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// One batch of a party's open proposals.
///
/// Paged because a party can hold tens of thousands: reading them all in one
/// request either times out or exhausts the node (#424). Carries no
/// confirmation counts — resolving those means reading every
/// `GovernanceConfirmation`, which is the same unbounded scan.
#[utoipa::path(
    tag = "Governance",
    params(ProposalsQuery),
    responses(
        (status = 200, description = "A batch of proposals", body = ProposalsPageResponse),
        (status = 400, description = "Malformed cursor", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/governance/proposals")]
pub async fn get_proposals_page(
    data: web::Data<AppState>,
    query: web::Query<ProposalsQuery>,
) -> impl Responder {
    let party_id = &query.party_id;
    let limit = query
        .limit
        .unwrap_or(PROPOSALS_BATCH_DEFAULT)
        .clamp(1, PROPOSALS_BATCH_MAX);

    let cursor = match &query.cursor {
        Some(raw) if !raw.is_empty() => match decode_cursor(raw) {
            Some(c) => Some(c),
            None => {
                return HttpResponse::BadRequest().json(ErrorResponse {
                    error: "cursor is not one this endpoint issued".to_string(),
                });
            }
        },
        _ => None,
    };

    let token = get_party_token(&data, party_id).await;
    let packages = packages();

    // One contract, so cheap next to the batch. Lets a card render
    // "n of threshold" without the client fetching the rules separately.
    let threshold = query_governance_state(&data.config, party_id, token.clone(), &packages)
        .await
        .ok()
        .flatten()
        .map(|state| state.threshold.max(0) as usize)
        .unwrap_or(0);

    match crate::server::queries::page_proposal_summaries(
        &data.config,
        party_id,
        token,
        &packages,
        limit,
        cursor,
    )
    .await
    {
        Ok((proposals, next)) => HttpResponse::Ok().json(ProposalsPageResponse {
            proposals,
            threshold,
            next_cursor: next.as_ref().and_then(encode_cursor),
        }),
        Err(e) => {
            tracing::error!(%party_id, "Failed to read a proposals batch: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to read proposals: {e}"),
            })
        }
    }
}

#[utoipa::path(
    tag = "Governance",
    params(GovernanceQuery),
    responses(
        (status = 200, description = "Governance state", body = GovernanceStateResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/governance/state")]
pub async fn get_governance_state(
    data: web::Data<AppState>,
    query: web::Query<GovernanceQuery>,
) -> impl Responder {
    let party_id = &query.party_id;

    let token = get_party_token(&data, party_id).await;
    let packages = packages();

    match query_governance_state(&data.config, party_id, token, &packages).await {
        Ok(state) => HttpResponse::Ok().json(GovernanceStateResponse { state }),
        Err(e) => {
            tracing::error!("Failed to fetch governance state: {e}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch governance state: {e}"),
            })
        }
    }
}

#[utoipa::path(
    tag = "Governance",
    params(GovernanceQuery),
    responses(
        (status = 200, description = "Member parties known to each participant", body = KnownMembersResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[get("/governance/known-members")]
pub async fn get_known_members(
    data: web::Data<AppState>,
    query: web::Query<GovernanceQuery>,
) -> impl Responder {
    match collect_known_members(&data, &query.party_id).await {
        Ok(members) => HttpResponse::Ok().json(KnownMembersResponse { members }),
        Err(e) => {
            tracing::error!("Failed to collect known members: {e:#}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to collect known members: {e}"),
            })
        }
    }
}

async fn collect_known_members(
    data: &web::Data<AppState>,
    dec_party_id: &CantonId,
) -> Result<Vec<KnownMember>> {
    let dec_party_str = dec_party_id.to_string();
    let network_config = NetworkConfig::from_peers(data.db.get_all_peers().await?);
    let keypair = NoiseKeypair::from_file(&data.config.key_file_path()).await?;
    let self_id = data.config.participant_id();
    let identity_bytes = self_id.to_string();
    let request = Message::new(
        MessageType::RequestMemberParty,
        dec_party_str.as_bytes().to_vec(),
    );

    let mut out = Vec::new();

    {
        let creds = data.party_credentials.read().await;
        let self_member = creds
            .iter()
            .find(|c| c.dec_party_id == *dec_party_id)
            .map(|c| c.member_party_id.clone());
        out.push(KnownMember {
            participant_uid: self_id.clone(),
            member_party_id: self_member,
        });
    }

    for peer in &network_config.peers {
        if peer.participant_id == *self_id {
            continue;
        }
        if peer.public_key.is_empty() {
            out.push(KnownMember {
                participant_uid: peer.participant_id.clone(),
                member_party_id: None,
            });
            continue;
        }
        let peer_pub_key = match parse_public_key(&peer.public_key) {
            Ok(pk) => pk,
            Err(e) => {
                tracing::warn!(
                    "Skipping member-party query to {pid}: invalid public key: {e}",
                    pid = peer.participant_id,
                );
                out.push(KnownMember {
                    participant_uid: peer.participant_id.clone(),
                    member_party_id: None,
                });
                continue;
            }
        };

        let psk = keypair.derive_psk(&peer_pub_key);
        let response = match send_noise_message(
            &peer.address,
            peer.port,
            &psk,
            identity_bytes.as_bytes(),
            &request,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    "Failed to query member party from {pid}: {e}",
                    pid = peer.participant_id,
                );
                out.push(KnownMember {
                    participant_uid: peer.participant_id.clone(),
                    member_party_id: None,
                });
                continue;
            }
        };

        let member_party = match Message::from_bytes(&response) {
            Ok(msg) if msg.msg_type == MessageType::MemberPartyResponse => {
                String::from_utf8(msg.payload)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| CantonId::parse(&s).ok())
            }
            _ => None,
        };
        out.push(KnownMember {
            participant_uid: peer.participant_id.clone(),
            member_party_id: member_party,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withholding_drops_the_payload_and_keeps_the_summary() -> anyhow::Result<()> {
        let mut actions: Vec<DomainGovernanceAction> =
            vec![serde_json::from_value(serde_json::json!({
                "proposal_cid": "00proposal",
                "action_label": "GenericVote",
                "description": "vote on it",
                "confirmations": [],
                "confirmation_count": 0,
                "executable_confirmation_cids": [],
                "can_execute": false,
                "proposal_template_id": "pkg:Governance.GenericVote:GenericVoteProposal",
                "proposal_payload": {"description": "vote on it", "secret": "x"},
            }))?];

        withhold_payloads(&mut actions);

        let wire = serde_json::to_value(&actions[0])?;
        assert!(wire.get("proposal_payload").is_none(), "{wire}");
        assert!(wire.get("proposal_template_id").is_none(), "{wire}");
        assert_eq!(wire["description"], "vote on it");
        assert_eq!(wire["proposal_cid"], "00proposal");
        Ok(())
    }

    /// The next batch resumes at the offset and page token of the cursor that
    /// the last batch issued. The cursor travels in a query string, so it
    /// must be URL safe. A string the feed did not issue is no cursor.
    #[test]
    fn a_cursor_round_trips_and_a_foreign_string_is_no_cursor() -> anyhow::Result<()> {
        use anyhow::Context;

        let issued = AcsCursor {
            offset: 42,
            page_token: vec![0xfb, 0xff, 0x00, 0x3e, 0x3f],
        };
        let encoded = encode_cursor(&issued).context("the cursor does not encode")?;
        assert!(
            encoded
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "{encoded} is not URL safe"
        );
        let decoded = decode_cursor(&encoded).context("the issued cursor does not decode")?;
        assert_eq!(decoded.offset, issued.offset);
        assert_eq!(decoded.page_token, issued.page_token);

        let missing_token =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"offset":42}"#);
        for foreign in ["not a cursor", "e30", missing_token.as_str()] {
            assert!(decode_cursor(foreign).is_none(), "{foreign} decoded");
        }
        Ok(())
    }

    /// A cursor the feed did not issue gets a 400 before any ledger read.
    #[actix_web::test]
    async fn the_proposals_feed_refuses_a_cursor_it_did_not_issue() -> anyhow::Result<()> {
        use actix_web::{App, http::StatusCode, test as actix_test};

        let app = actix_test::init_service(
            App::new()
                .app_data(AppState::for_test(None).await?)
                .service(get_proposals_page),
        )
        .await;
        let party = format!("dec-party::1220{}", "ab".repeat(32));
        let request = actix_test::TestRequest::get()
            .uri(&format!(
                "/governance/proposals?party_id={party}&cursor=e30"
            ))
            .to_request();

        let response = actix_test::call_service(&app, request).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        Ok(())
    }
}

/// `GET /governance/confirmations` read against a participant's ACS.
#[cfg(test)]
mod confirmations_feed_tests {
    use std::{
        convert::Infallible,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use actix_web::{
        App,
        http::{StatusCode, header::AUTHORIZATION},
        test as actix_test,
    };
    use canton_proto_rs::com::daml::ledger::api::v2::{
        ActiveContract, CreatedEvent, GenMap, GetActiveContractsPageRequest,
        GetActiveContractsPageResponse, GetActiveContractsResponse, GetLedgerEndRequest,
        GetLedgerEndResponse, Identifier, Record, RecordField, Value,
        cumulative_filter::IdentifierFilter, gen_map, get_active_contracts_response::ContractEntry,
        value,
    };
    use serde_json::json;
    use sqlx::SqlitePool;
    use tonic::{
        body::Body,
        codegen::{BoxFuture, Context as TaskContext, Poll, Service, http},
        server::NamedService,
        transport::{Server, server::TcpIncoming},
    };

    use super::super::hiding::{hide_confirmations, unhide_confirmations};
    use super::*;
    use crate::{
        auth::{MockAuthRegistry, WorkflowAuth},
        db::{MIGRATOR, schema::SchemaWrite},
        server::{ledger_rejection::fixtures, middleware::AuthMiddleware, types::ActionType},
        signing::fake_admin_api::unary,
    };

    /// The Ledger API state service of a participant whose ACS holds
    /// `contracts`. A page read returns, in one page, every contract whose
    /// template matches a template filter of the request. An interface read,
    /// such as the one for proposals, returns `proposals`, a page of the
    /// requested size at a time, and `proposal_reads` counts those reads. A
    /// read of the `missing` template fails the way Canton fails it when the
    /// package is uploaded but lacks the template. A read of the `refused`
    /// template fails with a permission error. Each proposal read after the
    /// first `proposal_reads_served` fails the same way.
    #[derive(Clone, Default)]
    struct AcsLedger {
        contracts: Arc<Vec<CreatedEvent>>,
        missing: Option<&'static str>,
        proposals: Arc<Vec<CreatedEvent>>,
        proposal_reads: Arc<AtomicUsize>,
        proposal_reads_served: Option<usize>,
        refused: Option<&'static str>,
    }

    impl AcsLedger {
        /// Serves the ledger on a free local port and returns the port.
        fn serve(&self) -> Result<u16> {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
            let port = incoming.local_addr()?.port();
            tokio::spawn(
                Server::builder()
                    .add_service(self.clone())
                    .serve_with_incoming(incoming),
            );
            Ok(port)
        }

        fn page(
            &self,
            request: &GetActiveContractsPageRequest,
        ) -> std::result::Result<GetActiveContractsPageResponse, tonic::Status> {
            let wanted: Vec<(&str, &str)> = request
                .event_format
                .iter()
                .flat_map(|format| format.filters_by_party.values())
                .flat_map(|filters| &filters.cumulative)
                .filter_map(|filter| match &filter.identifier_filter {
                    Some(IdentifierFilter::TemplateFilter(t)) => t.template_id.as_ref(),
                    _ => None,
                })
                .map(|id| (id.module_name.as_str(), id.entity_name.as_str()))
                .collect();
            if let Some(missing) = self.missing.filter(|m| wanted.iter().any(|w| w.1 == *m)) {
                return Err(tonic::Status::invalid_argument(format!(
                    "NO_TEMPLATES_FOR_PACKAGE_NAME_AND_QUALIFIED_NAME(8,0): no template {missing}"
                )));
            }
            if let Some(refused) = self.refused.filter(|r| wanted.iter().any(|w| w.1 == *r)) {
                return Err(tonic::Status::permission_denied(format!(
                    "PERMISSION_DENIED(7,0): cannot read {refused} at ledger.internal:5001"
                )));
            }
            let reads_proposals = request
                .event_format
                .iter()
                .flat_map(|format| format.filters_by_party.values())
                .flat_map(|filters| &filters.cumulative)
                .any(|filter| {
                    matches!(
                        filter.identifier_filter,
                        Some(IdentifierFilter::InterfaceFilter(_))
                    )
                });
            if reads_proposals {
                let read = self.proposal_reads.fetch_add(1, Ordering::SeqCst) + 1;
                if self
                    .proposal_reads_served
                    .is_some_and(|served| read > served)
                {
                    return Err(tonic::Status::permission_denied(
                        "PERMISSION_DENIED(7,0): cannot read the proposals at ledger.internal:5001",
                    ));
                }
                return Ok(self.proposal_page(request));
            }
            let active_contracts = self
                .contracts
                .iter()
                .filter(|c| {
                    c.template_id.as_ref().is_some_and(|t| {
                        wanted.contains(&(t.module_name.as_str(), t.entity_name.as_str()))
                    })
                })
                .map(|c| GetActiveContractsResponse {
                    contract_entry: Some(ContractEntry::ActiveContract(ActiveContract {
                        created_event: Some(c.clone()),
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .collect();
            Ok(GetActiveContractsPageResponse {
                active_contracts,
                active_at_offset: 1,
                next_page_token: None,
            })
        }

        /// The page of `proposals` that `request` asks for. The page token is
        /// the index of its first proposal.
        fn proposal_page(
            &self,
            request: &GetActiveContractsPageRequest,
        ) -> GetActiveContractsPageResponse {
            let start = request
                .page_token
                .as_deref()
                .and_then(|token| std::str::from_utf8(token).ok()?.parse().ok())
                .unwrap_or(0usize);
            let size = request.max_page_size.unwrap_or(1).max(1) as usize;
            let end = (start + size).min(self.proposals.len());
            GetActiveContractsPageResponse {
                active_contracts: self.proposals[start..end]
                    .iter()
                    .map(|c| GetActiveContractsResponse {
                        contract_entry: Some(ContractEntry::ActiveContract(ActiveContract {
                            created_event: Some(c.clone()),
                            ..Default::default()
                        })),
                        ..Default::default()
                    })
                    .collect(),
                active_at_offset: 1,
                next_page_token: (end < self.proposals.len()).then(|| end.to_string().into_bytes()),
            }
        }
    }

    impl Service<http::Request<Body>> for AcsLedger {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Infallible>;

        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
            let ledger = self.clone();
            Box::pin(async move {
                let path = request.uri().path().to_string();
                Ok(match path.strip_prefix(&format!("/{}/", Self::NAME)) {
                    Some("GetLedgerEnd") => {
                        unary(request, |_: GetLedgerEndRequest| {
                            Ok(GetLedgerEndResponse {
                                offset: 1,
                                ..Default::default()
                            })
                        })
                        .await
                    }
                    Some("GetActiveContractsPage") => {
                        unary(request, move |r: GetActiveContractsPageRequest| {
                            ledger.page(&r)
                        })
                        .await
                    }
                    _ => tonic::Status::unimplemented("").into_http(),
                })
            })
        }
    }

    impl NamedService for AcsLedger {
        const NAME: &'static str = "com.daml.ledger.api.v2.StateService";
    }

    fn id(name: &str, byte: &str) -> CantonId {
        CantonId::parse(&format!("{name}::1220{}", byte.repeat(32))).expect("valid party")
    }

    fn field(label: &str, sum: value::Sum) -> RecordField {
        RecordField {
            label: label.to_string(),
            value: Some(Value { sum: Some(sum) }),
        }
    }

    fn contract(
        contract_id: &str,
        module: &str,
        entity: &str,
        fields: Vec<RecordField>,
    ) -> CreatedEvent {
        CreatedEvent {
            contract_id: contract_id.to_string(),
            template_id: Some(Identifier {
                package_id: "00pkg".to_string(),
                module_name: module.to_string(),
                entity_name: entity.to_string(),
            }),
            create_arguments: Some(Record {
                record_id: None,
                fields,
            }),
            ..Default::default()
        }
    }

    /// The `GovernanceRules` contract of `party`, with `members`.
    fn rules(party: &CantonId, members: &[&CantonId]) -> CreatedEvent {
        let members = GenMap {
            entries: members
                .iter()
                .map(|member| gen_map::Entry {
                    key: Some(Value {
                        sum: Some(value::Sum::Party(member.to_string())),
                    }),
                    value: Some(Value {
                        sum: Some(value::Sum::Unit(())),
                    }),
                })
                .collect(),
        };
        contract(
            "00rules",
            "Governance.Rules",
            "GovernanceRules",
            vec![
                field("governanceParty", value::Sum::Party(party.to_string())),
                field("members", value::Sum::GenMap(members)),
                field("threshold", value::Sum::Int64(2)),
            ],
        )
    }

    /// A self-action confirmation by `confirmer` that expires at `expires_at`
    /// (Unix seconds).
    fn self_confirmation(
        contract_id: &str,
        action: &ActionType,
        confirmer: &CantonId,
        expires_at: i64,
    ) -> Result<CreatedEvent> {
        let action = action
            .to_self_proto()?
            .sum
            .context("an action has a value")?;
        Ok(contract(
            contract_id,
            "Governance.Rules",
            "GovernanceSelfConfirmation",
            vec![
                field("action", action),
                field("confirmer", value::Sum::Party(confirmer.to_string())),
                field("expiresAt", value::Sum::Timestamp(expires_at * 1_000_000)),
            ],
        ))
    }

    /// A confirmation by `confirmer` of the proposal `proposal_cid`.
    fn domain_confirmation(
        contract_id: &str,
        proposal_cid: &str,
        confirmer: &CantonId,
        expires_at: i64,
    ) -> CreatedEvent {
        contract(
            contract_id,
            "Governance.Confirmation",
            "GovernanceConfirmation",
            vec![
                field(
                    "actionProposalCid",
                    value::Sum::ContractId(proposal_cid.to_string()),
                ),
                field("actionLabel", value::Sum::Text("GenericVote".to_string())),
                field("confirmer", value::Sum::Party(confirmer.to_string())),
                field("expiresAt", value::Sum::Timestamp(expires_at * 1_000_000)),
            ],
        )
    }

    /// Mock credentials, and the Ledger API at `ledger_port`.
    async fn state(pool: SqlitePool, ledger_port: u16) -> Result<web::Data<AppState>> {
        let mut state = AppState::for_test_on(None, pool).into_inner();
        Arc::get_mut(&mut state)
            .context("a fresh test state has one owner")?
            .config
            .canton
            .ledger_api_port = ledger_port;
        let mock = MockAuthRegistry::new(state.party_credentials.clone());
        *state.auth.write().await = Some(WorkflowAuth::Mock(Arc::new(mock)));
        Ok(web::Data::from(state))
    }

    /// The feed of `party` against `ledger`.
    async fn feed(
        pool: &SqlitePool,
        ledger: &AcsLedger,
        party: &CantonId,
    ) -> Result<serde_json::Value> {
        feed_with(pool, ledger, party, "").await
    }

    /// The feed of `party` against `ledger`, read as an admin, with `extra`
    /// appended to the query string.
    async fn feed_with(
        pool: &SqlitePool,
        ledger: &AcsLedger,
        party: &CantonId,
        extra: &str,
    ) -> Result<serde_json::Value> {
        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool.clone(), ledger.serve()?).await?)
                .wrap(AuthMiddleware)
                .service(get_governance),
        )
        .await;
        let request = actix_test::TestRequest::get()
            .uri(&format!(
                "/governance/confirmations?party_id={party}{extra}"
            ))
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .to_request();
        let response = actix_test::call_service(&app, request).await;
        anyhow::ensure!(
            response.status() == StatusCode::OK,
            "the feed answered {}",
            response.status()
        );
        Ok(actix_test::read_body_json(response).await)
    }

    /// The entry of `list` that holds the confirmation `contract_id`.
    fn holding<'a>(
        list: &'a serde_json::Value,
        contract_id: &str,
    ) -> Result<&'a serde_json::Value> {
        list.as_array()
            .context("not a list")?
            .iter()
            .find(|action| action["confirmations"][0]["contract_id"] == contract_id)
            .with_context(|| format!("no action holds {contract_id}"))
    }

    /// Whether any entry of `list` holds the confirmation `contract_id`.
    fn lists(list: &serde_json::Value, contract_id: &str) -> bool {
        list.as_array().is_some_and(|actions| {
            actions.iter().any(|action| {
                action["confirmations"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|c| c["contract_id"] == contract_id))
            })
        })
    }

    /// Posts `confirmation_cids` of `party` to `uri`, the hide or the unhide
    /// route, as an admin.
    async fn post_ids(
        pool: &SqlitePool,
        uri: &str,
        party: &CantonId,
        confirmation_cids: &[&str],
    ) -> Result<StatusCode> {
        let data = AppState::for_test_on(None, pool.clone());
        super::hiding_tests::serve(&data, party).await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(data)
                .wrap(AuthMiddleware)
                .service(hide_confirmations)
                .service(unhide_confirmations),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri(uri)
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .set_json(json!({ "party_id": party, "confirmation_cids": confirmation_cids }))
            .to_request();
        Ok(actix_test::call_service(&app, request).await.status())
    }

    /// A hidden orphan that the feed leaves out anyway starts no scan of the
    /// active proposal ids. A read with `include_hidden` lists it, so that
    /// read scans. So does a read with another marked orphan that is shown.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hidden_orphan_starts_no_proposal_scan(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        for cid in ["00dom-hidden", "00dom-shown"] {
            pool.record_mediator_timeout(&party, cid, &[member.to_string()])
                .await?;
        }
        pool.hide_confirmations(&party, &["00dom-hidden".to_string()], "admin")
            .await?;
        // The first page reads the proposals once. A scan reads them again.
        for (shown, extra, reads, hidden_listed) in [
            (false, "", 1, false),
            (false, "&include_hidden=true", 2, true),
            (true, "", 2, false),
        ] {
            let mut contracts = vec![
                rules(&party, &[&member]),
                domain_confirmation("00dom-hidden", "00gone", &member, expired),
            ];
            if shown {
                contracts.push(domain_confirmation(
                    "00dom-shown",
                    "00gone-b",
                    &member,
                    expired,
                ));
            }
            let ledger = AcsLedger {
                contracts: Arc::new(contracts),
                proposals: Arc::new(
                    ["00p1", "00p2", "00p3"]
                        .iter()
                        .map(|cid| proposal(cid, &party, &member))
                        .collect(),
                ),
                ..AcsLedger::default()
            };

            let body = feed_with(&pool, &ledger, &party, &format!("&limit=2{extra}")).await?;

            let case = format!("shown: {shown}, query: {extra}");
            assert_eq!(
                ledger.proposal_reads.load(Ordering::SeqCst),
                reads,
                "{case}"
            );
            assert_eq!(
                lists(&body["domain_actions"], "00dom-hidden"),
                hidden_listed,
                "{case}: {body}"
            );
            assert_eq!(
                lists(&body["domain_actions"], "00dom-shown"),
                shown,
                "{case}: {body}"
            );
        }
        Ok(())
    }

    /// A hide records the confirmations the feed lists: each party's newest
    /// one. An older confirmation from the same party stays unrecorded. The
    /// orphan is still hidden, so it must still start no scan.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hidden_orphan_with_an_older_confirmation_starts_no_scan(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        let mut older = domain_confirmation("00dom-older", "00gone", &member, expired - 60);
        older.created_at = Some(prost_types::Timestamp {
            seconds: 100,
            nanos: 0,
        });
        let mut newer = domain_confirmation("00dom-newer", "00gone", &member, expired);
        newer.created_at = Some(prost_types::Timestamp {
            seconds: 200,
            nanos: 0,
        });
        pool.record_mediator_timeout(&party, "00dom-newer", &[member.to_string()])
            .await?;
        pool.hide_confirmations(&party, &["00dom-newer".to_string()], "admin")
            .await?;
        let ledger = AcsLedger {
            contracts: Arc::new(vec![rules(&party, &[&member]), older, newer]),
            proposals: Arc::new(
                ["00p1", "00p2", "00p3"]
                    .iter()
                    .map(|cid| proposal(cid, &party, &member))
                    .collect(),
            ),
            ..AcsLedger::default()
        };

        let body = feed_with(&pool, &ledger, &party, "&limit=2").await?;

        // The first page reads the proposals once. A scan reads them again.
        assert_eq!(ledger.proposal_reads.load(Ordering::SeqCst), 1);
        assert!(!lists(&body["domain_actions"], "00dom-newer"), "{body}");
        Ok(())
    }

    /// Issue #615 asks that an operator can hide an action that cannot be
    /// archived, on this node. The feed then leaves it out, `include_hidden`
    /// brings it back marked, and an unhide or a new confirmation lists it
    /// again. Hiding never removes an action that can still be archived.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hidden_action_stays_hidden_until_unhidden_or_confirmed_again(
        pool: SqlitePool,
    ) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let (former, other_former) = (id("former", "cc"), id("former-b", "dd"));
        let now = chrono::Utc::now().timestamp();
        let stuck_action = ActionType::GovernanceSetThreshold { new_threshold: 3 };
        let contracts = vec![
            rules(&party, &[&member]),
            self_confirmation("00self-former", &stuck_action, &former, now - 3600)?,
            self_confirmation(
                "00self-live",
                &ActionType::GovernanceSetThreshold { new_threshold: 1 },
                &member,
                now + 3600,
            )?,
            domain_confirmation("00dom-former", "00gone", &former, now - 3600),
        ];
        let ledger = AcsLedger {
            contracts: Arc::new(contracts.clone()),
            ..AcsLedger::default()
        };
        // Each expire of a former member's confirmation timed out naming it.
        for (cid, confirmer) in [
            ("00self-former", &former),
            ("00dom-former", &former),
            ("00self-former-b", &other_former),
        ] {
            pool.record_mediator_timeout(&party, cid, &[confirmer.to_string()])
                .await?;
        }
        let all = ["00self-former", "00self-live", "00dom-former"];

        let status = post_ids(&pool, "/governance/hide", &party, &all).await?;
        assert_eq!(status, StatusCode::OK);

        let default = feed(&pool, &ledger, &party).await?;
        assert!(!lists(&default["actions"], "00self-former"), "{default}");
        assert!(
            !lists(&default["domain_actions"], "00dom-former"),
            "{default}"
        );
        let live = holding(&default["actions"], "00self-live")?;
        assert_eq!(live["hidden"], json!(false));

        let with_hidden = feed_with(&pool, &ledger, &party, "&include_hidden=true").await?;
        let hidden = holding(&with_hidden["actions"], "00self-former")?;
        assert_eq!(hidden["hidden"], json!(true));
        assert_eq!(hidden["cannot_be_archived"], json!(true));
        let hidden = holding(&with_hidden["domain_actions"], "00dom-former")?;
        assert_eq!(hidden["hidden"], json!(true));
        let live = holding(&with_hidden["actions"], "00self-live")?;
        assert_eq!(live["hidden"], json!(false));

        // A second former member's confirmation of the same action arrives.
        let mut confirmed_again = contracts.clone();
        confirmed_again.push(self_confirmation(
            "00self-former-b",
            &stuck_action,
            &other_former,
            now - 60,
        )?);
        let ledger_again = AcsLedger {
            contracts: Arc::new(confirmed_again),
            ..AcsLedger::default()
        };
        let again = feed(&pool, &ledger_again, &party).await?;
        let shown = holding(&again["actions"], "00self-former")
            .or_else(|_| holding(&again["actions"], "00self-former-b"))?;
        assert!(lists(&again["actions"], "00self-former-b"), "{again}");
        assert_eq!(shown["hidden"], json!(false));
        assert_eq!(shown["cannot_be_archived"], json!(true));

        let status = post_ids(&pool, "/governance/unhide", &party, &["00dom-former"]).await?;
        assert_eq!(status, StatusCode::OK);

        let unhidden = feed(&pool, &ledger, &party).await?;
        let shown = holding(&unhidden["domain_actions"], "00dom-former")?;
        assert_eq!(shown["hidden"], json!(false));
        assert!(!lists(&unhidden["actions"], "00self-former"), "{unhidden}");
        Ok(())
    }

    /// Issue #615: an action whose expired confirmations all failed their
    /// latest expire with a mediator timeout naming the confirmer is marked as
    /// one that cannot be archived. A former member without such evidence is
    /// not marked: its participant may still be online. The evidence comes
    /// from this party's own timeout records.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_feed_marks_what_cannot_be_archived(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let other_party = id("other", "ef");
        let (member_a, member_b, former) = (
            id("member-a", "aa"),
            id("member-b", "bb"),
            id("former", "cc"),
        );
        let now = chrono::Utc::now().timestamp();
        let (expired, live) = (now - 3600, now + 3600);
        let threshold = |new_threshold| ActionType::GovernanceSetThreshold { new_threshold };
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member_a, &member_b]),
                self_confirmation("00self-former", &threshold(3), &former, expired)?,
                self_confirmation("00self-live", &threshold(1), &member_a, live)?,
                self_confirmation("00self-timeout", &threshold(4), &member_b, expired)?,
                self_confirmation("00self-named-other", &threshold(5), &member_a, expired)?,
                domain_confirmation("00dom-timeout", "00gone-a", &member_a, expired),
                domain_confirmation("00dom-elsewhere", "00gone-b", &member_b, expired),
            ]),
            ..AcsLedger::default()
        };
        pool.record_mediator_timeout(&party, "00self-timeout", &[member_b.to_string()])
            .await?;
        pool.record_mediator_timeout(&party, "00self-named-other", &[member_b.to_string()])
            .await?;
        pool.record_mediator_timeout(&party, "00dom-timeout", &[member_a.to_string()])
            .await?;
        // The same confirmation id timed out for another party only.
        pool.record_mediator_timeout(&other_party, "00dom-elsewhere", &[member_b.to_string()])
            .await?;

        let body = feed(&pool, &ledger, &party).await?;

        for unmarked in ["00self-former", "00self-live", "00self-named-other"] {
            let action = holding(&body["actions"], unmarked)?;
            assert_eq!(
                action["confirmations"][0]["stuck"],
                json!(null),
                "{unmarked}"
            );
            assert_eq!(action["cannot_be_archived"], json!(false), "{unmarked}");
        }
        let timed_out = holding(&body["actions"], "00self-timeout")?;
        assert_eq!(
            timed_out["confirmations"][0]["stuck"],
            json!("participant_unresponsive")
        );
        assert_eq!(timed_out["cannot_be_archived"], json!(true));
        let timed_out = holding(&body["domain_actions"], "00dom-timeout")?;
        assert_eq!(timed_out["orphaned"], json!(true));
        assert_eq!(
            timed_out["confirmations"][0]["stuck"],
            json!("participant_unresponsive")
        );
        assert_eq!(timed_out["cannot_be_archived"], json!(true));
        // An orphan that can still be archived stays out of the list.
        assert!(holding(&body["domain_actions"], "00dom-elsewhere").is_err());
        Ok(())
    }

    /// A proposal created on the ledger for `party`.
    fn proposal(contract_id: &str, party: &CantonId, proposer: &CantonId) -> CreatedEvent {
        contract(
            contract_id,
            "Governance.Proposal",
            "GenericVote",
            vec![
                field("governanceParty", value::Sum::Party(party.to_string())),
                field("proposer", value::Sum::Party(proposer.to_string())),
            ],
        )
    }

    /// #615 asks that an operator can hide an orphan that cannot be archived.
    /// With more than one page of proposals, no single page proves its
    /// proposal gone, so the first page checks every active proposal id. An
    /// orphan that can still be archived stays out, as on one page.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_marked_orphan_is_listed_when_the_proposals_span_pages(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member]),
                domain_confirmation("00dom-marked", "00gone", &member, expired),
                domain_confirmation("00dom-unmarked", "00gone-b", &member, expired),
            ]),
            proposals: Arc::new(
                ["00p1", "00p2", "00p3"]
                    .iter()
                    .map(|cid| proposal(cid, &party, &member))
                    .collect(),
            ),
            ..AcsLedger::default()
        };
        pool.record_mediator_timeout(&party, "00dom-marked", &[member.to_string()])
            .await?;

        let first = feed_with(&pool, &ledger, &party, "&limit=2").await?;

        let cursor = first["next_cursor"]
            .as_str()
            .context("the proposals fit one page")?;
        let marked = holding(&first["domain_actions"], "00dom-marked")?;
        assert_eq!(marked["orphaned"], json!(true));
        assert_eq!(marked["cannot_be_archived"], json!(true));
        assert!(holding(&first["domain_actions"], "00dom-unmarked").is_err());

        let second =
            feed_with(&pool, &ledger, &party, &format!("&limit=2&cursor={cursor}")).await?;
        assert!(holding(&second["domain_actions"], "00dom-marked").is_err());
        assert!(holding(&second["domain_actions"], "00dom-unmarked").is_err());
        Ok(())
    }

    /// The listed action holds each party's newest confirmation only. The
    /// scan must judge an orphan on the same confirmations, or a multi-page
    /// feed would leave out an orphan that one page lists as marked.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_orphan_scan_judges_each_partys_newest_confirmation(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        let mut older = domain_confirmation("00dom-older", "00gone", &member, expired - 60);
        older.created_at = Some(prost_types::Timestamp {
            seconds: 100,
            nanos: 0,
        });
        let mut newer = domain_confirmation("00dom-newer", "00gone", &member, expired);
        newer.created_at = Some(prost_types::Timestamp {
            seconds: 200,
            nanos: 0,
        });
        pool.record_mediator_timeout(&party, "00dom-newer", &[member.to_string()])
            .await?;
        for proposals in [1, 3] {
            let ledger = AcsLedger {
                contracts: Arc::new(vec![
                    rules(&party, &[&member]),
                    older.clone(),
                    newer.clone(),
                ]),
                proposals: Arc::new(
                    (0..proposals)
                        .map(|n| proposal(&format!("00p{n}"), &party, &member))
                        .collect(),
                ),
                ..AcsLedger::default()
            };

            let body = feed_with(&pool, &ledger, &party, "&limit=2").await?;

            let action = holding(&body["domain_actions"], "00dom-newer")
                .with_context(|| format!("{proposals} proposals: {body}"))?;
            assert_eq!(
                action["cannot_be_archived"],
                json!(true),
                "{proposals} proposals"
            );
        }
        Ok(())
    }

    /// The confirmation read stops at 5,000 contracts. A read that reached
    /// that bound may have missed a live confirmation, so it marks nothing and
    /// leaves its orphans out. One contract fewer still marks the orphan.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_capped_confirmation_read_marks_nothing(pool: SqlitePool) -> Result {
        const MAX_CONFIRMATIONS_SCANNED: usize = 5_000;
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        pool.record_mediator_timeout(&party, "00dom-marked", &[member.to_string()])
            .await?;
        for (confirmations, marked) in [
            (MAX_CONFIRMATIONS_SCANNED - 1, true),
            (MAX_CONFIRMATIONS_SCANNED, false),
        ] {
            let mut contracts = vec![
                rules(&party, &[&member]),
                domain_confirmation("00dom-marked", "00gone", &member, expired),
            ];
            contracts.extend((1..confirmations).map(|n| {
                domain_confirmation(
                    &format!("00dom-{n}"),
                    &format!("00gone-{n}"),
                    &member,
                    expired,
                )
            }));
            let ledger = AcsLedger {
                contracts: Arc::new(contracts),
                ..AcsLedger::default()
            };

            let body = feed(&pool, &ledger, &party).await?;

            let listed = holding(&body["domain_actions"], "00dom-marked");
            assert_eq!(listed.is_ok(), marked, "{confirmations} confirmations");
            if let Ok(action) = listed {
                assert_eq!(action["cannot_be_archived"], json!(true));
            }
        }
        Ok(())
    }

    /// The first page scans the active proposal ids for a marked orphan, on
    /// every read while the orphan exists. The scan stops after ten pages of
    /// 1,000 ids. It then leaves the orphan out and logs one warning.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_orphan_scan_stops_after_ten_pages(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        pool.record_mediator_timeout(&party, "00dom-marked", &[member.to_string()])
            .await?;
        // The feed reads one proposal, then the scan reads 1,000 a page.
        for (proposals, listed) in [(10_000, true), (10_001, false)] {
            let ledger = AcsLedger {
                contracts: Arc::new(vec![
                    rules(&party, &[&member]),
                    domain_confirmation("00dom-marked", "00gone", &member, expired),
                ]),
                proposals: Arc::new(
                    (0..proposals)
                        .map(|n| proposal(&format!("00p{n}"), &party, &member))
                        .collect(),
                ),
                ..AcsLedger::default()
            };
            let buffer = super::get_party_credentials_tests::LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(buffer.clone())
                .with_ansi(false)
                .finish();

            let body = {
                let _guard = tracing::subscriber::set_default(subscriber);
                feed_with(&pool, &ledger, &party, "&limit=1").await?
            };

            assert_eq!(
                holding(&body["domain_actions"], "00dom-marked").is_ok(),
                listed,
                "{proposals} proposals: {body}"
            );
            assert_eq!(
                ledger.proposal_reads.load(Ordering::SeqCst),
                11,
                "{proposals} proposals"
            );
            let logs = buffer.captured()?;
            assert_eq!(
                logs.matches("Leaving 1 marked orphans out").count(),
                usize::from(!listed),
                "{proposals} proposals: {logs}"
            );
        }
        Ok(())
    }

    /// A scan that fails cannot tell which marked orphans to list, so it
    /// leaves them all out. The feed answers that as the failed read it is,
    /// not as a shorter list.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_orphan_scan_answers_an_error(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member]),
                domain_confirmation("00dom-marked", "00gone", &member, expired),
            ]),
            proposals: Arc::new(
                ["00p1", "00p2", "00p3"]
                    .iter()
                    .map(|cid| proposal(cid, &party, &member))
                    .collect(),
            ),
            proposal_reads_served: Some(1),
            ..AcsLedger::default()
        };
        pool.record_mediator_timeout(&party, "00dom-marked", &[member.to_string()])
            .await?;
        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool, ledger.serve()?).await?)
                .service(get_governance),
        )
        .await;
        let request = actix_test::TestRequest::get()
            .uri(&format!(
                "/governance/confirmations?party_id={party}&limit=2"
            ))
            .to_request();

        let response = actix_test::call_service(&app, request).await;

        assert_eq!(ledger.proposal_reads.load(Ordering::SeqCst), 2);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        assert_eq!(body["error"], json!(FEED_READ_FAILED));
        Ok(())
    }

    /// A read that leaves confirmations out must not look like a short list.
    /// The answer names the failure, and keeps the ledger's text in the log.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_confirmation_read_answers_an_error(pool: SqlitePool) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let ledger = AcsLedger {
            contracts: Arc::new(vec![rules(&party, &[&member])]),
            refused: Some("GovernanceSelfConfirmation"),
            ..AcsLedger::default()
        };
        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool, ledger.serve()?).await?)
                .service(get_governance),
        )
        .await;
        let request = actix_test::TestRequest::get()
            .uri(&format!("/governance/confirmations?party_id={party}"))
            .to_request();

        let response = actix_test::call_service(&app, request).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        assert_eq!(body["error"], json!(FEED_READ_FAILED));
        Ok(())
    }

    /// A package can be uploaded without one of the governance templates.
    /// The confirmations of the templates it has must still be listed.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_template_missing_from_its_package_does_not_empty_the_feed(
        pool: SqlitePool,
    ) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let expired = chrono::Utc::now().timestamp() - 3600;
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member]),
                domain_confirmation("00dom-timeout", "00gone", &member, expired),
            ]),
            missing: Some("GovernanceSelfConfirmation"),
            ..AcsLedger::default()
        };
        pool.record_mediator_timeout(&party, "00dom-timeout", &[member.to_string()])
            .await?;

        let body = feed(&pool, &ledger, &party).await?;

        let action = holding(&body["domain_actions"], "00dom-timeout")?;
        assert_eq!(action["cannot_be_archived"], json!(true));
        Ok(())
    }

    /// A node without the `GovernableAction` interface has no proposals. The
    /// read is complete, so the pending-governance poller reports no error.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_node_without_the_proposal_interface_reads_a_complete_queue(
        pool: SqlitePool,
    ) -> Result {
        let party = id("dec", "ab");
        let member = id("member-a", "aa");
        let ledger = AcsLedger {
            contracts: Arc::new(vec![rules(&party, &[&member])]),
            ..AcsLedger::default()
        };
        let data = state(pool, ledger.serve()?).await?;
        let mut packages = packages();
        packages.governance_action = None;

        let queue = get_governance_confirmations(
            &data.config,
            &party,
            1,
            None,
            None,
            &packages,
            25,
            None,
            &ExpireTimeouts::new(),
            &HashSet::new(),
        )
        .await?;

        assert!(queue.complete);
        Ok(())
    }

    /// The operator flow of #615 from end to end: an expire times out at the
    /// mediator, which names the confirmer as Canton writes a party id. The
    /// feed then marks the confirmation, and lists the orphan it belongs to.
    /// The other tests store the record directly, so only this one shows that
    /// the stored names match the confirmers the feed reads from the ledger.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_expire_that_times_out_naming_the_confirmer_marks_its_action(
        pool: SqlitePool,
    ) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let party = id("dec", "ab");
        let confirmer = format!("member-a::1220{}", "aa".repeat(32));
        let member = CantonId::parse(&confirmer)?;
        let expired = chrono::Utc::now().timestamp() - 3600;
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member]),
                self_confirmation(
                    "00self",
                    &ActionType::GovernanceSetThreshold { new_threshold: 3 },
                    &member,
                    expired,
                )?,
                domain_confirmation("00dom", "00gone", &member, expired),
            ]),
            ..AcsLedger::default()
        };

        let before = feed(&pool, &ledger, &party).await?;
        assert_eq!(
            holding(&before["actions"], "00self")?["cannot_be_archived"],
            json!(false)
        );
        assert!(
            holding(&before["domain_actions"], "00dom").is_err(),
            "{before}"
        );

        for confirmation_cid in ["00self", "00dom"] {
            let mut offline = super::mediator_timeout_tests::RejectingLedger::new();
            offline.rejection = Some(fixtures::mediator_timeout(&confirmer));
            offline.release.notify_one();
            let (status, error) = super::mediator_timeout_tests::post_to_writes(
                &pool,
                &offline,
                "/governance/expire",
                json!({
                    "party_id": party,
                    "rules_contract_id": "00rules",
                    "confirmation_cid": confirmation_cid,
                }),
            )
            .await?;
            assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");
        }

        let after = feed(&pool, &ledger, &party).await?;
        for (list, cid) in [("actions", "00self"), ("domain_actions", "00dom")] {
            let action = holding(&after[list], cid)?;
            assert_eq!(
                action["confirmations"][0]["stuck"],
                json!("participant_unresponsive"),
                "{cid}"
            );
            assert_eq!(action["cannot_be_archived"], json!(true), "{cid}");
        }
        Ok(())
    }

    /// A hide rests on the latest expire attempt. When a later expire times
    /// out without naming the confirmer, the action may be archivable again,
    /// so the feed must list it although its confirmation is still hidden.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hidden_action_returns_when_a_later_expire_no_longer_names_its_confirmer(
        pool: SqlitePool,
    ) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let party = id("dec", "ab");
        let (member, other) = (id("member-a", "aa"), id("member-b", "bb"));
        let ledger = AcsLedger {
            contracts: Arc::new(vec![
                rules(&party, &[&member, &other]),
                self_confirmation(
                    "00self",
                    &ActionType::GovernanceSetThreshold { new_threshold: 3 },
                    &member,
                    chrono::Utc::now().timestamp() - 3600,
                )?,
            ]),
            ..AcsLedger::default()
        };
        let expire = |unresponsive: &CantonId| {
            let mut ledger = super::mediator_timeout_tests::RejectingLedger::new();
            ledger.rejection = Some(fixtures::mediator_timeout(&unresponsive.to_string()));
            ledger.release.notify_one();
            ledger
        };
        let body = json!({
            "party_id": party,
            "rules_contract_id": "00rules",
            "confirmation_cid": "00self",
        });

        let offline = expire(&member);
        let (status, error) = super::mediator_timeout_tests::post_to_writes(
            &pool,
            &offline,
            "/governance/expire",
            body.clone(),
        )
        .await?;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");
        assert_eq!(
            post_ids(&pool, "/governance/hide", &party, &["00self"]).await?,
            StatusCode::OK
        );
        let hidden = feed(&pool, &ledger, &party).await?;
        assert!(!lists(&hidden["actions"], "00self"), "{hidden}");

        let elsewhere = expire(&other);
        let (status, error) = super::mediator_timeout_tests::post_to_writes(
            &pool,
            &elsewhere,
            "/governance/expire",
            body,
        )
        .await?;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");

        let listed = feed(&pool, &ledger, &party).await?;
        let action = holding(&listed["actions"], "00self")?;
        assert_eq!(action["cannot_be_archived"], json!(false));
        assert_eq!(action["hidden"], json!(false));
        Ok(())
    }
}

#[cfg(test)]
mod archival_state_tests {
    use serde_json::{Value, json};
    use sqlx::SqlitePool;

    use super::*;
    use crate::db::{MIGRATOR, schema::SchemaWrite};

    fn party_id(prefix: &str) -> Result<CantonId> {
        CantonId::parse(&format!("{prefix}::1220{}", "ab".repeat(32)))
    }

    fn self_action(hash: &str, cid: &str, confirmer: &CantonId, expires_at: i64) -> Result<Value> {
        let action = json!({ "type": "governance_set_threshold", "new_threshold": 2 });
        Ok(json!({
            "action_hash": hash,
            "action": action,
            "confirmations": [{
                "contract_id": cid,
                "action": action,
                "confirming_party": confirmer,
                "created_at": 1,
                "expires_at": expires_at,
            }],
            "confirmation_count": 1,
            "executable_confirmation_cids": [],
            "can_execute": false,
        }))
    }

    /// A self action from a former member that expired, and a live one from a
    /// current member. Only the first cannot be archived, once its expire
    /// timed out naming the former member.
    fn queue() -> Result<GovernanceQueue> {
        let now = chrono::Utc::now().timestamp();
        let (member, former) = (party_id("member")?, party_id("former")?);
        let actions = vec![
            serde_json::from_value(self_action("stuck", "00stuck", &former, now - 60)?)?,
            serde_json::from_value(self_action("live", "00live", &member, now + 3600)?)?,
        ];
        Ok(GovernanceQueue {
            actions,
            domain_actions: vec![],
            next_cursor: None,
            complete: true,
            confirmations_capped: false,
        })
    }

    /// Records that the expire of `00stuck` timed out naming the former member.
    async fn record_the_stuck_timeout(pool: &SqlitePool) -> Result {
        let former = party_id("former")?.to_string();
        pool.record_mediator_timeout(&party_id("dec")?, "00stuck", &[former])
            .await
    }

    /// The action hashes the confirmations list returns, each with its
    /// `hidden` mark.
    async fn listed(pool: &SqlitePool, include_hidden: bool) -> Result<Vec<(String, bool)>> {
        let mut queue = queue()?;
        let (timeouts, hidden) = archival_state(pool, &party_id("dec")?).await;
        apply_archival_state(&mut queue, &timeouts, &hidden, include_hidden);
        Ok(queue
            .actions
            .into_iter()
            .map(|a| (a.action_hash, a.hidden))
            .collect())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_list_hides_a_hidden_action_until_it_is_unhidden(pool: SqlitePool) -> Result {
        let party = party_id("dec")?;
        record_the_stuck_timeout(&pool).await?;
        let both = || vec![("stuck".to_string(), false), ("live".to_string(), false)];
        assert_eq!(listed(&pool, false).await?, both());

        // The live action's confirmation is hidden too, but it can be archived.
        let ids = ["00stuck".to_string(), "00live".to_string()];
        pool.hide_confirmations(&party, &ids, "admin").await?;

        assert_eq!(listed(&pool, false).await?, [("live".to_string(), false)]);
        assert_eq!(
            listed(&pool, true).await?,
            [("stuck".to_string(), true), ("live".to_string(), false)]
        );

        pool.unhide_confirmations(&party, &ids[..1]).await?;

        assert_eq!(listed(&pool, false).await?, both());
        Ok(())
    }

    /// A failed read of this node's marks must not empty the list. The list
    /// then goes out unmarked, and a hidden action shows again.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_local_read_lists_every_action_unmarked(pool: SqlitePool) -> Result {
        record_the_stuck_timeout(&pool).await?;
        pool.hide_confirmations(&party_id("dec")?, &["00stuck".to_string()], "admin")
            .await?;
        assert_eq!(listed(&pool, false).await?, [("live".to_string(), false)]);

        for table in [
            "governance_hidden_confirmation",
            "governance_mediator_timeout",
        ] {
            sqlx::query(&format!("ALTER TABLE {table} RENAME TO {table}_gone"))
                .execute(&pool)
                .await?;

            assert_eq!(
                listed(&pool, false).await?,
                [("stuck".to_string(), false), ("live".to_string(), false)],
                "{table}"
            );

            sqlx::query(&format!("ALTER TABLE {table}_gone RENAME TO {table}"))
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn hiding_for_another_party_hides_nothing(pool: SqlitePool) -> Result {
        record_the_stuck_timeout(&pool).await?;
        let ids = ["00stuck".to_string()];
        pool.hide_confirmations(&party_id("other")?, &ids, "admin")
            .await?;

        assert_eq!(
            listed(&pool, false).await?,
            [("stuck".to_string(), false), ("live".to_string(), false)]
        );
        Ok(())
    }
}
