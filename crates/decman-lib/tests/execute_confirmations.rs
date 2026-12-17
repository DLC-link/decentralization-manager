//! Pins how the two execute builders encode the confirmations they spend:
//! a `[ContractId]` list, in the order the caller gives.
//!
//! Everything here goes through the public API only.

use decman_lib::CantonId;
use decman_lib::canton_proto_rs::com::daml::ledger::api::v2::{
    Commands, List, Value, command, value,
};
use decman_lib::catalog::action::ActionType;
use decman_lib::catalog::commands::{build_execute_proposal, build_execute_self_action};
use decman_lib::framework::TemplateId;

fn party(prefix: &str) -> CantonId {
    let namespace = "1220c4010d6883f367c7f45d55b2449501620130f9b21e96379f17dea455ac7a5892";
    CantonId::parse(&format!("{prefix}::{namespace}")).expect("valid canton id")
}

fn rules() -> TemplateId {
    TemplateId::new("#governance-core-v1", "Governance.Rules", "GovernanceRules")
}

/// The `confirmations` field of the single exercise in `commands`.
fn confirmations(commands: &Commands) -> Value {
    let [cmd] = commands.commands.as_slice() else {
        panic!("expected one command, got {}", commands.commands.len())
    };
    let Some(command::Command::Exercise(exercise)) = &cmd.command else {
        panic!("expected an exercise")
    };
    let Some(value::Sum::Record(record)) = exercise
        .choice_argument
        .as_ref()
        .and_then(|argument| argument.sum.as_ref())
    else {
        panic!("expected a record argument")
    };
    record
        .fields
        .iter()
        .find(|field| field.label == "confirmations")
        .and_then(|field| field.value.clone())
        .expect("argument has a confirmations field")
}

/// A `[ContractId]` list value holding `cids`, built by hand.
fn contract_id_list(cids: &[&str]) -> Value {
    Value {
        sum: Some(value::Sum::List(List {
            elements: cids
                .iter()
                .map(|cid| Value {
                    sum: Some(value::Sum::ContractId((*cid).to_string())),
                })
                .collect(),
        })),
    }
}

#[test]
fn execute_proposal_lists_each_confirmation_in_order() {
    let cids = ["00conf-b".to_string(), "00conf-a".to_string()];
    let commands = build_execute_proposal(
        &rules(),
        "00rules",
        &party("member"),
        &party("gov"),
        "00prop",
        &cids,
        vec![],
        "cmd-1".into(),
    );
    assert_eq!(
        confirmations(&commands),
        contract_id_list(&["00conf-b", "00conf-a"])
    );
}

#[test]
fn execute_self_action_lists_each_confirmation_in_order() {
    let cids = [
        "00conf-2".to_string(),
        "00conf-1".to_string(),
        "00conf-3".to_string(),
    ];
    let commands = build_execute_self_action(
        &rules(),
        "00rules",
        &party("member"),
        &party("gov"),
        &ActionType::GovernanceSetThreshold { new_threshold: 2 },
        &cids,
        vec![],
        "cmd-2".into(),
    )
    .expect("commands build");
    assert_eq!(
        confirmations(&commands),
        contract_id_list(&["00conf-2", "00conf-1", "00conf-3"])
    );
}

#[test]
fn execute_with_no_confirmations_sends_an_empty_list() {
    let commands = build_execute_proposal(
        &rules(),
        "00rules",
        &party("member"),
        &party("gov"),
        "00prop",
        &[],
        vec![],
        "cmd-3".into(),
    );
    assert_eq!(confirmations(&commands), contract_id_list(&[]));
}
