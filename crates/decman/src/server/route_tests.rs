//! The HTTP API that `start_server` mounts: the method and path of each
//! route, and the auth check that each guarded handler runs first.
//!
//! The tests reach each handler as `handlers::<name>`, the path that
//! `start_server` mounts it by, so a lost re-export fails to compile here.

use actix_web::{
    App, HttpResponse,
    http::{Method, StatusCode},
    test::{self as actix_test, TestRequest},
    web,
};
use serde_json::{Value, json};
use utoipa_actix_web::AppExt;

use super::{AppState, handlers, middleware::AuthMiddleware};
use crate::{canton_id::CantonId, config::PartyCredentials};

/// Every route that `start_server` mounts, as `METHOD path`.
const ROUTES: [&str; 117] = [
    "DELETE /acs-import-quarantine",
    "POST /add-party",
    "POST /add-party/cancel",
    "GET /add-party/status",
    "GET /auth-config",
    "POST /auth/grant-rights",
    "GET /auth/status",
    "POST /auth/test",
    "GET /block-list-shards",
    "POST /change-threshold",
    "POST /change-threshold/cancel",
    "GET /change-threshold/status",
    "POST /contracts",
    "POST /contracts/cancel",
    "GET /contracts/query",
    "GET /contracts/status",
    "GET /coupon-reassignment-delegation",
    "GET /credential-offers",
    "GET /credentials",
    "POST /dars/cancel",
    "POST /dars/distribute",
    "POST /dars/distribute-package",
    "GET /dars/distribute/status",
    "POST /dars/upload",
    "GET /decentralized-parties",
    "GET /external-parties",
    "POST /external-parties/{party_id}/unhost",
    "GET /external-parties/{party_id}/unhost-audit",
    "GET /external-parties/{party_id}/unhost/preview",
    "DELETE /former-parties",
    "GET /former-parties",
    "POST /former-parties/purge",
    "GET /former-parties/purge-preview",
    "POST /former-parties/reconnect",
    "GET /governance/audit",
    "GET /governance/burn-requests",
    "POST /governance/cancel",
    "POST /governance/cancel-proposal",
    "GET /governance/chain-audit",
    "POST /governance/confirm",
    "GET /governance/confirmations",
    "POST /governance/execute",
    "POST /governance/expire",
    "POST /governance/hide",
    "GET /governance/known-members",
    "GET /governance/mint-requests",
    "GET /governance/proposals",
    "POST /governance/propose",
    "GET /governance/state",
    "GET /governance/transfer-instructions",
    "POST /governance/unhide",
    "GET /healthz",
    "GET /holdings",
    "GET /instruments",
    "GET /invitations",
    "POST /invitations/accept",
    "POST /invitations/decline",
    "GET /invitations/handled",
    "GET /invitations/{id}/dars/{index}",
    "POST /keys/kms-check",
    "GET /keys/status",
    "POST /kick",
    "POST /kick/cancel",
    "GET /kick/status",
    "GET /network-config",
    "POST /network-config",
    "GET /network-info",
    "GET /node-config",
    "GET /node-health",
    "POST /onboarding",
    "POST /onboarding/cancel",
    "GET /onboarding/status",
    "GET /open-mining-round",
    "GET /operator-info",
    "GET /packages",
    "GET /packages/compare-peers",
    "GET /packages/expected-versions",
    "GET /packages/vetted",
    "GET /participants-status",
    "PUT /party-config",
    "POST /party-config/discover-member-party",
    "GET /party-config/{dec_party_id}",
    "GET /provider-configurations",
    "GET /registrar-service-requests",
    "GET /reward-status",
    "POST /rotate-key",
    "POST /rotate-key/cancel",
    "GET /rotate-key/status",
    "GET /services/provider",
    "GET /services/registrar",
    "GET /services/user",
    "GET /tenant-call-audit",
    "POST /token-standard-contracts",
    "GET /transfer-factories",
    "GET /transfer-preapprovals",
    "POST /v0/tenant/add-hosts/authorize",
    "POST /v0/tenant/add-hosts/execute",
    "POST /v0/tenant/add-hosts/import",
    "POST /v0/tenant/add-hosts/prepare",
    "POST /v0/tenant/add-hosts/publish",
    "POST /v0/tenant/add-hosts/stage",
    "POST /v0/tenant/execute",
    "POST /v0/tenant/local-party/adopt-key/execute",
    "POST /v0/tenant/local-party/adopt-key/prepare",
    "POST /v0/tenant/prepare",
    "POST /v0/tenant/threshold/authorize",
    "POST /v0/tenant/threshold/execute",
    "POST /v0/tenant/threshold/prepare",
    "POST /v0/tenant/unhost",
    "GET /v0/tenant/{party}/acs/{target}",
    "GET /v0/tenant/{party}/state",
    "GET /v0/tenant/{party}/status",
    "GET /workflows",
    "POST /workflows/{instance_name}/cancel",
    "POST /workflows/{instance_name}/dismiss",
    "POST /workflows/{instance_name}/invitations/resend",
    "POST /workflows/{instance_name}/retry",
];

/// Mounts every handler on a utoipa app, in the order `start_server` uses.
macro_rules! mount_every_route {
    ($app:expr) => {
        $app.service(handlers::healthz)
            .service(handlers::get_network_config)
            .service(handlers::save_network_config)
            .service(handlers::get_node_config)
            .service(handlers::get_decentralized_parties)
            .service(handlers::get_participants_status)
            .service(handlers::get_node_health)
            .service(handlers::compare_peer_packages)
            .service(handlers::get_vetted_packages)
            .service(handlers::get_expected_versions)
            .service(handlers::clear_acs_import_quarantine)
            .service(handlers::list_former_parties)
            .service(handlers::preview_former_party_purge)
            .service(handlers::purge_former_party)
            .service(handlers::reconnect_after_purge)
            .service(handlers::dismiss_former_party)
            .service(handlers::start_kick)
            .service(handlers::get_kick_status)
            .service(handlers::cancel_kick)
            .service(handlers::start_add_party)
            .service(handlers::get_add_party_status)
            .service(handlers::cancel_add_party)
            .service(handlers::start_change_threshold)
            .service(handlers::get_change_threshold_status)
            .service(handlers::cancel_change_threshold)
            .service(handlers::start_rotate_key)
            .service(handlers::get_rotate_key_status)
            .service(handlers::cancel_rotate_key)
            .service(handlers::list_external_parties)
            .service(handlers::unhost_external_party)
            .service(handlers::preview_unhost_external_party)
            .service(handlers::get_unhost_audit)
            .service(handlers::get_tenant_call_audit)
            .service(handlers::tenant_prepare)
            .service(handlers::tenant_execute)
            .service(handlers::tenant_add_hosts_prepare)
            .service(handlers::tenant_add_hosts_authorize)
            .service(handlers::tenant_add_hosts_execute)
            .service(handlers::tenant_add_hosts_stage)
            .service(handlers::tenant_add_hosts_publish)
            .service(handlers::tenant_acs_snapshot)
            .service(handlers::tenant_acs_import)
            .service(handlers::tenant_threshold_prepare)
            .service(handlers::tenant_threshold_authorize)
            .service(handlers::tenant_threshold_execute)
            .service(handlers::tenant_local_party_adopt_prepare)
            .service(handlers::tenant_local_party_adopt_execute)
            .service(handlers::tenant_party_state)
            .service(handlers::tenant_unhost)
            .service(handlers::tenant_status)
            .service(handlers::start_onboarding)
            .service(handlers::get_onboarding_status)
            .service(handlers::cancel_onboarding)
            .service(handlers::start_contracts)
            .service(handlers::get_contracts_status)
            .service(handlers::cancel_contracts)
            .service(handlers::upload_dars_local)
            .service(handlers::start_dars)
            .service(handlers::start_dars_for_package)
            .service(handlers::get_dars_status)
            .service(handlers::cancel_dars)
            .service(handlers::list_workflows)
            .service(handlers::dismiss_workflow)
            .service(handlers::retry_workflow)
            .service(handlers::cancel_workflow_instance)
            .service(handlers::resend_workflow_invitations)
            .service(handlers::get_key_status)
            .service(handlers::check_kms_signing)
            .service(handlers::get_invitations)
            .service(handlers::list_handled_invitations)
            .service(handlers::get_invitation_dar)
            .service(handlers::accept_invitation)
            .service(handlers::decline_invitation)
            .service(handlers::get_auth_config)
            .service(handlers::get_auth_status)
            .service(handlers::test_auth)
            .service(handlers::grant_rights)
            .service(handlers::get_governance)
            .service(handlers::get_governance_state)
            .service(handlers::get_proposals_page)
            .service(handlers::get_known_members)
            .service(handlers::get_provider_services_handler)
            .service(handlers::get_user_services_handler)
            .service(handlers::get_credential_offers_handler)
            .service(handlers::get_credentials_handler)
            .service(handlers::get_registrar_service_requests_handler)
            .service(handlers::get_provider_configurations_handler)
            .service(handlers::get_block_list_shards_handler)
            .service(handlers::get_registrar_services_handler)
            .service(handlers::get_instruments_handler)
            .service(handlers::get_transfer_instructions_handler)
            .service(handlers::get_mint_requests_handler)
            .service(handlers::get_burn_requests_handler)
            .service(handlers::get_transfer_preapprovals_handler)
            .service(handlers::get_transfer_factories_handler)
            .service(handlers::get_holdings_handler)
            .service(handlers::query_contracts_handler)
            .service(handlers::get_packages)
            .service(handlers::propose_action)
            .service(handlers::confirm_action)
            .service(handlers::execute_action)
            .service(handlers::expire_confirmation)
            .service(handlers::cancel_confirmation)
            .service(handlers::cancel_proposal)
            .service(handlers::hide_confirmations)
            .service(handlers::unhide_confirmations)
            .service(handlers::get_governance_audit)
            .service(handlers::get_governance_chain_audit)
            .service(handlers::get_token_standard_contracts)
            .service(handlers::get_coupon_reassignment_delegation)
            .service(handlers::get_reward_status)
            .service(handlers::get_network_info)
            .service(handlers::get_open_mining_round)
            .service(handlers::get_operator_info)
            .service(handlers::get_party_config)
            .service(handlers::save_party_config)
            .service(handlers::discover_member_party)
    };
}

/// `route` with each path parameter filled in with a value its handler parses.
fn request_path(route: &str) -> String {
    route
        .split('/')
        .map(|segment| match segment {
            "{index}" => "0",
            s if s.starts_with('{') => "x",
            s => s,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn party() -> String {
    format!("dec-party::1220{}", "ab".repeat(32))
}

fn host() -> String {
    format!("participant-2::1220{}", "cd".repeat(32))
}

/// Party credentials on the node, so `PUT /party-config` is past its
/// first-run bootstrap and checks the admin role.
async fn configure_a_party(data: &web::Data<AppState>) -> anyhow::Result<()> {
    let party = CantonId::parse(&party())?;
    data.party_credentials.write().await.push(PartyCredentials {
        dec_party_id: party.clone(),
        member_party_id: party,
        user_id: "user".to_string(),
        keycloak: Default::default(),
        auth0: None,
        packages: Default::default(),
    });
    Ok(())
}

/// A request to each route whose handler refuses a caller without the
/// admin role, with a body its extractors accept. `GET /governance/confirmations`
/// is not here: it serves every caller and only withholds payloads.
fn admin_calls() -> Vec<(&'static str, TestRequest)> {
    let p = party();
    let post = |uri: &str, body: Value| TestRequest::post().uri(uri).set_json(body);
    let action = json!({"type": "governance_set_threshold", "new_threshold": 1});
    vec![
        (
            "DELETE /acs-import-quarantine",
            TestRequest::delete().uri(&format!(
                "/acs-import-quarantine?party_id={p}&participant_id={}",
                host()
            )),
        ),
        (
            "POST /add-party",
            post(
                "/add-party",
                json!({
                    "decentralized_party_id": p,
                    "new_participant_id": host(),
                    "new_threshold": 2,
                }),
            ),
        ),
        (
            "POST /add-party/cancel",
            TestRequest::post().uri("/add-party/cancel"),
        ),
        (
            "POST /auth/grant-rights",
            post(
                "/auth/grant-rights",
                json!({
                    "dec_party_id": p,
                    "admin_client_id": "id",
                    "admin_client_secret": "secret",
                }),
            ),
        ),
        (
            "POST /change-threshold",
            post(
                "/change-threshold",
                json!({"decentralized_party_id": p, "new_threshold": 2}),
            ),
        ),
        (
            "POST /change-threshold/cancel",
            TestRequest::post().uri("/change-threshold/cancel"),
        ),
        (
            "POST /contracts",
            post(
                "/contracts",
                json!({
                    "decentralized_party_id": p,
                    "participant_ids": [],
                    "participant_parties": [],
                    "operator_party": p,
                }),
            ),
        ),
        (
            "POST /contracts/cancel",
            TestRequest::post().uri("/contracts/cancel"),
        ),
        ("POST /dars/cancel", TestRequest::post().uri("/dars/cancel")),
        (
            "POST /dars/distribute",
            post("/dars/distribute", json!({"dar_files": []})),
        ),
        (
            "POST /dars/distribute-package",
            post(
                "/dars/distribute-package",
                json!({"package_id": "pkg", "peer_ids": []}),
            ),
        ),
        (
            "POST /dars/upload",
            post("/dars/upload", json!({"dar_files": []})),
        ),
        (
            "POST /external-parties/{party_id}/unhost",
            post(
                &format!("/external-parties/{p}/unhost"),
                json!({"base_serial": 1}),
            ),
        ),
        (
            "GET /external-parties/{party_id}/unhost/preview",
            TestRequest::get().uri(&format!("/external-parties/{p}/unhost/preview")),
        ),
        (
            "DELETE /former-parties",
            TestRequest::delete().uri(&format!("/former-parties?party_id={p}")),
        ),
        (
            "POST /former-parties/purge",
            post("/former-parties/purge", json!({"party_id": p})),
        ),
        (
            "GET /former-parties/purge-preview",
            TestRequest::get().uri(&format!("/former-parties/purge-preview?party_id={p}")),
        ),
        (
            "POST /former-parties/reconnect",
            post("/former-parties/reconnect", json!({"party_id": p})),
        ),
        (
            "POST /governance/cancel",
            post(
                "/governance/cancel",
                json!({"party_id": p, "confirmation_cid": "00confirmation"}),
            ),
        ),
        (
            "POST /governance/cancel-proposal",
            post(
                "/governance/cancel-proposal",
                json!({"party_id": p, "proposal_cid": "00proposal"}),
            ),
        ),
        (
            "POST /governance/confirm",
            post(
                "/governance/confirm",
                json!({"party_id": p, "rules_contract_id": "00rules", "action": action}),
            ),
        ),
        (
            "POST /governance/execute",
            post(
                "/governance/execute",
                json!({
                    "party_id": p,
                    "rules_contract_id": "00rules",
                    "action": action,
                    "confirmation_cids": [],
                }),
            ),
        ),
        (
            "POST /governance/expire",
            post(
                "/governance/expire",
                json!({
                    "party_id": p,
                    "rules_contract_id": "00rules",
                    "confirmation_cid": "00confirmation",
                }),
            ),
        ),
        (
            "POST /governance/hide",
            post(
                "/governance/hide",
                json!({"party_id": p, "confirmation_cids": ["00confirmation"]}),
            ),
        ),
        (
            "POST /governance/propose",
            post(
                "/governance/propose",
                json!({
                    "party_id": p,
                    "rules_contract_id": "00rules",
                    "proposal": {"type": "generic_vote", "description": "a vote"},
                }),
            ),
        ),
        (
            "POST /governance/unhide",
            post(
                "/governance/unhide",
                json!({"party_id": p, "confirmation_cids": ["00confirmation"]}),
            ),
        ),
        (
            "POST /invitations/accept",
            post("/invitations/accept", json!({"id": "invitation"})),
        ),
        (
            "POST /invitations/decline",
            post("/invitations/decline", json!({"id": "invitation"})),
        ),
        (
            "GET /invitations/{id}/dars/{index}",
            TestRequest::get().uri("/invitations/invitation/dars/0"),
        ),
        (
            "POST /kick",
            post(
                "/kick",
                json!({"decentralized_party_id": p, "participant_id": host(), "new_threshold": 1}),
            ),
        ),
        ("POST /kick/cancel", TestRequest::post().uri("/kick/cancel")),
        ("POST /network-config", post("/network-config", json!([]))),
        (
            "POST /onboarding",
            post(
                "/onboarding",
                json!({"party_id_prefix": "alice", "peer_ids": []}),
            ),
        ),
        (
            "POST /onboarding/cancel",
            TestRequest::post().uri("/onboarding/cancel"),
        ),
        (
            "PUT /party-config",
            TestRequest::put().uri("/party-config").set_json(json!({
                "dec_party_id": p,
                "member_party_id": p,
                "user_id": "user",
            })),
        ),
        (
            "POST /party-config/discover-member-party",
            post("/party-config/discover-member-party", json!({})),
        ),
        (
            "POST /rotate-key",
            post("/rotate-key", json!({"decentralized_party_id": p})),
        ),
        (
            "POST /rotate-key/cancel",
            TestRequest::post().uri("/rotate-key/cancel"),
        ),
        (
            "GET /tenant-call-audit",
            TestRequest::get().uri("/tenant-call-audit"),
        ),
        (
            "POST /token-standard-contracts",
            post("/token-standard-contracts", json!({})),
        ),
        (
            "POST /workflows/{instance_name}/cancel",
            TestRequest::post().uri("/workflows/run/cancel"),
        ),
        (
            "POST /workflows/{instance_name}/dismiss",
            TestRequest::post().uri("/workflows/run/dismiss"),
        ),
        (
            "POST /workflows/{instance_name}/invitations/resend",
            TestRequest::post().uri("/workflows/run/invitations/resend"),
        ),
        (
            "POST /workflows/{instance_name}/retry",
            TestRequest::post().uri("/workflows/run/retry"),
        ),
    ]
}

/// A request to each tenant route, with a body its extractors accept.
fn tenant_calls() -> Vec<(&'static str, TestRequest)> {
    let p = party();
    let post = |uri: &str, body: Value| TestRequest::post().uri(uri).set_json(body);
    let hosts = json!({
        "party_id": p,
        "permission": "submission",
        "new_hosts": [host()],
        "base_serial": 1,
    });
    let signed = json!({
        "party_id": p,
        "base_serial": 1,
        "topology_transactions": ["AQID"],
        "signatures": ["BAU="],
        "signed_by": "1220aa",
    });
    let public_key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
    vec![
        (
            "POST /v0/tenant/add-hosts/authorize",
            post("/v0/tenant/add-hosts/authorize", hosts.clone()),
        ),
        (
            "POST /v0/tenant/add-hosts/execute",
            post("/v0/tenant/add-hosts/execute", signed.clone()),
        ),
        (
            "POST /v0/tenant/add-hosts/import",
            post(
                "/v0/tenant/add-hosts/import",
                json!({"party_id": p, "base_serial": 1, "seq": 1, "chunk": "AQID", "end": false}),
            ),
        ),
        (
            "POST /v0/tenant/add-hosts/prepare",
            post("/v0/tenant/add-hosts/prepare", hosts.clone()),
        ),
        (
            "POST /v0/tenant/add-hosts/publish",
            post(
                "/v0/tenant/add-hosts/publish",
                json!({
                    "party_id": p,
                    "permission": "submission",
                    "new_hosts": [host()],
                    "base_serial": 1,
                    "signed_topology_transactions": ["AQID"],
                }),
            ),
        ),
        (
            "POST /v0/tenant/add-hosts/stage",
            post("/v0/tenant/add-hosts/stage", hosts),
        ),
        (
            "POST /v0/tenant/execute",
            post(
                "/v0/tenant/execute",
                json!({
                    "party_hint": "alice",
                    "public_key": public_key,
                    "topology_transactions": ["AQID"],
                    "signatures": ["BAU="],
                    "signed_by": "1220aa",
                }),
            ),
        ),
        (
            "POST /v0/tenant/local-party/adopt-key/execute",
            post(
                "/v0/tenant/local-party/adopt-key/execute",
                json!({
                    "party_id": p,
                    "base_serial": 1,
                    "public_key": public_key,
                    "topology_transactions": ["AQID"],
                    "signatures": ["BAU="],
                    "signed_by": "1220aa",
                }),
            ),
        ),
        (
            "POST /v0/tenant/local-party/adopt-key/prepare",
            post(
                "/v0/tenant/local-party/adopt-key/prepare",
                json!({"party_id": p, "public_key": public_key, "base_serial": 1}),
            ),
        ),
        (
            "POST /v0/tenant/prepare",
            post(
                "/v0/tenant/prepare",
                json!({"party_hint": "alice", "public_key": public_key, "hosting_peers": [host()]}),
            ),
        ),
        (
            "POST /v0/tenant/threshold/authorize",
            post(
                "/v0/tenant/threshold/authorize",
                json!({"party_id": p, "new_threshold": 1, "base_serial": 1}),
            ),
        ),
        (
            "POST /v0/tenant/threshold/execute",
            post("/v0/tenant/threshold/execute", signed),
        ),
        (
            "POST /v0/tenant/threshold/prepare",
            post(
                "/v0/tenant/threshold/prepare",
                json!({"party_id": p, "new_threshold": 1, "base_serial": 1}),
            ),
        ),
        (
            "POST /v0/tenant/unhost",
            post(
                "/v0/tenant/unhost",
                json!({"party_id": p, "participant_id": host(), "base_serial": 1}),
            ),
        ),
        (
            "GET /v0/tenant/{party}/acs/{target}",
            TestRequest::get().uri(&format!(
                "/v0/tenant/{p}/acs/{}?base_serial=1&seq=1",
                host()
            )),
        ),
        (
            "GET /v0/tenant/{party}/state",
            TestRequest::get().uri(&format!("/v0/tenant/{p}/state")),
        ),
        (
            "GET /v0/tenant/{party}/status",
            TestRequest::get().uri(&format!("/v0/tenant/{p}/status")),
        ),
    ]
}

/// The OpenAPI document lists the same method and path for each route as
/// the actix attribute that mounts it, so it gives the whole route table.
#[test]
fn every_route_keeps_its_method_and_path() -> anyhow::Result<()> {
    let (_, api) = mount_every_route!(App::new().into_utoipa_app()).split_for_parts();
    let document: Value = serde_json::from_str(&api.to_json()?)?;
    let paths = document["paths"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("the OpenAPI document has no paths"))?;

    let mut mounted: Vec<String> = paths
        .iter()
        .flat_map(|(path, operations)| {
            operations
                .as_object()
                .into_iter()
                .flat_map(|operations| operations.keys())
                .map(move |method| format!("{} {path}", method.to_uppercase()))
        })
        .collect();
    mounted.sort_unstable();
    let mut expected = ROUTES.map(str::to_string).to_vec();
    expected.sort_unstable();
    expected.dedup();

    assert_eq!(expected.len(), ROUTES.len(), "ROUTES names a route twice");
    assert_eq!(mounted, expected);
    Ok(())
}

/// The router hands each route to a handler, and a method that no handler
/// takes on that path reaches no handler. A request that reaches no handler
/// gets the teapot status of the default service.
#[actix_web::test]
async fn the_router_hands_each_route_to_a_handler() -> anyhow::Result<()> {
    let (app, _) = mount_every_route!(App::new().into_utoipa_app()).split_for_parts();
    let app = actix_test::init_service(
        app.default_service(web::to(|| async { HttpResponse::ImATeapot().finish() })),
    )
    .await;

    for route in ROUTES {
        let (method, path) = route
            .split_once(' ')
            .ok_or_else(|| anyhow::anyhow!("{route} has no method"))?;
        let uri = request_path(path);

        let request = TestRequest::default()
            .method(Method::from_bytes(method.as_bytes())?)
            .uri(&uri)
            .to_request();
        let status = actix_test::call_service(&app, request).await.status();
        assert_ne!(
            status,
            StatusCode::IM_A_TEAPOT,
            "{route} reached no handler"
        );

        let request = TestRequest::default()
            .method(Method::PATCH)
            .uri(&uri)
            .to_request();
        let status = actix_test::call_service(&app, request).await.status();
        assert_eq!(
            status,
            StatusCode::IM_A_TEAPOT,
            "PATCH {path} reached a handler"
        );
    }
    Ok(())
}

/// Without the middleware no principal is attached, so the admin check in
/// each handler must refuse the call before the handler acts on it.
#[actix_web::test]
async fn every_admin_route_refuses_a_caller_without_a_principal() -> anyhow::Result<()> {
    let data = AppState::for_test(None).await?;
    configure_a_party(&data).await?;
    let (app, _) =
        mount_every_route!(App::new().app_data(data).into_utoipa_app()).split_for_parts();
    let app = actix_test::init_service(app).await;

    let calls = admin_calls();
    assert_eq!(calls.len(), 44);
    for (route, request) in calls {
        assert!(ROUTES.contains(&route), "{route} is not a route");
        let response = actix_test::call_service(&app, request.to_request()).await;
        let status = response.status();
        let body = actix_test::read_body(response).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{route}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(())
}

/// A valid token whose principal lacks the admin role passes the
/// middleware, and each admin handler must then refuse it.
#[actix_web::test]
async fn every_admin_route_refuses_a_caller_without_the_admin_role() -> anyhow::Result<()> {
    let data = AppState::for_test_as_non_admin().await?;
    configure_a_party(&data).await?;
    let (app, _) = mount_every_route!(
        App::new()
            .app_data(data)
            .wrap(AuthMiddleware)
            .into_utoipa_app()
    )
    .split_for_parts();
    let app = actix_test::init_service(app).await;

    for (route, request) in admin_calls() {
        let request = request
            .insert_header(("Authorization", "Bearer viewer.token"))
            .to_request();
        let response = actix_test::call_service(&app, request).await;
        let status = response.status();
        let body = actix_test::read_body(response).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{route}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(())
}

/// The middleware attaches the tenant key it admitted. A call that reaches a
/// tenant handler without one must be refused before the handler acts on it.
#[actix_web::test]
async fn every_tenant_route_refuses_a_call_without_an_admitted_key() -> anyhow::Result<()> {
    let data = AppState::for_test(None).await?;
    let (app, _) =
        mount_every_route!(App::new().app_data(data).into_utoipa_app()).split_for_parts();
    let app = actix_test::init_service(app).await;

    let calls = tenant_calls();
    let mut called: Vec<&str> = calls.iter().map(|(route, _)| *route).collect();
    called.sort_unstable();
    let mut tenant_routes: Vec<&str> = ROUTES
        .into_iter()
        .filter(|route| route.contains(" /v0/tenant/"))
        .collect();
    tenant_routes.sort_unstable();
    assert_eq!(called, tenant_routes);
    for (route, request) in calls {
        let response = actix_test::call_service(&app, request.to_request()).await;
        let status = response.status();
        let body = actix_test::read_body(response).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{route}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(())
}
