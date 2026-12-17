//! Pins what a template id lookup returns when its package is not
//! configured, and how an empty contract-id list encodes. decman returns the
//! `PackageNotConfigured` text in an HTTP body, so each template must keep
//! naming its own package key.
//!
//! Everything here goes through the public API only.

use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::{Value, value};
use decman_lib::catalog::proposals::core::GenericVote;
use decman_lib::catalog::proposals::credential::{AcceptPaidCredential, OfferFreeCredential};
use decman_lib::catalog::proposals::custody::SetupCcPreapproval;
use decman_lib::catalog::proposals::rewards::SetupMintingDelegation;
use decman_lib::catalog::proposals::utility::{CreateProviderServiceRequest, Mint};
use decman_lib::catalog::templates::{
    domain_confirmation_template, governable_action_interface, governance_rules_template,
    self_confirmation_template,
};
use decman_lib::catalog::types::AppTransferContextInput;
use decman_lib::framework::{DamlProtoEncode, PackageResolver, TemplateId, TemplateInfo};
use decman_lib::{CantonId, Error, InstrumentId, PackageConfig};

fn party(prefix: &str) -> CantonId {
    let namespace = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
    CantonId::parse(&format!("{prefix}::{namespace}")).expect("valid canton id")
}

/// A fixed template lookup, such as `governance_rules_template`.
type TemplateLookup = fn(&dyn PackageResolver) -> Result<TemplateId, Error>;

/// The package key a `PackageNotConfigured` error names, and its text.
fn missing_key(result: Result<TemplateId, Error>) -> (&'static str, String) {
    match result {
        Err(error @ Error::PackageNotConfigured(key)) => (key, error.to_string()),
        other => panic!("expected PackageNotConfigured, got {other:?}"),
    }
}

/// One payload per package module, each paired with the key it must name.
fn one_payload_per_package() -> Vec<(Box<dyn TemplateInfo>, &'static str)> {
    vec![
        (
            Box::new(GenericVote {
                description: "a vote".into(),
            }),
            "governance_core",
        ),
        (
            Box::new(OfferFreeCredential {
                user_service_cid: "00usc".into(),
                holder: party("holder"),
                id: "cred-1".into(),
                description: "a credential".into(),
                claims: vec![],
            }),
            "governance_utility_credential",
        ),
        (
            Box::new(SetupCcPreapproval {
                provider: party("prov"),
                expected_dso: party("dso"),
            }),
            "governance_token_custody",
        ),
        (
            Box::new(SetupMintingDelegation {
                delegate: party("delegate"),
                dso: party("dso"),
                expires_at_micros: 1,
                amulet_merge_limit: 1,
                description: "delegate".into(),
            }),
            "governance_rewards",
        ),
        (
            Box::new(CreateProviderServiceRequest {
                operator: party("op"),
                provider: party("prov"),
            }),
            "governance_utility_onboarding",
        ),
    ]
}

/// With no packages configured, each payload names its own package key, in
/// the text decman returns.
#[test]
fn each_payload_names_its_own_missing_package() {
    let empty = PackageConfig::default();
    for (payload, key) in one_payload_per_package() {
        assert_eq!(
            missing_key(payload.template_id(&empty)),
            (key, format!("{key} package not configured"))
        );
    }
}

/// A payload resolves only through its own key: configuring every other key
/// still leaves it unresolved.
#[test]
fn a_payload_ignores_every_package_key_but_its_own() {
    let all = PackageConfig {
        governance_action: Some("#action".into()),
        governance_core: Some("#core".into()),
        governance_rewards: Some("#rewards".into()),
        governance_token_custody: Some("#custody".into()),
        governance_utility_credential: Some("#credential".into()),
        governance_utility_onboarding: Some("#onboarding".into()),
        utility_credential: Some("#u-credential".into()),
        utility_credential_app: Some("#u-credential-app".into()),
        utility_registry: Some("#u-registry".into()),
    };
    for (payload, key) in one_payload_per_package() {
        let mut without_key = all.clone();
        match key {
            "governance_core" => without_key.governance_core = None,
            "governance_utility_credential" => without_key.governance_utility_credential = None,
            "governance_token_custody" => without_key.governance_token_custody = None,
            "governance_rewards" => without_key.governance_rewards = None,
            "governance_utility_onboarding" => without_key.governance_utility_onboarding = None,
            other => panic!("no case for {other}"),
        }
        assert_eq!(missing_key(payload.template_id(&without_key)).0, key);
        assert!(payload.template_id(&all).is_ok(), "{key} resolves");
    }
}

/// The four fixed templates name their package keys too.
#[test]
fn each_fixed_template_names_its_own_missing_package() {
    let empty = PackageConfig::default();
    let lookups: [(TemplateLookup, &str); 4] = [
        (governance_rules_template, "governance_core"),
        (self_confirmation_template, "governance_core"),
        (domain_confirmation_template, "governance_core"),
        (governable_action_interface, "governance_action"),
    ];
    for (lookup, key) in lookups {
        assert_eq!(
            missing_key(lookup(&empty)),
            (key, format!("{key} package not configured"))
        );
    }
}

/// An integrator's bare package ref still serves every template.
#[test]
fn a_bare_package_ref_serves_payloads_and_fixed_templates() {
    let bare: &dyn PackageResolver = &"#my-pkg";
    for (payload, key) in one_payload_per_package() {
        let id = payload.template_id(bare).expect("a bare ref resolves");
        assert!(
            id.to_string().starts_with("#my-pkg:"),
            "{key}: {id} should use the bare ref"
        );
    }
    assert_eq!(
        governable_action_interface(bare)
            .expect("a bare ref resolves")
            .to_string(),
        "#my-pkg:Governance.Action:GovernableAction"
    );
}

/// The value of the record field `label` in an encoded payload.
fn field_value<'a>(payload: &'a Value, label: &str) -> &'a value::Sum {
    let Some(value::Sum::Record(record)) = &payload.sum else {
        panic!("payload is not a record: {payload:?}");
    };
    record
        .fields
        .iter()
        .find(|f| f.label == label)
        .and_then(|f| f.value.as_ref())
        .and_then(|v| v.sum.as_ref())
        .unwrap_or_else(|| panic!("no field {label}"))
}

/// An empty list keeps the shape its field has on the wire: a plain list
/// stays an empty list, and an optional list becomes `None`.
#[test]
fn an_empty_contract_id_list_keeps_the_shape_of_its_field() {
    let accept = AcceptPaidCredential {
        user_service_cid: "00usc".into(),
        credential_offer_cid: "00offer".into(),
        deposit_amulet_cids: vec![],
        app_transfer_context: AppTransferContextInput {
            amulet_rules_cid: "00rules".into(),
            open_mining_round_cid: "00round".into(),
            featured_app_right_cid: None,
        },
        deposit_amount_usd: None,
    }
    .to_daml_proto()
    .expect("payload encodes");
    match field_value(&accept, "depositAmulets") {
        value::Sum::List(list) => assert!(list.elements.is_empty()),
        other => panic!("depositAmulets should be a list, got {other:?}"),
    }

    let mint = Mint {
        allocation_factory_cid: "00alloc".into(),
        instrument_id: InstrumentId {
            admin: "admin::ns".into(),
            id: "instr-1".into(),
        },
        instrument_configuration_cid: "00icc".into(),
        recipient: party("recipient"),
        amount: "1.5".parse().expect("valid decimal"),
        description: "mint it".into(),
        block_list_shard_cids: vec![],
    }
    .to_daml_proto()
    .expect("payload encodes");
    match field_value(&mint, "blockListShardCids") {
        value::Sum::Optional(optional) => assert!(optional.value.is_none()),
        other => panic!("blockListShardCids should be optional, got {other:?}"),
    }
}
