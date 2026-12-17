//! Pins the error text `ActionType::from_cbtc_proto` gives for a malformed
//! nested action. decman shows this text when it cannot read a CBTC
//! confirmation, so a decoder split must keep each message and the order of
//! the checks that produce it.
//!
//! The inputs are hand-written CBTC wire values, built only through the
//! public encode helpers.

use decman_lib::Error;
use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::{RecordField, Value};
use decman_lib::catalog::action::ActionType;
use decman_lib::framework::encode::{
    field, make_contract_id, make_int64, make_list, make_party, make_record, make_text,
    make_variant,
};

/// A valid party id, for the fields a case does not break.
const PARTY: &str = "op::1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";

/// The CBTC form: the family variant wraps the action variant, which wraps
/// `payload`.
fn nested(family: &str, constructor: &str, payload: Value) -> Value {
    make_variant(family, make_variant(constructor, payload))
}

fn nested_record(family: &str, constructor: &str, fields: Vec<RecordField>) -> Value {
    nested(family, constructor, make_record(fields))
}

/// The decode error message for `value`, or a panic for any other outcome.
fn decode_error(value: &Value) -> String {
    match ActionType::from_cbtc_proto(value) {
        Err(Error::Decode { message, .. }) => message,
        other => panic!("expected a decode error, got {other:?}"),
    }
}

/// Every constructor of every family, so each decoder is reached.
const CONSTRUCTORS: [(&str, &str); 10] = [
    ("GovernanceAction", "Governance_AddMemberAndSetThreshold"),
    ("GovernanceAction", "Governance_RemoveMemberAndSetThreshold"),
    ("GovernanceAction", "Governance_SetThreshold"),
    (
        "GovernanceAction",
        "Governance_SetActionConfirmationTimeout",
    ),
    (
        "UtilityOnboardingAction",
        "UtilityOnboarding_CreateProviderServiceRequest",
    ),
    (
        "UtilityOnboardingAction",
        "UtilityOnboarding_CreateUserServiceRequest",
    ),
    ("UtilityOnboardingAction", "UtilityOnboarding_SetupUtility"),
    (
        "UtilityOnboardingAction",
        "UtilityOnboarding_AcceptHolderServiceRequest",
    ),
    ("CredentialAction", "Credential_OfferFreeCredential"),
    ("CredentialAction", "Credential_AcceptFreeCredential"),
];

/// A nested action whose payload is not a record fails on the record, for
/// every constructor and also for a constructor no family knows. The record
/// is read before the constructor is matched.
#[test]
fn a_nested_payload_that_is_not_a_record_fails_before_the_constructor_match() {
    for (family, constructor) in CONSTRUCTORS {
        assert_eq!(
            decode_error(&nested(family, constructor, make_text("x"))),
            "Expected Record value",
            "{family}/{constructor}"
        );
    }
    for family in [
        "GovernanceAction",
        "UtilityOnboardingAction",
        "CredentialAction",
    ] {
        assert_eq!(
            decode_error(&nested(family, "Bogus", make_int64(1))),
            "Expected Record value",
            "{family}/Bogus"
        );
    }
    assert_eq!(
        decode_error(&make_variant("DevNetFeatureAppAction", make_text("x"))),
        "Expected Record value"
    );
}

/// An empty record names the first field each decoder reads. The credential
/// offer reads `claims` before any other field.
#[test]
fn an_empty_record_names_the_first_field_each_constructor_reads() {
    let first_field = [
        "member",
        "member",
        "newThreshold",
        "newActionConfirmationTimeout",
        "operator",
        "operator",
        "operator",
        "operator",
        "claims",
        "operator",
    ];
    for ((family, constructor), label) in CONSTRUCTORS.into_iter().zip(first_field) {
        assert_eq!(
            decode_error(&nested_record(family, constructor, vec![])),
            format!("Missing field: {label}"),
            "{family}/{constructor}"
        );
    }
    assert_eq!(
        decode_error(&make_variant("DevNetFeatureAppAction", make_record(vec![]))),
        "Missing field: amuletRulesCid"
    );
}

/// With the first fields present, the decoder goes on to name the next one
/// that is missing, in field order.
#[test]
fn a_partial_record_names_the_next_missing_field_in_order() {
    let cases = [
        (
            nested_record(
                "GovernanceAction",
                "Governance_AddMemberAndSetThreshold",
                vec![field("member", make_party(PARTY))],
            ),
            "Missing field: newThreshold",
        ),
        (
            nested_record(
                "UtilityOnboardingAction",
                "UtilityOnboarding_SetupUtility",
                vec![
                    field("operator", make_party(PARTY)),
                    field("providerServiceCid", make_contract_id("00psc")),
                ],
            ),
            "Missing field: userServiceCid",
        ),
        (
            nested_record(
                "UtilityOnboardingAction",
                "UtilityOnboarding_AcceptHolderServiceRequest",
                vec![
                    field("operator", make_party(PARTY)),
                    field("providerServiceCid", make_contract_id("00psc")),
                    field("holderServiceRequestCid", make_contract_id("00hsr")),
                ],
            ),
            "Missing field: holder",
        ),
        (
            nested_record(
                "CredentialAction",
                "Credential_OfferFreeCredential",
                vec![
                    field("claims", make_list(vec![])),
                    field("operator", make_party(PARTY)),
                    field("userServiceCid", make_contract_id("00usc")),
                    field("holder", make_party(PARTY)),
                    field("id", make_text("cred-1")),
                ],
            ),
            "Missing field: description",
        ),
        (
            nested_record(
                "CredentialAction",
                "Credential_AcceptFreeCredential",
                vec![
                    field("operator", make_party(PARTY)),
                    field("userServiceCid", make_contract_id("00usc")),
                ],
            ),
            "Missing field: credentialOfferCid",
        ),
    ];
    for (value, expected) in cases {
        assert_eq!(decode_error(&value), expected);
    }
}

/// A field of the wrong type gives the message of the extractor that reads
/// it.
#[test]
fn a_field_of_the_wrong_type_names_the_type_it_expected() {
    let cases = [
        (
            nested_record(
                "GovernanceAction",
                "Governance_SetThreshold",
                vec![field("newThreshold", make_text("2"))],
            ),
            "Expected Int64 value".to_string(),
        ),
        (
            nested_record(
                "GovernanceAction",
                "Governance_SetActionConfirmationTimeout",
                vec![field("newActionConfirmationTimeout", make_int64(60))],
            ),
            "Expected Record value".to_string(),
        ),
        (
            nested_record(
                "GovernanceAction",
                "Governance_RemoveMemberAndSetThreshold",
                vec![
                    field("member", make_party("nope")),
                    field("newThreshold", make_int64(1)),
                ],
            ),
            "invalid party id `nope`".to_string(),
        ),
        (
            nested_record(
                "UtilityOnboardingAction",
                "UtilityOnboarding_SetupUtility",
                vec![
                    field("operator", make_party(PARTY)),
                    field("providerServiceCid", make_text("00psc")),
                    field("userServiceCid", make_contract_id("00usc")),
                ],
            ),
            "Expected ContractId value".to_string(),
        ),
        (
            nested_record(
                "CredentialAction",
                "Credential_OfferFreeCredential",
                vec![field("claims", make_text("not a list"))],
            ),
            "Expected List value".to_string(),
        ),
        (
            nested_record(
                "CredentialAction",
                "Credential_OfferFreeCredential",
                vec![field(
                    "claims",
                    make_list(vec![make_record(vec![field("subject", make_text("s"))])]),
                )],
            ),
            "Missing field: property".to_string(),
        ),
        (
            nested_record(
                "CredentialAction",
                "Credential_AcceptFreeCredential",
                vec![
                    field("operator", make_party(PARTY)),
                    field("userServiceCid", make_contract_id("00usc")),
                    field("credentialOfferCid", make_party(PARTY)),
                ],
            ),
            "Expected ContractId value".to_string(),
        ),
    ];
    for (value, expected) in cases {
        assert_eq!(decode_error(&value), expected);
    }
}
