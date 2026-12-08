//! Canton ledger query layer.
//!
//! Read-side helpers that query the Canton Ledger API (active contracts,
//! governance state, holdings, transfers, rewards, etc.) and shape the results
//! into the response types served by the HTTP handlers.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    time::{SystemTime, UNIX_EPOCH},
};

use canton_common::decimal::DamlDecimal;
use canton_proto_rs::com::{
    daml::ledger::api::v2::{
        CreatedEvent, GetEventsByContractIdRequest, Identifier, Record,
        admin::{ListKnownPartiesRequest, ListKnownPartiesResponse},
        value,
    },
    digitalasset::canton::admin::participant::v30::{
        ListPackagesRequest, package_service_client::PackageServiceClient,
    },
};
use common::api::{
    InstrumentConfigurationFields, InstrumentIdentifier, PartyCredentialRequirement, RequiredClaim,
};
use decman_lib::{
    catalog::interpret::{
        self, DomainAction, ParsedConfirmation, ParsedDomainConfirmation, ProposalInfo,
    },
    framework::record::{field_int64, field_numeric, field_party, field_text, field_timestamp},
};

use crate::{
    canton_id::CantonId,
    config::{NodeConfig, PackageConfig},
    error::Result,
    utils,
};

use super::{
    chain_audit::record_to_json,
    event_filters::{interface_filter, party_event_format, template_filter, wildcard_filter},
    ledger_paging::{
        AcsCursor, FETCH_CHUNK, fetch_active_contracts_filtered, fetch_first_active_contract,
        for_each_active_contract, page_active_contracts,
    },
    ledger_rejection::canton_error_id,
    package_inventory::{
        fetch_package_id_to_name, fetch_package_names, newest_matching_names, package_name_prefix,
    },
    record::{field_record, record_field},
    types::{
        ActionType, BillingParams, BlockListShardInfo, Claim, ContractInfo, ContractWithBlob,
        CredentialInfo, CredentialOfferInfo, DomainConfirmation, DomainGovernanceAction,
        GovernanceAction, GovernanceConfirmation, GovernanceState, HoldingInfo, InstrumentInfo,
        PartyMetadata, PendingAction, ProposalSummary, ProviderConfigurationInfo,
        ProviderServiceInfo, RegistrarServiceInfo, RegistrarServiceRequestInfo, StuckReason,
        TokenRequestInfo, TransferFactoryInfo, TransferInstructionInfo, TransferInstructionStatus,
        UserServiceInfo,
    },
};

/// Template identifier for Daml contracts
pub struct TemplateId {
    package_id: String,
    module_name: &'static str,
    entity_name: &'static str,
}

/// Contract template identifiers for the contracts list
/// Each template is queried separately to handle cases where packages may not exist
/// Every template the parties detail view can show.
pub fn contract_templates_all(packages: &PackageConfig) -> Vec<TemplateId> {
    contract_templates(packages)
}

/// The governance-rules templates only.
///
/// The parties list needs exactly one contract per party: the `GovernanceRules`
/// the notifications flow keys off. Reading all nine templates for every hosted
/// party is what OOMKilled nodes (#424), so the list reads this subset and the
/// full set stays behind `include_contracts`.
pub fn rules_templates(packages: &PackageConfig) -> Vec<TemplateId> {
    contract_templates(packages)
        .into_iter()
        .filter(|t| t.entity_name.contains("GovernanceRules"))
        .collect()
}

fn contract_templates(packages: &PackageConfig) -> Vec<TemplateId> {
    let mut templates = vec![
        // CBTC contracts (hardcoded package IDs)
        TemplateId {
            package_id: "#cbtc-governance".to_string(),
            module_name: "CBTC.Governance",
            entity_name: "CBTCGovernanceRules",
        },
        TemplateId {
            package_id: "#cbtc".to_string(),
            module_name: "CBTC.DepositAccount",
            entity_name: "CBTCDepositAccountRules",
        },
        TemplateId {
            package_id: "#cbtc".to_string(),
            module_name: "CBTC.DepositAccount",
            entity_name: "CBTCDepositAccount",
        },
        TemplateId {
            package_id: "#cbtc".to_string(),
            module_name: "CBTC.WithdrawAccount",
            entity_name: "CBTCWithdrawAccountRules",
        },
        TemplateId {
            package_id: "#cbtc".to_string(),
            module_name: "CBTC.WithdrawAccount",
            entity_name: "CBTCWithdrawAccount",
        },
    ];
    // Governance Core contracts (configurable package ID)
    if let Some(ref pkg) = packages.governance_core {
        templates.push(TemplateId {
            package_id: pkg.clone(),
            module_name: "Governance.Rules",
            entity_name: "GovernanceRules",
        });
    }
    // Utility-Registry offer contracts produced by AllocationFactory_OfferMint /
    // AllocationFactory_OfferBurn (used by the utility-onboarding plugin).
    if let Some(ref pkg) = packages.utility_registry {
        templates.push(TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Registry.App.V0.Model.Mint",
            entity_name: "MintOffer",
        });
        templates.push(TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Registry.App.V0.Model.Burn",
            entity_name: "BurnOffer",
        });
    }
    templates
}

/// ProviderService template identifier
fn provider_service_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages.utility_registry.as_ref().map(|pkg| TemplateId {
        package_id: pkg.clone(),
        module_name: "Utility.Registry.App.V0.Service.Provider",
        entity_name: "ProviderService",
    })
}

/// UserService template identifier
fn user_service_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages
        .utility_credential_app
        .as_ref()
        .map(|pkg| TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Credential.App.V0.Service.User",
            entity_name: "UserService",
        })
}

/// CredentialOffer template identifier
fn credential_offer_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages
        .utility_credential_app
        .as_ref()
        .map(|pkg| TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Credential.App.V0.Model.Offer",
            entity_name: "CredentialOffer",
        })
}

/// Credential template identifier. Uses the base `utility_credential`
/// package, which defines the `Credential` template; the app package
/// (`utility_credential_app`) only bundles it as a dependency.
fn credential_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages.utility_credential.as_ref().map(|pkg| TemplateId {
        package_id: pkg.clone(),
        module_name: "Utility.Credential.V0.Credential",
        entity_name: "Credential",
    })
}

/// RegistrarService template identifier
fn registrar_service_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages.utility_registry.as_ref().map(|pkg| TemplateId {
        package_id: pkg.clone(),
        module_name: "Utility.Registry.App.V0.Service.Registrar",
        entity_name: "RegistrarService",
    })
}

/// RegistrarServiceRequest template identifier
fn registrar_service_request_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages.utility_registry.as_ref().map(|pkg| TemplateId {
        package_id: pkg.clone(),
        module_name: "Utility.Registry.App.V0.Service.Registrar",
        entity_name: "RegistrarServiceRequest",
    })
}

/// ProviderConfiguration template identifier
fn provider_configuration_template(packages: &PackageConfig) -> Option<TemplateId> {
    packages.utility_registry.as_ref().map(|pkg| TemplateId {
        package_id: pkg.clone(),
        module_name: "Utility.Registry.App.V0.Configuration.Provider",
        entity_name: "ProviderConfiguration",
    })
}
/// Get active contracts for a party
///
/// Queries each template separately, so a package that is not deployed on this
/// participant degrades to "no contracts of that type" rather than failing the
/// whole read.
pub async fn get_contracts(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
    package_versions: &HashMap<String, String>,
    templates: &[TemplateId],
) -> Result<Vec<ContractInfo>> {
    let _ = packages;
    let mut contracts = Vec::new();

    {
        // One query per template, so a package missing from this participant
        // degrades to "no contracts of that type" instead of failing the read.
        tracing::debug!("Using TemplateFilter for contracts query (per-template)");
        for t in templates {
            match fetch_contracts_for_template(
                config,
                party_id,
                token.clone(),
                t,
                package_versions,
                &mut contracts,
            )
            .await
            {
                Ok(()) => {
                    tracing::debug!("Successfully queried {}:{}", t.module_name, t.entity_name);
                }
                Err(e) => {
                    let err_str = e.to_string();
                    if err_str.contains("PACKAGE_NAMES_NOT_FOUND") {
                        tracing::debug!(
                            "Package {} not found, skipping {}:{}",
                            t.package_id,
                            t.module_name,
                            t.entity_name
                        );
                    } else {
                        tracing::warn!(
                            "Failed to query {}:{}: {e}, continuing...",
                            t.module_name,
                            t.entity_name
                        );
                    }
                }
            }
        }
    }

    sort_contracts(&mut contracts);
    Ok(contracts)
}

/// Sort contracts for display and collapse duplicates.
///
/// Sort order:
///   1. `package_name` ascending (case-insensitive)
///   2. `package_version` descending (semver-aware: numeric segments compared
///      numerically; non-numeric tail compared lexicographically so
///      `0.1.18 > 0.1.7`)
///   3. `template_id` ascending (groups duplicate template instances together)
///   4. `created_at` descending (latest first within a duplicate group)
///
/// Then duplicates that share the same
/// `(package_name, package_version, template_id)` triple are collapsed into
/// the latest one — `dedup_by` after the sort keeps the first occurrence,
/// which is the latest by `created_at`.
///
/// Used by both the live ACS path (`get_contracts`) and the cache-read path
/// in `handlers::parties` so the frontend always receives the same ordering.
#[allow(clippy::ptr_arg)] // need Vec for dedup_by truncation
pub fn sort_contracts(contracts: &mut Vec<ContractInfo>) {
    contracts.sort_by(|a, b| {
        a.package_name
            .to_lowercase()
            .cmp(&b.package_name.to_lowercase())
            .then_with(|| compare_versions(&b.package_version, &a.package_version))
            .then_with(|| a.template_id.cmp(&b.template_id))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    contracts.dedup_by(|a, b| {
        a.package_name == b.package_name
            && a.package_version == b.package_version
            && a.template_id == b.template_id
    });
}

pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                    _ => x.cmp(y),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// A `{package_id → version}` map from the participant's Admin PackageService.
///
/// The Ledger API returns only `package_name` on a created event; version
/// metadata lives on the Admin `PackageService`. This is a whole-participant
/// read, identical for every party, so a caller reading many parties must fetch
/// it **once** and pass it to each [`get_contracts`] call — one inventory in
/// flight per party is what OOMKilled a node (#415).
pub(crate) async fn fetch_package_versions(config: &NodeConfig) -> Result<HashMap<String, String>> {
    let mut client = PackageServiceClient::new(config.admin_channel().await?);
    let response = client
        .list_packages(tonic::Request::new(ListPackagesRequest {
            limit: 0,
            filter_name: String::new(),
        }))
        .await?
        .into_inner();
    Ok(response
        .package_descriptions
        .into_iter()
        .map(|p| (p.package_id, p.version))
        .collect())
}

/// Format a `prost_types::Timestamp` as an ISO 8601 UTC string with
/// nanosecond precision (`YYYY-MM-DDTHH:MM:SS.nnnnnnnnnZ`). Hand-rolled with
/// Howard Hinnant's date algorithm to avoid pulling in chrono just for this.
fn format_timestamp(ts: &::prost_types::Timestamp) -> String {
    let secs = ts.seconds;
    let day_secs = 86_400i64;
    let days = secs.div_euclid(day_secs);
    let sod = secs.rem_euclid(day_secs);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    // Civil-from-days: see https://howardhinnant.github.io/date_algorithms.html
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }

    format!(
        "{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z",
        nanos = ts.nanos
    )
}

fn render_contract_info(
    created: &CreatedEvent,
    package_versions: &HashMap<String, String>,
) -> ContractInfo {
    let template = created.template_id.as_ref();
    let template_id = template
        .map(|t| format!("{}:{}", t.module_name, t.entity_name))
        .unwrap_or_default();
    let package_id = template.map(|t| t.package_id.clone()).unwrap_or_default();
    let package_version = package_versions
        .get(&package_id)
        .cloned()
        .unwrap_or_default();
    let created_at = created
        .created_at
        .as_ref()
        .map(format_timestamp)
        .unwrap_or_default();
    ContractInfo {
        contract_id: created.contract_id.clone(),
        template_id,
        package_id,
        package_name: created.package_name.clone(),
        package_version,
        created_at,
    }
}

/// Fetch contracts for a specific template
async fn fetch_contracts_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
    package_versions: &HashMap<String, String>,
    contracts: &mut Vec<ContractInfo>,
) -> Result {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.to_string(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        false,
    );

    for_each_active_contract(config, token, event_format, None, |created| {
        contracts.push(render_contract_info(&created, package_versions));
    })
    .await?;

    Ok(())
}

/// Get party metadata from Ledger API
pub async fn get_party_metadata(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Option<PartyMetadata>> {
    let client = utils::create_party_client(config, token).await?;
    let party_id_str = party_id.to_string();

    // `filter_party` is a server-side prefix match, so a full party id narrows
    // this to the one party we want. Paging is still walked because the prefix
    // can in principle match more than one id, and a participant hosting more
    // parties than one page holds would otherwise silently report no metadata.
    //
    // `FETCH_CHUNK` rather than the wire `PAGE_SIZE`: this is an internal
    // full-collection read, and on a participant that ignores `filter_party`
    // the wire size would turn the walk into a round trip per 25 parties.
    find_party_annotations(&party_id_str, |page_token| {
        let request = ListKnownPartiesRequest {
            identity_provider_id: String::new(),
            page_token,
            page_size: FETCH_CHUNK,
            filter_party: party_id_str.clone(),
        };
        let mut client = client.clone();

        async move {
            Ok(client
                .list_known_parties(tonic::Request::new(request))
                .await?
                .into_inner())
        }
    })
    .await
}

/// Walk `ListKnownParties` pages for `party_id`, returning its annotations.
///
/// `fetch_page` takes the token of the page to read and is a parameter so the
/// walk can be tested; production passes the Ledger API call.
async fn find_party_annotations<F, Fut>(
    party_id: &str,
    mut fetch_page: F,
) -> Result<Option<PartyMetadata>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<ListKnownPartiesResponse>>,
{
    let mut page_token = String::new();

    loop {
        let response = fetch_page(page_token.clone()).await?;

        if let Some(details) = response.party_details.iter().find(|p| p.party == party_id) {
            let annotations = details
                .local_metadata
                .as_ref()
                .map(|m| m.annotations.clone())
                .unwrap_or_default();

            return if annotations.is_empty() {
                Ok(None)
            } else {
                Ok(Some(PartyMetadata { annotations }))
            };
        }

        // A repeated token means the server is not advancing; treating it as the
        // end keeps a misbehaving participant from walking forever.
        if response.next_page_token.is_empty() || response.next_page_token == page_token {
            return Ok(None);
        }
        page_token = response.next_page_token;
    }
}

// ============================================================================
// Governance Queries (with parsed actions)
// ============================================================================

/// Get governance confirmations for a decentralized party with parsed actions
///
/// Similar to get_governance_confirmations but parses the action field into ActionType
/// and groups by deterministic action hash.
/// One batch of a party's governance queue.
///
/// `limit` bounds how many proposals are read from the ledger per call, and the
/// returned cursor resumes the next batch. Reading a party's whole proposal set
/// in one request is what left the approvals feed spinning (#424). The
/// confirmations behind the batch come from a short-lived per-party cache, so
/// scrolling does not re-read them.
///
/// `rules` is the live rules contract, or `None` when it could not be read.
/// `timeouts` is this node's expire evidence. A first batch uses it to find
/// the orphans that cannot be archived when the proposals span several pages.
/// `left_out` holds the hidden confirmations that the caller leaves out. That
/// search skips an orphan whose confirmations are all in it.
#[allow(clippy::too_many_arguments)]
pub async fn get_governance_confirmations(
    config: &NodeConfig,
    party_id: &CantonId,
    threshold: usize,
    rules: Option<&GovernanceState>,
    token: Option<String>,
    packages: &PackageConfig,
    limit: usize,
    cursor: Option<AcsCursor>,
    timeouts: &ExpireTimeouts,
    left_out: &HashSet<String>,
) -> Result<GovernanceQueue> {
    // Collect confirmations grouped by action hash (core self-management)
    let mut confirmations_by_hash: HashMap<String, (ActionType, Vec<ParsedConfirmation>)> =
        HashMap::new();
    // Collect domain confirmations grouped by proposal CID (core domain actions)
    let mut domain_confirmations: HashMap<String, (String, Vec<ParsedDomainConfirmation>)> =
        HashMap::new();
    // Active proposals in this ACS batch. Only an exhausted first batch can
    // prove that a confirmation's missing proposal has been archived.
    let mut proposal_infos: HashMap<String, ProposalInfo> = HashMap::new();
    // Whether `proposal_infos` reflects the full active-proposal set
    // for this party on this participant. If the proposal fetch errored we
    // can't tell orphans apart from "we just couldn't read the proposals", so
    // we skip orphan-marking below to avoid surfacing a flood of false
    // orphans to the user.
    // Whether `domain_confirmations` reflects every active on-ledger
    // `Governance.Confirmation:GovernanceConfirmation` contract for this party.
    // (The Rust value carrying each one is a `DomainConfirmation`; the Daml
    // template it comes from keeps its own name.) A confirmation query that fails leaves a confirmed
    // proposal looking untouched, and synthesizing it as a zero-confirmation
    // card would offer Confirm to a member who has already confirmed. Skip
    // synthesis in that case and wait for a refresh that reads cleanly.
    let mut domain_confirmations_complete = true;

    // Bounded, not cached: see read_domain_confirmations.
    let (cached, confirmations_capped) =
        match read_domain_confirmations(config, party_id, token.clone(), packages).await {
            Ok(read) => read,
            Err(e) => {
                tracing::warn!("Could not read confirmations: {e}");
                domain_confirmations_complete = false;
                ((HashMap::new(), HashMap::new()), false)
            }
        };
    if confirmations_capped {
        tracing::warn!(
            %party_id,
            "The confirmation read stopped at {MAX_CONFIRMATIONS_SCANNED} contracts, so no \
             action is marked as one that cannot be archived"
        );
    }
    confirmations_by_hash.extend(cached.0.clone());

    // One batch of proposals, not the party's whole history.
    let first_page = cursor.is_none();
    // A node without the `GovernableAction` interface has no proposals to
    // read. That is a complete read, not a failed one.
    let mut proposals_read_ok = true;
    let (batch, next_cursor) =
        match page_proposal_infos(config, party_id, token.clone(), packages, limit, cursor).await {
            Ok(page) => page,
            Err(e) => {
                // Warn, not debug: this drops every unconfirmed card from the page,
                // and the operator needs to know why the queue looks empty.
                tracing::warn!("Could not fetch proposal infos: {e}");
                proposals_read_ok = false;
                (Vec::new(), None)
            }
        };
    let proposal_infos_complete = proposals_read_ok;
    proposal_infos.extend(batch);

    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // With several pages of proposals, no single page proves that a
    // confirmation's proposal is gone. An orphan that cannot be archived must
    // still reach the operator, so the first page checks such orphans against
    // every active proposal id. Only marked orphans start that scan. It runs
    // on every first-page read while one exists, and the web UI reads the
    // first page every 10 s. So it stops after MAX_ORPHAN_SCAN_PAGES pages
    // of FETCH_CHUNK ids, and then leaves the orphans out. A scan that fails
    // leaves them out too, so the batch is then incomplete. An orphan is
    // marked on each party's newest confirmation, as the listed action is. A
    // hidden orphan that the caller leaves out anyway starts no scan.
    let mut gone = HashSet::new();
    let mut orphan_scan_ok = true;
    if first_page
        && next_cursor.is_some()
        && proposals_read_ok
        && !confirmations_capped
        && decman_lib::catalog::templates::governable_action_interface(packages).is_ok()
    {
        let marked: Vec<&String> = cached
            .1
            .iter()
            .filter(|(cid, (_, confirmations))| {
                let newest = interpret::dedupe_newest_per_party(
                    confirmations.iter().collect(),
                    |c| &c.confirming_party,
                    |c| c.created_at,
                );
                !proposal_infos.contains_key(*cid)
                    && !newest.is_empty()
                    && newest.iter().all(|c| {
                        is_stuck(
                            &c.contract_id,
                            &c.confirming_party,
                            c.expires_at,
                            timeouts,
                            now_seconds,
                        )
                    })
                    && !newest.iter().all(|c| left_out.contains(&c.contract_id))
            })
            .map(|(cid, _)| cid)
            .collect();
        if !marked.is_empty() {
            match active_proposal_ids(config, party_id, token, packages).await {
                Ok(Some(active)) => {
                    gone = marked
                        .into_iter()
                        .filter(|cid| !active.contains(*cid))
                        .cloned()
                        .collect();
                }
                Ok(None) => tracing::warn!(
                    %party_id,
                    "Leaving {} marked orphans out: the active proposals fill more than \
                     {MAX_ORPHAN_SCAN_PAGES} pages",
                    marked.len()
                ),
                Err(e) => {
                    tracing::warn!("Could not check the proposals of marked orphans: {e:#}");
                    orphan_scan_ok = false;
                }
            }
        }
    }

    domain_confirmations.extend(domain_confirmations_for_batch(
        cached.1,
        &proposal_infos,
        first_page,
        next_cursor.is_some(),
        proposals_read_ok,
        packages,
        &gone,
    ));

    let members: Option<HashSet<CantonId>> =
        rules.map(|rules| rules.members.iter().cloned().collect());
    let actions = assemble_self_actions(
        confirmations_by_hash,
        threshold,
        members.as_ref(),
        now_seconds,
    );

    let domain_actions: Vec<DomainGovernanceAction> = interpret::assemble_domain_actions(
        domain_confirmations,
        proposal_infos,
        proposal_infos_complete,
        domain_confirmations_complete,
        threshold,
        members.as_ref(),
        now_seconds,
    )
    .into_iter()
    .map(|action| domain_action_dto(action, rules))
    .collect();

    Ok(GovernanceQueue {
        actions,
        domain_actions,
        next_cursor,
        complete: proposal_infos_complete && domain_confirmations_complete && orphan_scan_ok,
        confirmations_capped,
    })
}

/// One batch of a party's governance queue.
pub struct GovernanceQueue {
    pub actions: Vec<GovernanceAction>,
    pub domain_actions: Vec<DomainGovernanceAction>,
    pub next_cursor: Option<AcsCursor>,
    /// False when a read behind the batch failed and left cards out. A caller
    /// that counts the queue must not take an incomplete batch as empty.
    pub complete: bool,
    /// True when the confirmation read reached [`MAX_CONFIRMATIONS_SCANNED`].
    /// It may have left out a live confirmation, so the batch gives no
    /// "cannot be archived" marks.
    pub confirmations_capped: bool,
}

/// The parties each confirmation's latest expire attempt named as
/// unresponsive, keyed by confirmation contract id.
pub(crate) type ExpireTimeouts = HashMap<String, HashSet<String>>;

/// Whether a confirmation has expired and the latest expire attempt on this
/// node timed out naming its confirmer.
fn is_stuck(
    contract_id: &str,
    confirmer: &CantonId,
    expires_at: i64,
    timeouts: &ExpireTimeouts,
    now: i64,
) -> bool {
    let expired = expires_at > 0 && expires_at <= now;
    expired
        && timeouts
            .get(contract_id)
            .is_some_and(|unresponsive| unresponsive.contains(&confirmer.to_string()))
}

/// Marks the expired confirmations that cannot be archived, then drops the
/// orphaned domain actions that can.
///
/// A confirmation is stuck only on evidence: it has expired, and the latest
/// expire attempt on this node timed out at the mediator naming its confirmer.
/// Being a former member is no such evidence: its participant may still be
/// online and confirm the archive. The actions hold each party's newest
/// confirmation only. An older one from the same party needs the same
/// participant, so the newest one decides.
///
/// An orphan's proposal is gone, so nobody can act on it. It stays listed only
/// when it cannot be archived, so the operator can hide it.
pub(crate) fn mark_stuck(
    actions: &mut [GovernanceAction],
    domain_actions: &mut Vec<DomainGovernanceAction>,
    timeouts: &ExpireTimeouts,
    now: i64,
) {
    let reason = |contract_id: &str, confirmer: &CantonId, expires_at: i64| {
        is_stuck(contract_id, confirmer, expires_at, timeouts, now)
            .then_some(StuckReason::ParticipantUnresponsive)
    };
    for action in actions {
        for c in &mut action.confirmations {
            c.stuck = reason(&c.contract_id, &c.confirming_party, c.expires_at);
        }
        action.cannot_be_archived = !action.confirmations.is_empty()
            && action.confirmations.iter().all(|c| c.stuck.is_some());
    }
    for action in domain_actions.iter_mut() {
        for c in &mut action.confirmations {
            c.stuck = reason(&c.contract_id, &c.confirming_party, c.expires_at);
        }
        action.cannot_be_archived = action.orphaned
            && !action.confirmations.is_empty()
            && action.confirmations.iter().all(|c| c.stuck.is_some());
    }
    domain_actions.retain(|action| !action.orphaned || action.cannot_be_archived);
}

/// Apply this node's hidden confirmations after [`mark_stuck`].
///
/// An action is hidden only when it could not be archived at the last expire
/// attempt and every one of its confirmations is in `hidden`. A new
/// confirmation therefore shows it again. That evidence does not age: an
/// action whose confirmer's participant came back stays hidden until someone
/// runs expire again. A hidden action leaves the lists, unless `include`
/// keeps it marked.
pub(crate) fn apply_hidden(
    actions: &mut Vec<GovernanceAction>,
    domain_actions: &mut Vec<DomainGovernanceAction>,
    hidden: &HashSet<String>,
    include: bool,
) {
    for action in actions.iter_mut() {
        action.hidden = action.cannot_be_archived
            && !action.confirmations.is_empty()
            && action
                .confirmations
                .iter()
                .all(|c| hidden.contains(&c.contract_id));
    }
    for action in domain_actions.iter_mut() {
        action.hidden = action.cannot_be_archived
            && !action.confirmations.is_empty()
            && action
                .confirmations
                .iter()
                .all(|c| hidden.contains(&c.contract_id));
    }
    if !include {
        actions.retain(|action| !action.hidden);
        domain_actions.retain(|action| !action.hidden);
    }
}

/// Map an assembled domain proposal onto the wire DTO.
///
/// The payload is rendered from the create arguments the proposal read already
/// holds, so it adds no ledger read. `rules` is the live rules contract, or
/// `None` when it could not be read.
fn domain_action_dto(
    action: DomainAction,
    rules: Option<&GovernanceState>,
) -> DomainGovernanceAction {
    let not_authorized = proposer_not_authorized(action.proposer.as_ref(), rules);
    DomainGovernanceAction {
        cannot_be_archived: false,
        hidden: false,
        proposal_cid: action.proposal_cid,
        action_label: action.action_label,
        description: action.description,
        confirmations: action
            .confirmations
            .into_iter()
            .map(domain_confirmation_dto)
            .collect(),
        confirmation_count: action.confirmation_count,
        executable_confirmation_cids: action.executable_confirmation_cids,
        can_execute: action.can_execute,
        orphaned: action.orphaned,
        transfer_details: action.transfer_details,
        accept_transfer_details: action.accept_transfer_details,
        service_request_details: action.service_request_details,
        proposer: action.proposer,
        proposer_not_authorized: not_authorized,
        created_at: action.created_at,
        proposal_template_id: action
            .template_id
            .map(|t| format!("{}:{}:{}", t.package_id, t.module_name, t.entity_name)),
        proposal_payload: action
            .create_arguments
            .is_some()
            .then(|| record_to_json(&action.create_arguments)),
    }
}

/// Whether `GovernanceRules_ConfirmAction` rejects every confirmation of a
/// proposal from `proposer`. That choice accepts a proposer only when the rules
/// contract lists it as a member or as an additional proposer.
///
/// An unknown reads as authorized, so the card keeps Confirm and the ledger
/// decides. That covers an unread rules contract, an unparsed proposer, and an
/// empty member set, which the template's `ensure` rules out on-ledger and so
/// can only mean a decode failure.
fn proposer_not_authorized(proposer: Option<&CantonId>, rules: Option<&GovernanceState>) -> bool {
    let (Some(proposer), Some(rules)) = (proposer, rules) else {
        return false;
    };
    !rules.members.is_empty()
        && !rules.members.contains(proposer)
        && !rules.additional_proposers.contains(proposer)
}

/// Group self-action confirmations into cards. Only executable confirmations
/// from members count toward `threshold`. The Execute also submits live
/// non-member confirmations: `ExecuteGovernanceAction` tolerates them and
/// consuming them clears additional-proposer markers.
fn assemble_self_actions(
    confirmations_by_hash: HashMap<String, (ActionType, Vec<ParsedConfirmation>)>,
    threshold: usize,
    members: Option<&HashSet<CantonId>>,
    now_seconds: i64,
) -> Vec<GovernanceAction> {
    confirmations_by_hash
        .into_iter()
        .map(|(action_hash, (action, confirmations))| {
            let unique_confirmations = interpret::dedupe_newest_per_party(
                confirmations,
                |c| &c.confirming_party,
                |c| c.created_at,
            );
            let confirmation_count = unique_confirmations
                .iter()
                .filter(|c| {
                    interpret::counts_toward_threshold(
                        &c.confirming_party,
                        c.expires_at,
                        members,
                        now_seconds,
                    )
                })
                .count();
            let executable_confirmation_cids = unique_confirmations
                .iter()
                .filter(|c| interpret::is_executable(c.expires_at, now_seconds))
                .map(|c| c.contract_id.clone())
                .collect();
            let last_confirmation_at = unique_confirmations
                .iter()
                .map(|c| c.created_at)
                .max()
                .unwrap_or(0);
            GovernanceAction {
                cannot_be_archived: false,
                hidden: false,
                action_hash,
                action,
                confirmations: unique_confirmations
                    .into_iter()
                    .map(confirmation_dto)
                    .collect(),
                confirmation_count,
                executable_confirmation_cids,
                can_execute: confirmation_count >= threshold,
                last_confirmation_at,
            }
        })
        .collect()
}

/// Map a parsed confirmation onto the wire DTO.
fn confirmation_dto(parsed: ParsedConfirmation) -> GovernanceConfirmation {
    GovernanceConfirmation {
        stuck: None,
        contract_id: parsed.contract_id,
        action: parsed.action,
        confirming_party: parsed.confirming_party,
        created_at: parsed.created_at,
        expires_at: parsed.expires_at,
    }
}

/// Map a parsed domain confirmation onto the wire DTO. The on-ledger domain
/// confirmation carries no action, and neither does the DTO.
fn domain_confirmation_dto(parsed: ParsedDomainConfirmation) -> DomainConfirmation {
    DomainConfirmation {
        stuck: None,
        contract_id: parsed.contract_id,
        confirming_party: parsed.confirming_party,
        created_at: parsed.created_at,
        expires_at: parsed.expires_at,
    }
}

/// Fetch governance confirmations for a specific template. Returns whether
/// the read reached [`MAX_CONFIRMATIONS_SCANNED`].
async fn fetch_governance_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &decman_lib::framework::TemplateId,
    confirmations_by_hash: &mut HashMap<String, (ActionType, Vec<ParsedConfirmation>)>,
    domain_confirmations: &mut HashMap<String, (String, Vec<ParsedDomainConfirmation>)>,
) -> Result<bool> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(template.into(), false)],
        true,
    );

    let mut seen = 0usize;
    for_each_active_contract(
        config,
        token,
        event_format,
        Some(MAX_CONFIRMATIONS_SCANNED),
        |created| {
            seen += 1;
            if created.template_id.as_ref().is_some_and(|t| {
                t.module_name == "Governance.Confirmation"
                    && t.entity_name == "GovernanceConfirmation"
            }) {
                // Domain confirmations carry no inline action — they group by the
                // proposal cid they reference, labelled by whichever confirmation
                // for that proposal arrived first.
                if let Some(parsed) = interpret::parse_domain_confirmation(&created) {
                    domain_confirmations
                        .entry(parsed.proposal_cid.clone())
                        .or_insert_with(|| (parsed.action_label.clone(), Vec::new()))
                        .1
                        .push(parsed);
                }
            } else if let Some(parsed) = interpret::parse_confirmation(&created) {
                // By-value confirmations group by a deterministic hash of the
                // action they carry — the hash is decman's, not the lib's.
                let action_hash = compute_action_hash(&parsed.action);
                let action = parsed.action.clone();
                confirmations_by_hash
                    .entry(action_hash)
                    .or_insert_with(|| (action, Vec::new()))
                    .1
                    .push(parsed);
            }
        },
    )
    .await?;

    Ok(seen >= MAX_CONFIRMATIONS_SCANNED)
}

/// Resolve each `TransferInstruction` cid captured on
/// `AcceptTransferProposal`s into an `AcceptTransferDetails` and store it on
/// the corresponding `ProposalInfo`. Skips silently per-cid on failure — the
/// card just falls back to its cid-only rendering rather than blocking the
/// whole confirmations response on one bad instruction.
async fn resolve_accept_transfer_details(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    proposal_infos: &mut HashMap<String, ProposalInfo>,
) -> Result {
    let pending: Vec<(String, String)> = proposal_infos
        .iter()
        .filter_map(|(proposal_cid, info)| {
            if info.accept_transfer.is_some() {
                return None;
            }
            info.accept_transfer_instruction_cid
                .as_ref()
                .map(|cid| (proposal_cid.clone(), cid.clone()))
        })
        .collect();
    if pending.is_empty() {
        return Ok(());
    }

    let mut client = utils::create_event_query_client(config, token).await?;

    for (proposal_cid, instruction_cid) in pending {
        let request = GetEventsByContractIdRequest {
            contract_id: instruction_cid.clone(),
            event_format: Some(party_event_format(
                party_id,
                vec![interface_filter(
                    Identifier {
                        package_id: "#splice-api-token-transfer-instruction-v1".to_string(),
                        module_name: "Splice.Api.Token.TransferInstructionV1".to_string(),
                        entity_name: "TransferInstruction".to_string(),
                    },
                    false,
                )],
                true,
            )),
        };
        let created_event = match client
            .get_events_by_contract_id(tonic::Request::new(request))
            .await
        {
            Ok(resp) => resp.into_inner().created.and_then(|c| c.created_event),
            Err(e) => {
                tracing::debug!(
                    "Could not resolve TransferInstruction {instruction_cid} for proposal \
                     {proposal_cid}: {e}"
                );
                continue;
            }
        };
        let Some(created_event) = created_event else {
            continue;
        };
        if let Some(details) = interpret::extract_accept_transfer_details_from_view(&created_event)
            && let Some(info) = proposal_infos.get_mut(&proposal_cid)
        {
            info.accept_transfer = Some(details);
        }
    }
    Ok(())
}

/// Most `GovernanceConfirmation` contracts one read walks.
///
/// Confirmations are small individually but a load-tested party can hold tens
/// of thousands, and walking them all is what left the approvals feed spinning
/// (#424). Every proposal a member could act on has at most a handful, so this
/// is far above what a real queue needs.
const MAX_CONFIRMATIONS_SCANNED: usize = 5_000;

/// One batch of a party's open proposals, keyed by cid, plus where to resume.
async fn page_proposal_infos(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
    limit: usize,
    cursor: Option<AcsCursor>,
) -> Result<(Vec<(String, ProposalInfo)>, Option<AcsCursor>)> {
    let Ok(template) = decman_lib::catalog::templates::governable_action_interface(packages) else {
        return Ok((Vec::new(), None));
    };

    let event_format = party_event_format(
        party_id,
        vec![interface_filter((&template).into(), false)],
        true,
    );

    let (items, next) = page_active_contracts(
        config,
        token.clone(),
        event_format,
        limit,
        cursor,
        |created| interpret::extract_proposal_info(&created, party_id),
    )
    .await?;

    // Resolve the linked `TransferInstruction`s for this batch only, so an
    // AcceptTransfer card still renders sender/amount/instrument.
    let mut map: HashMap<String, ProposalInfo> = items.into_iter().collect();
    resolve_accept_transfer_details(config, party_id, token, &mut map).await?;

    Ok((map.into_iter().collect(), next))
}

/// Live confirmation counts for a party, keyed by proposal cid.
///
/// Cached briefly: the walk covers every `GovernanceConfirmation` the party
/// holds, which is cheap per contract but not per scroll. Without this, each
/// batch of a paged feed would rescan the whole set.
/// A party's parsed confirmations: domain ones keyed by proposal cid, and
/// self-management ones keyed by action hash.
type ParsedConfirmations = (
    HashMap<String, (ActionType, Vec<ParsedConfirmation>)>,
    DomainConfirmations,
);

type DomainConfirmations = HashMap<String, (String, Vec<ParsedDomainConfirmation>)>;

/// Missing proposals prove orphanhood only after a successful complete read.
/// Off-page proposals and unconfigured interfaces provide no such evidence.
/// `gone` holds proposals that a scan of every active id proved gone.
fn domain_confirmations_for_batch(
    confirmations: DomainConfirmations,
    proposals: &HashMap<String, ProposalInfo>,
    first_page: bool,
    has_next_page: bool,
    read_ok: bool,
    packages: &PackageConfig,
    gone: &HashSet<String>,
) -> DomainConfirmations {
    let include_orphans = first_page
        && !has_next_page
        && read_ok
        && decman_lib::catalog::templates::governable_action_interface(packages).is_ok();
    confirmations
        .into_iter()
        .filter(|(cid, _)| include_orphans || proposals.contains_key(cid) || gone.contains(cid))
        .collect()
}

/// The most pages of [`FETCH_CHUNK`] proposal ids that one read scans for
/// marked orphans.
const MAX_ORPHAN_SCAN_PAGES: usize = 10;

/// The ids of every active proposal of `party_id`, read [`FETCH_CHUNK`] at a
/// time. `None` when the proposals fill more than [`MAX_ORPHAN_SCAN_PAGES`]
/// such pages.
async fn active_proposal_ids(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Option<HashSet<String>>> {
    let template = decman_lib::catalog::templates::governable_action_interface(packages)?;
    let event_format = party_event_format(
        party_id,
        vec![interface_filter((&template).into(), false)],
        false,
    );
    let mut ids = HashSet::new();
    let mut cursor = None;
    for _ in 0..MAX_ORPHAN_SCAN_PAGES {
        let (page, next) = page_active_contracts(
            config,
            token.clone(),
            event_format.clone(),
            FETCH_CHUNK as usize,
            cursor,
            |created| Some(created.contract_id),
        )
        .await?;
        ids.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok(Some(ids)),
        }
    }
    Ok(None)
}

/// The Canton error ids that mean a template is not on this participant:
/// its package name is not uploaded, or the package is but lacks the
/// template. The other template readers in this module skip both as well.
const ABSENT_TEMPLATE_ERRORS: [&str; 2] = [
    "PACKAGE_NAMES_NOT_FOUND",
    "NO_TEMPLATES_FOR_PACKAGE_NAME_AND_QUALIFIED_NAME",
];

/// Optional packages and templates can be absent. Other failures leave a
/// read incomplete.
fn allow_absent_confirmation_package<T: Default>(result: Result<T>) -> Result<T> {
    match result {
        Err(error)
            if canton_error_id(&error)
                .is_some_and(|id| ABSENT_TEMPLATE_ERRORS.contains(&id.as_str())) =>
        {
            Ok(T::default())
        }
        other => other,
    }
}

/// Read a party's confirmations, bounded by [`MAX_CONFIRMATIONS_SCANNED`]
/// for each template. Also says whether a template's read reached that bound,
/// and so may have left confirmations out.
///
/// Deliberately uncached. These are small — a few hundred bytes each — and a
/// confirmation has to show up on the next read, not once a TTL lapses: caching
/// them for five minutes hid a peer's confirmation and left `can_execute` false
/// long after quorum was reached.
async fn read_domain_confirmations(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<(ParsedConfirmations, bool)> {
    let mut by_hash: HashMap<String, (ActionType, Vec<ParsedConfirmation>)> = HashMap::new();
    let mut domain: HashMap<String, (String, Vec<ParsedDomainConfirmation>)> = HashMap::new();
    let mut capped = false;
    for t in &decman_lib::catalog::templates::governance_templates(packages) {
        capped |= allow_absent_confirmation_package(
            fetch_governance_for_template(
                config,
                party_id,
                token.clone(),
                t,
                &mut by_hash,
                &mut domain,
            )
            .await,
        )?;
    }

    Ok(((by_hash, domain), capped))
}

/// One batch of a party's open proposals, plus where to resume.
///
/// Unlike [`fetch_proposal_infos`], this reads only as far as `limit` and hands
/// back a cursor, so a caller can show a batch while fetching the next instead
/// of waiting on a party's whole proposal history (#424).
pub async fn page_proposal_summaries(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
    limit: usize,
    cursor: Option<AcsCursor>,
) -> Result<(Vec<ProposalSummary>, Option<AcsCursor>)> {
    let Ok(template) = decman_lib::catalog::templates::governable_action_interface(packages) else {
        return Ok((Vec::new(), None));
    };

    let event_format = party_event_format(
        party_id,
        vec![interface_filter((&template).into(), false)],
        true,
    );

    let token_for_counts = token.clone();
    let (summaries, next) =
        page_active_contracts(config, token, event_format, limit, cursor, |created| {
            interpret::extract_proposal_info(&created, party_id).map(|(cid, info)| {
                ProposalSummary {
                    proposal_cid: cid,
                    // Filled in below, once the counts map is resolved.
                    confirmation_count: 0,
                    action_label: info.action_label,
                    description: info.description,
                    proposer: info.proposer,
                    created_at: info.created_at,
                }
            })
        })
        .await?;

    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let confirmations = read_domain_confirmations(config, party_id, token_for_counts, packages)
        .await
        .map(|(read, _)| read)
        .unwrap_or_default();
    let summaries = summaries
        .into_iter()
        .map(|mut p| {
            p.confirmation_count = confirmations
                .1
                .get(&p.proposal_cid)
                .map(|(_label, list)| {
                    let unique = interpret::dedupe_newest_per_party(
                        list.clone(),
                        |c| &c.confirming_party,
                        |c| c.created_at,
                    );
                    interpret::live_count(&unique, |c| c.expires_at, now_seconds)
                })
                .unwrap_or(0);
            p
        })
        .collect();

    Ok((summaries, next))
}

/// Compute a deterministic hash of an action for grouping confirmations
fn compute_action_hash(action: &ActionType) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    // Serialize to JSON for deterministic representation
    let json = serde_json::to_string(action).unwrap_or_default();

    let mut hasher = DefaultHasher::new();
    json.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

// ============================================================================
// Governance State Query
// ============================================================================

/// Get the state of the GovernanceRules contract for a party
///
/// A failed read is logged and reads as no contract, which is what the feed
/// shows. [`read_governance_state`] keeps the failure for a caller that must
/// tell the two apart.
pub async fn get_governance_state(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Option<GovernanceState>> {
    Ok(find_governance_state(config, party_id, token, packages, &mut None).await)
}

/// The GovernanceRules contract for a party. `Ok(None)` means every read
/// succeeded and found none; `Err` means a failed read left that unknown.
pub(crate) async fn read_governance_state(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Option<GovernanceState>> {
    let mut failure = None;
    let found = find_governance_state(config, party_id, token, packages, &mut failure).await;
    match (found, failure) {
        (Some(state), _) => Ok(Some(state)),
        (None, Some(e)) => Err(e),
        (None, None) => Ok(None),
    }
}

/// Searches the configured package, then older ones. Keeps the first failed
/// read in `failure`.
async fn find_governance_state(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
    failure: &mut Option<anyhow::Error>,
) -> Option<GovernanceState> {
    // Try each governance template until we find a match
    for template in decman_lib::catalog::templates::governance_state_templates(packages) {
        match fetch_governance_state_for_template(config, party_id, token.clone(), &template).await
        {
            Ok(Some(mut state)) => {
                // Found under the configured package — not out of date.
                state.package_ref = Some(template.package_ref.clone());
                state.out_of_date = false;
                return Some(state);
            }
            Ok(None) => continue,
            Err(e) => {
                let err_str = e.to_string();
                if err_str.contains("PACKAGE_NAMES_NOT_FOUND") {
                    continue;
                }
                tracing::warn!(
                    "Failed to query governance state for {}:{}: {e}",
                    template.module,
                    template.entity
                );
                failure.get_or_insert(e);
            }
        }
    }
    // Nothing under the configured packages — look for a GovernanceRules
    // contract under an older governance-core package version still
    // uploaded to the participant.
    fetch_governance_state_fallback(config, party_id, token, packages, failure).await
}

/// Look for a GovernanceRules contract under any OLDER governance-core
/// package version present on the participant. Runs only after the
/// configured templates yielded nothing; returns the newest match tagged
/// `out_of_date` with the package ref it actually lives under.
async fn fetch_governance_state_fallback(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
    failure: &mut Option<anyhow::Error>,
) -> Option<GovernanceState> {
    let configured = packages.governance_core.as_deref()?;
    let names = match fetch_package_names(config).await {
        Ok(names) => names,
        Err(e) => {
            tracing::warn!("Fallback gov-core discovery: cannot list packages: {e:#}");
            failure.get_or_insert(e);
            return None;
        }
    };
    let prefix = package_name_prefix(configured);
    let configured_name = configured.trim_start_matches('#');
    for name in newest_matching_names(&names, &prefix) {
        // The configured name was already tried by the caller.
        if name == configured_name {
            continue;
        }
        let template = decman_lib::framework::TemplateId::new(
            format!("#{name}"),
            "Governance.Rules",
            "GovernanceRules",
        );
        match fetch_governance_state_for_template(config, party_id, token.clone(), &template).await
        {
            Ok(Some(mut state)) => {
                tracing::warn!(
                    "GovernanceRules contract for {party_id} found under fallback package \
                     #{name} (configured {configured}); flagging as out of date"
                );
                state.package_ref = Some(template.package_ref);
                state.out_of_date = true;
                return Some(state);
            }
            Ok(None) => continue,
            Err(e) => {
                // An auth failure is about the party, not the package, so every
                // remaining ref fails the same way. Walking all of them cost
                // seconds per ref per party and is what left the approvals feed
                // spinning across a deployment of parties this node cannot read
                // (#424).
                if is_auth_failure(&e) {
                    tracing::debug!(
                        "Fallback gov-core query for #{name} not attempted further:                          no credentials for {party_id}"
                    );
                    failure.get_or_insert(e);
                    return None;
                }
                if !e.to_string().contains("PACKAGE_NAMES_NOT_FOUND") {
                    tracing::warn!("Fallback gov-core query for #{name} failed: {e}");
                    failure.get_or_insert(e);
                }
                continue;
            }
        }
    }
    None
}

/// Whether an error is the participant refusing the caller's credentials.
///
/// Distinguishable from a missing package: retrying a different package ref
/// cannot fix it, so a caller should stop rather than pay for every ref.
fn is_auth_failure(e: &anyhow::Error) -> bool {
    let text = e.to_string();
    text.contains("valid authentication credentials")
        || text.contains("UNAUTHENTICATED")
        || text.contains("PERMISSION_DENIED")
}

/// Fetch governance state for a specific template
async fn fetch_governance_state_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &decman_lib::framework::TemplateId,
) -> Result<Option<GovernanceState>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(template.into(), false)],
        true,
    );

    Ok(fetch_first_active_contract(config, token, event_format)
        .await?
        .as_ref()
        .and_then(interpret::extract_governance_state)
        .map(|rules| GovernanceState {
            contract_id: rules.contract_id,
            governance_party: rules.governance_party,
            members: rules.members,
            threshold: rules.threshold,
            additional_proposers: rules.additional_proposers,
            disclosure_observers: rules.disclosure_observers,
            action_confirmation_timeout_microseconds: rules.timeout_micros,
            // Both callers overwrite these with the package the contract was
            // actually found under, so the parse says nothing about them.
            package_ref: None,
            out_of_date: false,
        }))
}

/// Resolve the package-name ref (`#name`) of the package an on-ledger
/// contract was actually created under. Used to exercise choices on
/// governance contracts that may live under an older package version than
/// the configured one. Returns `fallback` (the configured ref) on any
/// failure so callers degrade to the previous behavior instead of erroring.
pub(crate) async fn resolve_contract_package_ref(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    contract_id: &str,
    fallback: &str,
) -> String {
    match fetch_contract_package_ref(config, party_id, token, contract_id).await {
        Ok(Some(package_ref)) => package_ref,
        Ok(None) => {
            tracing::debug!(
                "Could not resolve package ref for {contract_id}; using configured {fallback}"
            );
            fallback.to_string()
        }
        Err(e) => {
            tracing::debug!(
                "Could not resolve package ref for {contract_id}: {e}; \
                 using configured {fallback}"
            );
            fallback.to_string()
        }
    }
}

/// Read the actual created template. Absence and RPC errors are distinct;
/// callers exercising delegated authority must not substitute a configured ref.
pub(crate) async fn fetch_contract_template_id(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    contract_id: &str,
) -> Result<Option<Identifier>> {
    let mut client = utils::create_event_query_client(config, token).await?;

    let request = GetEventsByContractIdRequest {
        contract_id: contract_id.to_string(),
        event_format: Some(party_event_format(
            party_id,
            vec![wildcard_filter(false)],
            false,
        )),
    };

    Ok(client
        .get_events_by_contract_id(tonic::Request::new(request))
        .await?
        .into_inner()
        .created
        .and_then(|c| c.created_event)
        .and_then(|e| e.template_id))
}

/// Look up a contract's created event and map its concrete package id back
/// to a `#name` ref via the participant's package inventory.
async fn fetch_contract_package_ref(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    contract_id: &str,
) -> Result<Option<String>> {
    let Some(template) = fetch_contract_template_id(config, party_id, token, contract_id).await?
    else {
        return Ok(None);
    };
    let package_id = template.package_id;
    // Already a `#name` ref — use it directly.
    if package_id.starts_with('#') {
        return Ok(Some(package_id));
    }
    let id_to_name = fetch_package_id_to_name(config).await?;
    Ok(id_to_name.get(&package_id).map(|name| format!("#{name}")))
}

// ============================================================================
// Utility Service Queries
// ============================================================================

/// Get all ProviderService contracts for a party
pub async fn get_provider_services(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<ProviderServiceInfo>> {
    match provider_service_template(packages) {
        Some(template) => {
            fetch_provider_services_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch provider services using TemplateFilter
async fn fetch_provider_services_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<ProviderServiceInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_provider_service_info(&created)
    })
    .await
}

/// Extract ProviderServiceInfo from a ProviderService created event
fn extract_provider_service_info(created: &CreatedEvent) -> Option<ProviderServiceInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator").and_then(|p| p.parse().ok())?;
    let provider: CantonId = field_party(record, "provider").and_then(|p| p.parse().ok())?;

    Some(ProviderServiceInfo {
        contract_id: created.contract_id.clone(),
        operator,
        provider,
    })
}

/// Get all UserService contracts for a party
pub async fn get_user_services(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<UserServiceInfo>> {
    match user_service_template(packages) {
        Some(template) => {
            fetch_user_services_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch user services using TemplateFilter
async fn fetch_user_services_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<UserServiceInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_user_service_info(&created)
    })
    .await
}

/// Extract UserServiceInfo from a UserService created event
fn extract_user_service_info(created: &CreatedEvent) -> Option<UserServiceInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator").and_then(|p| p.parse().ok())?;
    let user: CantonId = field_party(record, "user").and_then(|p| p.parse().ok())?;

    Some(UserServiceInfo {
        contract_id: created.contract_id.clone(),
        operator,
        user,
    })
}

// ============================================================================
// Credential Offer Queries
// ============================================================================

/// Get all CredentialOffer contracts visible to a party. Includes offers in
/// both directions (party as `holder` or as `issuer`); the caller filters for
/// the side it needs.
pub async fn get_credential_offers(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<CredentialOfferInfo>> {
    match credential_offer_template(packages) {
        Some(template) => {
            fetch_credential_offers_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch credential offers using TemplateFilter
async fn fetch_credential_offers_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<CredentialOfferInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_credential_offer_info(&created)
    })
    .await
}

/// Extract CredentialOfferInfo from a CredentialOffer created event. An offer
/// is free when its `billingParams : Optional BillingParams` field is `None` —
/// only those can be taken via `CredentialOffer_AcceptFree`.
fn extract_credential_offer_info(created: &CreatedEvent) -> Option<CredentialOfferInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator")?.parse().ok()?;
    let issuer: CantonId = field_party(record, "issuer")?.parse().ok()?;
    let holder: CantonId = field_party(record, "holder")?.parse().ok()?;
    let credential_id = field_text(record, "id")?;
    let description = field_text(record, "description").unwrap_or_default();

    let has_billing_params = match record_field(record, "billingParams") {
        Some(value::Sum::Optional(opt)) => opt.value.is_some(),
        _ => false,
    };

    Some(CredentialOfferInfo {
        contract_id: created.contract_id.clone(),
        operator,
        issuer,
        holder,
        credential_id,
        description,
        is_free: !has_billing_params,
        billing_params: offer_billing_params(record),
        deposit_initial_amount_usd: field_optional_decimal(record, "depositInitialAmountUsd"),
    })
}

/// The offer's `billingParams`. `None` for a free offer, or for params in a
/// shape decman cannot read.
fn offer_billing_params(record: &Record) -> Option<BillingParams> {
    let Some(value::Sum::Optional(opt)) = record_field(record, "billingParams") else {
        return None;
    };
    let Some(value::Sum::Record(params)) = opt.value.as_deref()?.sum.as_ref() else {
        return None;
    };
    Some(BillingParams {
        fee_per_day_usd: field_record(params, "feePerDayUsd")
            .and_then(|fee| field_numeric(fee, "rate"))?
            .parse()
            .ok()?,
        billing_period_minutes: field_int64(params, "billingPeriodMinutes")?,
        deposit_target_amount_usd: field_numeric(params, "depositTargetAmountUsd")?
            .parse()
            .ok()?,
        holder_activity_weight: field_optional_decimal(params, "holderActivityWeight"),
    })
}

/// An `Optional Decimal` field. `None` when the field is `None`, absent, or
/// not a decimal.
fn field_optional_decimal(record: &Record, label: &str) -> Option<DamlDecimal> {
    let Some(value::Sum::Optional(opt)) = record_field(record, label) else {
        return None;
    };
    match opt.value.as_deref()?.sum.as_ref()? {
        value::Sum::Numeric(n) => n.parse().ok(),
        _ => None,
    }
}

/// Get all Credential contracts visible to a party
pub async fn get_credentials(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<CredentialInfo>> {
    match credential_template(packages) {
        Some(template) => fetch_credentials_for_template(config, party_id, token, &template).await,
        None => Ok(Vec::new()),
    }
}

/// Fetch credentials using TemplateFilter
async fn fetch_credentials_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<CredentialInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_credential_info(&created)
    })
    .await
}

/// Extract CredentialInfo from a Credential created event.
fn extract_credential_info(created: &CreatedEvent) -> Option<CredentialInfo> {
    let record = created.create_arguments.as_ref()?;

    let issuer: CantonId = field_party(record, "issuer")?.parse().ok()?;
    let holder: CantonId = field_party(record, "holder")?.parse().ok()?;
    let credential_id = field_text(record, "id")?;
    let description = field_text(record, "description").unwrap_or_default();

    let claims = match record_field(record, "claims") {
        Some(value::Sum::List(l)) => Some(&l.elements),
        _ => None,
    }
    .map(|elements| {
        elements
            .iter()
            .filter_map(|v| match &v.sum {
                Some(value::Sum::Record(r)) => Some(Claim {
                    subject: field_text(r, "subject")?,
                    property: field_text(r, "property")?,
                    value: field_text(r, "value")?,
                }),
                _ => None,
            })
            .collect()
    })
    .unwrap_or_default();

    Some(CredentialInfo {
        contract_id: created.contract_id.clone(),
        issuer,
        holder,
        credential_id,
        description,
        claims,
    })
}

// ============================================================================
// Registrar Service Queries
// ============================================================================

/// Get all RegistrarService contracts for a party
pub async fn get_registrar_services(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<RegistrarServiceInfo>> {
    match registrar_service_template(packages) {
        Some(template) => {
            fetch_registrar_services_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch registrar services using TemplateFilter
async fn fetch_registrar_services_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<RegistrarServiceInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_registrar_service_info(&created)
    })
    .await
}

/// Extract RegistrarServiceInfo from a RegistrarService created event
fn extract_registrar_service_info(created: &CreatedEvent) -> Option<RegistrarServiceInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator").and_then(|p| p.parse().ok())?;
    let registrar: CantonId = field_party(record, "registrar").and_then(|p| p.parse().ok())?;

    Some(RegistrarServiceInfo {
        contract_id: created.contract_id.clone(),
        operator,
        registrar,
    })
}

// ============================================================================
// Registrar Service Request Queries
// ============================================================================

/// Get all RegistrarServiceRequest contracts visible to a party. The
/// OnboardRegistrar form lists these so the request backing the onboard can
/// be picked instead of pasted in by hand.
pub async fn get_registrar_service_requests(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<RegistrarServiceRequestInfo>> {
    match registrar_service_request_template(packages) {
        Some(template) => {
            fetch_registrar_service_requests_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch registrar service requests using TemplateFilter
async fn fetch_registrar_service_requests_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<RegistrarServiceRequestInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_registrar_service_request_info(&created)
    })
    .await
}

/// Read an `Optional Bool` field. An absent field or a `None` value reads as
/// `false`, matching the SDK's treatment of the request's flags.
fn field_optional_bool_or_false(record: &Record, label: &str) -> bool {
    match record_field(record, label) {
        Some(value::Sum::Optional(opt)) => {
            opt.value.as_deref().and_then(|inner| match &inner.sum {
                Some(value::Sum::Bool(b)) => Some(*b),
                _ => None,
            })
        }
        _ => None,
    }
    .unwrap_or(false)
}

/// Extract RegistrarServiceRequestInfo from a RegistrarServiceRequest
/// created event.
fn extract_registrar_service_request_info(
    created: &CreatedEvent,
) -> Option<RegistrarServiceRequestInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator")?.parse().ok()?;
    let provider: CantonId = field_party(record, "provider")?.parse().ok()?;
    let registrar: CantonId = field_party(record, "registrar")?.parse().ok()?;

    Some(RegistrarServiceRequestInfo {
        contract_id: created.contract_id.clone(),
        operator,
        provider,
        registrar,
        create_transfer_rule: field_optional_bool_or_false(record, "createTransferRule"),
        create_allocation_factory: field_optional_bool_or_false(record, "createAllocationFactory"),
    })
}

// ============================================================================
// Provider Configuration Queries
// ============================================================================

/// Get all ProviderConfiguration contracts visible to a party. The
/// OnboardRegistrar form lists these so the configuration backing the
/// onboard can be picked instead of pasted in by hand.
pub async fn get_provider_configurations(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<ProviderConfigurationInfo>> {
    match provider_configuration_template(packages) {
        Some(template) => {
            fetch_provider_configurations_for_template(config, party_id, token, &template).await
        }
        None => Ok(Vec::new()),
    }
}

/// Fetch provider configurations using TemplateFilter
async fn fetch_provider_configurations_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<ProviderConfigurationInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_provider_configuration_info(&created)
    })
    .await
}

/// Extract ProviderConfigurationInfo from a ProviderConfiguration created
/// event. The requirement lists stay behind: the picker labels
/// configurations by contract id alone.
fn extract_provider_configuration_info(
    created: &CreatedEvent,
) -> Option<ProviderConfigurationInfo> {
    let record = created.create_arguments.as_ref()?;

    let operator: CantonId = field_party(record, "operator")?.parse().ok()?;
    let provider: CantonId = field_party(record, "provider")?.parse().ok()?;

    Some(ProviderConfigurationInfo {
        contract_id: created.contract_id.clone(),
        operator,
        provider,
    })
}

// ============================================================================
// Block List Shard Queries
// ============================================================================

/// StoredBlockListPartyShas template identifier. Hard-coded
/// `#utility-registry-v0` for the same reason as
/// [`instrument_configuration_template`].
fn block_list_shard_template() -> TemplateId {
    TemplateId {
        package_id: "#utility-registry-v0".to_string(),
        module_name: "Utility.Registry.V0.Rule.BlockList",
        entity_name: "StoredBlockListPartyShas",
    }
}

/// Get all StoredBlockListPartyShas contracts visible to a party. The
/// registrar signs its shards, so a registrar decparty sees its own.
pub async fn get_block_list_shards(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<BlockListShardInfo>> {
    let template = block_list_shard_template();
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_block_list_shard_info(&created)
    })
    .await
}

/// Extract BlockListShardInfo from a StoredBlockListPartyShas created event.
/// The blocked parties stay behind: the picker labels shards by prefix.
fn extract_block_list_shard_info(created: &CreatedEvent) -> Option<BlockListShardInfo> {
    let record = created.create_arguments.as_ref()?;

    Some(BlockListShardInfo {
        contract_id: created.contract_id.clone(),
        operator: field_party(record, "operator")?.parse().ok()?,
        registrar: field_party(record, "registrar")?.parse().ok()?,
        prefix: field_text(record, "prefix")?,
    })
}

// ============================================================================
// InstrumentConfiguration Queries
// ============================================================================

/// InstrumentConfiguration template identifier. Hard-coded `#utility-registry-v0`
/// because it lives in a different package than `utility_registry`
/// (= `#utility-registry-app-v0`) and PackageConfig has no separate field for
/// it. Canton resolves the `#name-version` selector at query time.
fn instrument_configuration_template() -> TemplateId {
    TemplateId {
        package_id: "#utility-registry-v0".to_string(),
        module_name: "Utility.Registry.V0.Configuration.Instrument",
        entity_name: "InstrumentConfiguration",
    }
}

/// Get all InstrumentConfiguration contracts for a party. Each one represents
/// one token the governance party can mint/burn against.
pub async fn get_instruments(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<InstrumentInfo>> {
    fetch_instruments_for_template(
        config,
        party_id,
        token,
        &instrument_configuration_template(),
    )
    .await
}

async fn fetch_instruments_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
) -> Result<Vec<InstrumentInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_instrument_info(&created)
    })
    .await
}

/// Extract InstrumentInfo from an InstrumentConfiguration created event.
/// Reads `instrument_admin` and `instrument_id` from the contract's
/// `defaultIdentifier` record (fields `source` and `id` respectively, per
/// `Utility.Registry.Holding.V0.Types.InstrumentIdentifier`).
fn extract_instrument_info(created: &CreatedEvent) -> Option<InstrumentInfo> {
    let record = created.create_arguments.as_ref()?;

    let default_identifier = field_record(record, "defaultIdentifier")?;

    let instrument_admin: CantonId =
        field_party(default_identifier, "source").and_then(|p| p.parse().ok())?;

    let instrument_id: String = field_text(default_identifier, "id")?;

    Some(InstrumentInfo {
        contract_id: created.contract_id.clone(),
        instrument_admin,
        instrument_id,
        configuration: extract_instrument_configuration_fields(record),
    })
}

/// Read the fields an update replaces. `None` if any of them has an
/// unexpected shape, so the form never starts from a partial read. A
/// configuration created before checkBlockList existed has no such field,
/// which reads as unset.
fn extract_instrument_configuration_fields(
    record: &Record,
) -> Option<InstrumentConfigurationFields> {
    Some(InstrumentConfigurationFields {
        additional_identifiers: list_field_records(record, "additionalIdentifiers")?
            .into_iter()
            .map(|identifier| {
                Some(InstrumentIdentifier {
                    source: field_party(identifier, "source")?.parse().ok()?,
                    id: field_text(identifier, "id")?,
                    scheme: field_text(identifier, "scheme")?,
                })
            })
            .collect::<Option<_>>()?,
        issuer_requirements: credential_requirements(record, "issuerRequirements")?,
        holder_requirements: credential_requirements(record, "holderRequirements")?,
        check_block_list: match record_field(record, "checkBlockList") {
            Some(value::Sum::Optional(opt)) => match opt.value.as_deref() {
                None => None,
                Some(inner) => match inner.sum {
                    Some(value::Sum::Bool(b)) => Some(b),
                    _ => return None,
                },
            },
            None => None,
            _ => return None,
        },
    })
}

/// The record elements of a list field. `None` if the field is not a list
/// of records.
fn list_field_records<'a>(record: &'a Record, label: &str) -> Option<Vec<&'a Record>> {
    let Some(value::Sum::List(list)) = record_field(record, label) else {
        return None;
    };
    list.elements
        .iter()
        .map(|element| match &element.sum {
            Some(value::Sum::Record(r)) => Some(r),
            _ => None,
        })
        .collect()
}

/// Read a `[PartyCredentialRequirement]` field. Each required claim is a
/// Daml `(Text, Text)` tuple, whose fields are `_1` and `_2`.
fn credential_requirements(
    record: &Record,
    label: &str,
) -> Option<Vec<PartyCredentialRequirement>> {
    list_field_records(record, label)?
        .into_iter()
        .map(|requirement| {
            Some(PartyCredentialRequirement {
                issuer: field_party(requirement, "issuer")?.parse().ok()?,
                required_claims: list_field_records(requirement, "requiredClaims")?
                    .into_iter()
                    .map(|claim| {
                        Some(RequiredClaim {
                            property: field_text(claim, "_1")?,
                            value: field_text(claim, "_2")?,
                        })
                    })
                    .collect::<Option<_>>()?,
            })
        })
        .collect()
}

// ============================================================================
// Generic Contract ID Query
// ============================================================================

/// Query contracts by template (module_name + entity_name)
///
/// Returns contract IDs with their base64-encoded created_event_blob.
/// Parameters for querying contracts by template or interface
pub struct ContractQueryParams {
    pub package_id: String,
    pub module_name: String,
    pub entity_name: String,
    pub use_interface_filter: bool,
    /// When true, drop contracts whose `executeBefore` field is already in
    /// the past. No-op for templates that don't carry an `executeBefore`.
    pub active_only: bool,
    /// When true, fill each result's `payload` with its decoded fields. See
    /// [`contract_payload`].
    pub include_payload: bool,
}

/// A contract's decoded fields for `include_payload`.
///
/// Canton sends create arguments through a template filter only; an interface
/// filter carries the computed view instead. So a template query gets the
/// create arguments and an interface query gets the view of the interface it
/// asked for, which is also the shape the caller filtered on. Field labels are
/// present because the query reads verbose events. A view that failed to
/// compute has no value and renders as `null`.
fn contract_payload(created: &CreatedEvent, params: &ContractQueryParams) -> serde_json::Value {
    if !params.use_interface_filter {
        return record_to_json(&created.create_arguments);
    }
    created
        .interface_views
        .iter()
        .find(|view| {
            view.interface_id.as_ref().is_some_and(|id| {
                id.module_name == params.module_name && id.entity_name == params.entity_name
            })
        })
        .map_or(serde_json::Value::Null, |view| {
            record_to_json(&view.view_value)
        })
}

/// Uses TemplateFilter or InterfaceFilter, chosen by `params.use_interface_filter`.
pub async fn query_contracts_by_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    params: &ContractQueryParams,
) -> Result<Vec<ContractWithBlob>> {
    use base64::Engine;

    let identifier = Identifier {
        package_id: params.package_id.clone(),
        module_name: params.module_name.clone(),
        entity_name: params.entity_name.clone(),
    };

    let filter = if params.use_interface_filter {
        interface_filter(identifier, true)
    } else {
        template_filter(identifier, true)
    };

    let event_format = party_event_format(party_id, vec![filter], true);

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        // QA flagged the Accept Mint Request dropdown for surfacing contracts
        // whose `executeBefore` has already passed — accepting them would fail
        // at interpretation with deadline-exceeded. Drop them here when the
        // caller opts in.
        if params.active_only && is_execute_before_expired(&created) {
            return None;
        }

        let blob = base64::engine::general_purpose::STANDARD.encode(&created.created_event_blob);
        let payload = params
            .include_payload
            .then(|| contract_payload(&created, params));
        Some(ContractWithBlob {
            contract_id: created.contract_id,
            blob,
            payload,
        })
    })
    .await
}

// ============================================================================
// Token-standard TransferInstruction Query (for Accept Transfer dropdown)
// ============================================================================

/// `TransferInstructionStatus` constructor names — see
/// `Splice.Api.Token.TransferInstructionV1` in the token-standard package.
/// Lifted here so a grep surfaces every place that depends on the spelling.
const TRANSFER_PENDING_RECEIVER_ACCEPTANCE: &str = "TransferPendingReceiverAcceptance";
const TRANSFER_PENDING_INTERNAL_WORKFLOW: &str = "TransferPendingInternalWorkflow";

/// Fetch open `TransferInstruction` contracts (status
/// `TransferPendingReceiverAcceptance`) whose `receiver` is `party_id`.
///
/// The token-standard registry models `TransferInstruction` as an interface
/// (`Splice.Api.Token.TransferInstructionV1:TransferInstruction`), so this
/// uses an `InterfaceFilter` and reads the computed `TransferInstructionView`
/// to surface sender / receiver / amount / instrument for the UI dropdown.
pub async fn get_open_transfer_instructions(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<TransferInstructionInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![interface_filter(
            Identifier {
                package_id: "#splice-api-token-transfer-instruction-v1".to_string(),
                module_name: "Splice.Api.Token.TransferInstructionV1".to_string(),
                entity_name: "TransferInstruction".to_string(),
            },
            false,
        )],
        true,
    );

    let receiver_str = party_id.to_string();

    // The InterfaceFilter only enforces party visibility — this party can see
    // the contract as sender, receiver, or an instrument-admin stakeholder.
    // Keep only the ones where it's the *receiver*, since those are the only
    // ones it can Accept.
    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_transfer_instruction_info(&created)
            .filter(|info| info.receiver.to_string() == receiver_str)
    })
    .await
}

/// Pull sender / receiver / amount / instrument out of a `TransferInstruction`
/// interface view. Returns `None` if the view is missing, the status is not
/// `TransferPendingReceiverAcceptance`, or any expected field is absent.
fn extract_transfer_instruction_info(created: &CreatedEvent) -> Option<TransferInstructionInfo> {
    // The view is delivered under `interface_views` (not `create_arguments`).
    // Pick the first one matching the TransferInstruction interface; there's
    // typically only one for this filter shape.
    let view = created.interface_views.iter().find(|v| {
        v.interface_id.as_ref().is_some_and(|id| {
            id.module_name == "Splice.Api.Token.TransferInstructionV1"
                && id.entity_name == "TransferInstruction"
        })
    })?;
    let view_record = view.view_value.as_ref()?;

    // Surface both pending-acceptance (immediately acceptable) and
    // pending-internal-workflow (blocked on an admin/registrar action). The UI
    // disables the latter with a "Pending: <party> — <action>" subtitle so
    // operators see the offer exists instead of getting silent "no offers".
    let status_variant = match record_field(view_record, "status") {
        Some(value::Sum::Variant(v)) => v,
        _ => return None,
    };
    let (status, pending_actions) = match status_variant.constructor.as_str() {
        TRANSFER_PENDING_RECEIVER_ACCEPTANCE => (
            TransferInstructionStatus::PendingReceiverAcceptance,
            Vec::new(),
        ),
        TRANSFER_PENDING_INTERNAL_WORKFLOW => {
            let actions = status_variant
                .value
                .as_ref()
                .and_then(|v| match &v.sum {
                    Some(value::Sum::Record(r)) => Some(r),
                    _ => None,
                })
                .and_then(|r| record_field(r, "pendingActions"))
                .map(extract_pending_actions)
                .unwrap_or_default();
            (TransferInstructionStatus::PendingInternalWorkflow, actions)
        }
        _ => return None,
    };

    let transfer_record = field_record(view_record, "transfer")?;

    transfer_instruction_from_transfer(created, transfer_record, status, pending_actions)
}

/// Read the token-standard `Transfer` record shared by every transfer instruction.
///
/// The utility registry supplies it inside the `TransferInstruction` interface view;
/// Canton Coin supplies the same shape in the template's own create arguments. One
/// parser reads both, so the two paths cannot drift.
fn transfer_instruction_from_transfer(
    created: &CreatedEvent,
    transfer_record: &Record,
    status: TransferInstructionStatus,
    pending_actions: Vec<PendingAction>,
) -> Option<TransferInstructionInfo> {
    // Surface the deadline so the UI can disable past-deadline rows; do *not*
    // hide them. Accepting an expired offer would fail at interpretation with
    // `deadline-exceeded`, but staying silent left users wondering where their
    // offers went — surface them as disabled "expired" entries instead.
    let expires_at = field_timestamp(transfer_record, "executeBefore")? / 1_000_000;

    let sender: CantonId = field_party(transfer_record, "sender")?.parse().ok()?;
    let receiver: CantonId = field_party(transfer_record, "receiver")?.parse().ok()?;
    let amount =
        field_numeric(transfer_record, "amount").and_then(|s| DamlDecimal::parse(&s).ok())?;

    let instrument_record = field_record(transfer_record, "instrumentId")?;
    let instrument_admin: CantonId = field_party(instrument_record, "admin")?.parse().ok()?;
    let instrument_id = field_text(instrument_record, "id")?;

    Some(TransferInstructionInfo {
        contract_id: created.contract_id.clone(),
        sender,
        receiver,
        amount,
        instrument_admin,
        instrument_id,
        status,
        pending_actions,
        expires_at,
    })
}

/// Fetch active `MintRequest` contracts (`Utility.Registry.App.V0.Model.Mint`)
/// visible to `party_id`. Past-deadline contracts are dropped so the Accept
/// dropdown only offers requests that would still succeed at interpretation.
pub async fn get_open_mint_requests(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<TokenRequestInfo>> {
    let Some(pkg) = packages.utility_registry.as_ref() else {
        return Ok(Vec::new());
    };
    fetch_token_requests_for_template(
        config,
        party_id,
        token,
        &TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Registry.App.V0.Model.Mint",
            entity_name: "MintRequest",
        },
        "mint",
    )
    .await
}

/// Fetch active `BurnRequest` contracts. Mirrors `get_open_mint_requests`.
pub async fn get_open_burn_requests(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    packages: &PackageConfig,
) -> Result<Vec<TokenRequestInfo>> {
    let Some(pkg) = packages.utility_registry.as_ref() else {
        return Ok(Vec::new());
    };
    fetch_token_requests_for_template(
        config,
        party_id,
        token,
        &TemplateId {
            package_id: pkg.clone(),
            module_name: "Utility.Registry.App.V0.Model.Burn",
            entity_name: "BurnRequest",
        },
        "burn",
    )
    .await
}

async fn fetch_token_requests_for_template(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    template: &TemplateId,
    payload_field: &str,
) -> Result<Vec<TokenRequestInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: template.package_id.clone(),
                module_name: template.module_name.to_string(),
                entity_name: template.entity_name.to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        if is_execute_before_expired_in_payload(&created, payload_field) {
            return None;
        }
        extract_token_request_info(&created, payload_field)
    })
    .await
}

/// Extract `{holder, amount, instrumentId.{admin,id}, executeBefore}` from a
/// MintRequest/BurnRequest created event. `payload_field` is `"mint"` or
/// `"burn"` — the nested record wrapping the shared `Mint`/`Burn` payload.
fn extract_token_request_info(
    created: &CreatedEvent,
    payload_field: &str,
) -> Option<TokenRequestInfo> {
    let record = created.create_arguments.as_ref()?;
    let payload = field_record(record, payload_field)?;

    let holder: CantonId = field_party(payload, "holder")?.parse().ok()?;
    let amount = field_numeric(payload, "amount").and_then(|s| DamlDecimal::parse(&s).ok())?;

    let instrument_record = field_record(payload, "instrumentId")?;
    let instrument_admin: CantonId = field_party(instrument_record, "admin")?.parse().ok()?;
    let instrument_id = field_text(instrument_record, "id")?;

    let expires_at = field_timestamp(payload, "executeBefore")? / 1_000_000;

    Some(TokenRequestInfo {
        contract_id: created.contract_id.clone(),
        holder,
        amount,
        instrument_admin,
        instrument_id,
        expires_at,
    })
}

/// Same as `is_execute_before_expired`, but looks inside the nested `mint`/
/// `burn` payload record where MintRequest/BurnRequest carry their deadline.
fn is_execute_before_expired_in_payload(created: &CreatedEvent, payload_field: &str) -> bool {
    let Some(record) = created.create_arguments.as_ref() else {
        return false;
    };
    let Some(payload) = field_record(record, payload_field) else {
        return false;
    };
    let Some(execute_before_micros) = field_timestamp(payload, "executeBefore") else {
        return false;
    };
    let now_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    execute_before_micros <= now_micros
}

/// Decode the `pendingActions :: Map Party Text` payload of
/// `TransferPendingInternalWorkflow`. Daml `Map` is delivered as a `GenMap` of
/// key/value pairs; we drop entries with malformed party ids rather than
/// failing the whole instruction.
fn extract_pending_actions(sum: &value::Sum) -> Vec<PendingAction> {
    let entries = match sum {
        value::Sum::GenMap(m) => &m.entries,
        value::Sum::TextMap(_) => return Vec::new(), // party-keyed maps come as GenMap
        _ => return Vec::new(),
    };
    entries
        .iter()
        .filter_map(|entry| {
            let key_party = entry
                .key
                .as_ref()
                .and_then(|v| match &v.sum {
                    Some(value::Sum::Party(p)) => Some(p.clone()),
                    _ => None,
                })
                .and_then(|s| CantonId::parse(&s).ok())?;
            let action = entry
                .value
                .as_ref()
                .and_then(|v| match &v.sum {
                    Some(value::Sum::Text(t)) => Some(t.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            Some(PendingAction {
                party: key_party,
                action,
            })
        })
        .collect()
}

/// Returns true if the contract's create-arguments carry an `executeBefore`
/// Time field whose value is in the past. Returns false when no such field
/// exists, so templates without a deadline are kept as-is.
fn is_execute_before_expired(created: &CreatedEvent) -> bool {
    let Some(record) = created.create_arguments.as_ref() else {
        return false;
    };
    let Some(execute_before_micros) = field_timestamp(record, "executeBefore") else {
        return false;
    };
    let now_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    execute_before_micros <= now_micros
}

// ============================================================================
// Token-standard TransferFactory Query (for Transfer Proposal form prefill)
// ============================================================================

/// Fetch active `Splice.Api.Token.TransferInstructionV1:TransferFactory`
/// contracts visible to `party_id`. Used by the Transfer Proposal form's
/// instrument dropdown to prefill the factory CID and expected-admin once the
/// user picks an instrument — joined on
/// `expected_admin == holding.instrument_admin`.
pub async fn get_transfer_factories(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<TransferFactoryInfo>> {
    let event_format = party_event_format(
        party_id,
        vec![interface_filter(
            Identifier {
                package_id: "#splice-api-token-transfer-instruction-v1".to_string(),
                module_name: "Splice.Api.Token.TransferInstructionV1".to_string(),
                entity_name: "TransferFactory".to_string(),
            },
            false,
        )],
        true,
    );

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_transfer_factory_info(&created)
    })
    .await
}

/// Pull `admin` (the instrument admin / expected admin) out of the
/// `TransferFactory` interface view. The view is the standard
/// `TransferFactoryView` which contains an `admin: Party` field.
fn extract_transfer_factory_info(created: &CreatedEvent) -> Option<TransferFactoryInfo> {
    let view = created.interface_views.iter().find(|v| {
        v.interface_id.as_ref().is_some_and(|id| {
            id.module_name == "Splice.Api.Token.TransferInstructionV1"
                && id.entity_name == "TransferFactory"
        })
    })?;
    let view_record = view.view_value.as_ref()?;
    let admin: CantonId = field_party(view_record, "admin")?.parse().ok()?;
    Some(TransferFactoryInfo {
        contract_id: created.contract_id.clone(),
        expected_admin: admin,
    })
}

// ============================================================================
// Token-standard Holding Query (for the Holdings section in PartyDetail)
// ============================================================================

/// Standard `instrumentId.id` for Canton Coin holdings — used to route the
/// preapproval check to `Splice.AmuletRules:TransferPreapproval` (which has no
/// explicit instrument field) instead of the per-instrument Utility registry.
const AMULET_INSTRUMENT_ID: &str = "Amulet";

/// Fetch all token-standard holdings owned by `party_id`, aggregated by
/// instrument. Each returned `HoldingInfo` represents one
/// `(instrument_admin, instrument_id)` pair with the summed amount across
/// every active `Holding` contract.
///
/// `preapproval_set_up` reflects whether the party has a `TransferPreapproval`
/// in place for that instrument: CC holdings match any
/// `Splice.AmuletRules:TransferPreapproval`, other instruments match by
/// `(admin, id)` against `Utility.Registry.App.V0.Model.TransferPreapproval`.
pub async fn get_holdings(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<HoldingInfo>> {
    let raw = fetch_holding_views(config, party_id, token.clone()).await?;

    // Aggregate amounts by (admin, id). A party can own many Holding contracts
    // for the same instrument (one per UTXO-style entry). Track the locked
    // subtotal separately: locked holdings are escrowed for an in-flight
    // transfer/allocation and can't fund a new one, so the UI shows them apart
    // from the freely-transferable balance.
    let mut totals: HashMap<(String, String), (CantonId, String, DamlDecimal, DamlDecimal)> =
        HashMap::new();
    for raw_holding in raw {
        let key = (
            raw_holding.instrument_admin.to_string(),
            raw_holding.instrument_id.clone(),
        );
        let locked_delta = if raw_holding.is_locked {
            raw_holding.amount
        } else {
            DamlDecimal::ZERO
        };
        totals
            .entry(key)
            .and_modify(|(_, _, total, locked)| {
                *total += raw_holding.amount;
                *locked += locked_delta;
            })
            .or_insert((
                raw_holding.instrument_admin,
                raw_holding.instrument_id,
                raw_holding.amount,
                locked_delta,
            ));
    }

    if totals.is_empty() {
        return Ok(Vec::new());
    }

    // Look up preapprovals once and join.
    let preapprovals = fetch_preapproved_instruments(config, party_id, token).await?;

    let mut holdings: Vec<HoldingInfo> = totals
        .into_values()
        .map(|(instrument_admin, instrument_id, amount, locked_amount)| {
            let preapproval_set_up = if instrument_id == AMULET_INSTRUMENT_ID {
                preapprovals.has_amulet
            } else {
                let admin = instrument_admin.to_string();
                preapprovals
                    .utility
                    .contains(&(admin.clone(), instrument_id.clone()))
                    || preapprovals
                        .utility
                        .contains(&(admin, PREAPPROVAL_WILDCARD_ID.to_string()))
            };
            HoldingInfo {
                instrument_admin,
                instrument_id,
                amount,
                locked_amount,
                preapproval_set_up,
            }
        })
        .collect();

    // Stable display order: admin ascending, then id ascending.
    holdings.sort_by(|a, b| {
        a.instrument_admin
            .to_string()
            .cmp(&b.instrument_admin.to_string())
            .then_with(|| a.instrument_id.cmp(&b.instrument_id))
    });

    Ok(holdings)
}

/// Run the ACS query with `InterfaceFilter` for `Holding` and return one
/// parsed view per active contract owned by `party_id`.
async fn fetch_holding_views(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<Vec<HoldingView>> {
    let event_format = party_event_format(
        party_id,
        vec![interface_filter(
            Identifier {
                package_id: "#splice-api-token-holding-v1".to_string(),
                module_name: "Splice.Api.Token.HoldingV1".to_string(),
                entity_name: "Holding".to_string(),
            },
            false,
        )],
        true,
    );

    let owner_str = party_id.to_string();

    fetch_active_contracts_filtered(config, token, event_format, |created| {
        extract_holding_view(&created).filter(|view| view.owner == owner_str)
    })
    .await
}

/// Intermediate parse result. `owner` lets `fetch_holding_views` drop holdings
/// the party can see (via interface visibility) but doesn't actually own,
/// before the views reach any caller. `is_locked` is `true` when the Holding
/// carries a `lock` (it's reserved for an in-flight transfer/allocation); such
/// holdings can't fund a new `TransferFactory_Transfer`.
struct HoldingView {
    contract_id: String,
    owner: String,
    instrument_admin: CantonId,
    instrument_id: String,
    amount: DamlDecimal,
    is_locked: bool,
}

fn extract_holding_view(created: &CreatedEvent) -> Option<HoldingView> {
    let view = created.interface_views.iter().find(|v| {
        v.interface_id.as_ref().is_some_and(|id| {
            id.module_name == "Splice.Api.Token.HoldingV1" && id.entity_name == "Holding"
        })
    })?;
    let view_record = view.view_value.as_ref()?;

    let owner = field_party(view_record, "owner")?;
    let amount = field_numeric(view_record, "amount").and_then(|s| DamlDecimal::parse(&s).ok())?;

    let instrument_record = field_record(view_record, "instrumentId")?;
    let instrument_admin: CantonId = field_party(instrument_record, "admin")?.parse().ok()?;
    let instrument_id = field_text(instrument_record, "id")?;

    // `lock : Optional Lock` — present (`Some`) means the holding is locked for
    // an in-flight transfer/allocation. A missing field is treated as unlocked.
    let is_locked = match record_field(view_record, "lock") {
        Some(value::Sum::Optional(opt)) => opt.value.is_some(),
        _ => false,
    };

    Some(HoldingView {
        contract_id: created.contract_id.clone(),
        owner,
        instrument_admin,
        instrument_id,
        amount,
        is_locked,
    })
}

/// Collect the contract ids of every *unlocked* `Holding` the party owns for a
/// given instrument `(admin, id)`. Used by the Transfer proposal flow to fund
/// the transfer when the caller doesn't pin specific holdings: the token-standard
/// transfer factory rejects an empty `inputHoldingCids` ("No holdings
/// provided"), so we hand it every matching holding and let the choice consume
/// what it needs and return change.
///
/// Locked holdings are excluded: they're reserved for an in-flight
/// transfer/allocation, and feeding one to `TransferFactory_Transfer` fails at
/// execute time with `AssertionFailed: Input holding lock must match`.
///
/// `max_inputs` keeps only that many of the largest holdings. A factory with
/// an input limit, such as Canton Coin's, refuses a transfer above it.
pub async fn select_input_holdings(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
    instrument_admin: &CantonId,
    instrument_id: &str,
    max_inputs: Option<usize>,
) -> Result<InputHoldings> {
    let raw = fetch_holding_views(config, party_id, token).await?;
    pick_input_holdings(raw, instrument_admin, instrument_id, max_inputs)
}

/// The holdings picked to fund a transfer.
#[derive(Debug)]
pub struct InputHoldings {
    pub contract_ids: Vec<String>,
    /// The sum of the picked holdings' amounts.
    pub total: DamlDecimal,
}

fn pick_input_holdings(
    views: Vec<HoldingView>,
    instrument_admin: &CantonId,
    instrument_id: &str,
    max_inputs: Option<usize>,
) -> Result<InputHoldings> {
    let mut picked: Vec<HoldingView> = views
        .into_iter()
        .filter(|h| {
            !h.is_locked
                && h.instrument_admin == *instrument_admin
                && h.instrument_id == instrument_id
        })
        .collect();
    if let Some(max) = max_inputs {
        picked.sort_by_key(|h| std::cmp::Reverse(h.amount));
        picked.truncate(max);
    }
    // Any package can claim to be a holding of any amount, so the sum
    // saturates instead of overflowing.
    let total = picked.iter().fold(DamlDecimal::ZERO.value(), |sum, h| {
        sum.saturating_add(h.amount.value())
    });
    Ok(InputHoldings {
        total: DamlDecimal::new(total)
            .map_err(|e| anyhow::anyhow!("the holdings add up to no Daml decimal: {e}"))?,
        contract_ids: picked.into_iter().map(|h| h.contract_id).collect(),
    })
}

/// Result of the per-party preapproval lookup. `utility` is the set of
/// instruments (`(admin, id)`) that have an active utility-registry
/// `TransferPreapproval`; `has_amulet` is true iff at least one Amulet
/// `TransferPreapproval` exists.
struct PartyPreapprovals {
    has_amulet: bool,
    utility: std::collections::HashSet<(String, String)>,
}

/// `NO_TEMPLATES_FOR_PACKAGE_NAME_AND_QUALIFIED_NAME` means the template
/// simply isn't uploaded on this participant — there's nothing to count, not
/// a failure. Demote those to debug so the logs don't fill with red herrings
/// on participants without splice-amulet / utility-registry packages.
fn log_preapproval_lookup_error(label: &str, e: &anyhow::Error) {
    let msg = e.to_string();
    if msg.contains("NO_TEMPLATES_FOR_PACKAGE_NAME_AND_QUALIFIED_NAME") {
        tracing::debug!("No {label} templates on this participant; treating as 0");
    } else {
        tracing::warn!("Failed to query {label}: {e}");
    }
}

async fn fetch_preapproved_instruments(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<PartyPreapprovals> {
    let amulet_params = ContractQueryParams {
        package_id: "#splice-amulet".to_string(),
        module_name: "Splice.AmuletRules".to_string(),
        entity_name: "TransferPreapproval".to_string(),
        use_interface_filter: false,
        active_only: false,
        include_payload: false,
    };
    let has_amulet =
        match query_contracts_by_template(config, party_id, token.clone(), &amulet_params).await {
            Ok(rows) => !rows.is_empty(),
            Err(e) => {
                log_preapproval_lookup_error("Amulet TransferPreapproval", &e);
                false
            }
        };

    // Utility preapprovals carry their instrument on the create-arguments
    // payload, so re-fetch with a TemplateFilter to get create_arguments and
    // parse `instrumentId.{admin,id}` out.
    let utility = match fetch_utility_preapproval_instruments(config, party_id, token).await {
        Ok(set) => set,
        Err(e) => {
            log_preapproval_lookup_error("utility TransferPreapproval", &e);
            std::collections::HashSet::new()
        }
    };

    Ok(PartyPreapprovals {
        has_amulet,
        utility,
    })
}

async fn fetch_utility_preapproval_instruments(
    config: &NodeConfig,
    party_id: &CantonId,
    token: Option<String>,
) -> Result<std::collections::HashSet<(String, String)>> {
    let event_format = party_event_format(
        party_id,
        vec![template_filter(
            Identifier {
                package_id: "#utility-registry-app-v0".to_string(),
                module_name: "Utility.Registry.App.V0.Model.TransferPreapproval".to_string(),
                entity_name: "TransferPreapproval".to_string(),
            },
            false,
        )],
        true,
    );

    let entries = fetch_active_contracts_filtered(config, token, event_format, |created| {
        created
            .create_arguments
            .as_ref()
            .map(extract_preapproval_entries)
    })
    .await?;

    Ok(entries.into_iter().flatten().collect())
}

/// Sentinel `instrument_id` for a preapproval whose `instrumentAllowances` is
/// empty — utility-registry semantics is "any instrument from this admin", so
/// we store the wildcard once and the join check matches all of that admin's
/// holdings.
pub(super) const PREAPPROVAL_WILDCARD_ID: &str = "*";

/// Extract one `(admin, id)` per allowance from a `Utility.Registry.App.V0
/// .Model.TransferPreapproval.TransferPreapproval` contract. The on-chain
/// shape is `instrumentAdmin: Party` + `instrumentAllowances: [{ id: Text }]`;
/// an empty allowance list is the registrar's wildcard ("preapprove any
/// instrument issued by this admin"), which we represent as
/// `(admin, PREAPPROVAL_WILDCARD_ID)`.
fn extract_preapproval_entries(args: &Record) -> Vec<(String, String)> {
    let Some(admin) = field_party(args, "instrumentAdmin") else {
        return Vec::new();
    };
    let allowances = match record_field(args, "instrumentAllowances") {
        Some(value::Sum::List(l)) => Some(&l.elements),
        _ => None,
    };
    let Some(elements) = allowances else {
        return vec![(admin, PREAPPROVAL_WILDCARD_ID.to_string())];
    };
    if elements.is_empty() {
        return vec![(admin, PREAPPROVAL_WILDCARD_ID.to_string())];
    }
    elements
        .iter()
        .filter_map(|v| match &v.sum {
            Some(value::Sum::Record(r)) => field_text(r, "id"),
            _ => None,
        })
        .map(|id| (admin.clone(), id))
        .collect()
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::daml::ledger::api::v2::{
        Value,
        admin::{ObjectMeta, PartyDetails},
    };

    use super::*;

    fn named_party(name: &str) -> CantonId {
        format!("{name}::1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892")
            .parse()
            .expect("valid party")
    }

    fn holding(cid: &str, admin: &CantonId, id: &str, amount: &str, locked: bool) -> HoldingView {
        HoldingView {
            contract_id: cid.to_string(),
            owner: "owner::1220aa".to_string(),
            instrument_admin: admin.clone(),
            instrument_id: id.to_string(),
            amount: DamlDecimal::parse(amount).expect("valid decimal"),
            is_locked: locked,
        }
    }

    #[test]
    fn pick_input_holdings_keeps_every_unlocked_match_without_a_limit() {
        let dso = named_party("DSO");
        let other = named_party("cbtc-network");
        let views = vec![
            holding("00a", &dso, "Amulet", "1.0", false),
            holding("00locked", &dso, "Amulet", "50.0", true),
            holding("00cbtc", &other, "CBTC", "9.0", false),
            holding("00b", &dso, "Amulet", "3.0", false),
        ];

        let picked = pick_input_holdings(views, &dso, "Amulet", None).expect("picks");

        assert_eq!(picked.contract_ids, ["00a", "00b"]);
        assert_eq!(
            picked.total,
            DamlDecimal::parse("4.0").expect("valid decimal")
        );
    }

    #[test]
    fn pick_input_holdings_keeps_the_largest_up_to_the_limit() {
        let dso = named_party("DSO");
        let views = vec![
            holding("00small", &dso, "Amulet", "0.5", false),
            holding("00big", &dso, "Amulet", "40.0", false),
            holding("00locked", &dso, "Amulet", "99.0", true),
            holding("00mid", &dso, "Amulet", "7.25", false),
        ];

        let picked = pick_input_holdings(views, &dso, "Amulet", Some(2)).expect("picks");

        assert_eq!(picked.contract_ids, ["00big", "00mid"]);
        assert_eq!(
            picked.total,
            DamlDecimal::parse("47.25").expect("valid decimal")
        );
    }

    /// A spoofed holding can claim the largest Daml amount. Several of them
    /// must not overflow the sum and panic the propose request.
    #[test]
    fn pick_input_holdings_sums_huge_amounts_without_overflow() {
        let dso = named_party("DSO");
        let huge = "9999999999999999999999999999";
        let views = (0..8)
            .map(|i| holding(&format!("00spoof{i}"), &dso, "Amulet", huge, false))
            .collect();

        let picked = pick_input_holdings(views, &dso, "Amulet", Some(100)).expect("picks");

        assert_eq!(picked.contract_ids.len(), 8);
        assert!(
            picked.total > DamlDecimal::parse(huge).expect("valid decimal"),
            "{}",
            picked.total
        );
    }

    /// Only the DSO's Amulet is Canton Coin. A token another party names
    /// "Amulet", or another DSO instrument, must not fund the transfer, even
    /// when it is the largest holding.
    #[test]
    fn pick_input_holdings_needs_both_the_admin_and_the_instrument_id() {
        let dso = named_party("DSO");
        let other = named_party("lookalike");
        let views = || {
            vec![
                holding("00fakeamulet", &other, "Amulet", "500.0", false),
                holding("00otherdso", &dso, "NotAmulet", "400.0", false),
                holding("00cc", &dso, "Amulet", "2.0", false),
            ]
        };

        assert_eq!(
            pick_input_holdings(views(), &dso, "Amulet", None)
                .expect("picks")
                .contract_ids,
            ["00cc"]
        );
        assert_eq!(
            pick_input_holdings(views(), &dso, "Amulet", Some(100))
                .expect("picks")
                .contract_ids,
            ["00cc"]
        );
    }

    #[test]
    fn credential_template_names_the_defining_package() {
        // The `Credential` template is defined in `utility-credential-v0`;
        // `utility-credential-app-v0` only bundles that dalf as a dependency.
        // Canton resolves a `#name` filter against the defining package's
        // name, so naming the app package matches no contracts.
        let template = credential_template(&crate::config::default_package_config())
            .expect("default package config sets utility_credential");
        assert_eq!(template.package_id, "#utility-credential-v0");
        assert_eq!(template.module_name, "Utility.Credential.V0.Credential");
        assert_eq!(template.entity_name, "Credential");
    }

    fn ci(name: &str, version: &str, created_at: &str, contract_id: &str) -> ContractInfo {
        ContractInfo {
            contract_id: contract_id.to_string(),
            template_id: format!("Mod:{name}"),
            package_id: format!("pkg-id-of-{name}-{version}"),
            package_name: name.to_string(),
            package_version: version.to_string(),
            created_at: created_at.to_string(),
        }
    }

    #[test]
    fn sort_contracts_by_name_asc_version_desc_created_at_desc() {
        // Arrange — deliberately scrambled order across all three keys, with
        // `alpha 0.1.18` repeated twice (two different created_at) so the
        // dedup keeps only the latest.
        let mut contracts = vec![
            ci("zeta", "1.0.0", "2026-04-30T00:00:00Z", "z-1"),
            ci("alpha", "0.1.7", "2026-04-29T00:00:00Z", "a-1"),
            ci("alpha", "0.1.18", "2026-04-28T00:00:00Z", "a-2"),
            ci("alpha", "0.1.18", "2026-04-30T00:00:00Z", "a-3"),
            ci("beta", "2.0.0", "2026-04-29T00:00:00Z", "b-1"),
        ];

        // Act
        sort_contracts(&mut contracts);

        // Assert — `a-3` (2026-04-30) wins over `a-2` (2026-04-28) within
        // the (alpha, 0.1.18, Mod:alpha) duplicate group.
        let order: Vec<&str> = contracts.iter().map(|c| c.contract_id.as_str()).collect();
        assert_eq!(order, vec!["a-3", "a-1", "b-1", "z-1"]);
    }

    #[test]
    fn sort_contracts_dedups_by_name_version_template_keeping_latest() {
        // Same package+version but DIFFERENT templates → not deduplicated.
        let mut contracts = vec![
            ContractInfo {
                contract_id: "x".to_string(),
                template_id: "Mod:Foo".to_string(),
                package_id: "p".to_string(),
                package_name: "pkg".to_string(),
                package_version: "1.0.0".to_string(),
                created_at: "2026-04-29T00:00:00Z".to_string(),
            },
            ContractInfo {
                contract_id: "y".to_string(),
                template_id: "Mod:Bar".to_string(),
                package_id: "p".to_string(),
                package_name: "pkg".to_string(),
                package_version: "1.0.0".to_string(),
                created_at: "2026-04-28T00:00:00Z".to_string(),
            },
        ];
        sort_contracts(&mut contracts);
        assert_eq!(contracts.len(), 2);
    }

    #[test]
    fn compare_versions_handles_numeric_segments() {
        use std::cmp::Ordering;
        assert_eq!(compare_versions("0.1.18", "0.1.7"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "0.99.99"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Less);
    }

    // ------------------------------------------------------------------------
    // extract_transfer_instruction_info
    //
    // Locks the two filters that are easy to break by accident: the status
    // constructor match and the `executeBefore` deadline check.
    // ------------------------------------------------------------------------

    use canton_proto_rs::com::daml::ledger::api::v2::{
        InterfaceView, List, Optional, RecordField, TextMap, Variant, text_map,
    };

    fn field(label: &str, value: Value) -> RecordField {
        RecordField {
            label: label.to_string(),
            value: Some(value),
        }
    }

    fn text_value(s: &str) -> Value {
        Value {
            sum: Some(value::Sum::Text(s.to_string())),
        }
    }

    fn party_value(p: &str) -> Value {
        Value {
            sum: Some(value::Sum::Party(p.to_string())),
        }
    }

    fn numeric_value(n: &str) -> Value {
        Value {
            sum: Some(value::Sum::Numeric(n.to_string())),
        }
    }

    fn timestamp_value(micros: i64) -> Value {
        Value {
            sum: Some(value::Sum::Timestamp(micros)),
        }
    }

    fn variant_value(constructor: &str, inner: Value) -> Value {
        Value {
            sum: Some(value::Sum::Variant(Box::new(Variant {
                variant_id: None,
                constructor: constructor.to_string(),
                value: Some(Box::new(inner)),
            }))),
        }
    }

    fn record_value(fields: Vec<RecordField>) -> Value {
        Value {
            sum: Some(value::Sum::Record(Record {
                record_id: None,
                fields,
            })),
        }
    }

    fn unit_value() -> Value {
        record_value(vec![])
    }

    /// Build a `CreatedEvent` carrying a `TransferInstructionView` interface
    /// view. `status_ctor` is the variant constructor on the status field;
    /// `execute_before_micros` populates the transfer record's
    /// `executeBefore` field.
    fn make_event(status_ctor: &str, execute_before_micros: i64) -> CreatedEvent {
        // Canton party id format: `<prefix>::<34-byte-multihash-hex>`.
        // `CantonId::parse` rejects anything else, so use a real-shaped fingerprint.
        const FP: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        let transfer = record_value(vec![
            field("sender", party_value(&format!("alice::{FP}"))),
            field("receiver", party_value(&format!("bob::{FP}"))),
            field("amount", numeric_value("10.0")),
            field(
                "instrumentId",
                record_value(vec![
                    field("admin", party_value(&format!("admin::{FP}"))),
                    field("id", text_value("CBTC")),
                ]),
            ),
            field("executeBefore", timestamp_value(execute_before_micros)),
        ]);
        let view = InterfaceView {
            interface_id: Some(Identifier {
                package_id: "#splice-api-token-transfer-instruction-v1".to_string(),
                module_name: "Splice.Api.Token.TransferInstructionV1".to_string(),
                entity_name: "TransferInstruction".to_string(),
            }),
            view_status: None,
            view_value: Some(Record {
                record_id: None,
                fields: vec![
                    field("status", variant_value(status_ctor, unit_value())),
                    field("transfer", transfer),
                ],
            }),
            implementation_package_id: String::new(),
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: None,
            created_event_blob: vec![],
            interface_views: vec![view],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_transfer_instruction_info_accepts_pending_in_future() {
        let future_micros = i64::MAX / 4;
        let info = extract_transfer_instruction_info(&make_event(
            TRANSFER_PENDING_RECEIVER_ACCEPTANCE,
            future_micros,
        ))
        .expect("pending + in-future should yield info");
        assert_eq!(info.contract_id, "cid-1");
        assert!(info.sender.to_string().starts_with("alice::"));
        assert!(info.receiver.to_string().starts_with("bob::"));
    }

    #[test]
    fn extract_transfer_instruction_info_drops_non_pending_status() {
        let future_micros = i64::MAX / 4;
        assert!(
            extract_transfer_instruction_info(&make_event("TransferInProgress", future_micros))
                .is_none(),
        );
    }

    #[test]
    fn extract_transfer_instruction_info_keeps_expired_with_zero_deadline() {
        // Expired offers used to be dropped silently; now they're returned so
        // the UI can render them as disabled "expired" rows.
        let info =
            extract_transfer_instruction_info(&make_event(TRANSFER_PENDING_RECEIVER_ACCEPTANCE, 0))
                .expect("expired offer should still be returned, just past-deadline");
        assert_eq!(info.expires_at, 0);
    }

    // ------------------------------------------------------------------------
    // extract_holding_view
    //
    // The `lock` field on the Holding interface view decides whether a holding
    // can fund a transfer. A locked holding fed to TransferFactory_Transfer
    // fails at execute time with "Input holding lock must match", so the parser
    // must surface `is_locked` for select_input_holdings to filter on.
    // ------------------------------------------------------------------------

    // `<prefix>::<34-byte-multihash-hex>`; CantonId::parse rejects other shapes.
    const HOLDING_FP: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";

    /// Build a `CreatedEvent` carrying a `HoldingV1.Holding` interface view.
    /// `lock` populates the optional `lock` field — `None` for an unlocked
    /// holding, `Some` (any record) for a locked one.
    fn make_holding_event(amount: &str, lock: Option<Value>) -> CreatedEvent {
        let view = InterfaceView {
            interface_id: Some(Identifier {
                package_id: "#splice-api-token-holding-v1".to_string(),
                module_name: "Splice.Api.Token.HoldingV1".to_string(),
                entity_name: "Holding".to_string(),
            }),
            view_status: None,
            view_value: Some(Record {
                record_id: None,
                fields: vec![
                    field("owner", party_value(&format!("owner::{HOLDING_FP}"))),
                    field("amount", numeric_value(amount)),
                    field(
                        "instrumentId",
                        record_value(vec![
                            field("admin", party_value(&format!("admin::{HOLDING_FP}"))),
                            field("id", text_value("Test01")),
                        ]),
                    ),
                    field("lock", optional_value(lock)),
                ],
            }),
            implementation_package_id: String::new(),
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "holding-cid".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: None,
            created_event_blob: vec![],
            interface_views: vec![view],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_holding_view_unlocked_when_lock_none() {
        // The `lock` field is present but an empty `Optional` (None) — the
        // on-ledger shape for an unlocked holding.
        let view = extract_holding_view(&make_holding_event("20.0", None))
            .expect("unlocked holding view should parse");
        assert!(!view.is_locked);
        assert_eq!(view.instrument_id, "Test01");
        assert_eq!(view.amount, DamlDecimal::parse("20.0").expect("decimal"));
    }

    #[test]
    fn extract_holding_view_unlocked_when_lock_field_missing() {
        // Defensive path: if the interface view omits the `lock` field entirely,
        // the holding is treated as unlocked rather than failing to parse.
        let mut event = make_holding_event("7.0", None);
        if let Some(view) = event.interface_views.first_mut()
            && let Some(record) = view.view_value.as_mut()
        {
            record.fields.retain(|f| f.label != "lock");
        }
        let view =
            extract_holding_view(&event).expect("holding view without a lock field should parse");
        assert!(!view.is_locked);
    }

    #[test]
    fn extract_holding_view_locked_when_lock_present() {
        // A non-empty record stands in for the Lock payload; only presence matters.
        let lock = record_value(vec![field(
            "holders",
            party_value(&format!("locker::{HOLDING_FP}")),
        )]);
        let view = extract_holding_view(&make_holding_event("5.0", Some(lock)))
            .expect("locked holding view should still parse");
        assert!(view.is_locked);
    }

    // `<prefix>::<34-byte-multihash-hex>`; CantonId::parse rejects other shapes.
    const SR_FP: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";

    // ------------------------------------------------------------------------
    // extract_credential_offer_info
    //
    // `Utility.Credential.App.V0.Model.Offer:CredentialOffer` carries the
    // issuer/holder parties, the credential id/description, and an optional
    // `billingParams`. Offers with `billingParams = None` are free and the only
    // kind `AcceptFreeCredential` can take, so the extractor surfaces that as
    // `is_free` for the accept-form dropdown to filter on.
    // ------------------------------------------------------------------------

    fn optional_value(inner: Option<Value>) -> Value {
        Value {
            sum: Some(value::Sum::Optional(Box::new(Optional {
                value: inner.map(Box::new),
            }))),
        }
    }

    /// A CredentialOffer created event; `billing_params` is the raw value of
    /// the template's `billingParams : Optional BillingParams` field.
    fn credential_offer_event(billing_params: Value) -> CreatedEvent {
        let record = Record {
            record_id: None,
            fields: vec![
                field("operator", party_value(&format!("operator::{SR_FP}"))),
                field("issuer", party_value(&format!("issuer::{SR_FP}"))),
                field("holder", party_value(&format!("holder::{SR_FP}"))),
                field("dso", party_value(&format!("dso::{SR_FP}"))),
                field("id", text_value("provider-service-credential")),
                field("description", text_value("Provider service access")),
                field("billingParams", billing_params),
                field("depositInitialAmountUsd", optional_value(None)),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "offer-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_credential_offer_info_reads_free_offer() {
        let event = credential_offer_event(optional_value(None));
        let Some(info) = extract_credential_offer_info(&event) else {
            panic!("free offer should yield info");
        };
        assert_eq!(info.contract_id, "offer-cid-1");
        assert_eq!(info.operator.to_string(), format!("operator::{SR_FP}"));
        assert_eq!(info.issuer.to_string(), format!("issuer::{SR_FP}"));
        assert_eq!(info.holder.to_string(), format!("holder::{SR_FP}"));
        assert_eq!(info.credential_id, "provider-service-credential");
        assert_eq!(info.description, "Provider service access");
        assert!(info.is_free);
        assert_eq!(info.billing_params, None);
        assert_eq!(info.deposit_initial_amount_usd, None);
    }

    /// The ledger answers each `Numeric 10` with ten decimal places.
    #[test]
    fn extract_credential_offer_info_reads_the_billing_params_and_initial_deposit() {
        let billing = optional_value(Some(record_value(vec![
            field(
                "feePerDayUsd",
                record_value(vec![field("rate", numeric_value("1.5000000000"))]),
            ),
            field(
                "billingPeriodMinutes",
                Value {
                    sum: Some(value::Sum::Int64(60)),
                },
            ),
            field("depositTargetAmountUsd", numeric_value("30.0000000000")),
            field(
                "holderActivityWeight",
                optional_value(Some(numeric_value("0.2000000000"))),
            ),
        ])));
        let mut event = credential_offer_event(billing);
        if let Some(record) = event.create_arguments.as_mut() {
            for f in &mut record.fields {
                if f.label == "depositInitialAmountUsd" {
                    f.value = Some(optional_value(Some(numeric_value("20.0000000000"))));
                }
            }
        }
        let dec = |s: &str| -> DamlDecimal { s.parse().expect("valid decimal") };

        let Some(info) = extract_credential_offer_info(&event) else {
            panic!("paid offer should yield info");
        };

        assert!(!info.is_free);
        assert_eq!(
            info.billing_params,
            Some(BillingParams {
                fee_per_day_usd: dec("1.5"),
                billing_period_minutes: 60,
                deposit_target_amount_usd: dec("30"),
                holder_activity_weight: Some(dec("0.2")),
            })
        );
        assert_eq!(info.deposit_initial_amount_usd, Some(dec("20")));
    }

    #[test]
    fn extract_credential_offer_info_marks_paid_offer_not_free() {
        let billing = optional_value(Some(record_value(vec![field(
            "billingPeriodDuration",
            text_value("placeholder"),
        )])));
        let Some(info) = extract_credential_offer_info(&credential_offer_event(billing)) else {
            panic!("paid offer should still yield info");
        };
        assert!(!info.is_free);
        // Params decman cannot read are left out, not guessed.
        assert_eq!(info.billing_params, None);
    }

    #[test]
    fn extract_credential_offer_info_skips_event_without_holder() {
        let mut event = credential_offer_event(optional_value(None));
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "holder");
        }
        assert!(extract_credential_offer_info(&event).is_none());
    }

    // ------------------------------------------------------------------------
    // extract_credential_info
    //
    // `Utility.Credential.V0.Credential:Credential` carries issuer/holder,
    // the credential id/description, and a `claims` list whose `subject`
    // names the party each claim attests for. The extractor feeds the
    // issuer-credential picker on the accept mint/burn request forms.
    // ------------------------------------------------------------------------

    fn list_value(elements: Vec<Value>) -> Value {
        Value {
            sum: Some(value::Sum::List(List { elements })),
        }
    }

    fn claim_value(subject: &str, property: &str, value: &str) -> Value {
        record_value(vec![
            field("subject", text_value(subject)),
            field("property", text_value(property)),
            field("value", text_value(value)),
        ])
    }

    /// A Credential created event; `claims` is the raw value of the
    /// template's `claims : [Claim]` field.
    fn credential_event(claims: Value) -> CreatedEvent {
        let record = Record {
            record_id: None,
            fields: vec![
                field("issuer", party_value(&format!("issuer::{SR_FP}"))),
                field("holder", party_value(&format!("holder::{SR_FP}"))),
                field(
                    "id",
                    text_value("LAUNCH-TOKEN-instrument-issuer-credential/subject/0-0"),
                ),
                field("description", text_value("Governance-minted credential")),
                field("validFrom", optional_value(None)),
                field("validUntil", optional_value(None)),
                field("claims", claims),
                field("observers", list_value(vec![])),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "credential-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_credential_info_reads_credential_with_claims() {
        let claims = list_value(vec![
            claim_value("subject-party", "role", "instrument-issuer"),
            claim_value("subject-party", "kyc", "passed"),
        ]);
        let Some(info) = extract_credential_info(&credential_event(claims)) else {
            panic!("credential should yield info");
        };
        assert_eq!(info.contract_id, "credential-cid-1");
        assert_eq!(info.issuer.to_string(), format!("issuer::{SR_FP}"));
        assert_eq!(info.holder.to_string(), format!("holder::{SR_FP}"));
        assert_eq!(
            info.credential_id,
            "LAUNCH-TOKEN-instrument-issuer-credential/subject/0-0"
        );
        assert_eq!(info.description, "Governance-minted credential");
        assert_eq!(info.claims.len(), 2);
        assert_eq!(info.claims[0].subject, "subject-party");
        assert_eq!(info.claims[0].property, "role");
        assert_eq!(info.claims[0].value, "instrument-issuer");
    }

    #[test]
    fn extract_credential_info_defaults_missing_description_and_empty_claims() {
        let mut event = credential_event(list_value(vec![]));
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "description");
        }
        let Some(info) = extract_credential_info(&event) else {
            panic!("claimless credential should still yield info");
        };
        assert!(info.claims.is_empty());
        assert_eq!(info.description, "");
    }

    #[test]
    fn extract_credential_info_skips_event_without_holder() {
        let mut event = credential_event(list_value(vec![]));
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "holder");
        }
        assert!(extract_credential_info(&event).is_none());
    }

    // ------------------------------------------------------------------------
    // extract_registrar_service_request_info
    //
    // `Utility.Registry.App.V0.Service.Registrar:RegistrarServiceRequest`
    // carries the operator/provider/registrar parties plus two
    // `Optional Bool` flags the SDK reads as `false` when absent. The
    // extractor feeds the request picker on the OnboardRegistrar form.
    // ------------------------------------------------------------------------

    fn bool_value(b: bool) -> Value {
        Value {
            sum: Some(value::Sum::Bool(b)),
        }
    }

    /// A RegistrarServiceRequest created event; the two arguments are the
    /// raw values of the template's `Optional Bool` flag fields.
    fn registrar_service_request_event(
        create_transfer_rule: Value,
        create_allocation_factory: Value,
    ) -> CreatedEvent {
        let record = Record {
            record_id: None,
            fields: vec![
                field("operator", party_value(&format!("operator::{SR_FP}"))),
                field("provider", party_value(&format!("provider::{SR_FP}"))),
                field("registrar", party_value(&format!("registrar::{SR_FP}"))),
                field("createTransferRule", create_transfer_rule),
                field("createAllocationFactory", create_allocation_factory),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "rsr-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_registrar_service_request_info_reads_request_with_flags() {
        let event = registrar_service_request_event(
            optional_value(Some(bool_value(true))),
            optional_value(Some(bool_value(false))),
        );
        let Some(info) = extract_registrar_service_request_info(&event) else {
            panic!("request should yield info");
        };
        assert_eq!(info.contract_id, "rsr-cid-1");
        assert_eq!(info.operator.to_string(), format!("operator::{SR_FP}"));
        assert_eq!(info.provider.to_string(), format!("provider::{SR_FP}"));
        assert_eq!(info.registrar.to_string(), format!("registrar::{SR_FP}"));
        assert!(info.create_transfer_rule);
        assert!(!info.create_allocation_factory);
    }

    #[test]
    fn extract_registrar_service_request_info_defaults_absent_flags_to_false() {
        // `None` flags — and fields missing outright — read as `false`,
        // matching the SDK's treatment.
        let mut event = registrar_service_request_event(optional_value(None), optional_value(None));
        if let Some(record) = event.create_arguments.as_mut() {
            record
                .fields
                .retain(|f| f.label != "createAllocationFactory");
        }
        let Some(info) = extract_registrar_service_request_info(&event) else {
            panic!("flagless request should still yield info");
        };
        assert!(!info.create_transfer_rule);
        assert!(!info.create_allocation_factory);
    }

    #[test]
    fn extract_registrar_service_request_info_skips_event_without_registrar() {
        let mut event = registrar_service_request_event(optional_value(None), optional_value(None));
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "registrar");
        }
        assert!(extract_registrar_service_request_info(&event).is_none());
    }

    // ------------------------------------------------------------------------
    // extract_provider_configuration_info
    //
    // `Utility.Registry.App.V0.Configuration.Provider:ProviderConfiguration`
    // carries the operator/provider parties plus the registrar and holder
    // requirement lists. The extractor reads the parties only — the picker
    // labels configurations by contract id — and must tolerate the
    // requirement lists it ignores. It feeds the configuration picker on the
    // OnboardRegistrar form.
    // ------------------------------------------------------------------------

    /// A ProviderConfiguration created event, with empty requirement lists.
    fn provider_configuration_event() -> CreatedEvent {
        let record = Record {
            record_id: None,
            fields: vec![
                field("operator", party_value(&format!("operator::{SR_FP}"))),
                field("provider", party_value(&format!("provider::{SR_FP}"))),
                field("registrarRequirements", list_value(vec![])),
                field("holderRequirements", list_value(vec![])),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "pc-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_provider_configuration_info_reads_parties() {
        let Some(info) = extract_provider_configuration_info(&provider_configuration_event())
        else {
            panic!("configuration should yield info");
        };
        assert_eq!(info.contract_id, "pc-cid-1");
        assert_eq!(info.operator.to_string(), format!("operator::{SR_FP}"));
        assert_eq!(info.provider.to_string(), format!("provider::{SR_FP}"));
    }

    #[test]
    fn extract_provider_configuration_info_skips_event_without_provider() {
        let mut event = provider_configuration_event();
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "provider");
        }
        assert!(extract_provider_configuration_info(&event).is_none());
    }

    // ------------------------------------------------------------------------
    // extract_block_list_shard_info
    //
    // `Utility.Registry.V0.Rule.BlockList:StoredBlockListPartyShas` carries
    // the operator and registrar parties, the hash prefix, the blocked
    // parties and the shard size. The extractor reads the parties and the
    // prefix, and must tolerate the fields it ignores. It feeds the shard
    // picker on the accept mint and burn request forms.
    // ------------------------------------------------------------------------

    /// A StoredBlockListPartyShas created event with an empty block list.
    fn block_list_shard_event() -> CreatedEvent {
        let record = Record {
            record_id: None,
            fields: vec![
                field("operator", party_value(&format!("operator::{SR_FP}"))),
                field("registrar", party_value(&format!("registrar::{SR_FP}"))),
                field("prefix", text_value("a")),
                field("blockList", record_value(vec![])),
                field(
                    "maxBlockListShardSize",
                    Value {
                        sum: Some(value::Sum::Int64(16)),
                    },
                ),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "shard-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_block_list_shard_info_reads_parties_and_prefix() {
        let Some(info) = extract_block_list_shard_info(&block_list_shard_event()) else {
            panic!("shard should yield info");
        };
        assert_eq!(info.contract_id, "shard-cid-1");
        assert_eq!(info.operator.to_string(), format!("operator::{SR_FP}"));
        assert_eq!(info.registrar.to_string(), format!("registrar::{SR_FP}"));
        assert_eq!(info.prefix, "a");
    }

    #[test]
    fn extract_block_list_shard_info_skips_event_without_prefix() {
        let mut event = block_list_shard_event();
        if let Some(record) = event.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "prefix");
        }
        assert!(extract_block_list_shard_info(&event).is_none());
    }

    /// An InstrumentConfiguration created event in the shape the ledger
    /// sends: one additional identifier, one issuer requirement with one
    /// claim, no holder requirements, and the given block list flag.
    fn instrument_configuration_event(check_block_list: Value) -> CreatedEvent {
        let registrar = format!("registrar::{SR_FP}");
        let identifier = |id: &str, scheme: &str| {
            record_value(vec![
                field("source", party_value(&registrar)),
                field("id", text_value(id)),
                field("scheme", text_value(scheme)),
            ])
        };
        let record = Record {
            record_id: None,
            fields: vec![
                field("operator", party_value(&format!("operator::{SR_FP}"))),
                field("provider", party_value(&format!("provider::{SR_FP}"))),
                field("registrar", party_value(&registrar)),
                field(
                    "defaultIdentifier",
                    identifier("TOKEN", "RegistrarInternalScheme"),
                ),
                field(
                    "additionalIdentifiers",
                    list_value(vec![identifier("TICK", "Ticker")]),
                ),
                field(
                    "issuerRequirements",
                    list_value(vec![record_value(vec![
                        field("issuer", party_value(&registrar)),
                        field(
                            "requiredClaims",
                            list_value(vec![record_value(vec![
                                field("_1", text_value("role")),
                                field("_2", text_value("instrument-issuer")),
                            ])]),
                        ),
                    ])]),
                ),
                field("holderRequirements", list_value(vec![])),
                field("providerAppRewardBeneficiaries", optional_value(None)),
                field("checkBlockList", check_block_list),
            ],
        };
        CreatedEvent {
            offset: 0,
            node_id: 0,
            contract_id: "icc-cid-1".to_string(),
            template_id: None,
            contract_key: None,
            create_arguments: Some(record),
            created_event_blob: vec![],
            interface_views: vec![],
            witness_parties: vec![],
            signatories: vec![],
            observers: vec![],
            created_at: None,
            package_name: String::new(),
            representative_package_id: String::new(),
            acs_delta: false,
            contract_key_hash: Vec::new(),
        }
    }

    #[test]
    fn extract_instrument_info_reads_the_replaceable_fields() {
        let registrar: CantonId = format!("registrar::{SR_FP}").parse().expect("party id");
        for (flag, expected) in [
            (optional_value(None), None),
            (optional_value(Some(bool_value(true))), Some(true)),
            (optional_value(Some(bool_value(false))), Some(false)),
        ] {
            let info = extract_instrument_info(&instrument_configuration_event(flag))
                .expect("configuration should yield info");
            assert_eq!(info.instrument_id, "TOKEN");
            assert_eq!(
                info.configuration,
                Some(InstrumentConfigurationFields {
                    additional_identifiers: vec![InstrumentIdentifier {
                        source: registrar.clone(),
                        id: "TICK".to_string(),
                        scheme: "Ticker".to_string(),
                    }],
                    issuer_requirements: vec![PartyCredentialRequirement {
                        issuer: registrar.clone(),
                        required_claims: vec![RequiredClaim {
                            property: "role".to_string(),
                            value: "instrument-issuer".to_string(),
                        }],
                    }],
                    holder_requirements: vec![],
                    check_block_list: expected,
                })
            );
        }
    }

    /// A configuration from before registry-v0 0.7.0 has no checkBlockList,
    /// which reads as unset.
    #[test]
    fn extract_instrument_info_reads_a_missing_block_list_flag_as_unset() {
        let mut without_flag = instrument_configuration_event(optional_value(None));
        if let Some(record) = without_flag.create_arguments.as_mut() {
            record.fields.retain(|f| f.label != "checkBlockList");
        }
        let info = extract_instrument_info(&without_flag).expect("instrument lists");
        let fields = info.configuration.expect("fields read");
        assert_eq!(fields.check_block_list, None);
        assert_eq!(fields.issuer_requirements.len(), 1);
    }

    /// A claim of the wrong shape cannot be read, and neither can a flag that
    /// is not an Optional Bool. The form then gets no partial values, and the
    /// instrument still lists for mint and burn.
    #[test]
    fn extract_instrument_info_leaves_out_fields_it_cannot_read() {
        let bad_flag = instrument_configuration_event(bool_value(true));
        let info = extract_instrument_info(&bad_flag).expect("instrument still lists");
        assert_eq!(info.configuration, None);

        let mut bad_claim = instrument_configuration_event(optional_value(None));
        if let Some(record) = bad_claim.create_arguments.as_mut() {
            for f in record.fields.iter_mut() {
                if f.label == "issuerRequirements" {
                    f.value = Some(list_value(vec![record_value(vec![
                        field("issuer", party_value(&format!("registrar::{SR_FP}"))),
                        field("requiredClaims", list_value(vec![text_value("role")])),
                    ])]));
                }
            }
        }
        let info = extract_instrument_info(&bad_claim).expect("instrument still lists");
        assert_eq!(info.configuration, None);
    }

    // ====================================================================
    // Party metadata page walk
    // ====================================================================

    fn party_page(parties: &[(&str, &[(&str, &str)])], next: &str) -> ListKnownPartiesResponse {
        ListKnownPartiesResponse {
            party_details: parties
                .iter()
                .map(|(party, annotations)| PartyDetails {
                    party: (*party).to_string(),
                    is_local: true,
                    local_metadata: Some(ObjectMeta {
                        resource_version: String::new(),
                        annotations: annotations
                            .iter()
                            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                            .collect(),
                    }),
                    identity_provider_id: String::new(),
                })
                .collect(),
            next_page_token: next.to_string(),
        }
    }

    /// Walk `pages` in order. Asking past the script is an error, so a test that
    /// over-reads fails instead of quietly passing.
    async fn walk_parties(
        party_id: &str,
        pages: Vec<ListKnownPartiesResponse>,
    ) -> Result<Option<PartyMetadata>> {
        let mut remaining = std::collections::VecDeque::from(pages);

        find_party_annotations(party_id, |_page_token| {
            let page = remaining.pop_front();
            async move { page.ok_or_else(|| anyhow::anyhow!("asked for a page beyond the script")) }
        })
        .await
    }

    /// `filter_party` is only a prefix match, so the wanted party can sit behind
    /// a page of others — the walk has to follow the token to find it.
    #[tokio::test]
    async fn party_walk_finds_the_party_on_a_later_page() -> Result {
        let pages = vec![
            party_page(&[("other::1220aa", &[("k", "v")])], "page-2"),
            party_page(&[("wanted::1220bb", &[("owner", "alice")])], ""),
        ];

        let metadata = walk_parties("wanted::1220bb", pages).await?;

        assert_eq!(
            metadata.map(|m| m.annotations),
            Some([("owner".to_string(), "alice".to_string())].into())
        );

        Ok(())
    }

    /// An exhausted token list means the party is not hosted here.
    #[tokio::test]
    async fn party_walk_reports_nothing_when_the_tokens_run_out() -> Result {
        let pages = vec![
            party_page(&[("other::1220aa", &[])], "page-2"),
            party_page(&[("another::1220cc", &[])], ""),
        ];

        assert!(walk_parties("wanted::1220bb", pages).await?.is_none());

        Ok(())
    }

    /// A participant that keeps handing back the same token would otherwise walk
    /// forever; the walk treats a repeat as the end. The script holds two pages,
    /// so a third read would error rather than return `None`.
    #[tokio::test]
    async fn party_walk_stops_on_a_repeated_page_token() -> Result {
        let pages = vec![
            party_page(&[("other::1220aa", &[])], "stuck"),
            party_page(&[("other::1220aa", &[])], "stuck"),
        ];

        assert!(walk_parties("wanted::1220bb", pages).await?.is_none());

        Ok(())
    }

    /// Found, but carrying no annotations — there is no metadata to report, and
    /// the walk must not keep looking for a better match.
    #[tokio::test]
    async fn party_walk_reports_nothing_for_a_party_without_annotations() -> Result {
        let pages = vec![
            party_page(&[("wanted::1220bb", &[])], "page-2"),
            party_page(&[("wanted::1220bb", &[("owner", "alice")])], ""),
        ];

        assert!(walk_parties("wanted::1220bb", pages).await?.is_none());

        Ok(())
    }

    #[test]
    fn self_actions_count_only_executable_member_confirmations() -> Result {
        let now = 1_700_000_000;
        let alice: CantonId =
            "alice::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .parse()?;
        let bob: CantonId =
            "bob::1220bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".parse()?;
        let proposer: CantonId =
            "carol::1220cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                .parse()?;
        let members: HashSet<CantonId> = [alice.clone(), bob.clone()].into_iter().collect();
        let action = ActionType::GovernanceSetThreshold { new_threshold: 2 };
        let confirmation = |contract_id: &str, party: &CantonId, expires_at| ParsedConfirmation {
            contract_id: contract_id.to_string(),
            action: action.clone(),
            confirming_party: party.clone(),
            created_at: 100,
            expires_at,
        };
        let confirmations = vec![
            confirmation("member", &alice, now + 3600),
            confirmation(
                "near-expiry",
                &bob,
                now + interpret::EXECUTE_EXPIRY_MARGIN_SECONDS,
            ),
            confirmation("proposer", &proposer, now + 3600),
        ];
        let mut by_hash = HashMap::new();
        by_hash.insert("hash".to_string(), (action.clone(), confirmations));

        let actions = assemble_self_actions(by_hash, 2, Some(&members), now);

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].confirmations.len(), 3);
        assert_eq!(actions[0].confirmation_count, 1);
        assert!(!actions[0].can_execute);
        let mut cids = actions[0].executable_confirmation_cids.clone();
        cids.sort();
        assert_eq!(cids, vec!["member".to_string(), "proposer".to_string()]);

        Ok(())
    }

    // ------------------------------------------------------------------------
    // proposer_not_authorized
    //
    // Mirrors the proposer check in `GovernanceRules_ConfirmAction`
    // (daml/governance-core/daml/Governance/Rules.daml).
    // ------------------------------------------------------------------------

    fn party(hint: &str, namespace_byte: &str) -> Result<CantonId> {
        format!("{hint}::1220{}", namespace_byte.repeat(32)).parse()
    }

    fn rules_with(
        members: &[&CantonId],
        additional_proposers: &[&CantonId],
    ) -> Result<GovernanceState> {
        Ok(GovernanceState {
            contract_id: "00rules".to_string(),
            governance_party: party("gov", "00")?,
            members: members.iter().map(|p| (*p).clone()).collect(),
            threshold: 1,
            additional_proposers: additional_proposers.iter().map(|p| (*p).clone()).collect(),
            disclosure_observers: vec![],
            action_confirmation_timeout_microseconds: None,
            package_ref: None,
            out_of_date: false,
        })
    }

    #[test]
    fn members_and_additional_proposers_may_propose() -> Result {
        let member = party("member", "aa")?;
        let agent = party("agent", "bb")?;
        let rules = rules_with(&[&member], &[&agent])?;

        assert!(!proposer_not_authorized(Some(&member), Some(&rules)));
        assert!(!proposer_not_authorized(Some(&agent), Some(&rules)));
        Ok(())
    }

    #[test]
    fn a_proposer_the_live_rules_no_longer_list_cannot_gather_confirmations() -> Result {
        // The #518 case: the proposal came from an earlier seat's paying agent,
        // and the live rules authorize a different one.
        let member = party("member", "aa")?;
        let former_agent = party("agent", "bb")?;
        let current_agent = party("agent", "cc")?;
        let rules = rules_with(&[&member], &[&current_agent])?;

        assert!(proposer_not_authorized(Some(&former_agent), Some(&rules)));
        Ok(())
    }

    #[test]
    fn a_party_sharing_a_members_namespace_is_not_that_member() -> Result {
        // Daml compares whole party ids. Parties allocated on one participant
        // share its namespace, so a sibling party must not pass as the member.
        let member = party("member", "aa")?;
        let sibling = party("operator", "aa")?;
        let rules = rules_with(&[&member], &[])?;

        assert!(proposer_not_authorized(Some(&sibling), Some(&rules)));
        Ok(())
    }

    #[test]
    fn an_unknown_never_withholds_confirm() -> Result {
        let member = party("member", "aa")?;
        let stranger = party("stranger", "dd")?;
        let rules = rules_with(&[&member], &[])?;
        // `ensure not (Set.null members)` holds on-ledger, so no members means
        // the decode failed, not that nobody may propose.
        let undecoded_rules = rules_with(&[], &[])?;

        // The rules contract could not be read.
        assert!(!proposer_not_authorized(Some(&stranger), None));
        // The proposal named no proposer we could parse.
        assert!(!proposer_not_authorized(None, Some(&rules)));
        assert!(!proposer_not_authorized(
            Some(&stranger),
            Some(&undecoded_rules)
        ));
        Ok(())
    }

    // ------------------------------------------------------------------------
    // contract_payload (`/contracts/query?include_payload=true`)
    // ------------------------------------------------------------------------

    fn payload_params(
        module_name: &str,
        entity_name: &str,
        interface: bool,
    ) -> ContractQueryParams {
        ContractQueryParams {
            package_id: "#pkg".to_string(),
            module_name: module_name.to_string(),
            entity_name: entity_name.to_string(),
            use_interface_filter: interface,
            active_only: false,
            include_payload: true,
        }
    }

    fn view_of(module_name: &str, entity_name: &str, fields: Vec<RecordField>) -> InterfaceView {
        InterfaceView {
            interface_id: Some(Identifier {
                package_id: "#pkg".to_string(),
                module_name: module_name.to_string(),
                entity_name: entity_name.to_string(),
            }),
            view_status: None,
            view_value: Some(Record {
                record_id: None,
                fields,
            }),
            implementation_package_id: String::new(),
        }
    }

    /// A template query returns the create arguments, with nested records,
    /// variants and lists decoded the way the chain audit renders them.
    #[test]
    fn template_payload_is_the_create_arguments() {
        let created = CreatedEvent {
            contract_id: "batch-cid".to_string(),
            create_arguments: Some(Record {
                record_id: None,
                fields: vec![
                    field("operator", party_value("operator::1220aa")),
                    field("batchId", text_value("window-1")),
                    field("totalRequested", numeric_value("1000.0")),
                    field(
                        "rows",
                        Value {
                            sum: Some(value::Sum::List(List {
                                elements: vec![record_value(vec![
                                    field("requestId", text_value("r-1")),
                                    field("allocatedUnits", numeric_value("240.0")),
                                ])],
                            })),
                        },
                    ),
                    field("stage", variant_value("Open", unit_value())),
                ],
            }),
            ..Default::default()
        };

        let payload = contract_payload(&created, &payload_params("Fund.Batch", "Batch", false));

        assert_eq!(
            payload,
            serde_json::json!({
                "operator": "operator::1220aa",
                "batchId": "window-1",
                "totalRequested": "1000.0",
                "rows": [{ "requestId": "r-1", "allocatedUnits": "240.0" }],
                "stage": { "_variant": "Open", "value": {} },
            })
        );
    }

    /// Canton sends no create arguments through an interface filter, so an
    /// interface query returns the view — of the interface it asked for, even
    /// when the contract implements others the party can also see.
    #[test]
    fn interface_payload_is_the_queried_interface_view() {
        let created = CreatedEvent {
            contract_id: "holding-cid".to_string(),
            interface_views: vec![
                view_of(
                    "Other.Api",
                    "Lockable",
                    vec![field("locked", text_value("no"))],
                ),
                view_of(
                    "Splice.Api.Token.HoldingV1",
                    "Holding",
                    vec![
                        field("owner", party_value("owner::1220aa")),
                        field("amount", numeric_value("12.5")),
                    ],
                ),
            ],
            ..Default::default()
        };

        let payload = contract_payload(
            &created,
            &payload_params("Splice.Api.Token.HoldingV1", "Holding", true),
        );

        assert_eq!(
            payload,
            serde_json::json!({ "owner": "owner::1220aa", "amount": "12.5" })
        );
    }

    /// No view for the queried interface (or one that failed to compute and
    /// carries no value) is `null`, never another interface's view.
    #[test]
    fn interface_payload_without_a_matching_view_is_null() {
        let mut failed = view_of("Splice.Api.Token.HoldingV1", "Holding", vec![]);
        failed.view_value = None;
        let created = CreatedEvent {
            interface_views: vec![
                view_of(
                    "Other.Api",
                    "Lockable",
                    vec![field("locked", text_value("no"))],
                ),
                failed,
            ],
            ..Default::default()
        };
        let params = payload_params("Splice.Api.Token.HoldingV1", "Holding", true);
        assert_eq!(contract_payload(&created, &params), serde_json::Value::Null);

        let unrelated = CreatedEvent {
            interface_views: vec![view_of("Other.Api", "Lockable", vec![])],
            ..Default::default()
        };
        assert_eq!(
            contract_payload(&unrelated, &params),
            serde_json::Value::Null
        );
    }

    /// Callers that don't ask for the payload get the response they always
    /// had: no `payload` key at all.
    #[test]
    fn contract_without_payload_serializes_as_before() {
        let contract = ContractWithBlob {
            contract_id: "cid".to_string(),
            blob: "YmxvYg==".to_string(),
            payload: None,
        };
        assert_eq!(
            serde_json::to_value(&contract).expect("serializes"),
            serde_json::json!({ "contract_id": "cid", "blob": "YmxvYg==" })
        );
    }

    /// With both APIs on port 1, where nothing listens, every rules read fails.
    /// The feed's read still shows no contract; the strict read reports the
    /// failure, so the poller cannot mistake an outage for a party without rules.
    #[tokio::test]
    async fn a_failed_rules_read_is_an_error_only_to_the_strict_read() -> Result {
        let mut config = NodeConfig::default();
        config.canton.ledger_api_port = 1;
        config.canton.admin_api_port = 1;
        let party = CantonId::parse(&format!("gov::{}", "0".repeat(68)))?;
        let packages = crate::config::default_package_config();

        assert!(
            get_governance_state(&config, &party, None, &packages)
                .await?
                .is_none()
        );
        assert!(
            read_governance_state(&config, &party, None, &packages)
                .await
                .is_err()
        );
        Ok(())
    }

    // ------------------------------------------------------------------------
    // domain_action_dto
    //
    // Review shows `proposal_payload` as the whole of what a member confirms
    // or executes, so it has to carry every create argument of the proposal.
    // ------------------------------------------------------------------------

    fn contract_id_value(cid: &str) -> Value {
        Value {
            sum: Some(value::Sum::ContractId(cid.to_string())),
        }
    }

    fn text_map_value(entries: &[(&str, Value)]) -> Value {
        Value {
            sum: Some(value::Sum::TextMap(TextMap {
                entries: entries
                    .iter()
                    .map(|(key, value)| text_map::Entry {
                        key: (*key).to_string(),
                        value: Some(value.clone()),
                    })
                    .collect(),
            })),
        }
    }

    /// A `TransferProposal` the way the proposal read returns it: the
    /// `GovernableAction` view beside the template's create arguments.
    fn transfer_proposal_event(gov: &CantonId, proposer: &CantonId) -> Result<CreatedEvent> {
        let admin = party("dso", "dd")?.to_string();
        let receiver = party("bob", "ee")?.to_string();
        let transfer = record_value(vec![
            field("sender", party_value(&gov.to_string())),
            field("receiver", party_value(&receiver)),
            field("amount", numeric_value("12.5000000000")),
            field(
                "instrumentId",
                record_value(vec![
                    field("admin", party_value(&admin)),
                    field("id", text_value("Amulet")),
                ]),
            ),
            field("requestedAt", timestamp_value(1_700_000_000_000_000)),
            field("executeBefore", timestamp_value(1_700_086_400_000_000)),
            field(
                "inputHoldingCids",
                list_value(vec![contract_id_value("00holding")]),
            ),
            field(
                "meta",
                record_value(vec![field(
                    "values",
                    text_map_value(&[("memo", text_value("March rent"))]),
                )]),
            ),
        ]);
        let empty_metadata = || record_value(vec![field("values", text_map_value(&[]))]);
        Ok(CreatedEvent {
            contract_id: "00transfer-proposal".to_string(),
            template_id: Some(Identifier {
                package_id: "4d1f".to_string(),
                module_name: "Governance.TokenCustody.TransferProposal".to_string(),
                entity_name: "TransferProposal".to_string(),
            }),
            create_arguments: Some(Record {
                record_id: None,
                fields: vec![
                    field("governanceParty", party_value(&gov.to_string())),
                    field("proposer", party_value(&proposer.to_string())),
                    field("transferFactoryCid", contract_id_value("00factory")),
                    field("expectedAdmin", party_value(&admin)),
                    field("transfer", transfer),
                    field(
                        "extraArgs",
                        record_value(vec![
                            field("context", empty_metadata()),
                            field("meta", empty_metadata()),
                        ]),
                    ),
                ],
            }),
            interface_views: vec![InterfaceView {
                interface_id: Some(Identifier {
                    package_id: "#governance-action".to_string(),
                    module_name: "Governance.Action".to_string(),
                    entity_name: "GovernableAction".to_string(),
                }),
                view_status: None,
                view_value: Some(Record {
                    record_id: None,
                    fields: vec![
                        field("governanceParty", party_value(&gov.to_string())),
                        field("proposer", party_value(&proposer.to_string())),
                        field("actionLabel", text_value("Transfer")),
                        field("description", text_value("Pay March rent")),
                    ],
                }),
                implementation_package_id: String::new(),
            }],
            created_at: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            ..Default::default()
        })
    }

    #[test]
    fn a_domain_action_carries_every_create_argument_as_json() -> Result {
        let gov = party("gov", "aa")?;
        let proposer = party("member", "bb")?;
        let created = transfer_proposal_event(&gov, &proposer)?;
        let (cid, info) = interpret::extract_proposal_info(&created, &gov)
            .ok_or_else(|| anyhow::anyhow!("a proposal our party governs parses"))?;

        let actions = interpret::assemble_domain_actions(
            HashMap::new(),
            HashMap::from([(cid, info)]),
            true,
            true,
            2,
            None,
            0,
        );
        let action = actions
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("the unconfirmed proposal gets a card"))?;
        let dto = domain_action_dto(action, None);

        assert_eq!(dto.proposal_cid, "00transfer-proposal");
        assert_eq!(
            dto.proposal_template_id.as_deref(),
            Some("4d1f:Governance.TokenCustody.TransferProposal:TransferProposal")
        );
        let admin = party("dso", "dd")?.to_string();
        assert_eq!(
            dto.proposal_payload,
            Some(serde_json::json!({
                "governanceParty": gov.to_string(),
                "proposer": proposer.to_string(),
                "transferFactoryCid": "00factory",
                "expectedAdmin": admin,
                "transfer": {
                    "sender": gov.to_string(),
                    "receiver": party("bob", "ee")?.to_string(),
                    "amount": "12.5000000000",
                    "instrumentId": { "admin": admin, "id": "Amulet" },
                    "requestedAt": 1_700_000_000_000_000_i64,
                    "executeBefore": 1_700_086_400_000_000_i64,
                    "inputHoldingCids": ["00holding"],
                    "meta": { "values": { "memo": "March rent" } },
                },
                "extraArgs": {
                    "context": { "values": {} },
                    "meta": { "values": {} },
                },
            }))
        );
        Ok(())
    }

    #[test]
    fn an_orphaned_domain_action_has_no_payload() -> Result {
        let confirmations = HashMap::from([(
            "00gone".to_string(),
            (
                "Transfer".to_string(),
                vec![ParsedDomainConfirmation {
                    contract_id: "00conf".to_string(),
                    proposal_cid: "00gone".to_string(),
                    action_label: "Transfer".to_string(),
                    confirming_party: party("member", "bb")?,
                    created_at: 100,
                    expires_at: 0,
                }],
            ),
        )]);

        let actions = interpret::assemble_domain_actions(
            confirmations,
            HashMap::new(),
            true,
            true,
            2,
            None,
            0,
        );
        let action = actions
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("the orphan keeps a dismiss-only card"))?;
        let dto = domain_action_dto(action, None);

        assert!(dto.orphaned);
        assert_eq!(dto.proposal_template_id, None);
        assert_eq!(dto.proposal_payload, None);
        let wire = serde_json::to_value(&dto)?;
        assert!(
            wire.get("proposal_payload").is_none() && wire.get("proposal_template_id").is_none(),
            "an orphan omits both fields on the wire: {wire}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod domain_confirmation_page_tests {
    use super::*;
    use crate::config::default_package_config;

    const NOW: i64 = 1_800_000_000;

    fn confirmation(proposal_cid: &str) -> (String, (String, Vec<ParsedDomainConfirmation>)) {
        (
            proposal_cid.to_string(),
            (
                "GenericVote".to_string(),
                vec![ParsedDomainConfirmation {
                    contract_id: format!("{proposal_cid}-confirmation"),
                    proposal_cid: proposal_cid.to_string(),
                    action_label: "GenericVote".to_string(),
                    confirming_party: CantonId::parse(&format!("former::1220{}", "ab".repeat(32)))
                        .expect("valid party"),
                    created_at: 1,
                    expires_at: NOW - 1,
                }],
            ),
        )
    }

    /// The orphans of a complete single-page read, marked against `timeouts`.
    fn orphans_marked_with(timeouts: &ExpireTimeouts) -> Vec<DomainGovernanceAction> {
        let selected = domain_confirmations_for_batch(
            HashMap::from([confirmation("00archived")]),
            &HashMap::new(),
            true,
            false,
            true,
            &default_package_config(),
            &HashSet::new(),
        );
        let mut actions: Vec<_> =
            interpret::assemble_domain_actions(selected, HashMap::new(), true, true, 2, None, NOW)
                .into_iter()
                .map(|action| domain_action_dto(action, None))
                .collect();
        mark_stuck(&mut [], &mut actions, timeouts, NOW);
        actions
    }

    #[test]
    fn an_orphan_that_cannot_be_archived_is_listed() {
        let timeouts = HashMap::from([(
            "00archived-confirmation".to_string(),
            HashSet::from([format!("former::1220{}", "ab".repeat(32))]),
        )]);

        let actions = orphans_marked_with(&timeouts);

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].proposal_cid, "00archived");
        assert!(actions[0].orphaned);
        assert!(actions[0].cannot_be_archived);
        assert!(!actions[0].can_execute);
    }

    /// #425 took orphans out of the list: their proposal is gone, so nobody
    /// can confirm or execute them.
    #[test]
    fn an_orphan_that_can_be_archived_stays_out_of_the_list() {
        assert!(orphans_marked_with(&HashMap::new()).is_empty());
    }

    #[test]
    fn an_active_proposal_outside_the_current_page_is_never_shown_as_an_orphan() {
        for (first_page, has_next_page) in [(true, true), (false, false)] {
            let proposals = HashMap::from([("00visible".to_string(), ProposalInfo::default())]);
            let selected = domain_confirmations_for_batch(
                HashMap::from([confirmation("00visible"), confirmation("00other-page")]),
                &proposals,
                first_page,
                has_next_page,
                true,
                &default_package_config(),
                &HashSet::new(),
            );

            let actions =
                interpret::assemble_domain_actions(selected, proposals, true, true, 2, None, NOW);

            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0].proposal_cid, "00visible");
            assert!(!actions[0].orphaned);
        }
    }

    #[test]
    fn a_failed_or_unconfigured_proposal_read_cannot_prove_orphanhood() {
        let mut unconfigured = default_package_config();
        unconfigured.governance_action = None;
        for (read_ok, packages) in [(false, default_package_config()), (true, unconfigured)] {
            let selected = domain_confirmations_for_batch(
                HashMap::from([confirmation("00unknown")]),
                &HashMap::new(),
                true,
                false,
                read_ok,
                &packages,
                &HashSet::new(),
            );

            assert!(selected.is_empty());
        }
    }

    #[test]
    fn an_absent_optional_confirmation_package_is_not_a_read_failure() {
        let absent = anyhow::Error::new(tonic::Status::not_found(
            "PACKAGE_NAMES_NOT_FOUND(11,abc): optional package is not uploaded",
        ))
        .context("reading confirmations");

        assert!(allow_absent_confirmation_package::<()>(Err(absent)).is_ok());
        assert!(allow_absent_confirmation_package(Ok(())).is_ok());
    }

    /// Canton answers this when the package name is uploaded but holds no
    /// such template, for example an older version of the package.
    #[test]
    fn a_template_missing_from_a_present_package_is_not_a_read_failure() {
        let absent = anyhow::Error::new(tonic::Status::invalid_argument(
            "NO_TEMPLATES_FOR_PACKAGE_NAME_AND_QUALIFIED_NAME(8,abc): no template \
             Governance.Confirmation:GovernanceConfirmation in package governance-core",
        ))
        .context("reading confirmations");

        assert!(allow_absent_confirmation_package::<()>(Err(absent)).is_ok());
    }

    #[test]
    fn other_confirmation_read_failures_are_propagated() {
        for error in [
            anyhow::Error::new(tonic::Status::unavailable("participant unavailable")),
            anyhow::Error::new(tonic::Status::permission_denied("not authorized")),
            anyhow::anyhow!("PACKAGE_NAMES_NOT_FOUND: not a ledger rejection"),
        ] {
            let expected = format!("{error:#}");

            let error = allow_absent_confirmation_package::<()>(Err(error))
                .expect_err("a failed confirmation read must not return a partial result");

            assert_eq!(format!("{error:#}"), expected);
        }
    }
}

#[cfg(test)]
mod stuck_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn member() -> CantonId {
        CantonId::parse(&format!("member::1220{}", "ab".repeat(32))).expect("valid party")
    }

    fn other_member() -> CantonId {
        CantonId::parse(&format!("other::1220{}", "cd".repeat(32))).expect("valid party")
    }

    /// The latest expire of each of `contract_ids` timed out naming `party`.
    fn timed_out(contract_ids: &[&str], party: &CantonId) -> ExpireTimeouts {
        contract_ids
            .iter()
            .map(|cid| (cid.to_string(), HashSet::from([party.to_string()])))
            .collect()
    }

    fn self_action(expiries: &[i64]) -> GovernanceAction {
        let action = ActionType::GovernanceSetThreshold { new_threshold: 2 };
        GovernanceAction {
            action_hash: "hash".to_string(),
            action: action.clone(),
            confirmations: expiries
                .iter()
                .enumerate()
                .map(|(i, &expires_at)| GovernanceConfirmation {
                    contract_id: format!("c{i}"),
                    action: action.clone(),
                    confirming_party: member(),
                    created_at: 1,
                    expires_at,
                    stuck: None,
                })
                .collect(),
            confirmation_count: 0,
            executable_confirmation_cids: vec![],
            can_execute: false,
            last_confirmation_at: 1,
            cannot_be_archived: false,
            hidden: false,
        }
    }

    fn domain_action(orphaned: bool, expiries: &[i64]) -> DomainGovernanceAction {
        DomainGovernanceAction {
            proposal_cid: "proposal".to_string(),
            action_label: "GenericVote".to_string(),
            description: None,
            confirmations: expiries
                .iter()
                .enumerate()
                .map(|(i, &expires_at)| DomainConfirmation {
                    contract_id: format!("c{i}"),
                    confirming_party: member(),
                    created_at: 1,
                    expires_at,
                    stuck: None,
                })
                .collect(),
            confirmation_count: 0,
            executable_confirmation_cids: vec![],
            can_execute: false,
            orphaned,
            transfer_details: None,
            accept_transfer_details: None,
            service_request_details: None,
            proposer: None,
            proposer_not_authorized: false,
            created_at: None,
            proposal_template_id: None,
            proposal_payload: None,
            cannot_be_archived: false,
            hidden: false,
        }
    }

    #[test]
    fn an_expired_confirmation_whose_expire_timed_out_naming_its_confirmer_is_stuck() {
        let mut actions = [self_action(&[NOW - 1])];
        let mut domains = vec![domain_action(true, &[NOW])];

        mark_stuck(
            &mut actions,
            &mut domains,
            &timed_out(&["c0"], &member()),
            NOW,
        );

        assert_eq!(
            actions[0].confirmations[0].stuck,
            Some(StuckReason::ParticipantUnresponsive)
        );
        assert_eq!(
            domains[0].confirmations[0].stuck,
            Some(StuckReason::ParticipantUnresponsive)
        );
        assert!(actions[0].cannot_be_archived);
        assert!(domains[0].cannot_be_archived);
    }

    /// A former member's participant may still be online and confirm the
    /// archive, so leaving the member set is no evidence on its own.
    #[test]
    fn an_expired_confirmation_without_a_timeout_is_not_stuck() {
        let mut actions = [self_action(&[NOW])];
        let mut domains = vec![domain_action(false, &[NOW - 1])];

        mark_stuck(&mut actions, &mut domains, &HashMap::new(), NOW);

        assert_eq!(actions[0].confirmations[0].stuck, None);
        assert_eq!(domains[0].confirmations[0].stuck, None);
        assert!(!actions[0].cannot_be_archived);
        assert!(!domains[0].cannot_be_archived);
    }

    /// The latest expire attempt wins. A timeout that names someone else, or
    /// nobody, leaves this confirmer's participant unproven.
    #[test]
    fn a_timeout_that_does_not_name_the_confirmer_marks_nothing() {
        for timeouts in [
            timed_out(&["c0"], &other_member()),
            HashMap::from([("c0".to_string(), HashSet::new())]),
        ] {
            let mut actions = [self_action(&[NOW - 1])];
            let mut domains = vec![domain_action(false, &[NOW - 1])];

            mark_stuck(&mut actions, &mut domains, &timeouts, NOW);

            assert_eq!(actions[0].confirmations[0].stuck, None);
            assert_eq!(domains[0].confirmations[0].stuck, None);
            assert!(!actions[0].cannot_be_archived);
        }
    }

    #[test]
    fn live_and_unresolved_confirmations_are_never_stuck() {
        let mut actions = [self_action(&[0, NOW + 1])];
        let mut domains = vec![domain_action(false, &[0, NOW + 1])];

        mark_stuck(
            &mut actions,
            &mut domains,
            &timed_out(&["c0", "c1"], &member()),
            NOW,
        );

        assert!(actions[0].confirmations.iter().all(|c| c.stuck.is_none()));
        assert!(domains[0].confirmations.iter().all(|c| c.stuck.is_none()));
        assert!(!actions[0].cannot_be_archived);
        assert!(!domains[0].cannot_be_archived);
    }

    #[test]
    fn one_archivable_confirmation_keeps_the_action_archivable() {
        let mut actions = [self_action(&[NOW - 1, NOW])];
        let mut domains = vec![domain_action(false, &[NOW - 1, NOW])];

        mark_stuck(
            &mut actions,
            &mut domains,
            &timed_out(&["c0"], &member()),
            NOW,
        );

        assert!(actions[0].confirmations[0].stuck.is_some());
        assert!(domains[0].confirmations[0].stuck.is_some());
        assert_eq!(actions[0].confirmations[1].stuck, None);
        assert_eq!(domains[0].confirmations[1].stuck, None);
        assert!(!actions[0].cannot_be_archived);
        assert!(!domains[0].cannot_be_archived);
    }

    #[test]
    fn a_live_proposal_stays_archivable_even_when_all_its_confirmations_are_stuck() {
        let mut domains = vec![domain_action(false, &[NOW - 1])];

        mark_stuck(&mut [], &mut domains, &timed_out(&["c0"], &member()), NOW);

        assert_eq!(
            domains[0].confirmations[0].stuck,
            Some(StuckReason::ParticipantUnresponsive)
        );
        assert!(!domains[0].cannot_be_archived);
    }

    #[test]
    fn an_orphan_stays_listed_only_while_it_cannot_be_archived() {
        let mut domains = vec![domain_action(true, &[NOW - 1]), domain_action(true, &[NOW])];
        domains[1].proposal_cid = "archivable".to_string();
        domains[1].confirmations[0].contract_id = "c-archivable".to_string();

        mark_stuck(&mut [], &mut domains, &timed_out(&["c0"], &member()), NOW);

        assert_eq!(domains.len(), 1);
        assert_eq!(domains[0].proposal_cid, "proposal");
        assert!(domains[0].cannot_be_archived);
    }

    #[test]
    fn an_empty_action_has_no_stuck_confirmations() {
        let mut actions = [self_action(&[])];
        let mut domains = vec![domain_action(false, &[])];

        mark_stuck(&mut actions, &mut domains, &HashMap::new(), NOW);

        assert!(!actions[0].cannot_be_archived);
        assert!(!domains[0].cannot_be_archived);
    }

    #[test]
    fn fresh_timeout_evidence_clears_old_marks() {
        let mut actions = [self_action(&[NOW])];
        let mut domains = vec![domain_action(false, &[NOW])];
        mark_stuck(
            &mut actions,
            &mut domains,
            &timed_out(&["c0"], &member()),
            NOW,
        );
        assert!(actions[0].cannot_be_archived);

        mark_stuck(&mut actions, &mut domains, &HashMap::new(), NOW);

        assert_eq!(actions[0].confirmations[0].stuck, None);
        assert_eq!(domains[0].confirmations[0].stuck, None);
        assert!(!actions[0].cannot_be_archived);
        assert!(!domains[0].cannot_be_archived);
    }

    /// Actions after `mark_stuck` with a timeout naming the confirmer of
    /// every confirmation, then `apply_hidden`.
    fn hide(
        mut actions: Vec<GovernanceAction>,
        mut domains: Vec<DomainGovernanceAction>,
        hidden: &[&str],
        include: bool,
    ) -> (Vec<GovernanceAction>, Vec<DomainGovernanceAction>) {
        mark_stuck(
            &mut actions,
            &mut domains,
            &timed_out(&["c0", "c1"], &member()),
            NOW,
        );
        let hidden = hidden.iter().map(|id| id.to_string()).collect();
        apply_hidden(&mut actions, &mut domains, &hidden, include);
        (actions, domains)
    }

    #[test]
    fn a_hidden_action_leaves_the_default_list() {
        let (actions, domains) = hide(
            vec![self_action(&[NOW, NOW - 1])],
            vec![domain_action(true, &[NOW - 1])],
            &["c0", "c1"],
            false,
        );

        assert!(actions.is_empty());
        assert!(domains.is_empty());
    }

    #[test]
    fn include_hidden_returns_the_action_marked() {
        let (actions, domains) = hide(
            vec![self_action(&[NOW, NOW - 1]), self_action(&[NOW])],
            vec![domain_action(true, &[NOW - 1])],
            &["c0", "c1"],
            true,
        );

        assert_eq!(actions.len(), 2);
        assert!(actions[0].hidden);
        assert!(actions[1].hidden);
        assert_eq!(domains.len(), 1);
        assert!(domains[0].hidden);
    }

    #[test]
    fn a_new_confirmation_shows_a_hidden_action_again() {
        // c0 was hidden. c1 arrived later and cannot be archived either.
        let (actions, domains) = hide(
            vec![self_action(&[NOW, NOW - 1])],
            vec![domain_action(true, &[NOW, NOW - 1])],
            &["c0"],
            false,
        );

        assert_eq!(actions.len(), 1);
        assert!(actions[0].cannot_be_archived);
        assert!(!actions[0].hidden);
        assert_eq!(domains.len(), 1);
        assert!(domains[0].cannot_be_archived);
        assert!(!domains[0].hidden);
    }

    #[test]
    fn hiding_never_removes_an_action_that_can_be_archived() {
        let (actions, domains) = hide(
            vec![self_action(&[NOW + 60]), self_action(&[0])],
            // A live proposal: its proposer can still cancel it.
            vec![domain_action(false, &[NOW - 1])],
            &["c0"],
            false,
        );

        assert_eq!(actions.len(), 2);
        assert!(actions.iter().all(|a| !a.cannot_be_archived && !a.hidden));
        assert_eq!(domains.len(), 1);
        assert!(!domains[0].cannot_be_archived);
        assert!(!domains[0].hidden);
    }
}
