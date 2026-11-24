//! The HTTP API that `start_server` mounts.
//!
//! `with_every_handler!` names each handler that `start_server` mounts, in its
//! order. `start_server` cannot run in a test, so one test reads every mount
//! call in `startup.rs` and `routes.rs`. Each must be a
//! `.service(handlers::…)` call for one of those handlers, in the same order,
//! or one of the non-API mounts that `OTHER_MOUNTS` names. The test also
//! checks that the source wraps the app in `AuthMiddleware` exactly once. The
//! other tests mount the handlers on an app of their own and check that:
//! - each route keeps the method and path that `ROUTES` lists;
//! - the router hands each route to a handler;
//! - each route is an admin, a tenant or an open route, and only one;
//! - each admin route refuses a caller without a principal, and one without
//!   the admin role;
//! - each tenant route refuses a call that the key check did not admit.
//!
//! The tests reach each handler as `handlers::<name>`, the path that
//! `start_server` mounts it by, so a lost re-export fails to compile here.

use std::collections::BTreeSet;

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

/// The routes whose handlers run no admin or tenant-key check of their own.
/// The middleware still asks for a token on all but its public paths.
const OPEN_ROUTES: [&str; 56] = [
    "GET /add-party/status",
    "GET /auth-config",
    "GET /auth/status",
    "POST /auth/test",
    "GET /block-list-shards",
    "GET /change-threshold/status",
    "GET /contracts/query",
    "GET /contracts/status",
    "GET /coupon-reassignment-delegation",
    "GET /credential-offers",
    "GET /credentials",
    "GET /dars/distribute/status",
    "GET /decentralized-parties",
    "GET /external-parties",
    "GET /external-parties/{party_id}/unhost-audit",
    "GET /former-parties",
    "GET /governance/audit",
    "GET /governance/burn-requests",
    "GET /governance/chain-audit",
    // Serves every caller. Its handler checks the admin role only to
    // withhold the proposal payloads from a caller without it.
    "GET /governance/confirmations",
    "GET /governance/known-members",
    "GET /governance/mint-requests",
    "GET /governance/proposals",
    "GET /governance/state",
    "GET /governance/transfer-instructions",
    "GET /healthz",
    "GET /holdings",
    "GET /instruments",
    "GET /invitations",
    "GET /invitations/handled",
    "POST /keys/kms-check",
    "GET /keys/status",
    "GET /kick/status",
    "GET /network-config",
    "GET /network-info",
    "GET /node-config",
    "GET /node-health",
    "GET /onboarding/status",
    "GET /open-mining-round",
    "GET /operator-info",
    "GET /packages",
    "GET /packages/compare-peers",
    "GET /packages/expected-versions",
    "GET /packages/vetted",
    "GET /participants-status",
    "GET /party-config/{dec_party_id}",
    "GET /provider-configurations",
    "GET /registrar-service-requests",
    "GET /reward-status",
    "GET /rotate-key/status",
    "GET /services/provider",
    "GET /services/registrar",
    "GET /services/user",
    "GET /transfer-factories",
    "GET /transfer-preapprovals",
    "GET /workflows",
];

/// Calls `$then!` with the tokens `$args`, then the name of every handler
/// that `start_server` mounts, in its order.
macro_rules! with_every_handler {
    ($then:ident!($($args:tt)*)) => {
        $then!(
            $($args)*
            healthz,
            get_network_config,
            save_network_config,
            get_node_config,
            get_decentralized_parties,
            get_participants_status,
            get_node_health,
            compare_peer_packages,
            get_vetted_packages,
            get_expected_versions,
            clear_acs_import_quarantine,
            list_former_parties,
            preview_former_party_purge,
            purge_former_party,
            reconnect_after_purge,
            dismiss_former_party,
            start_kick,
            get_kick_status,
            cancel_kick,
            start_add_party,
            get_add_party_status,
            cancel_add_party,
            start_change_threshold,
            get_change_threshold_status,
            cancel_change_threshold,
            start_rotate_key,
            get_rotate_key_status,
            cancel_rotate_key,
            list_external_parties,
            unhost_external_party,
            preview_unhost_external_party,
            get_unhost_audit,
            get_tenant_call_audit,
            tenant_prepare,
            tenant_execute,
            tenant_add_hosts_prepare,
            tenant_add_hosts_authorize,
            tenant_add_hosts_execute,
            tenant_add_hosts_stage,
            tenant_add_hosts_publish,
            tenant_acs_snapshot,
            tenant_acs_import,
            tenant_threshold_prepare,
            tenant_threshold_authorize,
            tenant_threshold_execute,
            tenant_local_party_adopt_prepare,
            tenant_local_party_adopt_execute,
            tenant_party_state,
            tenant_unhost,
            tenant_status,
            start_onboarding,
            get_onboarding_status,
            cancel_onboarding,
            start_contracts,
            get_contracts_status,
            cancel_contracts,
            upload_dars_local,
            start_dars,
            start_dars_for_package,
            get_dars_status,
            cancel_dars,
            list_workflows,
            dismiss_workflow,
            retry_workflow,
            cancel_workflow_instance,
            resend_workflow_invitations,
            get_key_status,
            check_kms_signing,
            get_invitations,
            list_handled_invitations,
            get_invitation_dar,
            accept_invitation,
            decline_invitation,
            get_auth_config,
            get_auth_status,
            test_auth,
            grant_rights,
            get_governance,
            get_governance_state,
            get_proposals_page,
            get_known_members,
            get_provider_services_handler,
            get_user_services_handler,
            get_credential_offers_handler,
            get_credentials_handler,
            get_registrar_service_requests_handler,
            get_provider_configurations_handler,
            get_block_list_shards_handler,
            get_registrar_services_handler,
            get_instruments_handler,
            get_transfer_instructions_handler,
            get_mint_requests_handler,
            get_burn_requests_handler,
            get_transfer_preapprovals_handler,
            get_transfer_factories_handler,
            get_holdings_handler,
            query_contracts_handler,
            get_packages,
            propose_action,
            confirm_action,
            execute_action,
            expire_confirmation,
            cancel_confirmation,
            cancel_proposal,
            hide_confirmations,
            unhide_confirmations,
            get_governance_audit,
            get_governance_chain_audit,
            get_token_standard_contracts,
            get_coupon_reassignment_delegation,
            get_reward_status,
            get_network_info,
            get_open_mining_round,
            get_operator_info,
            get_party_config,
            save_party_config,
            discover_member_party,
        )
    };
}

/// `$app` with each named handler mounted, in order.
macro_rules! mount {
    ($app:expr; $($name:ident),* $(,)?) => {
        $app$(.service(handlers::$name))*
    };
}

/// The names of the handlers, in order.
macro_rules! names {
    ($($name:ident),* $(,)?) => {
        [$(stringify!($name)),*]
    };
}

/// Mounts every handler on a utoipa app, in the order `start_server` uses.
macro_rules! mount_every_route {
    ($app:expr) => {
        with_every_handler!(mount!($app;))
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
/// admin role, with a body its extractors accept.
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

/// The lines of `startup.rs` that mount something other than an API handler.
/// Each is named in full, so any other kind of mount fails the test below.
const OTHER_MOUNTS: [&str; 3] = [
    // The Swagger UI, mounted only in insecure mode.
    r#".service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/api-docs/openapi.json", api));"#,
    // The embedded frontend, the catch-all after every API route.
    "app.service(assets::serve_frontend)",
    // `/metrics`, on the metrics server, which is not the API server.
    r#"HttpServer::new(|| App::new().route("/metrics", web::get().to(handlers::metrics)))"#,
];

/// `start_server` mounts the handlers that these tests mount, in the same
/// order, and nothing else but `OTHER_MOUNTS`, each once. It wraps the app in
/// the auth middleware once. `start_server` cannot run without a node, so the
/// test reads `startup.rs` and `routes.rs`, without their comments and their
/// test modules.
#[test]
fn start_server_mounts_the_handlers_these_tests_check() {
    const MOUNT_CALLS: [&str; 5] = [
        ".service(",
        ".route(",
        ".configure(",
        ".default_service(",
        "web::scope(",
    ];
    let code: Vec<&str> = [include_str!("startup.rs"), include_str!("routes.rs")]
        .into_iter()
        .flat_map(|source| {
            source
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(source, |(code, _)| code)
                .lines()
        })
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .collect();

    let mut handlers = Vec::new();
    let mut others = Vec::new();
    for line in code.iter().copied() {
        if !MOUNT_CALLS.iter().any(|call| line.contains(call)) {
            continue;
        }
        // The route list opens with `app.service(handlers::healthz)`.
        if let Some(name) = line
            .strip_prefix("app")
            .unwrap_or(line)
            .strip_prefix(".service(handlers::")
            .and_then(|rest| rest.strip_suffix(')'))
            .filter(|name| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        {
            handlers.push(name);
        } else {
            assert!(
                OTHER_MOUNTS.contains(&line),
                "the server mounts something these tests do not check: {line}"
            );
            others.push(line);
        }
    }
    assert_eq!(handlers, with_every_handler!(names!()));
    assert_eq!(others, OTHER_MOUNTS);

    let wraps: usize = code
        .iter()
        .map(|line| line.matches(".wrap(AuthMiddleware)").count())
        .sum();
    assert_eq!(
        wraps, 1,
        "startup.rs must wrap the app in AuthMiddleware once"
    );
}

/// Each route is an admin route with a request in `admin_calls`, a tenant
/// route with a request in `tenant_calls`, or an open route, and only one of
/// them. A new route fails here until it is put in one of the three. The
/// middleware admits a tenant key on any path under `/v0/tenant/`, so the
/// tenant routes must be exactly the routes there.
#[test]
fn every_route_is_an_admin_a_tenant_or_an_open_route() {
    let admin: BTreeSet<&str> = admin_calls().into_iter().map(|(route, _)| route).collect();
    let tenant: BTreeSet<&str> = tenant_calls().into_iter().map(|(route, _)| route).collect();
    let open: BTreeSet<&str> = OPEN_ROUTES.into_iter().collect();
    let routes: BTreeSet<&str> = ROUTES.into_iter().collect();

    assert_eq!(
        admin.len(),
        admin_calls().len(),
        "admin_calls names a route twice"
    );
    assert_eq!(
        tenant.len(),
        tenant_calls().len(),
        "tenant_calls names a route twice"
    );
    assert_eq!(
        open.len(),
        OPEN_ROUTES.len(),
        "OPEN_ROUTES names a route twice"
    );
    assert!(
        admin.is_disjoint(&tenant),
        "{:?}",
        admin.intersection(&tenant)
    );
    assert!(admin.is_disjoint(&open), "{:?}", admin.intersection(&open));
    assert!(
        tenant.is_disjoint(&open),
        "{:?}",
        tenant.intersection(&open)
    );
    let classified: BTreeSet<&str> = admin.iter().chain(&tenant).chain(&open).copied().collect();
    assert_eq!(classified, routes);

    let under_tenant_prefix: BTreeSet<&str> = routes
        .into_iter()
        .filter(|route| route.contains(" /v0/tenant/"))
        .collect();
    assert_eq!(tenant, under_tenant_prefix);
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

    for (route, request) in admin_calls() {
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

    for (route, request) in tenant_calls() {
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
