//! Pins what moving `api.rs` into `api/` must not change: every public item
//! still resolves at its old `api::` path. Other crates import the package
//! as `common`, so this is the `common::api::` path they use.
//!
//! The check is the compile. An item that loses its re-export fails this file
//! with an unresolved import, even when no other crate imports it yet.

/// Every public item that `common/src/api.rs` declared before the split.
#[test]
fn every_api_item_keeps_its_old_path() {
    #[allow(unused_imports)]
    use decman_common::api::{
        ActiveCouponReassignmentDelegation, AddPartyInvitePayload, AddPartyRequest,
        AuditLogResponse, AuthStatus, AuthStatusResponse, AuthTestResponse, AuthTestResult,
        BlockListShardInfo, BlockListShardsResponse, CancelConfirmationRequest,
        CancelProposalRequest, ChainAuditEntry, ChainAuditResponse, ChangeThresholdInvitePayload,
        ChangeThresholdRequest, Claim, ContractDefinition, ContractDeploymentIntent,
        ContractQueryResponse, ContractWithBlob, ContractsInvitePayload, ContractsRequest,
        CouponReassignmentDelegationSummary, CredentialInfo, CredentialsResponse, DarFile,
        DarsInvitePayload, DarsRequest, DecentralizedPartiesResponse, DeclineInvitationPayload,
        DisclosedContractInput, DiscoverMemberPartyRequest, DiscoverMemberPartyResponse,
        DistributePackageRequest, ErrorResponse, ExpireConfirmationRequest,
        ExternalPartiesResponse, ExternalPartyHost, ExternalPartyInfo, ExternalPartyUnhostPreview,
        ExternalPartyUnhostRequest, ExternalPartyUnhostResponse, FieldDefinition,
        FormerPartiesResponse, FormerParty, GovernanceState, GovernanceStateResponse,
        GovernanceType, GrantRightsRequest, GrantRightsResponse, HandledInvitationsResponse,
        HideConfirmationsRequest, HostPermission, InstrumentAllowance,
        InstrumentConfigurationFields, InstrumentId, InstrumentIdentifier, InstrumentInfo,
        InstrumentIssuerCredentials, InstrumentsResponse, InvitationActionRequest,
        KeyStatusResponse, KickInvitePayload, KickRequest, KmsSignCheck, KmsSignCheckResponse,
        KmsSignOutcome, KnownMember, KnownMembersResponse, LocalPartyAdoptExecuteRequest,
        LocalPartyAdoptRequest, MessageResponse, MissingEdgeKind, MissingPeerEdge, NetworkInfo,
        OnboardingInvitePayload, OnboardingMeshErrorResponse, OnboardingRequest,
        OpenMiningRoundInfo, OperatorInfo, PAGE_SIZE, PackageConfig, PartyAuthStatus,
        PartyConfigRequest, PartyConfigResponse, PartyCredentialRequirement,
        PendingInvitationsResponse, ProposalSummary, ProposalsPageResponse,
        ProviderConfigurationInfo, ProviderConfigurationsResponse, ProviderServiceInfo,
        ProviderServicesResponse, PurgeFormerPartyRequest, PurgePreview, PurgeStatus,
        ReconnectFormerPartyRequest, RegistrarServiceInfo, RegistrarServiceRequestInfo,
        RegistrarServiceRequestsResponse, RegistrarServicesResponse, RequestDarPayload,
        RequiredClaim, ResponseSource, RightsStatus, RotateKeyInvitePayload, RotateKeyRequest,
        SuccessResponse, TenantAcsBlockResponse, TenantAcsImportRequest, TenantAcsImportResponse,
        TenantAddHostsExecuteRequest, TenantAddHostsExecuteResponse, TenantAddHostsPrepareResponse,
        TenantAddHostsPublishRequest, TenantAddHostsRequest, TenantAddHostsStageResponse,
        TenantCallAuditEntry, TenantCallAuditResponse, TenantExecuteRequest, TenantExecuteResponse,
        TenantPartyStateResponse, TenantPrepareRequest, TenantPrepareResponse,
        TenantThresholdExecuteRequest, TenantThresholdRequest, TenantUnhostRequest,
        TransferFactoriesResponse, TransferFactoryInfo, TransferPreapprovalsResponse,
        UnhostAuditEntry, UnhostAuditResponse, UserServiceInfo, UserServicesResponse,
        WorkflowResponse, WorkflowRunsResponse, WorkflowStatusResponse,
    };
}
