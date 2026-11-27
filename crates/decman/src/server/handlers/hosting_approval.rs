//! Operator endpoints for hosting approval: the mode and policy, the list of
//! hosting requests, and the approve and decline actions.
//!
//! Every endpoint sits behind the API token check. Only an admin may change
//! the settings or act on a request.

use actix_web::{HttpRequest, HttpResponse, Responder, get, post, put, web};
use common::{
    api::{
        HostingApprovalConfig, HostingApprovalConfigResponse, HostingRequest, HostingRequestState,
        HostingRequestsResponse,
    },
    canton_id::{CantonId, Namespace},
};
use serde::Deserialize;

use crate::{
    server::{
        AppState,
        hosting_approval::{ActionError, approve, decline},
        middleware::require_admin,
        types::ErrorResponse,
    },
    workflow::hosting_approval::db::{self, HostingRequestRow},
};

/// How many requests one read returns.
const LIST_LIMIT: i64 = 500;

fn error(message: impl Into<String>) -> ErrorResponse {
    ErrorResponse {
        error: message.into(),
    }
}

fn internal(what: &str, e: &anyhow::Error) -> HttpResponse {
    tracing::error!(error = format!("{e:#}"), "hosting approval: {what} failed");
    HttpResponse::InternalServerError()
        .json(error(format!("Failed to {what}; see the host's logs")))
}

/// The settings response, from the stored row.
fn config_response(stored: db::StoredSettings) -> HostingApprovalConfigResponse {
    HostingApprovalConfigResponse {
        config: stored.config,
        updated_at: stored.updated_at,
        updated_by: stored.updated_by,
    }
}

/// The hosting-approval mode and policy of this node.
#[utoipa::path(
    tag = "Hosting approval",
    responses(
        (status = 200, description = "The mode and the policy", body = HostingApprovalConfigResponse),
        (status = 401, description = "Not authenticated", body = ErrorResponse),
        (status = 500, description = "The settings could not be read", body = ErrorResponse)
    )
)]
#[get("/hosting-approval/config")]
pub async fn get_hosting_approval_config(data: web::Data<AppState>) -> impl Responder {
    match db::read_settings(&data.db).await {
        Ok(stored) => HttpResponse::Ok().json(config_response(stored)),
        Err(e) => internal("read the hosting approval settings", &e),
    }
}

/// Replace the hosting-approval mode and policy.
#[utoipa::path(
    tag = "Hosting approval",
    request_body = HostingApprovalConfig,
    responses(
        (status = 200, description = "The saved mode and policy", body = HostingApprovalConfigResponse),
        (status = 400, description = "A list entry is not a namespace or a participant id", body = ErrorResponse),
        (status = 401, description = "Not authenticated", body = ErrorResponse),
        (status = 403, description = "Not an admin", body = ErrorResponse),
        (status = 500, description = "The settings could not be saved", body = ErrorResponse)
    )
)]
#[put("/hosting-approval/config")]
pub async fn put_hosting_approval_config(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<HostingApprovalConfig>,
) -> impl Responder {
    let principal = match require_admin(&http_req, data.admin_role.as_deref()) {
        Ok(principal) => principal,
        Err(resp) => return resp,
    };
    let config = match normalize(body.into_inner()) {
        Ok(config) => config,
        Err(reason) => return HttpResponse::BadRequest().json(error(reason)),
    };
    let updated_by = principal.email.unwrap_or(principal.sub);
    if let Err(e) = db::write_settings(&data.db, &config, &updated_by).await {
        return internal("save the hosting approval settings", &e);
    }
    tracing::info!(
        mode = config.mode.as_str(),
        on_policy_fail = config.on_policy_fail.as_str(),
        updated_by = %updated_by,
        "hosting approval: the settings changed"
    );
    match db::read_settings(&data.db).await {
        Ok(stored) => HttpResponse::Ok().json(config_response(stored)),
        Err(e) => internal("read the hosting approval settings", &e),
    }
}

/// Trim and check the lists, and drop repeated entries.
fn normalize(mut config: HostingApprovalConfig) -> Result<HostingApprovalConfig, String> {
    config.allowed_owners = clean(config.allowed_owners);
    config.allowed_cohosts = clean(config.allowed_cohosts);
    if let Some(owner) = config
        .allowed_owners
        .iter()
        .find(|owner| Namespace::from_hex(owner).is_err())
    {
        return Err(format!(
            "allowed_owners entry {owner} is not a namespace fingerprint"
        ));
    }
    if let Some(host) = config
        .allowed_cohosts
        .iter()
        .find(|host| CantonId::parse(host).is_err())
    {
        return Err(format!(
            "allowed_cohosts entry {host} is not a participant id"
        ));
    }
    Ok(config)
}

fn clean(entries: Vec<String>) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry = entry.trim().to_string();
        if !entry.is_empty() && !cleaned.contains(&entry) {
            cleaned.push(entry);
        }
    }
    cleaned
}

/// `?state=` on the request list.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct HostingRequestsQuery {
    /// Only the requests in this state.
    pub state: Option<HostingRequestState>,
}

fn wire(row: HostingRequestRow) -> HostingRequest {
    HostingRequest {
        transaction_hash: row.transaction_hash,
        party_id: row.party_id,
        state: row.state,
        check_result: row.check_result,
        first_seen_at: row.first_seen_at,
        updated_at: row.updated_at,
        details: row.details,
    }
}

/// The hosting proposals that name this participant, newest first.
#[utoipa::path(
    tag = "Hosting approval",
    params(HostingRequestsQuery),
    responses(
        (status = 200, description = "The hosting requests", body = HostingRequestsResponse),
        (status = 401, description = "Not authenticated", body = ErrorResponse),
        (status = 500, description = "The requests could not be read", body = ErrorResponse)
    )
)]
#[get("/hosting-requests")]
pub async fn list_hosting_requests(
    data: web::Data<AppState>,
    query: web::Query<HostingRequestsQuery>,
) -> impl Responder {
    match db::list_requests(&data.db, query.state, LIST_LIMIT).await {
        Ok(rows) => HttpResponse::Ok().json(HostingRequestsResponse {
            requests: rows.into_iter().map(wire).collect(),
        }),
        Err(e) => internal("read the hosting requests", &e),
    }
}

fn action_response(result: Result<HostingRequestRow, ActionError>) -> HttpResponse {
    match result {
        Ok(row) => HttpResponse::Ok().json(wire(row)),
        Err(ActionError::NotFound(hash)) => {
            HttpResponse::NotFound().json(error(format!("No hosting request has hash {hash}")))
        }
        Err(ActionError::Conflict(reason)) => HttpResponse::Conflict().json(error(reason)),
        Err(ActionError::Refused(reason)) => {
            HttpResponse::UnprocessableEntity().json(error(reason))
        }
        Err(ActionError::Internal(e)) => internal("act on the hosting request", &e),
    }
}

/// Sign a queued hosting request.
///
/// The node reads the proposal from its store again and runs every
/// structure check on it before it signs.
#[utoipa::path(
    tag = "Hosting approval",
    params(("transaction_hash" = String, Path, description = "The hex transaction hash")),
    responses(
        (status = 200, description = "This node signed the proposal", body = HostingRequest),
        (status = 401, description = "Not authenticated", body = ErrorResponse),
        (status = 403, description = "Not an admin", body = ErrorResponse),
        (status = 404, description = "No request has this hash", body = ErrorResponse),
        (status = 409, description = "The request is not queued, or its proposal left the store", body = ErrorResponse),
        (status = 422, description = "The proposal fails a structure check now", body = ErrorResponse),
        (status = 500, description = "A read or the signature failed", body = ErrorResponse)
    )
)]
#[post("/hosting-requests/{transaction_hash}/approve")]
pub async fn approve_hosting_request(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    path: web::Path<String>,
) -> impl Responder {
    let principal = match require_admin(&http_req, data.admin_role.as_deref()) {
        Ok(principal) => principal,
        Err(resp) => return resp,
    };
    let decided_by = principal.email.unwrap_or(principal.sub);
    action_response(approve(&data.config, &data.db, &path.into_inner(), &decided_by).await)
}

/// Decline a hosting request. This node never signs its transaction.
#[utoipa::path(
    tag = "Hosting approval",
    params(("transaction_hash" = String, Path, description = "The hex transaction hash")),
    responses(
        (status = 200, description = "The request is declined", body = HostingRequest),
        (status = 401, description = "Not authenticated", body = ErrorResponse),
        (status = 403, description = "Not an admin", body = ErrorResponse),
        (status = 404, description = "No request has this hash", body = ErrorResponse),
        (status = 409, description = "The request is already decided", body = ErrorResponse),
        (status = 500, description = "The decision could not be saved", body = ErrorResponse)
    )
)]
#[post("/hosting-requests/{transaction_hash}/decline")]
pub async fn decline_hosting_request(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    path: web::Path<String>,
) -> impl Responder {
    let principal = match require_admin(&http_req, data.admin_role.as_deref()) {
        Ok(principal) => principal,
        Err(resp) => return resp,
    };
    let decided_by = principal.email.unwrap_or(principal.sub);
    action_response(decline(&data.db, &path.into_inner(), &decided_by).await)
}

#[cfg(test)]
mod tests {
    use actix_web::{
        App,
        body::to_bytes,
        dev::{Service, ServiceResponse},
        http::StatusCode,
        test::{self as actix_test, TestRequest},
    };
    use common::api::{HostingApprovalMode, HostingRequestDetails};
    use serde_json::json;
    use sqlx::SqlitePool;

    use super::*;
    use crate::{
        db::MIGRATOR,
        server::middleware::AuthMiddleware,
        workflow::hosting_approval::db::{NewRequest, insert_request},
    };

    const TOKEN: (&str, &str) = ("Authorization", "Bearer spa.user.token");

    fn app_with(
        data: web::Data<AppState>,
    ) -> App<
        impl actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = ServiceResponse<actix_web::body::EitherBody<actix_web::body::BoxBody>>,
            Error = actix_web::Error,
            InitError = (),
        >,
    > {
        App::new()
            .app_data(data)
            .wrap(AuthMiddleware)
            .service(get_hosting_approval_config)
            .service(put_hosting_approval_config)
            .service(list_hosting_requests)
            .service(approve_hosting_request)
            .service(decline_hosting_request)
    }

    fn writes() -> Vec<TestRequest> {
        vec![
            TestRequest::put()
                .uri("/hosting-approval/config")
                .set_json(json!({"mode": "automatic", "on_policy_fail": "manual"})),
            TestRequest::post().uri("/hosting-requests/1220aa/approve"),
            TestRequest::post().uri("/hosting-requests/1220aa/decline"),
        ]
    }

    async fn body_of(response: ServiceResponse<impl actix_web::body::MessageBody>) -> String {
        match to_bytes(response.into_body()).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        }
    }

    async fn seed(db: &SqlitePool, hash: &str, state: HostingRequestState) -> anyhow::Result<()> {
        let details = HostingRequestDetails {
            party_id: "dapp-party::1220dd".to_string(),
            serial: 1,
            ..Default::default()
        };
        insert_request(
            db,
            &NewRequest {
                transaction_hash: hash,
                details: &details,
                check_result: "seeded",
                state,
            },
        )
        .await?;
        Ok(())
    }

    /// The handlers check the principal themselves, so a route mounted
    /// without the middleware still turns an anonymous caller away.
    #[actix_web::test]
    async fn a_write_without_a_principal_is_unauthorized() -> anyhow::Result<()> {
        let app = actix_test::init_service(
            App::new()
                .app_data(AppState::for_test(None).await?)
                .service(put_hosting_approval_config)
                .service(approve_hosting_request)
                .service(decline_hosting_request),
        )
        .await;
        for request in writes() {
            let response = actix_test::call_service(&app, request.to_request()).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }

    #[actix_web::test]
    async fn a_non_admin_cannot_write() -> anyhow::Result<()> {
        let app =
            actix_test::init_service(app_with(AppState::for_test_as_non_admin().await?)).await;
        for request in writes() {
            let response =
                actix_test::call_service(&app, request.insert_header(TOKEN).to_request()).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_config_starts_off_and_saves_with_its_author(db: SqlitePool) -> anyhow::Result<()> {
        let app = actix_test::init_service(app_with(AppState::for_test_on(None, db))).await;

        let read = TestRequest::get()
            .uri("/hosting-approval/config")
            .insert_header(TOKEN)
            .to_request();
        let initial: HostingApprovalConfigResponse =
            actix_test::call_and_read_body_json(&app, read).await;
        assert_eq!(initial.config.mode, HostingApprovalMode::Off);
        assert_eq!(initial.updated_by, None);

        let save = TestRequest::put()
            .uri("/hosting-approval/config")
            .insert_header(TOKEN)
            .set_json(json!({
                "mode": "automatic",
                "on_policy_fail": "ignore",
                "allowed_owners": [format!(" 1220{} ", "e1".repeat(32)), format!("1220{}", "e1".repeat(32))],
                "allowed_cohosts": [format!("participant-2::1220{}", "bb".repeat(32))],
                "min_hosts": 2,
            }))
            .to_request();
        let saved: HostingApprovalConfigResponse =
            actix_test::call_and_read_body_json(&app, save).await;

        assert_eq!(saved.config.mode, HostingApprovalMode::Automatic);
        assert_eq!(
            saved.config.allowed_owners,
            vec![format!("1220{}", "e1".repeat(32))],
            "entries are trimmed and kept once"
        );
        assert_eq!(saved.config.min_hosts, Some(2));
        assert!(saved.updated_by.is_some());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_malformed_list_entry_is_refused(db: SqlitePool) -> anyhow::Result<()> {
        let app = actix_test::init_service(app_with(AppState::for_test_on(None, db))).await;
        for body in [
            json!({"mode": "manual", "on_policy_fail": "manual", "allowed_owners": ["alice"]}),
            json!({"mode": "manual", "on_policy_fail": "manual", "allowed_cohosts": ["no-namespace"]}),
        ] {
            let request = TestRequest::put()
                .uri("/hosting-approval/config")
                .insert_header(TOKEN)
                .set_json(body)
                .to_request();
            let response = actix_test::call_service(&app, request).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_list_filters_by_state(db: SqlitePool) -> anyhow::Result<()> {
        seed(&db, "1220a1", HostingRequestState::Queued).await?;
        seed(&db, "1220a2", HostingRequestState::Invalid).await?;
        let app = actix_test::init_service(app_with(AppState::for_test_on(None, db))).await;

        let request = TestRequest::get()
            .uri("/hosting-requests?state=queued")
            .insert_header(TOKEN)
            .to_request();
        let listed: HostingRequestsResponse =
            actix_test::call_and_read_body_json(&app, request).await;

        assert_eq!(listed.requests.len(), 1);
        assert_eq!(listed.requests[0].transaction_hash, "1220a1");
        assert_eq!(listed.requests[0].state, HostingRequestState::Queued);
        Ok(())
    }

    /// A decline is final for its hash.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_approval_after_a_decline_is_a_conflict(db: SqlitePool) -> anyhow::Result<()> {
        seed(&db, "1220a1", HostingRequestState::Queued).await?;
        let app = actix_test::init_service(app_with(AppState::for_test_on(None, db))).await;

        let decline = TestRequest::post()
            .uri("/hosting-requests/1220a1/decline")
            .insert_header(TOKEN)
            .to_request();
        let declined = app
            .call(decline)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        assert_eq!(declined.status(), StatusCode::OK);

        let approve = TestRequest::post()
            .uri("/hosting-requests/1220a1/approve")
            .insert_header(TOKEN)
            .to_request();
        let response = actix_test::call_service(&app, approve).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(body_of(response).await.contains("declined"));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unknown_hash_is_not_found(db: SqlitePool) -> anyhow::Result<()> {
        let app = actix_test::init_service(app_with(AppState::for_test_on(None, db))).await;
        for action in ["approve", "decline"] {
            let request = TestRequest::post()
                .uri(&format!("/hosting-requests/1220ff/{action}"))
                .insert_header(TOKEN)
                .to_request();
            let response = actix_test::call_service(&app, request).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{action}");
        }
        Ok(())
    }

    #[test]
    fn each_action_error_has_its_status_code() {
        let cases = [
            (
                ActionError::NotFound("1220aa".into()),
                StatusCode::NOT_FOUND,
            ),
            (
                ActionError::Conflict("declined".into()),
                StatusCode::CONFLICT,
            ),
            (
                ActionError::Refused("Submission".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ActionError::Internal(anyhow::anyhow!("rpc failed")),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (error, expected) in cases {
            let label = error.to_string();
            assert_eq!(action_response(Err(error)).status(), expected, "{label}");
        }
    }
}
