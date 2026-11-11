//! Confirm, execute, expire and cancel endpoints.

use actix_web::{HttpRequest, HttpResponse, Responder, http::StatusCode, post, web};

use crate::{
    canton_id::CantonId,
    db::schema::SchemaWrite,
    error::Result,
    server::{
        AppState,
        ledger_rejection::{mediator_timeout, submission_failure},
        middleware::require_admin,
        scan::{ScanNotConfigured, ScanRefused, ScanUrlNotScanApi},
        types::{
            CancelConfirmationRequest, CancelProposalRequest, ConfirmActionRequest, ErrorResponse,
            ExecuteActionRequest, ExpireConfirmationRequest, GovernanceType, MessageResponse,
        },
    },
};

use super::{
    credentials::{get_party_credentials, packages},
    metrics::ActionStep,
    propose::validate_inline_action,
    submit::{
        execute_cancel_confirmation, execute_cancel_proposal, execute_confirm_action,
        execute_confirmed_action, execute_expire_confirmation,
    },
    write::{Submitted, WriteRecord, run_write, write_deadline},
};

/// Submit a confirmation for a governance action using structured ActionType
#[utoipa::path(
    tag = "Governance",
    request_body = ConfirmActionRequest,
    responses(
        (status = 200, description = "Confirmation submitted", body = MessageResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/confirm")]
pub async fn confirm_action(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<ConfirmActionRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    if let Err(error) = validate_inline_action(&body.action, body.governance_type) {
        return HttpResponse::BadRequest().json(ErrorResponse { error });
    }

    let party_id = &body.party_id;

    // Get token and credentials for this party
    let (token, member_party_id) = match get_party_credentials(&data, party_id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "No credentials configured for party".to_string(),
            });
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch auth token for party: {e}"),
            });
        }
    };

    let record = WriteRecord {
        step: ActionStep::Confirm,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: body.governance_type,
        action_summary: crate::server::audit::action_summary(&body.action),
        details: serde_json::to_string(&*body).unwrap_or_default(),
    };
    let db = data.db.clone();
    let body = body.into_inner();
    let deadline = write_deadline();
    let submission = async move {
        let result = execute_confirm_action(
            &data.config,
            &body,
            &token,
            &member_party_id,
            &packages(),
            deadline,
        )
        .await;
        Submitted::of(result, |e| {
            submission_failure("Failed to submit confirmation", e)
        })
    };
    run_write(
        db,
        record,
        "Confirmation submitted successfully",
        submission,
    )
    .await
}

/// Execute a confirmed governance action using structured ActionType
#[utoipa::path(
    tag = "Governance",
    request_body = ExecuteActionRequest,
    responses(
        (status = 200, description = "Action executed", body = MessageResponse),
        (status = 400, description = "Bad request", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 422, description = "A paid credential accept or a Canton Coin transfer needs DECPM_SCAN_URL, which is not set or does not end in /api/scan", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/execute")]
pub async fn execute_action(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<ExecuteActionRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    if let Err(error) = validate_inline_action(&body.action, body.governance_type) {
        return HttpResponse::BadRequest().json(ErrorResponse { error });
    }

    let party_id = &body.party_id;

    // Get token and credentials for this party
    let (token, member_party_id) = match get_party_credentials(&data, party_id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "No credentials configured for party".to_string(),
            });
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch auth token for party: {e}"),
            });
        }
    };

    // Redact disclosed contract blobs (can be very large) before storing in audit
    let mut redacted = body.clone();
    for dc in &mut redacted.disclosed_contracts {
        dc.blob = format!("<{} bytes>", dc.blob.len());
    }
    let record = WriteRecord {
        step: ActionStep::Execute,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: body.governance_type,
        action_summary: crate::server::audit::action_summary(&body.action),
        details: serde_json::to_string(&redacted).unwrap_or_default(),
    };
    let db = data.db.clone();
    let body = body.into_inner();
    let deadline = write_deadline();
    let submission = async move {
        let result = execute_confirmed_action(
            &data.config,
            &data.http_client,
            &body,
            &token,
            &member_party_id,
            &packages(),
            deadline,
        )
        .await;
        Submitted::of(result, execute_failure)
    };
    run_write(db, record, "Action executed successfully", submission).await
}

/// The execute handler's status and message for a failed execute. A node
/// without a usable `DECPM_SCAN_URL` cannot disclose what a paid credential
/// accept or a Canton Coin transfer reads. That is a setting the caller can
/// fix, so it is a 422, not a server fault. Its message is the setting error
/// itself, wherever it sits in the chain, so it names the setting to fix.
/// Any other message names the outermost cause without internal detail. A
/// scan error also names scan's HTTP status in the message, because that
/// status is not internal. A scan 403 then reads
/// differently from a malformed reply or a dropped connection. The answer
/// itself stays a 500: scan refused DecMan, not the caller.
pub(super) fn execute_failure(e: &anyhow::Error) -> (StatusCode, String) {
    let (status, error) = submission_failure("Failed to execute action", e);
    let setting = e
        .downcast_ref::<ScanNotConfigured>()
        .map(ToString::to_string)
        .or_else(|| {
            e.downcast_ref::<ScanUrlNotScanApi>()
                .map(ToString::to_string)
        });
    if let Some(setting) = setting {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Failed to execute action: {setting}"),
        );
    }
    if let Some(refused) = e.downcast_ref::<ScanRefused>() {
        let cause = e.to_string();
        let cause = cause.trim_end_matches('.');
        return (
            status,
            format!(
                "Failed to execute action: {cause} (scan answered {}). See the DecMan server log.",
                refused.status
            ),
        );
    }
    (status, error)
}

/// Keeps the outcome of the latest expire attempt on `contract_id`, the
/// evidence that marks a confirmation as one that cannot be archived.
///
/// A success forgets the record. A mediator timeout replaces it with the
/// parties this timeout named, so a timeout that no longer names the
/// confirmer clears its mark. Any other failure, an expire whose outcome is
/// unknown included, says nothing about the confirmer, so the record stays.
///
/// Only expire records. `_Cancel` is controlled by the confirmer, this node's
/// own member, so a cancel timeout never shows that the confirmer is gone.
pub(super) async fn remember_expire_outcome(
    db: &sqlx::SqlitePool,
    party_id: &CantonId,
    contract_id: &str,
    outcome: &Result<()>,
) {
    let persistence = match outcome {
        Ok(()) => db.clear_mediator_timeout(party_id, contract_id).await,
        Err(error) => match mediator_timeout(error) {
            Some(timeout) => {
                db.record_mediator_timeout(party_id, contract_id, &timeout.unresponsive)
                    .await
            }
            None => return,
        },
    };
    if let Err(e) = persistence {
        tracing::error!(%party_id, contract_id, "Failed to persist the expire outcome: {e}");
    }
}

/// Expire a stale governance confirmation
#[utoipa::path(
    tag = "Governance",
    request_body = ExpireConfirmationRequest,
    responses(
        (status = 200, description = "Confirmation expired", body = MessageResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/expire")]
pub async fn expire_confirmation(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<ExpireConfirmationRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let party_id = &body.party_id;

    // Get token and credentials for this party
    let (token, member_party_id) = match get_party_credentials(&data, party_id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "No credentials configured for party".to_string(),
            });
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch auth token for party: {e}"),
            });
        }
    };

    let record = WriteRecord {
        step: ActionStep::Expire,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: body.governance_type,
        action_summary: "expire_confirmation".to_string(),
        details: serde_json::to_string(&*body).unwrap_or_default(),
    };
    let db = data.db.clone();
    let body = body.into_inner();
    let deadline = write_deadline();
    let submission = async move {
        let result = execute_expire_confirmation(
            &data.config,
            &body,
            &token,
            &member_party_id,
            &packages(),
            deadline,
        )
        .await;
        remember_expire_outcome(&data.db, &body.party_id, &body.confirmation_cid, &result).await;
        Submitted::of(result, |e| {
            submission_failure("Failed to expire confirmation", e)
        })
    };
    run_write(db, record, "Confirmation expired successfully", submission).await
}

/// Cancel (revoke) own governance confirmation
#[utoipa::path(
    tag = "Governance",
    request_body = CancelConfirmationRequest,
    responses(
        (status = 200, description = "Confirmation cancelled", body = MessageResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/cancel")]
pub async fn cancel_confirmation(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<CancelConfirmationRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let party_id = &body.party_id;

    let (token, member_party_id) = match get_party_credentials(&data, party_id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "No credentials configured for party".to_string(),
            });
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch auth token for party: {e}"),
            });
        }
    };

    let record = WriteRecord {
        step: ActionStep::CancelConfirmation,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: body.governance_type,
        action_summary: "cancel_confirmation".to_string(),
        details: serde_json::to_string(&*body).unwrap_or_default(),
    };
    let db = data.db.clone();
    let body = body.into_inner();
    let deadline = write_deadline();
    let submission = async move {
        let result = execute_cancel_confirmation(
            &data.config,
            &body,
            &token,
            &member_party_id,
            &packages(),
            deadline,
        )
        .await;
        Submitted::of(result, |e| {
            submission_failure("Failed to cancel confirmation", e)
        })
    };
    run_write(
        db,
        record,
        "Confirmation cancelled successfully",
        submission,
    )
    .await
}

/// Retract a proposal the caller proposed
#[utoipa::path(
    tag = "Governance",
    request_body = CancelProposalRequest,
    responses(
        (status = 200, description = "Proposal cancelled", body = MessageResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required", body = ErrorResponse),
        (status = 404, description = "No credentials configured for party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse),
        (status = 504, description = "The mediator timed out waiting for confirmations; the error names the parties that did not answer", body = ErrorResponse)
    )
)]
#[post("/governance/cancel-proposal")]
pub async fn cancel_proposal(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<CancelProposalRequest>,
) -> impl Responder {
    if let Err(resp) = require_admin(&http_req, data.admin_role.as_deref()) {
        return resp;
    }
    let party_id = &body.party_id;

    let (token, member_party_id) = match get_party_credentials(&data, party_id).await {
        Ok(Some(creds)) => creds,
        Ok(None) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "No credentials configured for party".to_string(),
            });
        }
        Err(e) => {
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: format!("Failed to fetch auth token for party: {e}"),
            });
        }
    };

    let record = WriteRecord {
        step: ActionStep::CancelProposal,
        party_id: party_id.clone(),
        member_party_id: member_party_id.clone(),
        governance_type: GovernanceType::CoreDomain,
        action_summary: "cancel_proposal".to_string(),
        details: serde_json::to_string(&*body).unwrap_or_default(),
    };
    let db = data.db.clone();
    let body = body.into_inner();
    let deadline = write_deadline();
    let submission = async move {
        let result = execute_cancel_proposal(
            &data.config,
            &body,
            &token,
            &member_party_id,
            &packages(),
            deadline,
        )
        .await;
        Submitted::of(result, |e| {
            submission_failure("Failed to cancel proposal", e)
        })
    };
    run_write(db, record, "Proposal cancelled successfully", submission).await
}

#[cfg(test)]
mod cancel_confirmation_gate_tests {
    use actix_web::{
        App,
        http::StatusCode,
        test::{self, TestRequest},
    };
    use serde_json::json;

    use super::*;
    use crate::server::middleware::AuthMiddleware;

    fn cancel_request() -> TestRequest {
        TestRequest::post()
            .uri("/governance/cancel")
            .set_json(json!({
                "party_id": format!("dec-party::{}", "0".repeat(68)),
                "confirmation_cid": "00confirmation",
            }))
    }

    /// The gate fires before the handler reads the member's stored credentials.
    #[actix_web::test]
    async fn a_request_without_a_principal_is_unauthorized() -> anyhow::Result<()> {
        let data = AppState::for_test(None).await?;
        let app = test::init_service(App::new().app_data(data).service(cancel_confirmation)).await;

        let resp = test::call_service(&app, cancel_request().to_request()).await;

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    /// A valid token without the admin role must not revoke a member's live
    /// confirmation as that member.
    #[actix_web::test]
    async fn a_non_admin_cannot_cancel_a_confirmation() -> anyhow::Result<()> {
        let data = AppState::for_test_as_non_admin().await?;
        let app = test::init_service(
            App::new()
                .app_data(data)
                .wrap(AuthMiddleware)
                .service(cancel_confirmation),
        )
        .await;

        let req = cancel_request()
            .insert_header(("Authorization", "Bearer spa.user.token"))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        Ok(())
    }
}
