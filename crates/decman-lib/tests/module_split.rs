//! Pins what splitting `utility.rs` and `interpret.rs` into directories must
//! not change.
//!
//! - Every public item still resolves at its old path. The compile is that
//!   check: an item that loses its re-export fails this file with an
//!   unresolved import.
//! - The moved parse functions log under the module paths the split
//!   documents. A `tracing` call without an explicit target logs under its
//!   module path, and log filters match on that target.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use canton_proto_rs::com::daml::ledger::api::v2::value::Sum;
use canton_proto_rs::com::daml::ledger::api::v2::{CreatedEvent, Record, RecordField, Value};
use common::canton_id::CantonId;
use decman_lib::catalog::interpret::parse_domain_confirmation;
use decman_lib::catalog::interpret::{extract_proposal_info, parse_confirmation};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Metadata, Subscriber};

const ALICE: &str = "alice::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOB: &str = "bob::1220bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A subscriber that keeps the target and message of every event, so a test
/// can read where a function logged.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<(String, String)>>>);

impl Captured {
    /// The targets of the events whose message starts with `prefix`.
    fn targets_of(&self, prefix: &str) -> Vec<String> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events
            .iter()
            .filter(|(_, message)| message.starts_with(prefix))
            .map(|(target, _)| target.clone())
            .collect()
    }
}

struct MessageField<'a>(&'a mut String);

impl Visit for MessageField<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            *self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for Captured {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut message = String::new();
        event.record(&mut MessageField(&mut message));
        let target = event.metadata().target().to_owned();
        let mut events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.push((target, message));
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

fn party_field(label: &str, party: &str) -> RecordField {
    RecordField {
        label: label.to_owned(),
        value: Some(Value {
            sum: Some(Sum::Party(party.to_owned())),
        }),
    }
}

fn created(contract_id: &str, fields: Vec<RecordField>) -> CreatedEvent {
    CreatedEvent {
        contract_id: contract_id.to_owned(),
        create_arguments: Some(Record {
            record_id: None,
            fields,
        }),
        ..Default::default()
    }
}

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

#[test]
fn a_confirmation_without_an_action_logs_under_the_confirmations_module() {
    let captured = Captured::default();
    let event = created("00conf", vec![party_field("confirmingParty", ALICE)]);

    let parsed = tracing::subscriber::with_default(captured.clone(), || parse_confirmation(&event));

    assert_eq!(parsed, None);
    assert_eq!(
        captured.targets_of("No action field found in confirmation contract"),
        ["decman_lib::catalog::interpret::confirmations"]
    );
}

#[test]
fn a_domain_confirmation_without_a_confirmer_logs_under_the_confirmations_module() {
    let captured = Captured::default();
    let event = created("00domain", Vec::new());

    let parsed =
        tracing::subscriber::with_default(captured.clone(), || parse_domain_confirmation(&event));

    assert_eq!(parsed, None);
    assert_eq!(
        captured.targets_of("Skipping domain confirmation 00domain: missing confirmer field"),
        ["decman_lib::catalog::interpret::confirmations"]
    );
}

#[test]
fn a_proposal_for_another_party_logs_under_the_proposals_module() {
    let captured = Captured::default();
    let event = created(
        "00prop",
        vec![
            party_field("governanceParty", BOB),
            party_field("proposer", BOB),
        ],
    );
    let alice = CantonId::parse(ALICE).expect("valid party id");

    let info = tracing::subscriber::with_default(captured.clone(), || {
        extract_proposal_info(&event, &alice)
    });

    assert_eq!(info.map(|(cid, _)| cid), None);
    assert_eq!(
        captured.targets_of("Skipping proposal 00prop: governed by bob::"),
        ["decman_lib::catalog::interpret::proposals"]
    );
}
