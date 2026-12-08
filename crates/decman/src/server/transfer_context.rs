//! Token-standard registry lookups for transfer flows.
//!
//! `AcceptTransferProposal` execution invokes
//! `TransferInstruction_Accept`, which reads `utility.digitalasset.com/transfer-rule`
//! (and friends) from `extraArgs.context.values` and references the contracts
//! through `disclosed_contracts` on the submission. The registry's
//! `…/choice-contexts/accept` endpoint returns both pieces in one call.
//!
//! This module wraps `canton_registry::accept_context::get` and surfaces a
//! type the propose/execute handlers can pass into the action serializer and
//! the submission builder respectively.

use std::collections::HashMap;

use anyhow::Context as _;
use base64::Engine as _;
use canton_common::{
    decimal::DamlDecimal,
    instrument::InstrumentId,
    transfer::{DisclosedContract as RegistryDisclosedContract, Meta, Transfer},
    transfer_factory::{
        ChoiceArguments, Context, ContextValue, ExtraArgs, Meta as FactoryMeta,
        MetaValue as FactoryMetaValue,
    },
};
use canton_proto_rs::com::daml::ledger::api::v2::{
    CreatedEvent, DisclosedContract, GetEventsByContractIdRequest, Identifier, Record, Value, value,
};
use chrono::DateTime;

use crate::{
    canton_id::CantonId,
    config::{Network, NodeConfig},
    error::Result,
    server::event_filters::{interface_filter, party_event_format, wildcard_filter},
    server::record::{field_contract_id, field_record, record_field},
    utils,
};

fn micros_to_rfc3339(micros: i64) -> Result<String> {
    DateTime::from_timestamp_micros(micros)
        .map(|dt| dt.to_rfc3339())
        .ok_or_else(|| anyhow::anyhow!("timestamp {micros} micros is out of range for RFC3339"))
}

/// The data needed to submit an `AcceptTransfer` flow against the ledger.
///
/// `context` lands inside the proposal's `extraArgs.context.values` at
/// proposal-creation time. `disclosed_contracts` must be attached to the
/// `Commands` submission at execute-confirmed-action time (the contracts are
/// not stored on the ledger so the executor needs them on the wire).
#[derive(Debug, Clone)]
pub struct AcceptTransferContext {
    pub context: Context,
    pub disclosed_contracts: Vec<RegistryDisclosedContract>,
}

/// Registry-resolved data for a `Transfer` proposal whose instrument is
/// administered by a shared party (e.g. CBTC, admin = `cbtc-network`). The
/// `factory_cid` is the registrar's singleton `TransferFactory` contract that
/// the proposal must reference; `context` populates `extraArgs.context.values`;
/// `disclosed_contracts` must accompany the execute-time submission.
#[derive(Debug, Clone)]
pub struct ProposeTransferContext {
    pub factory_cid: String,
    pub context: Context,
    pub disclosed_contracts: Vec<RegistryDisclosedContract>,
}

/// Decide whether a `Transfer` proposal must resolve its choice context from
/// the token-standard registry before creation.
///
/// Returns `true` for utility-registry instruments, whose `TransferFactory`
/// reads `utility.digitalasset.com/instrument-configuration` (and friends) from
/// `extraArgs.context.values` at execute time:
///
///   * **Self-administered dec-party tokens** (`instrument_admin == dec_party`):
///     the factory lives on the dec party's own ACS, so the UI supplies a
///     non-empty `transfer_factory_cid` — but the choice context still has to be
///     fetched and baked into the proposal, or execute fails with
///     `Missing context entry for utility.digitalasset.com/instrument-configuration`.
///   * **Shared instruments** (e.g. CBTC, `admin = cbtc-network`): the factory
///     lives on the registrar, so the UI leaves `transfer_factory_cid` empty and
///     the registrar resolves both the cid and the context.
///
/// Returns `false` for Canton Coin, whose factory and choice context come from
/// scan rather than this registry (see [`fetch_cc_factory`]). The UI surfaces
/// CC as a synthetic factory keyed on the DSO party (non-empty cid, admin is the
/// DSO), so it is excluded by both predicates.
pub fn needs_registry_context(
    transfer_factory_cid: &str,
    instrument_admin: &str,
    dec_party: &str,
) -> bool {
    transfer_factory_cid.is_empty() || instrument_admin == dec_party
}

/// Call the registrar's `transfer-factory` endpoint to resolve the singleton
/// `TransferFactory` cid and the choice context required to exercise
/// `TransferFactory_Transfer` later. Used by the propose handler for
/// shared-instrument transfers where the factory isn't on the dec party's ACS.
/// Inputs that need to match byte-for-byte between the registry's choice-
/// context resolution and the on-chain `TransferProposal` — drifting on any
/// field invalidates the context returned by the registrar.
pub struct ProposeTransferArgs<'a> {
    pub sender: &'a CantonId,
    pub receiver: &'a CantonId,
    pub amount: &'a DamlDecimal,
    pub instrument_admin: &'a CantonId,
    pub instrument_id: &'a str,
    pub input_holding_cids: &'a [String],
    pub requested_at_micros: i64,
    pub execute_before_micros: i64,
}

pub async fn fetch_factory_for_propose(
    network: Network,
    args: ProposeTransferArgs<'_>,
) -> Result<ProposeTransferContext> {
    let response =
        canton_registry::transfer_factory::get(canton_registry::transfer_factory::Params {
            registry_url: network.registry_url().to_string(),
            decentralized_party_id: args.instrument_admin.to_string(),
            request: transfer_factory_request(&args)?,
        })
        .await
        .map_err(|e| anyhow::anyhow!("registry transfer-factory request failed: {e}"))?;

    Ok(ProposeTransferContext {
        factory_cid: response.factory_id,
        context: response.choice_context.choice_context_data,
        disclosed_contracts: response.choice_context.disclosed_contracts,
    })
}

/// The token-standard `transfer-factory` request body for `args`. The context
/// is empty: the registry answers with the context the transfer needs.
fn transfer_factory_request(
    args: &ProposeTransferArgs<'_>,
) -> Result<canton_registry::transfer_factory::Request> {
    Ok(canton_registry::transfer_factory::Request {
        choice_arguments: ChoiceArguments {
            expected_admin: args.instrument_admin.to_string(),
            transfer: Transfer {
                sender: args.sender.to_string(),
                receiver: args.receiver.to_string(),
                amount: *args.amount,
                instrument_id: InstrumentId {
                    admin: args.instrument_admin.to_string(),
                    id: args.instrument_id.to_string(),
                },
                requested_at: micros_to_rfc3339(args.requested_at_micros)?,
                execute_before: micros_to_rfc3339(args.execute_before_micros)?,
                input_holding_cids: Some(args.input_holding_cids.to_vec()),
                // `values` has no skip_serializing_if, so `None` serializes as
                // `"values": null`. The registry's token-standard Metadata
                // decoder expects an object — `null` fails with
                // "Expected { but was null". Send an empty map instead.
                meta: Some(Meta {
                    values: Some(HashMap::new()),
                }),
            },
            extra_args: ExtraArgs {
                context: Context {
                    values: HashMap::new(),
                },
                meta: FactoryMeta {
                    values: FactoryMetaValue {},
                },
            },
        },
        exclude_debug_fields: true,
    })
}

/// Splice's instrument id for Canton Coin. The DSO party is its admin.
pub const AMULET_INSTRUMENT_ID: &str = "Amulet";

/// The most holdings a Canton Coin transfer spends. Splice refuses a transfer
/// with more inputs than its `maxNumInputs` setting, which is 100 unless the
/// DSO changes it.
pub const MAX_CC_INPUT_HOLDINGS: usize = 100;

/// The choice-context key of the open mining round a Canton Coin transfer
/// pays its fees in.
const OPEN_ROUND_CONTEXT_KEY: &str = "open-round";

/// Ask scan for the factory and the choice context of a Canton Coin transfer.
///
/// Scan serves the token-standard registry for Canton Coin. The factory is
/// the DSO's `ExternalPartyAmuletRules` contract. The context names the
/// `AmuletRules` contract and the current open mining round.
pub async fn fetch_cc_factory(
    http_client: &reqwest::Client,
    scan_url: &str,
    args: ProposeTransferArgs<'_>,
) -> Result<ProposeTransferContext> {
    let response = crate::server::scan::fetch_transfer_factory(
        http_client,
        scan_url,
        &transfer_factory_request(&args)?,
    )
    .await?;
    Ok(ProposeTransferContext {
        factory_cid: response.factory_id,
        context: response.choice_context.choice_context_data,
        disclosed_contracts: response.choice_context.disclosed_contracts,
    })
}

/// The instrument admin of a `TransferProposal` whose instrument id is
/// Canton Coin's. The caller still checks that the admin is the DSO party.
/// Returns `None` for any other proposal.
pub fn amulet_transfer_admin(created_event: &CreatedEvent) -> Option<String> {
    if !has_template(
        created_event,
        "Governance.TokenCustody.TransferProposal",
        "TransferProposal",
    ) {
        return None;
    }
    let transfer = transfer_record_from_proposal(created_event.create_arguments.as_ref()?).ok()?;
    (transfer.instrument_id.id == AMULET_INSTRUMENT_ID).then_some(transfer.instrument_id.admin)
}

/// The disclosures that the execute of a Canton Coin `TransferProposal`
/// needs. The governance party sees none of the DSO contracts the proposal
/// names, so the submission must disclose each one.
///
/// Scan offers the contracts of a fresh transfer-factory call, and every open
/// mining round. A proposal may name an older round that is still open.
///
/// # Errors
/// Fails when scan cannot be read, and when the proposal names a contract
/// that is no longer active. That proposal can never execute.
pub async fn cc_transfer_disclosures(
    http_client: &reqwest::Client,
    scan_url: &str,
    created_event: &CreatedEvent,
) -> Result<Vec<RegistryDisclosedContract>> {
    let create_args = created_event
        .create_arguments
        .as_ref()
        .context("proposal create_arguments missing in event response")?;
    let transfer = transfer_record_from_proposal(create_args)?;
    let named = named_contracts(create_args)?;
    let parse = |party: &str, what: &str| -> Result<CantonId> {
        party
            .parse()
            .with_context(|| format!("TransferProposal {what} is not a valid party id"))
    };
    let factory = fetch_cc_factory(
        http_client,
        scan_url,
        ProposeTransferArgs {
            sender: &parse(&transfer.sender, "transfer.sender")?,
            receiver: &parse(&transfer.receiver, "transfer.receiver")?,
            amount: &transfer.amount,
            instrument_admin: &parse(&transfer.instrument_id.admin, "instrument admin")?,
            instrument_id: &transfer.instrument_id.id,
            input_holding_cids: transfer.input_holding_cids.as_deref().unwrap_or(&[]),
            requested_at_micros: transfer.requested_at_micros,
            execute_before_micros: transfer.execute_before_micros,
        },
    )
    .await
    .context("Failed to fetch the Canton Coin transfer factory from scan")?;
    // A proposal made before DecMan read the factory from scan names
    // `AmuletRules`, which scan still offers as a context contract.
    let stored_factory = &named[0].1;
    anyhow::ensure!(
        *stored_factory == factory.factory_cid,
        "The proposal names transfer factory {stored_factory}, which is not the current Canton \
         Coin transfer factory. Cancel this proposal and propose again."
    );
    let rounds = crate::server::scan::fetch_open_mining_rounds(http_client, scan_url)
        .await
        .context("Failed to fetch the open mining rounds from scan")?;
    let mut offered = factory.disclosed_contracts;
    offered.extend(rounds.into_iter().map(|round| RegistryDisclosedContract {
        template_id: None,
        contract_id: round.contract.contract_id,
        created_event_blob: round.contract.created_event_blob,
        synchronizer_id: String::new(),
    }));
    pick_disclosures(&named, &offered)
}

/// Every contract a `TransferProposal` names: its factory, then each contract
/// id in its stored choice context. Each one comes with the name of where it
/// appears.
fn named_contracts(create_args: &Record) -> Result<Vec<(String, String)>> {
    let factory = field_contract_id(create_args, "transferFactoryCid")
        .context("TransferProposal has no transferFactoryCid")?;
    let mut named = vec![("transfer factory".to_string(), factory)];
    let values = field_record(create_args, "extraArgs")
        .and_then(|extra_args| field_record(extra_args, "context"))
        .and_then(|context| record_field(context, "values"))
        .context("TransferProposal has no extraArgs.context.values")?;
    let value::Sum::TextMap(map) = values else {
        anyhow::bail!("TransferProposal extraArgs.context.values is not a text map");
    };
    for entry in &map.entries {
        if let Some(Value {
            sum: Some(value::Sum::Variant(variant)),
        }) = &entry.value
            && variant.constructor == "AV_ContractId"
            && let Some(Value {
                sum: Some(value::Sum::ContractId(cid)),
            }) = variant.value.as_deref()
        {
            named.push((entry.key.clone(), cid.clone()));
        }
    }
    Ok(named)
}

/// The disclosure of each named contract, from the contracts scan offers.
/// Scan offers only active contracts. A named contract it does not offer has
/// been archived, so the transfer can never execute.
fn pick_disclosures(
    named: &[(String, String)],
    offered: &[RegistryDisclosedContract],
) -> Result<Vec<RegistryDisclosedContract>> {
    let mut picked: Vec<RegistryDisclosedContract> = Vec::new();
    for (name, cid) in named {
        if picked.iter().any(|dc| &dc.contract_id == cid) {
            continue;
        }
        let found = offered
            .iter()
            .find(|dc| &dc.contract_id == cid)
            .with_context(|| {
                if name == OPEN_ROUND_CONTEXT_KEY {
                    format!(
                        "The proposal names open mining round {cid}, which has closed. Cancel \
                         this proposal and propose again. A Canton Coin transfer must collect \
                         its confirmations and execute before its mining round closes."
                    )
                } else {
                    format!(
                        "The proposal names {name} {cid}, which scan no longer lists as \
                         active. Cancel this proposal and propose again."
                    )
                }
            })?;
        picked.push(found.clone());
    }
    Ok(picked)
}

/// Fetch the accept choice context from the token-standard registry for a
/// given `TransferInstruction`. Used by the propose handler (to bake the
/// context into the proposal) and the execute handler (to attach disclosed
/// contracts to the submission).
///
/// The registry serves the choice context under the instrument's *registrar*
/// (`/registrars/{admin}/…`), which is the instrument admin — NOT the
/// accepting party. For utility tokens a dec-party administers itself the two
/// coincide, but for shared instruments (e.g. CBTC, admin = `cbtc-network`)
/// they differ, so we resolve the admin from the instruction rather than
/// assuming it's the caller. `party_id` is the accepting party, used only for
/// ledger visibility when looking the instruction up.
pub async fn fetch(
    config: &NodeConfig,
    token: Option<String>,
    network: Network,
    party_id: &CantonId,
    transfer_instruction_cid: &str,
) -> Result<AcceptTransferContext> {
    let registrar =
        fetch_instruction_registrar(config, token, party_id, transfer_instruction_cid).await?;

    let response = canton_registry::accept_context::get(canton_registry::accept_context::Params {
        registry_url: network.registry_url().to_string(),
        decentralized_party_id: registrar.to_string(),
        // Upstream field is named `transfer_offer_contract_id` but the
        // registry endpoint actually keys on the TransferInstruction cid.
        // Naming mismatch is in canton-lib, not here.
        transfer_offer_contract_id: transfer_instruction_cid.to_string(),
        request: canton_registry::accept_context::Request {
            meta: canton_registry::accept_context::Meta {
                values: String::new(),
            },
        },
    })
    .await
    .map_err(|e| anyhow::anyhow!("registry accept-context request failed: {e}"))?;

    // The registry's `choiceContextData` JSON is `{"values": {<key>: <AnyValue>, ...}}`.
    // `canton_registry::accept_context::Response` already strips the outer wrapper into
    // `ChoiceContextData { values: serde_json::Value }`, so `response.choice_context_data.values`
    // is the inner key→AnyValue map. Deserialize it directly into the map type and wrap.
    let values: HashMap<String, ContextValue> =
        serde_json::from_value(response.choice_context_data.values)
            .context("Failed to deserialize registry choice_context_data.values")?;

    Ok(AcceptTransferContext {
        context: Context { values },
        disclosed_contracts: response.disclosed_contracts,
    })
}

/// Resolve the token-standard registrar for a `TransferInstruction` — its
/// instrument admin — by reading the instruction's interface view. The
/// registry's accept choice-context is keyed on this registrar, not on the
/// accepting party.
async fn fetch_instruction_registrar(
    config: &NodeConfig,
    token: Option<String>,
    party_id: &CantonId,
    transfer_instruction_cid: &str,
) -> Result<CantonId> {
    let mut client = utils::create_event_query_client(config, token).await?;

    let request = GetEventsByContractIdRequest {
        contract_id: transfer_instruction_cid.to_string(),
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

    let created_event = client
        .get_events_by_contract_id(tonic::Request::new(request))
        .await
        .context("Failed to query transfer instruction by contract id")?
        .into_inner()
        .created
        .and_then(|c| c.created_event)
        .context("Transfer instruction not found or not visible to party")?;

    let view_record = created_event
        .interface_views
        .iter()
        .find(|v| {
            v.interface_id.as_ref().is_some_and(|id| {
                id.module_name == "Splice.Api.Token.TransferInstructionV1"
                    && id.entity_name == "TransferInstruction"
            })
        })
        .and_then(|v| v.view_value.as_ref())
        .context("Transfer instruction interface view missing")?;

    let instrument_record = record_field(view_record, "transfer")
        .and_then(|s| match s {
            value::Sum::Record(r) => Some(r),
            _ => None,
        })
        .and_then(|transfer| {
            record_field(transfer, "instrumentId").and_then(|s| match s {
                value::Sum::Record(r) => Some(r),
                _ => None,
            })
        })
        .context("Transfer instruction missing transfer.instrumentId")?;

    let admin = record_field(instrument_record, "admin")
        .and_then(|s| match s {
            value::Sum::Party(p) => Some(p.clone()),
            _ => None,
        })
        .context("instrumentId missing admin party")?;

    admin
        .parse()
        .context("Failed to parse instrument admin as a party id")
}

/// The create event of a governance proposal, looked up by contract id with
/// `EventQueryService.GetEventsByContractId` (cheap, single round-trip).
/// Returns `Ok(None)` when the proposal is not visible to `party_id` or is
/// already archived; the caller's own submission then surfaces the right error.
pub async fn fetch_proposal_created_event(
    config: &NodeConfig,
    token: Option<String>,
    party_id: &CantonId,
    proposal_cid: &str,
) -> Result<Option<CreatedEvent>> {
    let mut client = utils::create_event_query_client(config, token).await?;

    // `GetEventsByContractId` filters by party-visibility so the requester
    // must be authorized to read the proposal. Use the party that's executing
    // the action — they're a stakeholder on the governance proposal.
    let request = GetEventsByContractIdRequest {
        contract_id: proposal_cid.to_string(),
        event_format: Some(party_event_format(
            party_id,
            vec![wildcard_filter(false)],
            true,
        )),
    };

    let response = client
        .get_events_by_contract_id(tonic::Request::new(request))
        .await
        .context("Failed to query event for proposal contract id")?
        .into_inner();

    Ok(response.created.and_then(|created| created.created_event))
}

/// True when `created_event` was created from the template `module_name` /
/// `entity_name`. The package id is package-name-resolved (e.g.
/// `#governance-token-custody-v1`), so the match ignores it.
pub fn has_template(created_event: &CreatedEvent, module_name: &str, entity_name: &str) -> bool {
    created_event
        .template_id
        .as_ref()
        .map(|t| t.module_name == module_name && t.entity_name == entity_name)
        .unwrap_or(false)
}

/// Inspect a governance proposal's create event; if it's an
/// `AcceptTransferProposal` or a shared-instrument `TransferProposal`, fetch
/// the choice context from the registry and return it so the executor can
/// attach disclosed contracts. Returns `Ok(None)` for any other proposal type
/// so the caller can pass through.
pub async fn maybe_fetch_for_proposal_event(
    config: &NodeConfig,
    token: Option<String>,
    party_id: &CantonId,
    created_event: &CreatedEvent,
) -> Result<Option<AcceptTransferContext>> {
    let is_accept_transfer = has_template(
        created_event,
        "Governance.TokenCustody.AcceptTransfer",
        "AcceptTransferProposal",
    );
    let is_transfer = has_template(
        created_event,
        "Governance.TokenCustody.TransferProposal",
        "TransferProposal",
    );
    if !is_accept_transfer && !is_transfer {
        return Ok(None);
    }

    let Some(create_args) = created_event.create_arguments.as_ref() else {
        anyhow::bail!("proposal create_arguments missing in event response");
    };

    if is_accept_transfer {
        let transfer_instruction_cid = record_field(create_args, "transferInstructionCid")
            .and_then(|s| match s {
                value::Sum::ContractId(cid) => Some(cid.clone()),
                _ => None,
            })
            .context("AcceptTransferProposal missing transferInstructionCid field")?;

        let ctx = fetch(
            config,
            token,
            config.canton.network,
            party_id,
            &transfer_instruction_cid,
        )
        .await?;

        return Ok(Some(ctx));
    }

    // is_transfer: re-resolve disclosed contracts for the stored TransferProposal
    // so the executor's submission can exercise TransferFactory_Transfer. Only
    // needed for shared-instrument transfers (e.g. CBTC); for utility tokens the
    // factory lives in the dec party's own ACS and no extra disclosure is needed.
    let transfer = transfer_record_from_proposal(create_args)?;
    let instrument_admin: CantonId = transfer
        .instrument_id
        .admin
        .parse()
        .context("TransferProposal transfer.instrumentId.admin is not a valid party id")?;
    if &instrument_admin == party_id {
        return Ok(None);
    }
    let sender: CantonId = transfer
        .sender
        .parse()
        .context("TransferProposal transfer.sender is not a valid party id")?;
    let receiver: CantonId = transfer
        .receiver
        .parse()
        .context("TransferProposal transfer.receiver is not a valid party id")?;
    let resolved = fetch_factory_for_propose(
        config.canton.network,
        ProposeTransferArgs {
            sender: &sender,
            receiver: &receiver,
            amount: &transfer.amount,
            instrument_admin: &instrument_admin,
            instrument_id: &transfer.instrument_id.id,
            input_holding_cids: transfer.input_holding_cids.as_deref().unwrap_or(&[]),
            requested_at_micros: transfer.requested_at_micros,
            execute_before_micros: transfer.execute_before_micros,
        },
    )
    .await?;

    Ok(Some(AcceptTransferContext {
        context: resolved.context,
        disclosed_contracts: resolved.disclosed_contracts,
    }))
}

/// Decoded view of a `TransferProposal`'s `transfer` record. Keeps the raw
/// micros for `requestedAt` / `executeBefore` so the registry call can build a
/// request that matches the on-chain choice arguments byte-for-byte.
#[derive(Debug)]
struct StoredTransfer {
    sender: String,
    receiver: String,
    amount: DamlDecimal,
    instrument_id: InstrumentId,
    input_holding_cids: Option<Vec<String>>,
    requested_at_micros: i64,
    execute_before_micros: i64,
}

/// Pull the `transfer` record out of a `TransferProposal` create_arguments.
fn transfer_record_from_proposal(record: &Record) -> Result<StoredTransfer> {
    // `record_field` reaches all the way to the `Sum`, so a `transfer` field
    // that exists but carries `Value { sum: None }` reports as missing rather
    // than as "not a record", which is what the previous two-step read said.
    // That is a deliberate narrowing: a field holding no value at all is better
    // described as missing, nothing outside this module reads these strings,
    // and the case is pinned by a test below.
    let transfer_record = match record_field(record, "transfer") {
        Some(value::Sum::Record(r)) => r,
        Some(_) => anyhow::bail!("TransferProposal transfer field is not a record"),
        None => anyhow::bail!("TransferProposal missing transfer field"),
    };
    let sender = field_party_str(transfer_record, "sender")?;
    let receiver = field_party_str(transfer_record, "receiver")?;
    let amount = DamlDecimal::parse(&field_numeric_str(transfer_record, "amount")?)
        .context("TransferProposal transfer.amount is not a valid Daml decimal")?;
    let instrument_record = record_field(transfer_record, "instrumentId")
        .and_then(|s| match s {
            value::Sum::Record(r) => Some(r),
            _ => None,
        })
        .context("transfer record missing instrumentId")?;
    let admin = field_party_str(instrument_record, "admin")?;
    let id = field_text_str(instrument_record, "id")?;
    let input_holding_cids =
        record_field(transfer_record, "inputHoldingCids").and_then(|s| match s {
            value::Sum::List(l) => Some(
                l.elements
                    .iter()
                    .filter_map(|el| match &el.sum {
                        Some(value::Sum::ContractId(cid)) => Some(cid.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        });
    let requested_at_micros = field_timestamp_micros(transfer_record, "requestedAt")
        .context("TransferProposal transfer.requestedAt missing or not a Timestamp")?;
    let execute_before_micros = field_timestamp_micros(transfer_record, "executeBefore")
        .context("TransferProposal transfer.executeBefore missing or not a Timestamp")?;
    Ok(StoredTransfer {
        sender,
        receiver,
        amount,
        instrument_id: InstrumentId { admin, id },
        input_holding_cids,
        requested_at_micros,
        execute_before_micros,
    })
}

fn field_timestamp_micros(record: &Record, label: &str) -> Option<i64> {
    match record_field(record, label) {
        Some(value::Sum::Timestamp(t)) => Some(*t),
        _ => None,
    }
}

fn field_party_str(record: &Record, label: &str) -> Result<String> {
    match record_field(record, label) {
        Some(value::Sum::Party(p)) => Some(p.clone()),
        _ => None,
    }
    .with_context(|| format!("missing party field {label}"))
}

fn field_text_str(record: &Record, label: &str) -> Result<String> {
    match record_field(record, label) {
        Some(value::Sum::Text(t)) => Some(t.clone()),
        _ => None,
    }
    .with_context(|| format!("missing text field {label}"))
}

fn field_numeric_str(record: &Record, label: &str) -> Result<String> {
    match record_field(record, label) {
        Some(value::Sum::Numeric(n)) => Some(n.clone()),
        _ => None,
    }
    .with_context(|| format!("missing numeric field {label}"))
}

/// Translate the registry's JSON `DisclosedContract` view into the Ledger
/// API's proto form, base64-decoding the created-event blob.
pub fn to_proto_disclosed_contracts(
    contracts: &[RegistryDisclosedContract],
) -> Result<Vec<DisclosedContract>> {
    contracts
        .iter()
        .map(|dc| {
            let created_event_blob = base64::engine::general_purpose::STANDARD
                .decode(&dc.created_event_blob)
                .context("Invalid base64 in registry-provided disclosed contract blob")?;
            Ok(DisclosedContract {
                template_id: None,
                contract_id: dc.contract_id.clone(),
                created_event_blob,
                synchronizer_id: dc.synchronizer_id.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::daml::ledger::api::v2::{List, RecordField, Value};

    use super::*;

    const DEC_PARTY: &str = "Test01::1220c5deadbeef";
    const DSO: &str = "DSO::1220ffaabbcc";

    // ---- Small `Value` constructors (mirrors the ones in
    // `decman_lib::framework::encode`). Kept local so the parser tests can
    // build the proto `Record` inputs they exercise. ----

    fn party(s: &str) -> Value {
        Value {
            sum: Some(value::Sum::Party(s.to_string())),
        }
    }

    fn text(s: &str) -> Value {
        Value {
            sum: Some(value::Sum::Text(s.to_string())),
        }
    }

    fn numeric(s: &str) -> Value {
        Value {
            sum: Some(value::Sum::Numeric(s.to_string())),
        }
    }

    fn timestamp(n: i64) -> Value {
        Value {
            sum: Some(value::Sum::Timestamp(n)),
        }
    }

    fn contract_id(s: &str) -> Value {
        Value {
            sum: Some(value::Sum::ContractId(s.to_string())),
        }
    }

    fn list(vs: Vec<Value>) -> Value {
        Value {
            sum: Some(value::Sum::List(List { elements: vs })),
        }
    }

    fn record(fields: Vec<(&str, Value)>) -> Value {
        Value {
            sum: Some(value::Sum::Record(Record {
                record_id: None,
                fields: fields
                    .into_iter()
                    .map(|(label, value)| RecordField {
                        label: label.to_string(),
                        value: Some(value),
                    })
                    .collect(),
            })),
        }
    }

    /// Unwrap a `Value` into the inner proto `Record`, panicking with a clear
    /// message if it isn't one (test-only helper, so a panic is the assertion).
    fn as_record(v: Value) -> Record {
        match v.sum {
            Some(value::Sum::Record(r)) => r,
            other => panic!("expected a Record value, got {other:?}"),
        }
    }

    /// A fully-populated `transfer` record nested inside a `TransferProposal`
    /// create-arguments record, matching the field names the parser reads.
    fn valid_transfer_inner() -> Value {
        record(vec![
            ("sender", party(DEC_PARTY)),
            ("receiver", party(DSO)),
            ("amount", numeric("12.5")),
            (
                "instrumentId",
                record(vec![
                    ("admin", party("cbtc-network::1220aa")),
                    ("id", text("CBTC")),
                ]),
            ),
            ("requestedAt", timestamp(1_700_000_000_000_000)),
            ("executeBefore", timestamp(1_700_000_600_000_000)),
            (
                "inputHoldingCids",
                list(vec![contract_id("00holdingaa"), contract_id("00holdingbb")]),
            ),
        ])
    }

    /// Wrap a `transfer` value in the outer `TransferProposal` create-arguments
    /// record the parser is handed.
    fn proposal_with_transfer(transfer: Value) -> Record {
        as_record(record(vec![("transfer", transfer)]))
    }

    #[test]
    fn transfer_record_from_proposal_parses_full_record() -> Result {
        let proposal = proposal_with_transfer(valid_transfer_inner());

        let parsed = transfer_record_from_proposal(&proposal)?;

        assert_eq!(parsed.sender, DEC_PARTY);
        assert_eq!(parsed.receiver, DSO);
        assert_eq!(parsed.amount, DamlDecimal::parse("12.5")?);
        assert_eq!(parsed.instrument_id.admin, "cbtc-network::1220aa");
        assert_eq!(parsed.instrument_id.id, "CBTC");
        assert_eq!(parsed.requested_at_micros, 1_700_000_000_000_000);
        assert_eq!(parsed.execute_before_micros, 1_700_000_600_000_000);
        assert_eq!(
            parsed.input_holding_cids,
            Some(vec!["00holdingaa".to_string(), "00holdingbb".to_string()]),
        );

        Ok(())
    }

    /// Assert a `Result` is `Err` and its rendered message contains `needle`.
    /// Test-only: a non-matching error trips a `panic!` (an allowed assertion
    /// macro), keeping the suite free of `.unwrap_err()`.
    fn assert_err_contains<T: std::fmt::Debug>(result: Result<T>, needle: &str) {
        match result {
            Ok(v) => panic!("expected Err containing {needle:?}, got Ok({v:?})"),
            Err(e) => assert!(
                e.to_string().contains(needle),
                "error {e:?} did not contain {needle:?}"
            ),
        }
    }

    #[test]
    fn transfer_record_from_proposal_missing_transfer_field_errs() {
        // Outer record with no `transfer` field at all.
        let proposal = as_record(record(vec![("notTransfer", text("x"))]));

        assert_err_contains(
            transfer_record_from_proposal(&proposal),
            "missing transfer field",
        );
    }

    #[test]
    fn transfer_record_from_proposal_transfer_not_record_errs() {
        // `transfer` present but a Text, not a Record.
        let proposal = as_record(record(vec![("transfer", text("not a record"))]));

        assert_err_contains(transfer_record_from_proposal(&proposal), "is not a record");
    }

    /// A `transfer` field that is present but carries no value at all.
    ///
    /// The previous two-step read called this "is not a record"; going straight
    /// to the `Sum` calls it missing. Pinned so the wording is a decision rather
    /// than an accident. Both are errors and neither reaches the parse below.
    #[test]
    fn transfer_record_from_proposal_valueless_transfer_field_errs() {
        let proposal = as_record(record(vec![("transfer", Value { sum: None })]));

        assert_err_contains(
            transfer_record_from_proposal(&proposal),
            "missing transfer field",
        );
    }

    #[test]
    fn transfer_record_from_proposal_bad_amount_errs() {
        let transfer = record(vec![
            ("sender", party(DEC_PARTY)),
            ("receiver", party(DSO)),
            ("amount", numeric("not-a-decimal")),
            (
                "instrumentId",
                record(vec![("admin", party(DSO)), ("id", text("CBTC"))]),
            ),
            ("requestedAt", timestamp(1)),
            ("executeBefore", timestamp(2)),
        ]);
        let proposal = proposal_with_transfer(transfer);

        assert_err_contains(
            transfer_record_from_proposal(&proposal),
            "not a valid Daml decimal",
        );
    }

    #[test]
    fn transfer_record_from_proposal_missing_requested_at_errs() {
        // Everything present except `requestedAt`.
        let transfer = record(vec![
            ("sender", party(DEC_PARTY)),
            ("receiver", party(DSO)),
            ("amount", numeric("1.0")),
            (
                "instrumentId",
                record(vec![("admin", party(DSO)), ("id", text("CBTC"))]),
            ),
            ("executeBefore", timestamp(2)),
        ]);
        let proposal = proposal_with_transfer(transfer);

        assert_err_contains(transfer_record_from_proposal(&proposal), "requestedAt");
    }

    #[test]
    fn transfer_record_from_proposal_missing_execute_before_errs() {
        // Everything present except `executeBefore`.
        let transfer = record(vec![
            ("sender", party(DEC_PARTY)),
            ("receiver", party(DSO)),
            ("amount", numeric("1.0")),
            (
                "instrumentId",
                record(vec![("admin", party(DSO)), ("id", text("CBTC"))]),
            ),
            ("requestedAt", timestamp(1)),
        ]);
        let proposal = proposal_with_transfer(transfer);

        assert_err_contains(transfer_record_from_proposal(&proposal), "executeBefore");
    }

    #[test]
    fn to_proto_disclosed_contracts_decodes_valid_blob() -> Result {
        let raw = b"hello-disclosed-blob";
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let input = vec![RegistryDisclosedContract {
            template_id: None,
            contract_id: "00contractcid".to_string(),
            created_event_blob: encoded,
            synchronizer_id: "sync::1220beef".to_string(),
        }];

        let out = to_proto_disclosed_contracts(&input)?;

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].created_event_blob, raw.to_vec());
        assert_eq!(out[0].contract_id, "00contractcid");
        assert_eq!(out[0].synchronizer_id, "sync::1220beef");

        Ok(())
    }

    #[test]
    fn to_proto_disclosed_contracts_rejects_invalid_base64() {
        let input = vec![RegistryDisclosedContract {
            template_id: None,
            contract_id: "00contractcid".to_string(),
            created_event_blob: "!!!".to_string(),
            synchronizer_id: "sync::1220beef".to_string(),
        }];

        assert_err_contains(to_proto_disclosed_contracts(&input), "Invalid base64");
    }

    #[test]
    fn micros_to_rfc3339_rejects_out_of_range() {
        assert_err_contains(micros_to_rfc3339(i64::MAX), "out of range");
    }

    #[test]
    fn micros_to_rfc3339_formats_normal_value() -> Result {
        let s = micros_to_rfc3339(1_700_000_000_000_000)?;

        // 1_700_000_000 s since epoch is 2023-11-14T…Z; assert it both parses
        // back as RFC3339 and carries the expected date prefix.
        assert!(
            DateTime::parse_from_rfc3339(&s).is_ok(),
            "not parseable as RFC3339: {s}"
        );
        assert!(s.starts_with("2023-11-14"), "unexpected timestamp: {s}");

        Ok(())
    }

    #[test]
    fn self_administered_utility_token_needs_registry_context() {
        // The dec party administers the instrument itself, so the UI prefills
        // the on-ACS factory cid — yet the context still must be fetched.
        assert!(needs_registry_context(
            "00factory_cid_from_acs",
            DEC_PARTY,
            DEC_PARTY,
        ));
    }

    #[test]
    fn shared_instrument_with_empty_factory_needs_registry_context() {
        // CBTC-style: the factory lives on the registrar, so the UI leaves the
        // cid empty and the registrar resolves both the cid and the context.
        assert!(needs_registry_context(
            "",
            "cbtc-network::1220aa",
            DEC_PARTY
        ));
    }

    #[test]
    fn canton_coin_does_not_need_registry_context() {
        // CC surfaces a synthetic factory: AmuletRules cid + DSO admin. Its
        // context comes from the DSO scan API, not this registry.
        assert!(!needs_registry_context(
            "00amulet_rules_cid",
            DSO,
            DEC_PARTY,
        ));
    }

    mod canton_coin {
        use canton_proto_rs::com::daml::ledger::api::v2::{CreatedEvent, Identifier, Record};
        use decman_lib::catalog::proposals::custody::{
            Transfer as TransferPayload, TransferWithContext,
        };
        use decman_lib::framework::DamlProtoEncode;
        use decman_lib::framework::encode::TransferValidity;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path},
        };

        use super::super::*;
        use super::assert_err_contains;

        const NS: &str = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
        const FACTORY: &str = "00factory";
        const AMULET_RULES: &str = "00amuletrules";
        /// The round scan names in a fresh transfer-factory answer.
        const CURRENT_ROUND: &str = "00currentround";
        /// A round in the open-rounds fixture, round 66343.
        const OLDER_OPEN_ROUND: &str = "00daa21cd6810308cb0d541a0f7efba0332eaac91bb1845b98bb918b454c51e89bca12122018a77e59114857735d29eca844e521e734a76d3e5e7e463274d9272602f7f6f8";
        const ROUNDS: &str = include_str!("testdata/scan/open_and_issuing_mining_rounds.json");

        fn id(name: &str) -> CantonId {
            format!("{name}::{NS}").parse().expect("valid party")
        }

        /// Scan's answer to `transfer-factory`, in the shape the token-standard
        /// OpenAPI gives.
        fn factory_answer() -> serde_json::Value {
            factory_answer_naming(CURRENT_ROUND)
        }

        /// As [`factory_answer`], with `round` as the current open round.
        fn factory_answer_naming(round: &str) -> serde_json::Value {
            let disclosed = |cid: &str, blob: &str| {
                serde_json::json!({
                    "templateId": "pkg:Module:Entity",
                    "contractId": cid,
                    "createdEventBlob": blob,
                    "synchronizerId": "global-domain::1220aa",
                })
            };
            serde_json::json!({
                "factoryId": FACTORY,
                "transferKind": "offer",
                "choiceContext": {
                    "choiceContextData": { "values": {
                        "amulet-rules": { "tag": "AV_ContractId", "value": AMULET_RULES },
                        "open-round": { "tag": "AV_ContractId", "value": round },
                    }},
                    "disclosedContracts": [
                        disclosed(FACTORY, "ZmFjdG9yeQ=="),
                        disclosed(AMULET_RULES, "cnVsZXM="),
                        disclosed(round, "cm91bmQ="),
                    ],
                },
            })
        }

        async fn scan_with_factory() -> MockServer {
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
                .mount(&scan)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/scan/v0/open-and-issuing-mining-rounds"))
                .respond_with(ResponseTemplate::new(200).set_body_string(ROUNDS))
                .mount(&scan)
                .await;
            scan
        }

        fn context(round: &str) -> Context {
            Context {
                values: HashMap::from([
                    (
                        "amulet-rules".to_string(),
                        ContextValue::ContractId(AMULET_RULES.to_string()),
                    ),
                    (
                        OPEN_ROUND_CONTEXT_KEY.to_string(),
                        ContextValue::ContractId(round.to_string()),
                    ),
                    (
                        "reason".to_string(),
                        ContextValue::Text("rewards".to_string()),
                    ),
                ]),
            }
        }

        /// The create arguments DecMan writes for a Canton Coin transfer that
        /// names `round`, built by the encoder the propose handler uses.
        fn proposal_args(instrument_id: &str, round: &str) -> Record {
            proposal_args_with_factory(FACTORY, instrument_id, round)
        }

        fn proposal_args_with_factory(factory: &str, instrument_id: &str, round: &str) -> Record {
            let transfer = TransferPayload {
                transfer_factory_cid: factory.to_string(),
                expected_admin: id("DSO"),
                receiver: id("receiver"),
                amount: "25.5".parse().expect("valid decimal"),
                instrument_id: common::api::InstrumentId {
                    admin: id("DSO").to_string(),
                    id: instrument_id.to_string(),
                },
                input_holding_cids: vec!["00holding".to_string()],
                validity_window_hours: None,
            };
            let encoded = TransferWithContext {
                transfer: &transfer,
                sender: &id("pool"),
                context: Some(&context(round)),
                validity: TransferValidity::from_now(1_700_000_000_000_000),
            }
            .to_daml_proto()
            .expect("the proposal encodes");
            match encoded.sum {
                Some(value::Sum::Record(record)) => record,
                other => panic!("expected a record, got {other:?}"),
            }
        }

        fn proposal_event(create_args: Record) -> CreatedEvent {
            CreatedEvent {
                template_id: Some(Identifier {
                    package_id: "#governance-token-custody-v1".to_string(),
                    module_name: "Governance.TokenCustody.TransferProposal".to_string(),
                    entity_name: "TransferProposal".to_string(),
                }),
                create_arguments: Some(create_args),
                ..Default::default()
            }
        }

        fn offered(cid: &str) -> RegistryDisclosedContract {
            RegistryDisclosedContract {
                template_id: None,
                contract_id: cid.to_string(),
                created_event_blob: "YmxvYg==".to_string(),
                synchronizer_id: String::new(),
            }
        }

        fn cids(disclosed: &[RegistryDisclosedContract]) -> Vec<&str> {
            disclosed.iter().map(|dc| dc.contract_id.as_str()).collect()
        }

        #[tokio::test]
        async fn the_factory_call_returns_scan_factory_context_and_disclosures() -> Result {
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .and(body_partial_json(serde_json::json!({
                    "choiceArguments": {
                        "expectedAdmin": id("DSO").to_string(),
                        "transfer": {
                            "sender": id("pool").to_string(),
                            "amount": "25.5",
                            "instrumentId": { "admin": id("DSO").to_string(), "id": "Amulet" },
                            "inputHoldingCids": ["00holding"],
                        },
                    },
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
                .expect(1)
                .mount(&scan)
                .await;

            let resolved = fetch_cc_factory(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                ProposeTransferArgs {
                    sender: &id("pool"),
                    receiver: &id("receiver"),
                    amount: &DamlDecimal::parse("25.5")?,
                    instrument_admin: &id("DSO"),
                    instrument_id: AMULET_INSTRUMENT_ID,
                    input_holding_cids: &["00holding".to_string()],
                    requested_at_micros: 1_700_000_000_000_000,
                    execute_before_micros: 1_700_086_400_000_000,
                },
            )
            .await?;

            assert_eq!(resolved.factory_cid, FACTORY);
            assert_eq!(
                resolved.context.values.get(OPEN_ROUND_CONTEXT_KEY),
                Some(&ContextValue::ContractId(CURRENT_ROUND.to_string()))
            );
            assert_eq!(
                cids(&resolved.disclosed_contracts),
                [FACTORY, AMULET_RULES, CURRENT_ROUND]
            );
            Ok(())
        }

        #[test]
        fn a_proposal_names_its_factory_and_each_context_contract() -> Result {
            let mut named =
                named_contracts(&proposal_args(AMULET_INSTRUMENT_ID, OLDER_OPEN_ROUND))?;
            named.sort();

            assert_eq!(
                named,
                [
                    ("amulet-rules".to_string(), AMULET_RULES.to_string()),
                    (
                        OPEN_ROUND_CONTEXT_KEY.to_string(),
                        OLDER_OPEN_ROUND.to_string()
                    ),
                    ("transfer factory".to_string(), FACTORY.to_string()),
                ]
            );
            Ok(())
        }

        #[test]
        fn each_named_contract_is_disclosed_once() -> Result {
            let named = [
                ("transfer factory".to_string(), FACTORY.to_string()),
                ("amulet-rules".to_string(), AMULET_RULES.to_string()),
                ("featured-app-right".to_string(), AMULET_RULES.to_string()),
            ];
            let offered = [
                offered(CURRENT_ROUND),
                offered(AMULET_RULES),
                offered(FACTORY),
            ];

            let picked = pick_disclosures(&named, &offered)?;

            assert_eq!(cids(&picked), [FACTORY, AMULET_RULES]);
            Ok(())
        }

        #[test]
        fn a_closed_round_tells_the_user_to_propose_again() {
            let named = [(OPEN_ROUND_CONTEXT_KEY.to_string(), "00closed".to_string())];

            assert_err_contains(
                pick_disclosures(&named, &[offered(CURRENT_ROUND)]),
                "names open mining round 00closed, which has closed",
            );
        }

        #[test]
        fn a_replaced_factory_tells_the_user_to_propose_again() {
            let named = [("transfer factory".to_string(), "00oldfactory".to_string())];

            assert_err_contains(
                pick_disclosures(&named, &[offered(FACTORY)]),
                "names transfer factory 00oldfactory, which scan no longer lists as active",
            );
        }

        #[tokio::test]
        async fn execute_discloses_an_older_round_that_is_still_open() -> Result {
            let scan = scan_with_factory().await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, OLDER_OPEN_ROUND));

            let disclosed = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await?;

            // Each disclosure carries the blob scan served for that contract.
            let older_round = fixture_round(OLDER_OPEN_ROUND)?;
            assert_eq!(
                blob_of(&disclosed, OLDER_OPEN_ROUND),
                Some(older_round.created_event_blob.as_str())
            );
            assert_eq!(blob_of(&disclosed, FACTORY), Some("ZmFjdG9yeQ=="));
            assert_eq!(blob_of(&disclosed, AMULET_RULES), Some("cnVsZXM="));
            let mut disclosed = cids(&disclosed);
            disclosed.sort_unstable();
            assert_eq!(disclosed, [AMULET_RULES, OLDER_OPEN_ROUND, FACTORY]);
            Ok(())
        }

        fn blob_of<'a>(disclosed: &'a [RegistryDisclosedContract], cid: &str) -> Option<&'a str> {
            disclosed
                .iter()
                .find(|dc| dc.contract_id == cid)
                .map(|dc| dc.created_event_blob.as_str())
        }

        /// The round with contract id `cid` in the open-rounds fixture.
        fn fixture_round(cid: &str) -> Result<crate::server::scan::ScanContract> {
            crate::server::scan::parse_open_mining_rounds(ROUNDS)?
                .into_iter()
                .map(|round| round.contract)
                .find(|contract| contract.contract_id == cid)
                .with_context(|| format!("the fixture lists no round {cid}"))
        }

        /// The newest round in the open-rounds fixture, 66345.
        fn newest_fixture_round() -> Result<crate::server::scan::ScanContract> {
            crate::server::scan::parse_open_mining_rounds(ROUNDS)?
                .pop()
                .map(|round| round.contract)
                .context("the fixture lists no round")
        }

        #[tokio::test]
        async fn execute_asks_scan_again_for_the_transfer_the_proposal_stores() -> Result {
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .and(body_partial_json(serde_json::json!({
                    "choiceArguments": {
                        "expectedAdmin": id("DSO").to_string(),
                        "transfer": {
                            "sender": id("pool").to_string(),
                            "receiver": id("receiver").to_string(),
                            "amount": "25.5",
                            "instrumentId": { "admin": id("DSO").to_string(), "id": "Amulet" },
                            "requestedAt": "2023-11-14T22:13:20+00:00",
                            "executeBefore": "2023-11-15T22:13:20+00:00",
                            "inputHoldingCids": ["00holding"],
                        },
                    },
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
                .expect(1)
                .mount(&scan)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/scan/v0/open-and-issuing-mining-rounds"))
                .respond_with(ResponseTemplate::new(200).set_body_string(ROUNDS))
                .mount(&scan)
                .await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, CURRENT_ROUND));

            let disclosed = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await?;

            assert_eq!(disclosed.len(), 3);
            Ok(())
        }

        /// Scan names the current round in its factory answer and lists it
        /// again among the open rounds. The execute discloses it once.
        #[tokio::test]
        async fn execute_discloses_the_current_round_once_when_scan_lists_it_twice() -> Result {
            let current = newest_fixture_round()?;
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(factory_answer_naming(&current.contract_id)),
                )
                .mount(&scan)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/scan/v0/open-and-issuing-mining-rounds"))
                .respond_with(ResponseTemplate::new(200).set_body_string(ROUNDS))
                .mount(&scan)
                .await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, &current.contract_id));

            let disclosed = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await?;

            let mut disclosed = cids(&disclosed);
            disclosed.sort_unstable();
            let mut expected = [AMULET_RULES, current.contract_id.as_str(), FACTORY];
            expected.sort_unstable();
            assert_eq!(disclosed, expected);
            Ok(())
        }

        #[tokio::test]
        async fn execute_fails_when_scan_refuses_the_factory_call() {
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .respond_with(ResponseTemplate::new(503).set_body_string("registry is down"))
                .mount(&scan)
                .await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, CURRENT_ROUND));

            let err = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await
            .expect_err("a scan error fails the execute");

            // The answer and the audit row show only the outermost message.
            // Scan's body stays in the chain, which only the server log shows.
            assert_eq!(
                err.to_string(),
                "Failed to fetch the Canton Coin transfer factory from scan"
            );
            assert!(
                err.downcast_ref::<crate::server::scan::ScanRefused>()
                    .is_some()
            );
            let message = format!("{err:#}");
            assert!(message.contains("503"), "{message}");
            assert!(message.contains("registry is down"), "{message}");
        }

        #[tokio::test]
        async fn execute_fails_when_scan_cannot_list_the_open_rounds() {
            let scan = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/registry/transfer-instruction/v1/transfer-factory"))
                .respond_with(ResponseTemplate::new(200).set_body_json(factory_answer()))
                .mount(&scan)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/scan/v0/open-and-issuing-mining-rounds"))
                .respond_with(ResponseTemplate::new(500).set_body_string("rounds unavailable"))
                .mount(&scan)
                .await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, CURRENT_ROUND));

            let err = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await
            .expect_err("without the open rounds the execute cannot disclose its round");

            let message = format!("{err:#}");
            assert!(message.contains("open mining rounds"), "{message}");
            assert!(message.contains("rounds unavailable"), "{message}");
        }

        #[tokio::test]
        async fn execute_refuses_a_proposal_whose_round_has_closed() {
            let scan = scan_with_factory().await;
            let event = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, "00closed"));

            assert_err_contains(
                cc_transfer_disclosures(
                    &reqwest::Client::new(),
                    &format!("{}/api/scan", scan.uri()),
                    &event,
                )
                .await,
                "which has closed",
            );
        }

        /// A proposal made before DecMan read the factory from scan names
        /// `AmuletRules` as its factory. Scan offers that contract too, as a
        /// context contract, so only the factory check stops it.
        #[tokio::test]
        async fn execute_refuses_a_proposal_that_names_another_factory() {
            let scan = scan_with_factory().await;
            let event = proposal_event(proposal_args_with_factory(
                AMULET_RULES,
                AMULET_INSTRUMENT_ID,
                CURRENT_ROUND,
            ));

            let err = cc_transfer_disclosures(
                &reqwest::Client::new(),
                &format!("{}/api/scan", scan.uri()),
                &event,
            )
            .await
            .expect_err("the proposal names another factory");

            let message = err.to_string();
            assert!(
                message.contains("Cancel this proposal and propose again"),
                "{message}"
            );
            assert!(message.contains(AMULET_RULES), "{message}");
            // Scan's answer does not reach the message, the audit row or the log.
            assert!(!message.contains(FACTORY), "{message}");
        }

        #[test]
        fn only_an_amulet_transfer_reports_its_admin() {
            let amulet = proposal_event(proposal_args(AMULET_INSTRUMENT_ID, CURRENT_ROUND));
            let cbtc = proposal_event(proposal_args("CBTC", CURRENT_ROUND));
            let mut other_template = amulet.clone();
            if let Some(template) = other_template.template_id.as_mut() {
                template.entity_name = "AcceptTransferProposal".to_string();
            }

            assert_eq!(amulet_transfer_admin(&amulet), Some(id("DSO").to_string()));
            assert_eq!(amulet_transfer_admin(&cbtc), None);
            assert_eq!(amulet_transfer_admin(&other_template), None);
        }
    }
}
