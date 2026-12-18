//! The check that keeps a tenant key off a party in this node's own
//! namespace.

use actix_web::{HttpResponse, web};

use super::audit::record_refusal;
use crate::{
    config::NodeConfig,
    server::{
        AppState, middleware::TenantKey, tenant_call_audit::TenantEndpoint, types::ErrorResponse,
    },
};

/// Refuse a key that is not an operator key on a party whose namespace is
/// this node's own.
///
/// The node's participant key is that party's namespace key. So a tenant call
/// on such a party acts with the node's own authority, and only the node's
/// operator may make it. Insecure/test mode checks no key and passes. The
/// namespace is compared without regard to case, so a party id spelled in
/// upper case gets the same answer.
///
/// # Errors
/// A 403 for a tenant key on a party in this node's own namespace.
#[allow(clippy::result_large_err)]
pub(super) fn require_operator_for_own_party(
    config: &NodeConfig,
    key: Option<&TenantKey>,
    party_id: &str,
) -> Result<(), HttpResponse> {
    let Some(key) = key else {
        return Ok(());
    };
    if key.operator {
        return Ok(());
    }
    // A node that has not resolved its participant id cannot tell, so it
    // refuses.
    let own = config.node.participant_id.as_ref().is_none_or(|own| {
        party_id
            .rsplit_once("::")
            .is_some_and(|(_, ns)| ns.eq_ignore_ascii_case(&own.namespace.to_hex()))
    });
    if !own {
        return Ok(());
    }
    tracing::warn!(
        key_index = key.index,
        key_id = %key.id,
        %party_id,
        "refused a tenant key on a party in this node's own namespace"
    );
    Err(HttpResponse::Forbidden().json(ErrorResponse {
        error: format!(
            "{party_id} is in this node's own namespace; only an operator key from \
             DECPM_OPERATOR_API_KEYS may act on it"
        ),
    }))
}

/// [`require_operator_for_own_party`] for a call that the audit covers. A
/// refusal gets its audit row.
pub(super) async fn refuse_own_party(
    data: &web::Data<AppState>,
    key: Option<&TenantKey>,
    endpoint: TenantEndpoint,
    party_id: &str,
) -> Option<HttpResponse> {
    let refusal = require_operator_for_own_party(&data.config, key, party_id).err()?;
    Some(record_refusal(data, key.cloned(), endpoint, party_id.to_string(), refusal).await)
}

/// Tenant calls on a party in this node's own namespace. The node signs for
/// such a party with its own key, so only an operator key may make them.
#[cfg(test)]
mod tests {
    use actix_web::{App, http::StatusCode, test as actix_test};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use sqlx::SqlitePool;

    use super::{
        super::{
            tenant_acs_import, tenant_acs_snapshot, tenant_add_hosts_authorize,
            tenant_add_hosts_execute, tenant_add_hosts_publish, tenant_add_hosts_stage,
            tenant_local_party_adopt_execute, tenant_local_party_adopt_prepare,
            tenant_threshold_authorize, tenant_threshold_execute, tenant_unhost,
        },
        *,
    };
    use crate::{
        canton_id::CantonId,
        db::MIGRATOR,
        server::{middleware::AuthMiddleware, tenant_call_audit},
    };

    fn this_node() -> String {
        format!("participant-3::1220{}", "bb".repeat(32))
    }

    fn other_node() -> String {
        format!("participant-4::1220{}", "cc".repeat(32))
    }

    fn own_party() -> String {
        format!("alice::1220{}", "bb".repeat(32))
    }

    fn other_party() -> String {
        format!("alice::1220{}", "aa".repeat(32))
    }

    /// A node with the tenant key `tenant` and the operator key `operator`.
    fn state(db: SqlitePool) -> web::Data<AppState> {
        limited_state(db, 0)
    }

    /// [`state`] with a budget of `limit` calls per minute for each key.
    fn limited_state(db: SqlitePool, limit: u32) -> web::Data<AppState> {
        let Ok(mut state) =
            std::sync::Arc::try_unwrap(AppState::for_test_on(None, db).into_inner())
        else {
            panic!("the freshly built state has no other owner");
        };
        state.test_mode = false;
        state.config.tenant_api_keys = vec!["tenant".to_string()];
        state.config.operator_api_keys = vec!["operator".to_string()];
        state.config.tenant_rate_limit_per_minute = limit;
        state.config.node.participant_id = CantonId::parse(&this_node()).ok();
        // Nothing listens here, so a Canton call fails at once.
        state.config.canton.admin_api_host = "127.0.0.1".to_string();
        state.config.canton.admin_api_port = 1;
        web::Data::new(state)
    }

    /// One request to each tenant call that can act on `party`, sent with
    /// `key`.
    fn calls(party: &str, key: &str) -> Vec<(&'static str, actix_test::TestRequest)> {
        let bearer = ("Authorization", format!("Bearer {key}"));
        let post = |uri: &str, body: Value| {
            actix_test::TestRequest::post()
                .uri(uri)
                .insert_header(bearer.clone())
                .set_json(body)
        };
        let signed = json!({
            "party_id": party,
            "base_serial": 1,
            "topology_transactions": ["AQID"],
            "signatures": ["BAU="],
            "signed_by": "1220aa",
        });
        let public_key = STANDARD.encode([7u8; 32]);
        vec![
            (
                "add-hosts/authorize",
                post(
                    "/v0/tenant/add-hosts/authorize",
                    json!({
                        "party_id": party,
                        "permission": "submission",
                        "new_hosts": [other_node()],
                        "base_serial": 1,
                    }),
                ),
            ),
            (
                "add-hosts/execute",
                post("/v0/tenant/add-hosts/execute", signed.clone()),
            ),
            (
                "add-hosts/stage",
                post(
                    "/v0/tenant/add-hosts/stage",
                    json!({
                        "party_id": party,
                        "permission": "submission",
                        "new_hosts": [this_node()],
                        "base_serial": 1,
                    }),
                ),
            ),
            (
                "add-hosts/publish",
                post(
                    "/v0/tenant/add-hosts/publish",
                    json!({
                        "party_id": party,
                        "permission": "submission",
                        "new_hosts": [other_node()],
                        "base_serial": 1,
                        "signed_topology_transactions": ["AQID"],
                    }),
                ),
            ),
            (
                "threshold/authorize",
                post(
                    "/v0/tenant/threshold/authorize",
                    json!({"party_id": party, "new_threshold": 1, "base_serial": 1}),
                ),
            ),
            (
                "threshold/execute",
                post("/v0/tenant/threshold/execute", signed.clone()),
            ),
            (
                "adopt-key/prepare",
                post(
                    "/v0/tenant/local-party/adopt-key/prepare",
                    json!({"party_id": party, "public_key": public_key, "base_serial": 1}),
                ),
            ),
            (
                "adopt-key/execute",
                post(
                    "/v0/tenant/local-party/adopt-key/execute",
                    json!({
                        "party_id": party,
                        "base_serial": 1,
                        "public_key": public_key,
                        "topology_transactions": ["AQID"],
                        "signatures": ["BAU="],
                        "signed_by": "1220aa",
                    }),
                ),
            ),
            (
                "unhost",
                post(
                    "/v0/tenant/unhost",
                    json!({"party_id": party, "participant_id": other_node(), "base_serial": 1}),
                ),
            ),
            (
                "acs",
                actix_test::TestRequest::get()
                    .uri(&format!(
                        "/v0/tenant/{party}/acs/{target}?base_serial=1&seq=1",
                        target = other_node()
                    ))
                    .insert_header(bearer.clone()),
            ),
            (
                "import",
                post(
                    "/v0/tenant/add-hosts/import",
                    json!({
                        "party_id": party,
                        "base_serial": 1,
                        "seq": 1,
                        "chunk": "AQID",
                        "end": false,
                    }),
                ),
            ),
        ]
    }

    /// The status and body of each of [`calls`].
    async fn answers(
        db: SqlitePool,
        party: &str,
        key: &str,
    ) -> Vec<(&'static str, StatusCode, Value)> {
        let app = actix_test::init_service(
            App::new()
                .app_data(state(db))
                .wrap(AuthMiddleware)
                .service(tenant_add_hosts_authorize)
                .service(tenant_add_hosts_execute)
                .service(tenant_add_hosts_stage)
                .service(tenant_add_hosts_publish)
                .service(tenant_threshold_authorize)
                .service(tenant_threshold_execute)
                .service(tenant_local_party_adopt_prepare)
                .service(tenant_local_party_adopt_execute)
                .service(tenant_unhost)
                .service(tenant_acs_snapshot)
                .service(tenant_acs_import),
        )
        .await;
        let mut answers = Vec::new();
        for (label, request) in calls(party, key) {
            let response = actix_test::call_service(&app, request.to_request()).await;
            let status = response.status();
            let body = actix_test::read_body(response).await;
            answers.push((
                label,
                status,
                serde_json::from_slice(&body).unwrap_or(Value::Null),
            ));
        }
        answers
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_tenant_key_is_refused_on_every_call_for_an_own_party(
        db: SqlitePool,
    ) -> anyhow::Result<()> {
        let answers = answers(db.clone(), &own_party(), "tenant").await;
        assert_eq!(answers.len(), 11);
        for (label, status, body) in answers {
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
            let error = body["error"].as_str().unwrap_or_default();
            assert!(error.contains("DECPM_OPERATOR_API_KEYS"), "{label}: {body}");
        }
        // Each call that the audit covers records its refusal. The ACS block
        // read, adopt-key prepare and unhost are not audited calls.
        let rows = tenant_call_audit::list(&db, None, 100).await?;
        let mut endpoints: Vec<&str> = rows.iter().map(|row| row.endpoint.as_str()).collect();
        endpoints.sort_unstable();
        assert_eq!(
            endpoints,
            [
                "/v0/tenant/add-hosts/authorize",
                "/v0/tenant/add-hosts/execute",
                "/v0/tenant/add-hosts/import (start)",
                "/v0/tenant/add-hosts/publish",
                "/v0/tenant/add-hosts/stage",
                "/v0/tenant/local-party/adopt-key/execute",
                "/v0/tenant/threshold/authorize",
                "/v0/tenant/threshold/execute",
            ]
        );
        let tenant = crate::server::middleware::tenant_key_id("tenant");
        for row in &rows {
            assert_eq!(row.http_status, Some(403), "{}", row.endpoint);
            assert_eq!(row.key_index, Some(0), "{}", row.endpoint);
            assert_eq!(
                row.key_id.as_deref(),
                Some(tenant.as_str()),
                "{}",
                row.endpoint
            );
            assert_eq!(
                row.party_id.as_deref(),
                Some(own_party().as_str()),
                "{}",
                row.endpoint
            );
            let error = row.error.as_deref().unwrap_or_default();
            assert!(
                error.contains("DECPM_OPERATOR_API_KEYS"),
                "{}: {error}",
                row.endpoint
            );
        }
        Ok(())
    }

    /// A refused import block spends budget, so a key cannot write audit
    /// rows past its limit.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_refused_import_block_spends_budget(db: SqlitePool) -> anyhow::Result<()> {
        let app = actix_test::init_service(
            App::new()
                .app_data(limited_state(db.clone(), 1))
                .wrap(AuthMiddleware)
                .service(tenant_acs_import),
        )
        .await;
        let import = || {
            calls(&own_party(), "tenant")
                .into_iter()
                .find_map(|(label, request)| (label == "import").then_some(request))
                .map(actix_test::TestRequest::to_request)
        };
        let Some(first) = import() else {
            anyhow::bail!("calls() has no import");
        };
        let first = actix_test::call_service(&app, first).await;
        assert_eq!(first.status(), StatusCode::FORBIDDEN);
        let Some(second) = import() else {
            anyhow::bail!("calls() has no import");
        };
        let second = actix_test::call_service(&app, second).await;
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);

        let rows = tenant_call_audit::list(&db, None, 100).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].endpoint, "/v0/tenant/add-hosts/import (start)");
        assert_eq!(rows[0].http_status, Some(403));
        Ok(())
    }

    /// A party id with its namespace in upper case names the same party.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_check_ignores_the_case_of_the_namespace(db: SqlitePool) {
        let party = format!("alice::1220{}", "BB".repeat(32));
        for (label, status, body) in answers(db, &party, "tenant").await {
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        }
    }

    /// Only the check answers 403, so any other status shows the call got past
    /// it. Here every call then fails at a Canton that is not there, or at
    /// validation.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_operator_key_passes_the_check_on_an_own_party(db: SqlitePool) {
        for (label, status, body) in answers(db, &own_party(), "operator").await {
            assert_ne!(status, StatusCode::FORBIDDEN, "{label}: {body}");
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{label}: {body}");
        }
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_tenant_key_passes_the_check_on_a_party_in_another_namespace(db: SqlitePool) {
        for (label, status, body) in answers(db, &other_party(), "tenant").await {
            assert_ne!(status, StatusCode::FORBIDDEN, "{label}: {body}");
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{label}: {body}");
        }
    }

    /// A node that does not know its own participant id cannot tell which
    /// parties are its own, so it refuses a tenant key on every party.
    #[test]
    fn a_node_without_a_participant_id_refuses_a_tenant_key() {
        let config = NodeConfig::default();
        let tenant = TenantKey {
            index: 0,
            id: "0123456789abcdef".to_string(),
            operator: false,
        };
        let operator = TenantKey {
            operator: true,
            ..tenant.clone()
        };
        let refused = require_operator_for_own_party(&config, Some(&tenant), &other_party());
        assert!(refused.is_err_and(|resp| resp.status() == StatusCode::FORBIDDEN));
        assert!(require_operator_for_own_party(&config, Some(&operator), &other_party()).is_ok());
        // Insecure/test mode checks no key.
        assert!(require_operator_for_own_party(&config, None, &other_party()).is_ok());
    }
}
