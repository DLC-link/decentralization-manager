//! Pins what splitting `utility.rs` and `interpret.rs` into directories must
//! not change: every public item still resolves at its old path. The compile
//! is that check: an item that loses its re-export fails this file with an
//! unresolved import.

/// Every public item that `catalog/proposals/utility.rs` declared before the
/// split.
#[test]
fn every_utility_proposal_keeps_its_old_path() {
    #[allow(unused_imports)]
    use decman_lib::catalog::proposals::utility::{
        AcceptBurnRequest, AcceptMintRequest, Burn, CreateDelegatedBatchedMarkersProxy,
        CreateProviderConfiguration, CreateProviderServiceRequest, CreateRegistrarServiceRequest,
        CreateTransferRule, CreateUserServiceRequest, Mint, MintsCredentials,
        OffboardInstrumentIssuers, OnboardInstrumentIssuers, OnboardRegistrar, ProvisionInstrument,
        ProvisionProviderService, RequestDevNetFeaturedAppRight, SetEnableResultContracts,
        SetProviderAppRewardBeneficiaries, SetupUtility, UpdateInstrumentConfiguration,
        WithCredentialIdNonce,
    };
}

/// Every public item that `catalog/interpret.rs` declared before the split.
#[test]
fn every_interpret_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use decman_lib::catalog::interpret::{
        DESCRIPTION_PREVIEW_BYTES, DomainAction, EXECUTE_EXPIRY_MARGIN_SECONDS,
        FALLBACK_PROPOSAL_LABEL, ParsedConfirmation, ParsedDomainConfirmation, ProposalInfo,
        RulesState, assemble_domain_actions, counts_toward_threshold, dedupe_newest_per_party,
        extract_accept_transfer_details_from_view, extract_governance_state, extract_proposal_info,
        extract_service_request_details, extract_transfer_proposal_details, is_executable,
        live_count, parse_confirmation, parse_domain_confirmation,
    };
}
