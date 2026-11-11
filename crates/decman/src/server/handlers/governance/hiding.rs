//! Hide and unhide endpoints. They change what this node lists, not the ledger.

use actix_web::{HttpRequest, HttpResponse, Responder, post, web};
use sqlx::SqlitePool;

use crate::{
    canton_id::CantonId,
    db::schema::{Commitable, SchemaWrite},
    server::{
        AppState,
        audit::{AuditActor, HidingAuditEvent, log_hiding_failure, write_hiding_audit},
        middleware::require_admin,
        types::{ErrorResponse, HideConfirmationsRequest, MessageResponse},
    },
};

/// The most confirmation ids one hide or unhide request may name. An action
/// has at most one confirmation per member, far below this.
const MAX_HIDDEN_PER_REQUEST: usize = 100;

/// The longest confirmation id a hide or unhide request may name, in bytes.
/// A Canton contract id is well below this.
const MAX_CONFIRMATION_ID_LEN: usize = 256;

/// The confirmation ids of a hide or unhide request, each once.
///
/// The request is refused unless this node serves the party. That check reads
/// only the local party list, so the rows stay bounded without a ledger read.
#[allow(clippy::result_large_err)]
async fn requested_confirmations(
    data: &AppState,
    body: &HideConfirmationsRequest,
) -> std::result::Result<Vec<String>, HttpResponse> {
    let refuse = |error: String| Err(HttpResponse::BadRequest().json(ErrorResponse { error }));
    if body.confirmation_cids.is_empty() {
        return refuse("Name at least one confirmation.".to_string());
    }
    if body.confirmation_cids.len() > MAX_HIDDEN_PER_REQUEST {
        return refuse(format!(
            "Name at most {MAX_HIDDEN_PER_REQUEST} confirmations in one request."
        ));
    }
    if body
        .confirmation_cids
        .iter()
        .any(|cid| cid.trim().is_empty())
    {
        return refuse("A confirmation id is empty.".to_string());
    }
    if body
        .confirmation_cids
        .iter()
        .any(|cid| cid.len() > MAX_CONFIRMATION_ID_LEN)
    {
        return refuse(format!(
            "A confirmation id is longer than {MAX_CONFIRMATION_ID_LEN} bytes."
        ));
    }
    let served = data
        .party_credentials
        .read()
        .await
        .iter()
        .any(|credentials| credentials.dec_party_id == body.party_id);
    if !served {
        return Err(HttpResponse::NotFound().json(ErrorResponse {
            error: "This node does not serve the party.".to_string(),
        }));
    }
    let mut cids = body.confirmation_cids.clone();
    cids.sort();
    cids.dedup();
    Ok(cids)
}

/// The cause a failed hide or unhide gives its caller and its audit row. The
/// database error, which names tables, goes to the server log only.
const HIDING_WRITE_FAILED: &str = "the local database write failed. See the DecMan server log.";

/// The answer to a hide or unhide from a token without a subject. Both rows
/// name who made the change, so such a token would name nobody.
fn without_subject(actor: &AuditActor) -> Option<HttpResponse> {
    actor.sub.is_empty().then(|| {
        HttpResponse::Forbidden().json(ErrorResponse {
            error: "The token has no subject, so the change cannot record who made it.".to_string(),
        })
    })
}

/// Hides or unhides `cids` and writes the audit row in one transaction, so a
/// failed audit write leaves the hidden set as it was. On a failure the server
/// attempts a failure row outside the rolled-back transaction; that write
/// fails too when the audit table itself is broken. Returns how many
/// confirmations an unhide found hidden, or how many a hide named.
async fn change_hidden(
    db: &SqlitePool,
    event: HidingAuditEvent,
    party_id: &CantonId,
    cids: &[String],
    actor: &AuditActor,
) -> std::result::Result<u64, &'static str> {
    let change = async {
        let mut tx = db.begin_transaction().await?;
        let changed = match event {
            HidingAuditEvent::Hide => {
                // The `sub` is stable, while an email can change hands.
                tx.hide_confirmations(party_id, cids, &actor.sub).await?;
                cids.len() as u64
            }
            HidingAuditEvent::Unhide => tx.unhide_confirmations(party_id, cids).await?,
        };
        write_hiding_audit(&mut tx, event, party_id, cids, actor).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(changed)
    };
    match change.await {
        Ok(changed) => Ok(changed),
        Err(e) => {
            tracing::error!(%party_id, ?event, "Failed to change hidden confirmations: {e:#}");
            log_hiding_failure(db, event, party_id, cids, actor, HIDING_WRITE_FAILED).await;
            Err(HIDING_WRITE_FAILED)
        }
    }
}

/// Hide an action that cannot be archived, on this node only
///
/// Stores the confirmation ids and writes an audit row. Nothing is sent to the
/// ledger, and other nodes still list the action. `GET /governance/confirmations`
/// hides an action only while it cannot be archived and every one of its
/// confirmations is hidden.
#[utoipa::path(
    tag = "Governance",
    request_body = HideConfirmationsRequest,
    responses(
        (status = 200, description = "Confirmations hidden", body = MessageResponse),
        (status = 400, description = "No confirmation named, more than 100, an empty id, or an id over 256 bytes", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required, or the token has no subject", body = ErrorResponse),
        (status = 404, description = "This node does not serve the party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[post("/governance/hide")]
pub async fn hide_confirmations(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<HideConfirmationsRequest>,
) -> impl Responder {
    let actor = match require_admin(&http_req, data.admin_role.as_deref()) {
        Ok(principal) => AuditActor::from(&principal),
        Err(resp) => return resp,
    };
    if let Some(refusal) = without_subject(&actor) {
        return refusal;
    }
    let cids = match requested_confirmations(&data, &body).await {
        Ok(cids) => cids,
        Err(resp) => return resp,
    };
    let party_id = &body.party_id;
    match change_hidden(&data.db, HidingAuditEvent::Hide, party_id, &cids, &actor).await {
        Ok(_) => HttpResponse::Ok().json(MessageResponse {
            message: format!("Confirmations hidden on this node: {}.", cids.len()),
        }),
        Err(cause) => HttpResponse::InternalServerError().json(ErrorResponse {
            error: format!("Failed to hide the confirmations: {cause}"),
        }),
    }
}

/// Unhide confirmations hidden on this node
///
/// Deletes the stored hidden confirmations and writes an audit row. Nothing is
/// sent to the ledger. The action is listed again by default.
#[utoipa::path(
    tag = "Governance",
    request_body = HideConfirmationsRequest,
    responses(
        (status = 200, description = "Confirmations unhidden", body = MessageResponse),
        (status = 400, description = "No confirmation named, more than 100, an empty id, or an id over 256 bytes", body = ErrorResponse),
        (status = 401, description = "Unauthorized", body = ErrorResponse),
        (status = 403, description = "Forbidden: admin role required, or the token has no subject", body = ErrorResponse),
        (status = 404, description = "This node does not serve the party", body = ErrorResponse),
        (status = 500, description = "Internal server error", body = ErrorResponse)
    )
)]
#[post("/governance/unhide")]
pub async fn unhide_confirmations(
    http_req: HttpRequest,
    data: web::Data<AppState>,
    body: web::Json<HideConfirmationsRequest>,
) -> impl Responder {
    let actor = match require_admin(&http_req, data.admin_role.as_deref()) {
        Ok(principal) => AuditActor::from(&principal),
        Err(resp) => return resp,
    };
    if let Some(refusal) = without_subject(&actor) {
        return refusal;
    }
    let cids = match requested_confirmations(&data, &body).await {
        Ok(cids) => cids,
        Err(resp) => return resp,
    };
    let party_id = &body.party_id;
    match change_hidden(&data.db, HidingAuditEvent::Unhide, party_id, &cids, &actor).await {
        Ok(unhidden) => HttpResponse::Ok().json(MessageResponse {
            message: format!("Confirmations unhidden on this node: {unhidden}."),
        }),
        Err(cause) => HttpResponse::InternalServerError().json(ErrorResponse {
            error: format!("Failed to unhide the confirmations: {cause}"),
        }),
    }
}

#[cfg(test)]
pub(super) mod hiding_tests {
    use actix_web::{
        App, HttpMessage,
        dev::Service,
        http::{StatusCode, header::AUTHORIZATION},
        test as actix_test,
    };
    use serde_json::{Value, json};
    use sqlx::SqlitePool;

    use super::*;
    use crate::{
        auth::{Principal, mock::MOCK_USER_ID},
        config::{KeycloakConfig, PackageConfig, PartyCredentials},
        db::{MIGRATOR, schema::SchemaRead},
        error::Result,
        server::middleware::AuthMiddleware,
    };

    fn party_id() -> Result<CantonId> {
        CantonId::parse(&format!("dec::1220{}", "ab".repeat(32)))
    }

    /// Makes `party` one this node serves.
    pub(in super::super) async fn serve(data: &AppState, party: &CantonId) -> Result {
        data.party_credentials.write().await.push(PartyCredentials {
            dec_party_id: party.clone(),
            member_party_id: CantonId::parse(&format!("member::1220{}", "cd".repeat(32)))?,
            user_id: "user".to_string(),
            keycloak: KeycloakConfig::default(),
            auth0: None,
            packages: PackageConfig::default(),
        });
        Ok(())
    }

    /// A test state on `pool` that serves the party of these tests.
    async fn served_state(pool: &SqlitePool) -> Result<web::Data<AppState>> {
        let data = AppState::for_test_on(None, pool.clone());
        serve(&data, &party_id()?).await?;
        Ok(data)
    }

    fn request(uri: &str, cids: &[&str]) -> Result<actix_test::TestRequest> {
        Ok(actix_test::TestRequest::post()
            .uri(uri)
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .set_json(json!({ "party_id": party_id()?, "confirmation_cids": cids })))
    }

    /// Sends one request to the hide and unhide routes, as an admin.
    async fn send(pool: &SqlitePool, uri: &str, cids: &[&str]) -> Result<(StatusCode, Value)> {
        send_to(served_state(pool).await?, uri, cids).await
    }

    /// Sends one request to the hide and unhide routes of `data`, as an admin.
    async fn send_to(
        data: web::Data<AppState>,
        uri: &str,
        cids: &[&str],
    ) -> Result<(StatusCode, Value)> {
        let app = actix_test::init_service(
            App::new()
                .app_data(data)
                .wrap(AuthMiddleware)
                .service(hide_confirmations)
                .service(unhide_confirmations),
        )
        .await;
        let response = actix_test::call_service(&app, request(uri, cids)?.to_request()).await;
        let status = response.status();
        Ok((status, actix_test::read_body_json(response).await))
    }

    async fn hidden(pool: &SqlitePool) -> Result<Vec<String>> {
        Ok(pool
            .get_hidden_confirmations(&party_id()?)
            .await?
            .into_iter()
            .map(|row| row.contract_id)
            .collect())
    }

    #[actix_web::test]
    async fn hide_and_unhide_require_the_admin_role() -> Result {
        let app = actix_test::init_service(
            App::new()
                .app_data(AppState::for_test_as_non_admin().await?)
                .wrap(AuthMiddleware)
                .service(hide_confirmations)
                .service(unhide_confirmations),
        )
        .await;
        for uri in ["/governance/hide", "/governance/unhide"] {
            let response =
                actix_test::call_service(&app, request(uri, &["00stuck"])?.to_request()).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        Ok(())
    }

    /// The test state has no ledger. Hiding needs none.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hide_is_stored_once_per_confirmation_and_audited(pool: SqlitePool) -> Result {
        let (status, body) = send(&pool, "/governance/hide", &["00b", "00a", "00a"]).await?;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["message"], "Confirmations hidden on this node: 2.");
        assert_eq!(hidden(&pool).await?, ["00a", "00b"]);
        let rows = pool.get_hidden_confirmations(&party_id()?).await?;
        assert!(rows.iter().all(|r| r.hidden_by == MOCK_USER_ID));

        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].event_type, "hide");
        assert_eq!(audit[0].action_summary, "hide_confirmations");
        assert_eq!(audit[0].status, "success");
        assert_eq!(audit[0].governance_type, "none");
        let details: Value = serde_json::from_str(&audit[0].details)?;
        assert_eq!(details["confirmation_cids"], json!(["00a", "00b"]));
        assert_eq!(details["admin_sub"], MOCK_USER_ID);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unhide_removes_the_hidden_confirmations_and_is_audited(pool: SqlitePool) -> Result {
        let ids = vec!["00a".to_string(), "00b".to_string()];
        pool.hide_confirmations(&party_id()?, &ids, "admin").await?;

        let (status, body) = send(&pool, "/governance/unhide", &["00a", "00other"]).await?;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["message"], "Confirmations unhidden on this node: 1.");
        assert_eq!(hidden(&pool).await?, ["00b"]);
        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].event_type, "unhide");
        assert_eq!(audit[0].action_summary, "unhide_confirmations");
        assert_eq!(audit[0].status, "success");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_request_without_a_confirmation_is_refused(pool: SqlitePool) -> Result {
        for uri in ["/governance/hide", "/governance/unhide"] {
            for cids in [&[][..], &["00a", " "][..]] {
                let (status, body) = send(&pool, uri, cids).await?;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {cids:?}: {body}");
            }
        }

        assert!(hidden(&pool).await?.is_empty());
        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        assert!(audit.is_empty());
        Ok(())
    }

    /// A hide or an unhide and its audit row commit together. When the row
    /// cannot be written, the hidden set stays as it was.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_audit_write_undoes_the_change(pool: SqlitePool) -> Result {
        pool.hide_confirmations(&party_id()?, &["00kept".to_string()], "admin")
            .await?;
        sqlx::query("DROP TABLE governance_audit")
            .execute(&pool)
            .await?;

        let (status, body) = send(&pool, "/governance/hide", &["00new"]).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let (status, body) = send(&pool, "/governance/unhide", &["00kept"]).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

        assert_eq!(hidden(&pool).await?, ["00kept"]);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hide_stores_the_admin_sub_and_no_email(pool: SqlitePool) -> Result {
        let actor = AuditActor {
            sub: "admin-sub".to_string(),
            email: Some("admin@example.com".to_string()),
        };

        change_hidden(
            &pool,
            HidingAuditEvent::Hide,
            &party_id()?,
            &["00a".to_string()],
            &actor,
        )
        .await
        .map_err(anyhow::Error::msg)?;

        let rows = pool.get_hidden_confirmations(&party_id()?).await?;
        assert_eq!(rows[0].hidden_by, "admin-sub");
        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        let details: Value = serde_json::from_str(&audit[0].details)?;
        assert_eq!(details["admin_sub"], "admin-sub");
        // Any signed-in user can read the audit trail.
        assert!(details.get("admin_email").is_none(), "{details}");
        Ok(())
    }

    /// The hidden row names who hid the action, so a token without a subject
    /// cannot hide anything.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_hide_by_a_token_without_a_subject_is_refused(pool: SqlitePool) -> Result {
        let data = served_state(&pool).await?;
        let roles: Vec<String> = data.admin_role.iter().cloned().collect();
        let app = actix_test::init_service(
            App::new()
                .app_data(data)
                .wrap_fn(move |request, service| {
                    request.extensions_mut().insert(Principal {
                        sub: String::new(),
                        issuer: "test".to_string(),
                        roles: roles.clone(),
                        email: Some("admin@example.com".to_string()),
                    });
                    service.call(request)
                })
                .service(hide_confirmations),
        )
        .await;

        let response =
            actix_test::call_service(&app, request("/governance/hide", &["00a"])?.to_request())
                .await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: Value = actix_test::read_body_json(response).await;
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("no subject")),
            "{body}"
        );
        assert!(hidden(&pool).await?.is_empty());
        assert!(
            pool.get_governance_audit(&party_id()?, 50, 0)
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// The unhide row names who made the change too, so a token without a
    /// subject cannot unhide anything either.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unhide_by_a_token_without_a_subject_is_refused(pool: SqlitePool) -> Result {
        pool.hide_confirmations(&party_id()?, &["00a".to_string()], "admin")
            .await?;
        let data = served_state(&pool).await?;
        let roles: Vec<String> = data.admin_role.iter().cloned().collect();
        let app = actix_test::init_service(
            App::new()
                .app_data(data)
                .wrap_fn(move |request, service| {
                    request.extensions_mut().insert(Principal {
                        sub: String::new(),
                        issuer: "test".to_string(),
                        roles: roles.clone(),
                        email: None,
                    });
                    service.call(request)
                })
                .service(unhide_confirmations),
        )
        .await;

        let response =
            actix_test::call_service(&app, request("/governance/unhide", &["00a"])?.to_request())
                .await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(hidden(&pool).await?, ["00a"]);
        assert!(
            pool.get_governance_audit(&party_id()?, 50, 0)
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// A failed change answers and records a fixed cause. The database error
    /// names a table, and any signed-in user can read the audit trail. With
    /// the audit table writable, the failure row is written.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_change_records_its_cause_without_database_detail(pool: SqlitePool) -> Result {
        sqlx::query("ALTER TABLE governance_hidden_confirmation RENAME TO broken")
            .execute(&pool)
            .await?;

        for (uri, verb) in [
            ("/governance/hide", "hide"),
            ("/governance/unhide", "unhide"),
        ] {
            let (status, body) = send(&pool, uri, &["00a"]).await?;

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}");
            assert_eq!(
                body["error"],
                json!(format!(
                    "Failed to {verb} the confirmations: {HIDING_WRITE_FAILED}"
                )),
                "{uri}"
            );
        }
        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        assert_eq!(audit.len(), 2);
        for row in audit {
            assert_eq!(row.status, "failed");
            assert_eq!(row.error_message.as_deref(), Some(HIDING_WRITE_FAILED));
        }
        Ok(())
    }

    /// The server stores what it is given, so a request is bounded: at most
    /// 100 ids, each at most 256 bytes.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_request_over_the_limits_is_refused(pool: SqlitePool) -> Result {
        let ids: Vec<String> = (0..=100).map(|i| format!("00{i:03}")).collect();
        let too_many: Vec<&str> = ids.iter().map(String::as_str).collect();
        let long = "0".repeat(257);
        for uri in ["/governance/hide", "/governance/unhide"] {
            for cids in [&too_many[..], &[long.as_str()][..]] {
                let (status, body) = send(&pool, uri, cids).await?;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            }
        }
        assert!(hidden(&pool).await?.is_empty());

        let longest = "0".repeat(256);
        let mut at_the_limits = too_many[..99].to_vec();
        at_the_limits.push(&longest);
        let (status, body) = send(&pool, "/governance/hide", &at_the_limits).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(hidden(&pool).await?.len(), 100);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_party_this_node_does_not_serve_is_refused(pool: SqlitePool) -> Result {
        for uri in ["/governance/hide", "/governance/unhide"] {
            let data = AppState::for_test_on(None, pool.clone());
            let (status, body) = send_to(data, uri, &["00a"]).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }

        assert!(hidden(&pool).await?.is_empty());
        let audit = pool.get_governance_audit(&party_id()?, 50, 0).await?;
        assert!(audit.is_empty());
        Ok(())
    }
}
