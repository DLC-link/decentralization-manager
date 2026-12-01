//! Pins what splitting `utility.rs` into a directory must not change: every
//! public item still resolves at its old path. The compile is that check: an
//! item that loses its re-export fails this file with an unresolved import.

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
