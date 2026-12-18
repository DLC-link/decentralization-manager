mod auth;
mod config;
mod former_parties;
mod governance;
mod invitations;
mod keys;
mod packages;
mod participants;
mod parties;
mod party_config;
mod tenant;
mod tenant_call_audit;
mod token_standard;
mod unhost;
mod workflows;

pub(crate) use auth::{get_auth_config, get_auth_status, grant_rights, test_auth};
// `NodeConfigResponse` is reached externally as `dec_party_manager::server::NodeConfigResponse`
// by the `gen-types` binary (a separate crate from this lib), so it must stay `pub`; the
// handler functions beside it have no such consumer.
pub use config::NodeConfigResponse;
pub(crate) use config::{
    get_network_config, get_node_config, get_node_health, healthz, metrics, save_network_config,
};
pub(crate) use former_parties::{
    dismiss_former_party, list_former_parties, preview_former_party_purge, purge_former_party,
    reconnect_after_purge,
};
pub(crate) use governance::{
    cancel_confirmation, cancel_proposal, confirm_action, execute_action, expire_confirmation,
    get_coupon_reassignment_delegation, get_governance, get_governance_audit,
    get_governance_chain_audit, get_governance_state, get_known_members, get_proposals_page,
    get_reward_status, hide_confirmations, propose_action, unhide_confirmations,
};
// Crate-internal governance helpers reused by the reward-automation and
// governance-poller modules, re-exported here so they are reachable through the
// private `governance` submodule.
pub(crate) use governance::{get_party_credentials, packages};
// Server startup forces the governance action counter through this.
pub(crate) use governance::register_metrics as register_governance_metrics;
#[cfg(test)]
pub(crate) use invitations::MAX_HANDLED_INVITATIONS;
pub(crate) use invitations::{
    accept_invitation, decline_invitation, get_invitation_dar, get_invitations,
    list_handled_invitations,
};
pub(crate) use keys::{check_kms_signing, get_key_status};
pub(crate) use packages::{compare_peer_packages, get_expected_versions, get_vetted_packages};
pub(crate) use participants::{clear_acs_import_quarantine, get_participants_status};
pub(crate) use parties::{
    Discovery, DiscoveryGate, MAX_CONCURRENT_DISCOVERIES, discover_and_cache,
    get_decentralized_parties, refresh_cached_owner_keys, refresh_party_members,
    resolve_owner_keys_from_peers,
};
pub(crate) use party_config::{discover_member_party, get_party_config, save_party_config};
pub(crate) use tenant::{
    tenant_acs_import, tenant_acs_snapshot, tenant_add_hosts_authorize, tenant_add_hosts_execute,
    tenant_add_hosts_prepare, tenant_add_hosts_publish, tenant_add_hosts_stage, tenant_execute,
    tenant_local_party_adopt_execute, tenant_local_party_adopt_prepare, tenant_party_state,
    tenant_prepare, tenant_status, tenant_threshold_authorize, tenant_threshold_execute,
    tenant_threshold_prepare, tenant_unhost,
};
pub(crate) use tenant_call_audit::get_tenant_call_audit;
pub(crate) use token_standard::{
    get_block_list_shards_handler, get_burn_requests_handler, get_credential_offers_handler,
    get_credentials_handler, get_holdings_handler, get_instruments_handler,
    get_mint_requests_handler, get_network_info, get_open_mining_round, get_operator_info,
    get_packages, get_provider_configurations_handler, get_provider_services_handler,
    get_registrar_service_requests_handler, get_registrar_services_handler,
    get_token_standard_contracts, get_transfer_factories_handler,
    get_transfer_instructions_handler, get_transfer_preapprovals_handler,
    get_user_services_handler, query_contracts_handler,
};
pub(crate) use unhost::{get_unhost_audit, preview_unhost_external_party, unhost_external_party};
pub(crate) use workflows::{
    CoordinatorRequest, NodeHandles, RunEnd, RunLog, StatusOrder, TaskStart, cancel_add_party,
    cancel_change_threshold, cancel_contracts, cancel_dars, cancel_kick, cancel_onboarding,
    cancel_rotate_key, cancel_workflow_instance, dismiss_workflow, get_add_party_status,
    get_change_threshold_status, get_contracts_status, get_dars_status, get_kick_status,
    get_onboarding_status, get_rotate_key_status, list_external_parties, list_workflows,
    mark_run_failed, register_run_metrics, resend_workflow_invitations, retry_workflow, run_log,
    spawn_coordinator_task, start_add_party, start_change_threshold, start_contracts, start_dars,
    start_dars_for_package, start_kick, start_onboarding, start_rotate_key, upload_dars_local,
};
