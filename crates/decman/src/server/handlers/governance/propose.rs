//! The propose endpoint.

use std::time::Instant;

use actix_web::{HttpRequest, HttpResponse, Responder, http::StatusCode, post, web};
use anyhow::Context;

use canton_common::decimal::DamlDecimal;
use canton_proto_rs::com::daml::ledger::api::v2::{
    Commands, SubmitAndWaitForTransactionRequest, SubmitAndWaitRequest,
    command_service_client::CommandServiceClient,
};
use decman_lib::catalog::commands::build_confirm_proposal;
use decman_lib::catalog::proposals::custody::{
    AcceptTransfer, AcceptTransferWithContext, Transfer, TransferWithContext,
};
use decman_lib::catalog::proposals::rewards::SetupCouponReassignmentDelegation;
use decman_lib::catalog::proposals::utility::WithCredentialIdNonce;
use decman_lib::catalog::templates::governance_rules_template;
use decman_lib::framework::commands::{build_propose, first_created_contract_id};
use decman_lib::framework::encode::TransferValidity;

use crate::server::handlers::token_standard::fetch_amulet_rules;
use crate::{
    canton_id::CantonId,
    config::PackageConfig,
    error::Result,
    server::{
        AppState,
        error::ApiError,
        ledger_rejection::{LedgerConnectionFailed, submission_failure},
        middleware::require_admin,
        queries::{InputHoldings, resolve_contract_package_ref, select_input_holdings},
        scan::{self, ScanNotConfigured},
        transfer_context::{
            AMULET_INSTRUMENT_ID, AcceptTransferContext, MAX_CC_INPUT_HOLDINGS,
            ProposeTransferArgs, fetch as fetch_accept_transfer_context, fetch_cc_factory,
            fetch_factory_for_propose, needs_registry_context,
        },
        types::{
            ActionType, ErrorResponse, GovernanceType, MessageResponse, ProposalType,
            ProposeActionRequest,
        },
    },
    utils,
};

use super::{
    credentials::{PartySession, packages},
    metrics::ActionStep,
    write::{Submitted, WriteRecord, ledger_request, run_write, write_deadline},
};

// ============================================================================
// Action Endpoints
// ============================================================================

/// True when this proposal, on a decparty that already has a live
/// `CouponReassignmentDelegation`, would create a SECOND one.
///
/// Canton cannot enforce the per-decparty singleton — contract keys do not give
/// cross-participant uniqueness — and `executeImpl` cannot query the ACS, so the
/// propose boundary is the only place the accident is catchable. Replacing an
/// existing delegation is fine; leaving `prior_delegation` empty while one is
/// live is not, because an assigner can still pay the superseded split.
///
/// This is the proposal shape alone — the handler pairs it with the ACS read.
/// Keeping the shape test separate is what lets `propose_action` skip that read
/// entirely for every other proposal type, which would otherwise pay a
/// `GetLedgerEnd` plus a `GetActiveContracts` for an answer that cannot change.
fn may_create_second_delegation(proposal: &ProposalType) -> bool {
    matches!(
        proposal,
        ProposalType::SetupCouponReassignmentDelegation(SetupCouponReassignmentDelegation {
            prior_delegation: None,
            ..
        })
    )
}

/// A fresh nonce for a proposal whose template mints governance
/// credentials: the first 12 hex digits of a v4 UUID, which carry 48 random
/// bits. The template folds it into each credential id, so two such
/// proposals that mint for one subject at one ledger time still mint
/// distinct ids.
fn credential_id_nonce() -> String {
    let mut nonce = uuid::Uuid::new_v4().simple().to_string();
    nonce.truncate(12);
    nonce
}

/// Resolve a Canton Coin transfer against scan before the proposal is
/// created. The proposal stores the holdings to spend, the DSO's
/// `ExternalPartyAmuletRules` as the factory, and scan's choice context.
///
/// The context names the current open mining round, so the proposal can
/// execute only until that round closes.
async fn resolve_canton_coin_transfer(
    data: &AppState,
    party_id: &CantonId,
    token: &str,
    transfer: &mut Transfer,
    dso: &CantonId,
    validity: TransferValidity,
) -> std::result::Result<AcceptTransferContext, ApiError> {
    let Some(scan_url) = data.config.scan_url() else {
        return Err(ApiError::UnprocessableEntity(ScanNotConfigured.to_string()));
    };
    if let Err(e) = scan::scan_registry_root(scan_url) {
        return Err(ApiError::UnprocessableEntity(e.to_string()));
    }
    if transfer.expected_admin != *dso {
        return Err(ApiError::BadRequest(format!(
            "A Canton Coin transfer's expected_admin must be the DSO party {dso}, not {}",
            transfer.expected_admin
        )));
    }
    if transfer.input_holding_cids.len() > MAX_CC_INPUT_HOLDINGS {
        return Err(ApiError::BadRequest(format!(
            "A Canton Coin transfer spends at most {MAX_CC_INPUT_HOLDINGS} holdings, but the \
             proposal names {}",
            transfer.input_holding_cids.len()
        )));
    }
    if transfer.input_holding_cids.is_empty() {
        match select_input_holdings(
            &data.config,
            party_id,
            Some(token.to_owned()),
            dso,
            AMULET_INSTRUMENT_ID,
            Some(MAX_CC_INPUT_HOLDINGS),
        )
        .await
        {
            Ok(picked) => {
                transfer.input_holding_cids =
                    canton_coin_funding(picked, party_id, &transfer.amount)
                        .map_err(ApiError::BadRequest)?;
            }
            Err(e) => {
                tracing::error!("Failed to select Canton Coin holdings for a transfer: {e:#}");
                return Err(ApiError::Internal(format!(
                    "Failed to select input holdings: {e}"
                )));
            }
        }
    }
    let resolved = fetch_cc_factory(
        &data.http_client,
        scan_url,
        ProposeTransferArgs {
            sender: party_id,
            receiver: &transfer.receiver,
            amount: &transfer.amount,
            instrument_admin: dso,
            instrument_id: AMULET_INSTRUMENT_ID,
            input_holding_cids: &transfer.input_holding_cids,
            requested_at_micros: validity.requested_at_micros,
            execute_before_micros: validity.execute_before_micros,
        },
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to fetch the Canton Coin transfer factory from scan: {e:#}");
        ApiError::BadGateway(format!(
            "Failed to fetch the Canton Coin transfer factory from scan: {e:#}"
        ))
    })?;
    transfer.transfer_factory_cid = resolved.factory_cid;
    Ok(AcceptTransferContext {
        context: resolved.context,
        disclosed_contracts: resolved.disclosed_contracts,
    })
}

/// The holdings that fund a Canton Coin transfer, or why they cannot.
/// Fees come on top of the amount, so a total at or above it can still fall
/// short at execute. A total below it always does.
fn canton_coin_funding(
    picked: InputHoldings,
    party_id: &CantonId,
    amount: &DamlDecimal,
) -> std::result::Result<Vec<String>, String> {
    if picked.contract_ids.is_empty() {
        return Err(format!(
            "{party_id} owns no unlocked Canton Coin holdings to fund the transfer"
        ));
    }
    if picked.total < *amount {
        return Err(format!(
            "The unlocked Canton Coin that one transfer can spend adds up to {}, less than \
             the amount {amount}. One transfer spends at most {MAX_CC_INPUT_HOLDINGS} \
             holdings. Send less.",
            picked.total
        ));
    }
    Ok(picked.contract_ids)
}

/// Propose a domain governance action (creates a GovernableAction proposal contract)
#[utoipa::path(
    tag = "Governance",
    request_body = ProposeActionRequest,
    responses(
        (status = 200, description = "Proposal created", body = MessageResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 409, description = "A CouponReassignmentDelegation is already active; set prior_delegation to replace it", body = ErrorResponse),
        (status = 422, description = "A Canton Coin transfer needs DECPM_SCAN_URL, which is not set or does not end in /api/scan", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 502, description = "The token registry, scan or the DSO API could not resolve a transfer", body = ErrorResponse),
        (status = 503, description = "Node not provisioned for this proposal: the target package is not configured (the response says so, and whether the proposal was already created), or it cannot be confirmed whether a CouponReassignmentDelegation is already active", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/propose")]
pub async fn propose_action(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<ProposeActionRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    if let Err(msg) = body.proposal.validate(&body.party_id) {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: msg.to_string(),
        });
    }
    let party_id = &body.party_id;
    let PartySession {
        token,
        member_party_id,
    } = match PartySession::load(&data, party_id).await {
        Ok(session) => session,
        Err(e) => return e.into_response(),
    };

    if let Err(e) = refuse_second_delegation(&data, &body.proposal, party_id, &token).await {
        return e.into_response();
    }

    let packages = packages();

    let transfer_validity =
        transfer_validity_for(&body.proposal, chrono::Utc::now().timestamp_micros());
    let mut resolved_proposal = body.proposal.clone();
    let transfer_choice_context = match resolve_transfer_context(
        &data,
        party_id,
        &token,
        &mut resolved_proposal,
        transfer_validity,
    )
    .await
    {
        Ok(context) => context,
        Err(e) => return e.into_response(),
    };

    let commands = match build_propose_commands(
        &resolved_proposal,
        party_id,
        &member_party_id,
        &packages,
        transfer_choice_context.as_ref(),
        transfer_validity,
    ) {
        Ok(commands) => commands,
        Err(e) => return e.into_response(),
    };

    let record = WriteRecord {
        step: ActionStep::Propose,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: GovernanceType::CoreDomain,
        action_summary: crate::server::audit::proposal_summary(&body.proposal),
        details: serde_json::to_string(&*body).unwrap_or_default(),
    };
    let db = data.db.clone();
    let submission = submit_proposal(
        data,
        commands,
        token,
        record.member_party_id.clone(),
        body.into_inner(),
        write_deadline(),
    );
    run_write(db, record, "Proposal created and confirmed", submission).await
}

/// Creates a proposal from `commands`, then confirms it as the proposer.
///
/// Both submissions, and the ledger read between them, share one budget that
/// ends at `deadline`, so a propose waits no longer than any other write.
pub(super) async fn submit_proposal(
    data: web::Data<AppState>,
    commands: Commands,
    token: String,
    member_party_id: CantonId,
    body: ProposeActionRequest,
    deadline: Instant,
) -> Submitted {
    let channel = match data
        .config
        .ledger_channel()
        .await
        .context(LedgerConnectionFailed)
    {
        Ok(channel) => channel,
        Err(e) => {
            let (status, error) = submission_failure("Failed to create proposal", &e);
            return Submitted::failed(status, error);
        }
    };

    let mut client =
        CommandServiceClient::new(channel).max_decoding_message_size(utils::MAX_GRPC_MESSAGE_SIZE);

    // Step 1: Create the proposal and get the contract ID back
    let create = SubmitAndWaitForTransactionRequest {
        commands: Some(commands),
        transaction_format: None,
    };
    let created: Result<_> = async {
        let request = ledger_request(create, &token, deadline)?;
        Ok(client.submit_and_wait_for_transaction(request).await?)
    }
    .await;
    let proposal_cid = match created {
        Ok(response) => {
            let transaction = response.into_inner().transaction;
            match transaction.as_ref().and_then(first_created_contract_id) {
                Some(cid) => cid,
                None => {
                    let update_id = transaction.map(|t| t.update_id).unwrap_or_default();
                    return Submitted::failed(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!(
                            "Proposal created in update {update_id} but could not extract \
                             its contract ID. Find it in `governance pending` and confirm it \
                             there; do not re-propose."
                        ),
                    );
                }
            }
        }
        Err(e) => {
            let (status, error) = submission_failure("Failed to create proposal", &e);
            return Submitted::failed(status, error);
        }
    };

    tracing::info!("Proposal created with CID: {proposal_cid}");

    // Step 2: Immediately confirm the proposal as the proposer
    //
    // Reachable independently of the Step 1 checks: those only verify the
    // package the proposal type itself needs, so a rewards / token-custody /
    // utility proposal reaches here on a node with no governance_core. The
    // proposal is already on the ledger by this point, so the body has to say
    // so — the caller must not retry into a second proposal.
    let mut rules = match governance_rules_template(&packages()) {
        Ok(rules) => rules,
        Err(_) => {
            return Submitted::failed(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "Proposal {proposal_cid} was created but could not be confirmed: \
                     governance_core package not configured. Configure it and confirm \
                     the existing proposal; do not re-propose."
                ),
            )
            .of_proposal(proposal_cid);
        }
    };

    // The rules contract may be an out-of-date fallback living under an older
    // governance-core package — exercise it under its actual package ref.
    let package_ref = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        resolve_contract_package_ref(
            &data.config,
            &body.party_id,
            Some(token.clone()),
            &body.rules_contract_id,
            &rules.package_ref,
        ),
    )
    .await;
    rules.package_ref = match package_ref {
        Ok(package_ref) => package_ref,
        Err(_) => {
            return Submitted::failed(
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "Proposal created (CID: {proposal_cid}) but not confirmed: DecMan ran out \
                     of time while it read the governance rules, before it sent the \
                     confirmation. Confirm proposal {proposal_cid}; do not re-propose."
                ),
            )
            .of_proposal(proposal_cid);
        }
    };

    let confirm = SubmitAndWaitRequest {
        commands: Some(build_confirm_proposal(
            &rules,
            &body.rules_contract_id,
            &member_party_id,
            &body.party_id,
            &proposal_cid,
            uuid::Uuid::new_v4().to_string(),
        )),
    };
    let confirmed: Result = async {
        client
            .submit_and_wait(ledger_request(confirm, &token, deadline)?)
            .await?;
        Ok(())
    }
    .await;
    if confirmed.is_ok() {
        tracing::info!("Proposal {proposal_cid} confirmed by proposer");
    }
    Submitted::of(confirmed, |e| {
        let (status, error) = submission_failure(
            &format!("Proposal created (CID: {proposal_cid}) but confirmation failed"),
            e,
        );
        let advice = format!("Confirm proposal {proposal_cid}; do not re-propose.");
        (status, format!("{error} {advice}"))
    })
    .of_proposal(proposal_cid)
}

/// Refuse a proposal that would create a second
/// `CouponReassignmentDelegation` on `party_id`.
///
/// Canton cannot enforce the per-decparty singleton, so the propose boundary
/// is the only place a second CouponReassignmentDelegation is catchable.
///
/// Match on the proposal type BEFORE reading the ledger: only one variant can
/// trip this guard, and the read is a GetLedgerEnd plus a GetActiveContracts
/// that every other propose would otherwise pay for nothing.
async fn refuse_second_delegation(
    data: &AppState,
    proposal: &ProposalType,
    party_id: &CantonId,
    token: &str,
) -> Result<(), ApiError> {
    if may_create_second_delegation(proposal) {
        match crate::server::reward_automation::active_delegation(
            &data.config,
            &packages(),
            data.test_mode,
            party_id,
            token,
        )
        .await
        {
            Ok(Some(active)) => {
                return Err(ApiError::Conflict(format!(
                    "a CouponReassignmentDelegation is already active ({}); set \
                     prior_delegation to replace it — creating a second one stops \
                     assignment entirely",
                    active.cid
                )));
            }
            Ok(None) => {}
            // Do not swallow this. The guard exists for exactly the state a
            // failed read leaves us blind to, so let the proposer see it rather
            // than admitting a second delegation on a transport blip.
            Err(e) => {
                tracing::warn!(%party_id, error = %e, "delegation singleton check failed");
                return Err(ApiError::ServiceUnavailable(format!(
                    "cannot confirm whether a CouponReassignmentDelegation is already \
                     active, so this proposal is refused rather than risk a second \
                     one: {e}"
                )));
            }
        }
    }
    Ok(())
}

/// Bounded validity window for any Transfer proposal, captured ONCE so the
/// registry choice-context fetch and the on-chain create args agree
/// byte-for-byte. A bounded `executeBefore` lets an unaccepted two-step offer
/// expire and release its escrow instead of locking funds forever. The
/// window defaults to 24h but the caller may override it per-transfer.
fn transfer_validity_for(proposal: &ProposalType, now_micros: i64) -> TransferValidity {
    match proposal {
        ProposalType::Transfer(Transfer {
            validity_window_hours: Some(hours),
            ..
        }) => TransferValidity::from_now_with_window(
            now_micros,
            i64::from(*hours).saturating_mul(60 * 60 * 1_000_000),
        ),
        _ => TransferValidity::from_now(now_micros),
    }
}

/// Resolve registry-backed context for token-standard transfer flows:
///   * `AcceptTransfer`: fetch the `transfer-rule` choice context the
///     `TransferInstruction_Accept` choice reads at execute time. Without it
///     execute fails with `Missing context entry for
///     utility.digitalasset.com/transfer-rule`.
///   * `Transfer` of a utility-registry instrument: `TransferFactory_Transfer`
///     reads `utility.digitalasset.com/instrument-configuration` from
///     `extraArgs.context.values` at execute time, so the context must be
///     fetched from the registrar and baked into the proposal regardless of
///     whether the dec party administers the instrument. For shared
///     instruments (e.g. CBTC, admin = `cbtc-network`) the factory isn't on
///     the dec party's ACS, so we also substitute the resolved factory cid.
///   * `Transfer` of Canton Coin: scan serves its registry, so the holdings,
///     the factory and the context come from scan instead. See
///     `resolve_canton_coin_transfer`.
async fn resolve_transfer_context(
    data: &AppState,
    party_id: &CantonId,
    token: &str,
    proposal: &mut ProposalType,
    transfer_validity: TransferValidity,
) -> Result<Option<AcceptTransferContext>, ApiError> {
    let canton_coin_dso = canton_coin_dso(data, proposal).await?;
    Ok(match (proposal, canton_coin_dso.as_ref()) {
        (ProposalType::Transfer(transfer), Some(dso)) => Some(
            resolve_canton_coin_transfer(data, party_id, token, transfer, dso, transfer_validity)
                .await?,
        ),
        (
            ProposalType::AcceptTransfer(AcceptTransfer {
                transfer_instruction_cid,
            }),
            _,
        ) => match fetch_accept_transfer_context(
            &data.config,
            Some(token.to_string()),
            data.config.canton.network,
            party_id,
            transfer_instruction_cid,
        )
        .await
        {
            Ok(ctx) => Some(ctx),
            Err(e) => {
                tracing::warn!(
                    "Failed to fetch AcceptTransfer choice context from registry: {e:#}"
                );
                return Err(ApiError::BadGateway(format!(
                    "Failed to fetch transfer choice context: {e}"
                )));
            }
        },
        (
            ProposalType::Transfer(Transfer {
                transfer_factory_cid,
                receiver,
                amount,
                instrument_id,
                input_holding_cids,
                ..
            }),
            _,
        ) if needs_registry_context(
            transfer_factory_cid,
            &instrument_id.admin,
            &party_id.to_string(),
        ) =>
        {
            let admin: CantonId = match instrument_id.admin.parse() {
                Ok(p) => p,
                Err(e) => {
                    return Err(ApiError::BadRequest(format!(
                        "Invalid instrument admin party id: {e}"
                    )));
                }
            };
            // The token-standard transfer factory rejects an empty
            // `inputHoldingCids` ("No holdings provided"). When the caller
            // didn't pin specific holdings, fund the transfer with every
            // Holding the sender owns for this instrument and let the choice
            // consume what it needs (returning change).
            if input_holding_cids.is_empty() {
                match select_input_holdings(
                    &data.config,
                    party_id,
                    Some(token.to_string()),
                    &admin,
                    &instrument_id.id,
                    None,
                )
                .await
                {
                    Ok(picked) if picked.contract_ids.is_empty() => {
                        return Err(ApiError::BadRequest(format!(
                            "No holdings of instrument {} owned by {} to fund the transfer",
                            instrument_id.id, party_id
                        )));
                    }
                    Ok(picked) => *input_holding_cids = picked.contract_ids,
                    Err(e) => {
                        tracing::warn!("Failed to select input holdings for transfer: {e:#}");
                        return Err(ApiError::Internal(format!(
                            "Failed to select input holdings: {e}"
                        )));
                    }
                }
            }
            match fetch_factory_for_propose(
                data.config.canton.network,
                ProposeTransferArgs {
                    sender: party_id,
                    receiver,
                    amount,
                    instrument_admin: &admin,
                    instrument_id: &instrument_id.id,
                    input_holding_cids,
                    requested_at_micros: transfer_validity.requested_at_micros,
                    execute_before_micros: transfer_validity.execute_before_micros,
                },
            )
            .await
            {
                Ok(resolved) => {
                    // Self-administered utility tokens already carry the factory
                    // cid the UI read from the dec party's ACS; only fill it in
                    // for shared instruments where the UI left it empty.
                    if transfer_factory_cid.is_empty() {
                        *transfer_factory_cid = resolved.factory_cid;
                    }
                    Some(AcceptTransferContext {
                        context: resolved.context,
                        disclosed_contracts: resolved.disclosed_contracts,
                    })
                }
                Err(e) => {
                    tracing::warn!("Failed to fetch Transfer choice context from registry: {e:#}");
                    return Err(ApiError::BadGateway(format!(
                        "Failed to fetch transfer factory: {e}"
                    )));
                }
            }
        }
        _ => None,
    })
}

/// The DSO party when `proposal` transfers Canton Coin. Canton Coin's
/// instrument id is `Amulet` and its admin is the DSO party, which the DSO
/// API names.
async fn canton_coin_dso(
    data: &AppState,
    proposal: &ProposalType,
) -> Result<Option<CantonId>, ApiError> {
    let ProposalType::Transfer(t) = proposal else {
        return Ok(None);
    };
    if t.instrument_id.id != AMULET_INSTRUMENT_ID {
        return Ok(None);
    }
    match fetch_amulet_rules(&data.http_client, &data.config).await {
        Ok(rules) if rules.dso.to_string() == t.instrument_id.admin => Ok(Some(rules.dso)),
        Ok(_) => Ok(None),
        Err(e) => {
            tracing::error!("Failed to read the DSO party from the DSO API: {e:#}");
            Err(ApiError::BadGateway(format!(
                "Failed to read the DSO party from the DSO API: {e}"
            )))
        }
    }
}

/// Build the create command of the proposal.
///
/// The two transfer variants carry runtime data that is not a payload
/// field — the registry choice context, the validity window, and the
/// on-chain `sender` (the governance party) — so they submit through
/// their wrapper structs. The credential-minting variants carry a fresh
/// credential id nonce through theirs. Every other variant is its own
/// complete payload, reached through `grpc_payload()` without
/// re-listing every arm.
fn build_propose_commands(
    proposal: &ProposalType,
    party_id: &CantonId,
    member_party_id: &CantonId,
    packages: &PackageConfig,
    transfer_choice_context: Option<&AcceptTransferContext>,
    transfer_validity: TransferValidity,
) -> Result<Commands, ApiError> {
    let command_id = uuid::Uuid::new_v4().to_string();
    let commands = match proposal {
        ProposalType::Transfer(t) => build_propose(
            &TransferWithContext {
                transfer: t,
                sender: party_id,
                context: transfer_choice_context.map(|r| &r.context),
                validity: transfer_validity,
            },
            party_id,
            member_party_id,
            packages,
            command_id,
        ),
        ProposalType::AcceptTransfer(a) => build_propose(
            &AcceptTransferWithContext {
                accept: a,
                context: transfer_choice_context.map(|r| &r.context),
            },
            party_id,
            member_party_id,
            packages,
            command_id,
        ),
        other => match (other.credential_minting_payload(), other.grpc_payload()) {
            (Some(p), _) => build_propose(
                &WithCredentialIdNonce {
                    proposal: p,
                    nonce: &credential_id_nonce(),
                },
                party_id,
                member_party_id,
                packages,
                command_id,
            ),
            (None, Some(p)) => build_propose(p, party_id, member_party_id, packages, command_id),
            // No variant reaches this today: `grpc_payload` returns `None`
            // only for the two transfer variants, and both match above. A
            // new variant that returns `None` gets a 500, not a panic.
            (None, None) => {
                tracing::error!("Proposal variant has no gRPC payload: {other:?}");
                return Err(ApiError::Internal("Unsupported proposal type".to_string()));
            }
        },
    };
    // An unconfigured package is a provisioning gap, not bad input: 503 with
    // the lib's own `"<pkg> package not configured"` text, byte-identical to
    // what the hand-written package match returned.
    match commands {
        Ok(c) => Ok(c),
        Err(e @ decman_lib::Error::PackageNotConfigured(_)) => {
            Err(ApiError::ServiceUnavailable(e.to_string()))
        }
        Err(e) => Err(ApiError::BadRequest(format!(
            "Failed to build proposal create arguments: {e}"
        ))),
    }
}

/// Reject an inline action the `core_self` path cannot carry, before any
/// ledger work happens.
///
/// The inline confirm/execute choices serialize a `GovernanceSelfAction`, so
/// only the self-management variants fit. Everything else in `ActionType`
/// exists for the read path and belongs on `POST /governance/propose`. Caught
/// here it is a clear 400; left to the serializer it would be a 500.
///
/// Also runs the action's own field validation (thresholds, timeouts) so a
/// malformed value surfaces as a 400 rather than a generic ledger submission
/// error.
///
/// Scoped to `core_self` deliberately. `core_domain` builds its choice from
/// `proposal_cid` and ignores `action` entirely, so both clients send a
/// deliberate `governance_set_threshold: 0` placeholder there for payload
/// symmetry — validating it would 400 every domain confirm and execute.
pub(super) fn validate_inline_action(
    action: &ActionType,
    governance_type: GovernanceType,
) -> Result<(), String> {
    if !matches!(governance_type, GovernanceType::CoreSelf) {
        return Ok(());
    }
    if !action.is_governance_self_action() {
        return Err(format!(
            "action '{}' is not a governance self-management action; submit it as a domain \
             proposal via POST /governance/propose",
            crate::server::audit::action_summary(action)
        ));
    }
    action.validate().map_err(|e| e.to_string())
}

#[cfg(test)]
mod propose_guard_tests {
    use decman_lib::catalog::proposals::core::GenericVote;

    use super::*;

    fn party() -> CantonId {
        // `prefix::<68 hex chars>` = a 34-byte all-zero namespace: a well-formed id.
        CantonId::parse(&format!("p::{}", "0".repeat(68))).expect("valid canton id")
    }

    /// Only a Setup that omits `prior_delegation` can conflict with an active
    /// delegation. Replacing one is the normal path and must stay allowed, and no
    /// other proposal type is affected — a rule broad enough to block either would
    /// make the reward action unusable.
    ///
    /// This also gates the ACS read: a shape that returns false here never
    /// touches the ledger, so a false positive would tax every propose.
    #[test]
    fn only_an_unnamed_replacement_can_create_a_second_delegation() {
        let setup_without_prior =
            ProposalType::SetupCouponReassignmentDelegation(SetupCouponReassignmentDelegation {
                dso: party(),
                assigners: vec![party()],
                new_beneficiaries: vec![],
                prior_delegation: None,
            });
        let setup_with_prior =
            ProposalType::SetupCouponReassignmentDelegation(SetupCouponReassignmentDelegation {
                dso: party(),
                assigners: vec![party()],
                new_beneficiaries: vec![],
                prior_delegation: Some("00abc".to_string()),
            });
        let unrelated = ProposalType::GenericVote(GenericVote {
            description: "unrelated".to_string(),
        });

        // the accident: creating one without naming what it replaces
        assert!(may_create_second_delegation(&setup_without_prior));
        // replacement names what it replaces -> always allowed, no read needed
        assert!(!may_create_second_delegation(&setup_with_prior));
        // unrelated proposals are never blocked, and never pay for the read
        assert!(!may_create_second_delegation(&unrelated));
    }
}

#[cfg(test)]
mod propose_step_tests {
    use common::api::InstrumentId;
    use decman_lib::catalog::proposals::core::GenericVote;
    use decman_lib::framework::encode::TRANSFER_VALIDITY_WINDOW_MICROS;

    use super::*;

    fn party(prefix: &str) -> anyhow::Result<CantonId> {
        CantonId::parse(&format!("{prefix}::{}", "0".repeat(68)))
    }

    fn transfer(validity_window_hours: Option<u32>) -> anyhow::Result<ProposalType> {
        Ok(ProposalType::Transfer(Transfer {
            transfer_factory_cid: "00tf".into(),
            expected_admin: party("iadmin")?,
            receiver: party("recv")?,
            amount: "12.5".parse()?,
            instrument_id: InstrumentId {
                admin: "admin-party".into(),
                id: "TOK".into(),
            },
            input_holding_cids: vec!["00hold".into()],
            validity_window_hours,
        }))
    }

    /// A transfer's own window wins; every other proposal gets the default.
    #[test]
    fn a_transfer_may_set_its_own_validity_window() -> anyhow::Result<()> {
        let now = 1_000;
        let two_hours = transfer_validity_for(&transfer(Some(2))?, now);
        assert_eq!(two_hours.requested_at_micros, now);
        assert_eq!(
            two_hours.execute_before_micros,
            now + 2 * 60 * 60 * 1_000_000
        );

        let vote = ProposalType::GenericVote(GenericVote {
            description: "a vote".into(),
        });
        for proposal in [transfer(None)?, vote] {
            let validity = transfer_validity_for(&proposal, now);
            assert_eq!(validity.requested_at_micros, now);
            assert_eq!(
                validity.execute_before_micros,
                now + TRANSFER_VALIDITY_WINDOW_MICROS
            );
        }
        Ok(())
    }

    /// A proposal whose package is not configured answers 503 with the
    /// library's text; a configured one builds one create command.
    #[test]
    fn the_create_command_needs_the_proposal_package() -> anyhow::Result<()> {
        let vote = ProposalType::GenericVote(GenericVote {
            description: "a vote".into(),
        });
        let (dec, member) = (party("dec")?, party("member")?);
        let validity = TransferValidity::from_now(0);

        let unconfigured = PackageConfig::default();
        let error = build_propose_commands(&vote, &dec, &member, &unconfigured, None, validity)
            .err()
            .ok_or_else(|| anyhow::anyhow!("no package must give no command"))?;
        let ApiError::ServiceUnavailable(text) = error else {
            anyhow::bail!("an unconfigured package must answer 503: {error:?}");
        };
        assert!(text.ends_with("package not configured"), "{text}");

        let commands = build_propose_commands(&vote, &dec, &member, &packages(), None, validity)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(commands.commands.len(), 1);
        assert!(!commands.command_id.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// `core_domain` builds its choice from `proposal_cid` and never reads
    /// `action`, so both clients send `governance_set_threshold: 0` as a
    /// deliberate placeholder (`notifications/DomainActionCard.tsx`, `app.rs`). The inline
    /// guard must let it through untouched — validating it would 400 every
    /// domain confirm and execute.
    #[test]
    fn domain_confirms_accept_the_zero_threshold_placeholder() {
        let placeholder = ActionType::GovernanceSetThreshold { new_threshold: 0 };
        assert!(
            validate_inline_action(&placeholder, GovernanceType::CoreDomain).is_ok(),
            "the core_domain placeholder must not be validated"
        );
    }

    /// The same placeholder on the inline path is a real threshold, and 0 is
    /// not a legal one.
    #[test]
    fn self_management_confirms_still_validate_the_threshold() {
        let bad = ActionType::GovernanceSetThreshold { new_threshold: 0 };
        match validate_inline_action(&bad, GovernanceType::CoreSelf) {
            Ok(()) => panic!("new_threshold 0 must not pass core_self validation"),
            Err(error) => assert!(
                error.contains("at least 1"),
                "error should name the bound: {error}"
            ),
        }
    }

    /// A non-self-management action paired with `core_self` is a client error,
    /// caught before it reaches the serializer that cannot encode it.
    #[test]
    fn self_management_confirms_reject_a_domain_action() {
        let action = ActionType::DevNetFeatureApp {
            amulet_rules_cid: "00amulet".to_owned(),
        };
        match validate_inline_action(&action, GovernanceType::CoreSelf) {
            Ok(()) => panic!("DevNetFeatureApp is not a self-management action"),
            Err(error) => assert!(
                error.contains("/governance/propose"),
                "error should point at the proposal path: {error}"
            ),
        }
    }

    /// A cancellation vote is a self-management action, so `core_self` takes
    /// it, but only when it names the proposal to cancel.
    #[test]
    fn self_management_confirms_take_a_cancellation_with_a_proposal_cid() {
        let cancel = |proposal_cid: &str| ActionType::GovernanceCancelAction {
            proposal_cid: proposal_cid.to_owned(),
        };
        assert!(validate_inline_action(&cancel("00proposal"), GovernanceType::CoreSelf).is_ok());
        match validate_inline_action(&cancel(""), GovernanceType::CoreSelf) {
            Ok(()) => panic!("a cancellation without a proposal cid must not pass"),
            Err(error) => assert!(
                error.contains("proposal_cid"),
                "error should name the field: {error}"
            ),
        }
    }

    /// Each nonce is 12 lowercase hex digits, which the template's ensure
    /// clause accepts (non-empty, no "/"), and no two draws repeat.
    #[test]
    fn credential_id_nonces_are_distinct_lowercase_hex() {
        let nonces: HashSet<String> = (0..1000).map(|_| credential_id_nonce()).collect();
        assert_eq!(nonces.len(), 1000, "a nonce repeated");
        for nonce in &nonces {
            assert_eq!(nonce.len(), 12, "{nonce}");
            assert!(
                nonce
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{nonce}"
            );
        }
    }
}

#[cfg(test)]
mod canton_coin_propose_tests {
    use std::sync::Arc;

    use actix_web::{body::to_bytes, http::StatusCode};
    use canton_common::transfer_factory::ContextValue;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, method, path},
    };

    use super::super::actions::execute_failure;
    use super::*;
    use crate::server::scan::ScanUrlNotScanApi;

    const NS: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
    const FACTORY_PATH: &str = "/registry/transfer-instruction/v1/transfer-factory";
    /// The `transfer_factory_cid` a caller sends. Propose replaces it with
    /// scan's factory whatever it is. The tests send the `AmuletRules` cid,
    /// which older forms sent and which scan's context names as
    /// `amulet-rules`.
    const SYNTHETIC_FACTORY: &str = "00amuletrules";
    const SCAN_FACTORY: &str = "00externalpartyamuletrules";
    const OPEN_ROUND: &str = "00openround";

    fn id(name: &str) -> CantonId {
        format!("{name}::{NS}").parse().expect("valid party")
    }

    /// A one-hour window from 2023-11-14T22:13:20Z.
    fn validity() -> TransferValidity {
        TransferValidity::from_now_with_window(1_700_000_000_000_000, 3_600_000_000)
    }

    fn cc_transfer(expected_admin: CantonId, holdings: &[&str]) -> Transfer {
        Transfer {
            transfer_factory_cid: SYNTHETIC_FACTORY.to_string(),
            expected_admin,
            receiver: id("receiver"),
            amount: DamlDecimal::parse("25.5").expect("valid decimal"),
            instrument_id: common::api::InstrumentId {
                admin: id("DSO").to_string(),
                id: AMULET_INSTRUMENT_ID.to_string(),
            },
            input_holding_cids: holdings.iter().map(|h| h.to_string()).collect(),
            validity_window_hours: None,
        }
    }

    /// A test state whose scan is `scan_url` and whose Ledger API is on port
    /// 1, where nothing listens.
    async fn state(scan_url: Option<String>) -> Result<Arc<AppState>> {
        let mut state = AppState::for_test(None).await?.into_inner();
        let config = &mut Arc::get_mut(&mut state)
            .context("a fresh test state has one owner")?
            .config;
        config.canton.scan_url = scan_url;
        config.canton.ledger_api_port = 1;
        Ok(state)
    }

    fn factory_answer() -> serde_json::Value {
        let disclosed = |cid: &str| {
            serde_json::json!({
                "templateId": "pkg:Module:Entity",
                "contractId": cid,
                "createdEventBlob": "YmxvYg==",
                "synchronizerId": "global-domain::1220aa",
            })
        };
        serde_json::json!({
            "factoryId": SCAN_FACTORY,
            "transferKind": "offer",
            "choiceContext": {
                "choiceContextData": { "values": {
                    "amulet-rules": { "tag": "AV_ContractId", "value": SYNTHETIC_FACTORY },
                    "open-round": { "tag": "AV_ContractId", "value": OPEN_ROUND },
                }},
                "disclosedContracts": [
                    disclosed(SCAN_FACTORY),
                    disclosed(SYNTHETIC_FACTORY),
                    disclosed(OPEN_ROUND),
                ],
            },
        })
    }

    async fn resolve(
        state: &AppState,
        transfer: &mut Transfer,
    ) -> std::result::Result<AcceptTransferContext, ApiError> {
        resolve_canton_coin_transfer(state, &id("gov"), "token", transfer, &id("DSO"), validity())
            .await
    }

    /// The answer the handler gives for a refused transfer.
    async fn refusal(
        result: std::result::Result<AcceptTransferContext, ApiError>,
    ) -> Result<(StatusCode, String)> {
        let response = match result {
            Ok(ctx) => anyhow::bail!("expected a refusal, got {ctx:?}"),
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let body = to_bytes(response.into_body())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        let error = body["error"]
            .as_str()
            .context("no error field")?
            .to_string();
        Ok((status, error))
    }

    #[tokio::test]
    async fn the_proposal_takes_scan_factory_and_context_for_pinned_holdings() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(FACTORY_PATH))
            .and(body_partial_json(serde_json::json!({
                "choiceArguments": {
                    "expectedAdmin": id("DSO").to_string(),
                    "transfer": {
                        "sender": id("gov").to_string(),
                        "receiver": id("receiver").to_string(),
                        "amount": "25.5",
                        "instrumentId": { "admin": id("DSO").to_string(), "id": "Amulet" },
                        "requestedAt": "2023-11-14T22:13:20+00:00",
                        "executeBefore": "2023-11-14T23:13:20+00:00",
                        "inputHoldingCids": ["00pinned1", "00pinned2"],
                    },
                },
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
            .expect(1)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/api/scan", scan.uri()))).await?;
        let mut transfer = cc_transfer(id("DSO"), &["00pinned1", "00pinned2"]);

        let resolved = match resolve(&state, &mut transfer).await {
            Ok(ctx) => ctx,
            Err(response) => anyhow::bail!("refused: {:?}", refusal(Err(response)).await?),
        };

        assert_eq!(transfer.transfer_factory_cid, SCAN_FACTORY);
        assert_eq!(transfer.input_holding_cids, ["00pinned1", "00pinned2"]);
        assert_eq!(
            resolved.context.values.get("open-round"),
            Some(&ContextValue::ContractId(OPEN_ROUND.to_string()))
        );
        assert_eq!(
            resolved.context.values.get("amulet-rules"),
            Some(&ContextValue::ContractId(SYNTHETIC_FACTORY.to_string()))
        );
        let disclosed: Vec<&str> = resolved
            .disclosed_contracts
            .iter()
            .map(|dc| dc.contract_id.as_str())
            .collect();
        assert_eq!(disclosed, [SCAN_FACTORY, SYNTHETIC_FACTORY, OPEN_ROUND]);
        Ok(())
    }

    #[tokio::test]
    async fn without_a_scan_url_the_propose_is_refused_as_not_configured() -> Result {
        let state = state(None).await?;
        let mut transfer = cc_transfer(id("DSO"), &["00pinned1"]);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error, ScanNotConfigured.to_string());
        assert_eq!(transfer.transfer_factory_cid, SYNTHETIC_FACTORY);
        Ok(())
    }

    #[tokio::test]
    async fn an_expected_admin_other_than_the_dso_is_refused_before_scan() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
            .expect(0)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/api/scan", scan.uri()))).await?;
        let mut transfer = cc_transfer(id("cbtc-network"), &["00pinned1"]);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.contains(&id("DSO").to_string()), "{error}");
        assert!(error.contains(&id("cbtc-network").to_string()), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn a_scan_error_fails_the_propose_and_names_scan_answer() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(FACTORY_PATH))
            .respond_with(ResponseTemplate::new(404).set_body_string("no such instrument"))
            .expect(1)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/api/scan", scan.uri()))).await?;
        let mut transfer = cc_transfer(id("DSO"), &["00pinned1"]);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(error.contains("404"), "{error}");
        assert!(error.contains("no such instrument"), "{error}");
        assert_eq!(transfer.transfer_factory_cid, SYNTHETIC_FACTORY);
        Ok(())
    }

    #[tokio::test]
    async fn without_pinned_holdings_a_ledger_failure_stops_the_propose_before_scan() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
            .expect(0)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/api/scan", scan.uri()))).await?;
        let mut transfer = cc_transfer(id("DSO"), &[]);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(error.contains("Failed to select input holdings"), "{error}");
        assert!(transfer.input_holding_cids.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_scan_url_without_the_api_path_is_refused_as_a_setting() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
            .expect(0)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/registry", scan.uri()))).await?;
        let mut transfer = cc_transfer(id("DSO"), &["00pinned1"]);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error, ScanUrlNotScanApi.to_string());
        Ok(())
    }

    #[tokio::test]
    async fn more_pinned_holdings_than_one_transfer_spends_are_refused_before_scan() -> Result {
        let scan = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
            .expect(0)
            .mount(&scan)
            .await;
        let state = state(Some(format!("{}/api/scan", scan.uri()))).await?;
        let pinned: Vec<String> = (0..=MAX_CC_INPUT_HOLDINGS)
            .map(|i| format!("00h{i}"))
            .collect();
        let pinned: Vec<&str> = pinned.iter().map(String::as_str).collect();
        let mut transfer = cc_transfer(id("DSO"), &pinned);

        let (status, error) = refusal(resolve(&state, &mut transfer).await).await?;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.contains("at most 100 holdings"), "{error}");
        assert!(error.contains("names 101"), "{error}");
        Ok(())
    }

    fn picked(cids: &[&str], total: &str) -> InputHoldings {
        InputHoldings {
            contract_ids: cids.iter().map(|c| c.to_string()).collect(),
            total: DamlDecimal::parse(total).expect("valid decimal"),
        }
    }

    #[test]
    fn holdings_that_cover_the_amount_fund_the_transfer() {
        let amount = DamlDecimal::parse("25.5").expect("valid decimal");

        assert_eq!(
            canton_coin_funding(picked(&["00a", "00b"], "25.5"), &id("gov"), &amount),
            Ok(vec!["00a".to_string(), "00b".to_string()])
        );
    }

    #[test]
    fn holdings_below_the_amount_are_refused_with_both_numbers() {
        let amount = DamlDecimal::parse("25.5").expect("valid decimal");

        let error = canton_coin_funding(picked(&["00a"], "25.4999999999"), &id("gov"), &amount)
            .expect_err("the holdings fall short");

        assert!(error.contains("25.4999999999"), "{error}");
        assert!(error.contains("less than the amount 25.5"), "{error}");
    }

    #[test]
    fn no_holdings_are_refused_with_the_party() {
        let amount = DamlDecimal::parse("25.5").expect("valid decimal");

        let error = canton_coin_funding(picked(&[], "0"), &id("gov"), &amount)
            .expect_err("nothing funds the transfer");

        assert!(error.contains("owns no unlocked Canton Coin"), "{error}");
        assert!(error.contains(&id("gov").to_string()), "{error}");
    }

    /// The factory call at execute adds its own message on top of the
    /// setting error. The answer still names the setting to fix.
    #[test]
    fn a_scan_url_without_the_api_path_fails_the_execute_as_a_setting() {
        let err = anyhow::Error::new(ScanUrlNotScanApi)
            .context("Failed to fetch the Canton Coin transfer factory from scan");

        let (status, error) = execute_failure(&err);

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            error,
            format!("Failed to execute action: {ScanUrlNotScanApi}")
        );
        assert!(error.contains("end in /api/scan"), "{error}");
    }
}
