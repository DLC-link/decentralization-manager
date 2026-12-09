//! Governance confirm, execute, revoke, expire, cancel-proposal, hide and
//! unhide.
//!
//! Each of these needs ids from `GET /governance/confirmations`. The command
//! reads that list, finds the action the caller names, and builds the same
//! request bodies the web frontend sends.

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args, Subcommand};
use common::api::{GovernanceType, HideConfirmationsRequest};
use reqwest::Method;
use serde_json::{Value, json};

use super::args::PartyArg;
use super::http::{get, optional, post, to_body};
use super::parties::{canton_id, resolve_party};
use super::{Outcome, input};
use crate::api::{
    DecmanClient, DomainGovAction, GovAction, GovConfirmation, GovernanceConfirmations,
};
use crate::governance_body::{self, placeholder_action};

/// How the caller names a pending governance action.
#[derive(Clone, Debug)]
pub enum Target {
    /// An on-chain proposal, by its contract id (`core_domain`).
    Proposal(String),
    /// The action that holds this confirmation contract.
    Confirmation(String),
    /// A self-governance action (`core_self`), by its full action JSON.
    Action(Value),
    /// A self-governance action (`core_self`), by its `action_hash`.
    ActionHash(String),
}

/// A pending action found in the confirmations list.
#[derive(Clone, Copy, Debug)]
pub enum Pending<'a> {
    SelfAction(&'a GovAction),
    Domain(&'a DomainGovAction),
}

impl Pending<'_> {
    fn confirmations(&self) -> &[GovConfirmation] {
        match self {
            Self::SelfAction(action) => &action.confirmations,
            Self::Domain(domain) => &domain.confirmations,
        }
    }

    fn governance_type(&self) -> GovernanceType {
        match self {
            Self::SelfAction(_) => GovernanceType::CoreSelf,
            Self::Domain(_) => GovernanceType::CoreDomain,
        }
    }

    fn can_execute(&self) -> bool {
        match self {
            Self::SelfAction(action) => action.can_execute,
            Self::Domain(domain) => domain.can_execute,
        }
    }

    fn cannot_be_archived(&self) -> bool {
        match self {
            Self::SelfAction(action) => action.cannot_be_archived,
            Self::Domain(domain) => domain.cannot_be_archived,
        }
    }

    /// The confirmation ids for the execute call: the server's live subset,
    /// or every confirmation when an older server does not send that subset.
    fn executable_confirmation_cids(&self) -> Vec<String> {
        let executable = match self {
            Self::SelfAction(action) => action.executable_confirmation_cids.as_ref(),
            Self::Domain(domain) => domain.executable_confirmation_cids.as_ref(),
        };
        executable.cloned().unwrap_or_else(|| {
            self.confirmations()
                .iter()
                .map(|confirmation| confirmation.contract_id.clone())
                .collect()
        })
    }

    /// The `action`, `governance_type` and, for a proposal, `proposal_cid`
    /// fields every request about this action carries.
    fn action_fields(&self) -> Value {
        match self {
            Self::SelfAction(action) => json!({
                "action": action.action,
                "governance_type": "core_self",
            }),
            Self::Domain(domain) => json!({
                "action": placeholder_action(),
                "governance_type": "core_domain",
                "proposal_cid": domain.proposal_cid,
            }),
        }
    }
}

/// Proposals per page when the CLI reads every page.
const PAGE_SIZE: usize = 200;

/// Pages the CLI reads at most, so a server that always returns a cursor
/// cannot keep it busy.
const MAX_PAGES: usize = 50;

/// The full confirmations list for `party_id`, with every page of proposals.
/// The server sends 25 proposals per page by default, so an older proposal
/// is only found on a later page. Actions hidden on this node are left out.
///
/// # Errors
///
/// Returns an error if a request fails or a response does not parse.
pub fn fetch(client: &mut DecmanClient, party_id: &str) -> Result<GovernanceConfirmations> {
    read_pages(client, party_id, false)
}

/// As [`fetch`], with the actions hidden on this node, marked `hidden`.
///
/// # Errors
///
/// Returns an error if a request fails or a response does not parse.
pub fn fetch_with_hidden(
    client: &mut DecmanClient,
    party_id: &str,
) -> Result<GovernanceConfirmations> {
    read_pages(client, party_id, true)
}

fn read_pages(
    client: &mut DecmanClient,
    party_id: &str,
    include_hidden: bool,
) -> Result<GovernanceConfirmations> {
    let mut cursor: Option<String> = None;
    let mut all: Option<GovernanceConfirmations> = None;
    for page_number in 1..=MAX_PAGES {
        let mut query = vec![
            ("party_id".to_owned(), party_id.to_owned()),
            ("limit".to_owned(), PAGE_SIZE.to_string()),
        ];
        if include_hidden {
            query.push(("include_hidden".to_owned(), "true".to_owned()));
        }
        if let Some(cursor) = &cursor {
            query.push(("cursor".to_owned(), cursor.clone()));
        }
        let response = client.request(Method::GET, "/governance/confirmations", &query, None)?;
        let page: GovernanceConfirmations = serde_json::from_value(response)
            .context("failed to parse the /governance/confirmations response")?;
        cursor = page.next_cursor.clone();
        match &mut all {
            None => all = Some(page),
            Some(all) => all.domain_actions.extend(page.domain_actions),
        }
        if cursor.is_none() {
            break;
        }
        if page_number == MAX_PAGES {
            bail!(
                "the party has more than {} pending proposals; \
                 the CLI reads at most {MAX_PAGES} pages",
                MAX_PAGES * PAGE_SIZE
            );
        }
    }
    all.context("the /governance/confirmations response was empty")
}

/// The rules contract id that confirm, execute, expire and propose need.
///
/// # Errors
///
/// Returns an error if the party has no governance rules contract.
pub fn rules_contract_id(confirmations: &GovernanceConfirmations) -> Result<String> {
    confirmations
        .rules_contract_id
        .clone()
        .filter(|id| !id.is_empty())
        .context("no governance rules contract found for this party")
}

/// Find the pending action `target` names, or `None` if it is not pending.
pub fn find<'a>(
    confirmations: &'a GovernanceConfirmations,
    target: &Target,
) -> Option<Pending<'a>> {
    let has = |list: &[GovConfirmation], cid: &str| list.iter().any(|c| c.contract_id == cid);
    match target {
        Target::Proposal(cid) => confirmations
            .domain_actions
            .iter()
            .find(|domain| &domain.proposal_cid == cid)
            .map(Pending::Domain),
        Target::Action(action) => confirmations
            .actions
            .iter()
            .find(|pending| &pending.action == action)
            .map(Pending::SelfAction),
        Target::ActionHash(hash) => confirmations
            .actions
            .iter()
            .find(|pending| &pending.action_hash == hash)
            .map(Pending::SelfAction),
        Target::Confirmation(cid) => confirmations
            .actions
            .iter()
            .find(|pending| has(&pending.confirmations, cid))
            .map(Pending::SelfAction)
            .or_else(|| {
                confirmations
                    .domain_actions
                    .iter()
                    .find(|domain| has(&domain.confirmations, cid))
                    .map(Pending::Domain)
            }),
    }
}

fn require<'a>(confirmations: &'a GovernanceConfirmations, target: &Target) -> Result<Pending<'a>> {
    find(confirmations, target).with_context(|| match target {
        Target::Proposal(cid) => format!("proposal {cid} is not pending for this party"),
        Target::Confirmation(cid) => format!("no pending action holds confirmation {cid}"),
        Target::Action(_) => "the given action is not pending for this party".to_owned(),
        Target::ActionHash(hash) => format!("no pending action has the hash {hash}"),
    })
}

/// Body for `POST /governance/confirm`. A self action named by its JSON may be
/// new: confirming it is how a member starts it, so it need not be pending.
///
/// # Errors
///
/// Returns an error if a proposal or confirmation target is not pending.
pub fn confirm_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    rules_contract_id: &str,
    target: &Target,
) -> Result<Value> {
    let fields = if let Target::Action(action) = target {
        json!({"action": action, "governance_type": "core_self"})
    } else {
        require(confirmations, target)?.action_fields()
    };
    Ok(governance_body::confirm(
        party_id,
        rules_contract_id,
        &fields["action"],
        fields["governance_type"].as_str().unwrap(),
        fields.get("proposal_cid").and_then(Value::as_str),
    ))
}

/// Body for `POST /governance/execute`.
///
/// # Errors
///
/// Returns an error if the target is not pending or lacks confirmations.
pub fn execute_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    rules_contract_id: &str,
    target: &Target,
    disclosed_contracts: Value,
) -> Result<Value> {
    let pending = require(confirmations, target)?;
    if !pending.can_execute() {
        bail!(
            "not enough confirmations to execute this action yet (threshold {})",
            confirmations.threshold
        );
    }
    let fields = pending.action_fields();
    Ok(governance_body::execute(
        party_id,
        rules_contract_id,
        &fields["action"],
        fields["governance_type"].as_str().unwrap(),
        fields.get("proposal_cid").and_then(Value::as_str),
        &pending.executable_confirmation_cids(),
        disclosed_contracts,
    ))
}

/// This node's own confirmation on `pending`, matched by its member party.
fn own_confirmation<'a>(
    confirmations: &GovernanceConfirmations,
    pending: &Pending<'a>,
) -> Option<&'a GovConfirmation> {
    let member = confirmations.member_party_id.as_deref()?;
    let list: &'a [GovConfirmation] = match pending {
        Pending::SelfAction(action) => &action.confirmations,
        Pending::Domain(domain) => &domain.confirmations,
    };
    list.iter()
        .find(|confirmation| confirmation.confirming_party == member)
}

/// Body for `POST /governance/cancel`, which revokes this node's own
/// confirmation.
///
/// # Errors
///
/// Returns an error if the target is not pending or this node has not
/// confirmed it.
pub fn revoke_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    target: &Target,
) -> Result<Value> {
    let pending = require(confirmations, target)?;
    let mine = own_confirmation(confirmations, &pending)
        .context("this node has no confirmation on that action")?;
    let party_id = canton_id(party_id)?.to_string();
    let kind = match pending.governance_type() {
        GovernanceType::CoreSelf => "core_self",
        GovernanceType::CoreDomain => "core_domain",
    };
    Ok(governance_body::revoke(&party_id, &mine.contract_id, kind))
}

/// Body for `POST /governance/expire`.
///
/// # Errors
///
/// Returns an error if no pending action holds the confirmation.
pub fn expire_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    rules_contract_id: &str,
    confirmation_cid: &str,
) -> Result<Value> {
    let pending = require(
        confirmations,
        &Target::Confirmation(confirmation_cid.to_owned()),
    )?;
    let party_id = canton_id(party_id)?.to_string();
    let kind = match pending.governance_type() {
        GovernanceType::CoreSelf => "core_self",
        GovernanceType::CoreDomain => "core_domain",
    };
    Ok(governance_body::expire(
        &party_id,
        rules_contract_id,
        confirmation_cid,
        kind,
    ))
}

/// Body for `POST /governance/cancel-proposal`. It carries this node's own
/// confirmation, so the server archives it with the proposal.
///
/// # Errors
///
/// Returns an error if the proposal is not pending.
pub fn cancel_proposal_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    proposal_cid: &str,
) -> Result<Value> {
    let pending = require(confirmations, &Target::Proposal(proposal_cid.to_owned()))?;
    let mine = own_confirmation(confirmations, &pending).map(|c| c.contract_id.clone());
    let party_id = canton_id(party_id)?.to_string();
    Ok(governance_body::cancel_proposal(
        &party_id,
        proposal_cid,
        mine.as_deref(),
    ))
}

/// Body for `POST /governance/hide` or `POST /governance/unhide`: every
/// confirmation on the action.
fn confirmation_ids_body(party_id: &str, pending: &Pending<'_>) -> Result<Value> {
    to_body(&HideConfirmationsRequest {
        party_id: canton_id(party_id)?,
        confirmation_cids: pending
            .confirmations()
            .iter()
            .map(|confirmation| confirmation.contract_id.clone())
            .collect(),
    })
}

/// Body for `POST /governance/hide`, which hides the action on this node.
///
/// # Errors
///
/// Returns an error if the target is not listed, or if it can still be
/// archived.
pub fn hide_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    target: &Target,
) -> Result<Value> {
    let pending = require(confirmations, target)?;
    if !pending.cannot_be_archived() {
        bail!(
            "this action can still be archived, so it cannot be hidden. If a \
             confirmer's participant is gone for good, run `governance expire` on each \
             expired confirmation first"
        );
    }
    confirmation_ids_body(party_id, &pending)
}

/// Body for `POST /governance/unhide`, which shows the action again.
///
/// # Errors
///
/// Returns an error if the target is not listed.
pub fn unhide_body(
    confirmations: &GovernanceConfirmations,
    party_id: &str,
    target: &Target,
) -> Result<Value> {
    confirmation_ids_body(party_id, &require(confirmations, target)?)
}

/// Names one pending governance action.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).args(["proposal", "confirmation", "action"])))]
pub struct TargetArgs {
    /// Contract id of an on-chain proposal.
    #[arg(long)]
    proposal: Option<String>,
    /// Contract id of any confirmation on the action.
    #[arg(long)]
    confirmation: Option<String>,
    /// Full action JSON of a self-governance action: inline, @file, or -.
    #[arg(long)]
    action: Option<String>,
}

impl TargetArgs {
    fn target(&self) -> Result<Target> {
        match (&self.proposal, &self.confirmation, &self.action) {
            (Some(cid), _, _) => Ok(Target::Proposal(cid.clone())),
            (_, Some(cid), _) => Ok(Target::Confirmation(cid.clone())),
            (_, _, Some(action)) => Ok(Target::Action(input::read_json(action)?)),
            _ => bail!("name the action with --proposal, --confirmation, or --action"),
        }
    }
}

/// Names one governance action to hide or unhide.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).args(["proposal", "action"])))]
pub struct HideTargetArgs {
    /// Contract id of an on-chain proposal.
    #[arg(long)]
    proposal: Option<String>,
    /// The action_hash of a self-governance action, as `governance pending`
    /// shows it.
    #[arg(long, value_name = "HASH")]
    action: Option<String>,
}

impl HideTargetArgs {
    fn target(&self) -> Result<Target> {
        match (&self.proposal, &self.action) {
            (Some(cid), _) => Ok(Target::Proposal(cid.clone())),
            (_, Some(hash)) => Ok(Target::ActionHash(hash.clone())),
            _ => bail!("name the action with --proposal or --action"),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum GovernanceCommand {
    /// The governance rules: members, threshold, and timeout.
    State {
        #[command(flatten)]
        party: PartyArg,
    },
    /// Pending actions and proposals with their confirmations, one page of
    /// proposals at a time.
    Pending {
        #[command(flatten)]
        party: PartyArg,
        /// Proposals per page. The server default is 25, its maximum 200.
        #[arg(long)]
        limit: Option<usize>,
        /// The next_cursor of the previous page.
        #[arg(long)]
        cursor: Option<String>,
        /// Also list the actions hidden on this node.
        #[arg(long)]
        include_hidden: bool,
    },
    /// Proposals, one page at a time.
    Proposals {
        #[command(flatten)]
        party: PartyArg,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// The members the rules know, with their member parties.
    KnownMembers {
        #[command(flatten)]
        party: PartyArg,
    },
    /// This node's governance audit log.
    Audit {
        #[command(flatten)]
        party: PartyArg,
        #[arg(long)]
        limit: Option<i64>,
    },
    /// The governance history read from the ledger.
    ChainAudit {
        #[command(flatten)]
        party: PartyArg,
        #[arg(long)]
        limit: Option<usize>,
        /// Read from Canton now instead of the cache.
        #[arg(long)]
        refresh: bool,
    },
    /// Create a proposal. This node's confirmation is added to it.
    Propose {
        #[command(flatten)]
        party: PartyArg,
        /// The proposal JSON: inline, @file, or -.
        #[arg(long)]
        body: String,
    },
    /// Confirm a pending action, or start a self action with --action.
    Confirm {
        #[command(flatten)]
        party: PartyArg,
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Execute an action that has enough confirmations.
    Execute {
        #[command(flatten)]
        party: PartyArg,
        #[command(flatten)]
        target: TargetArgs,
        /// Disclosed contracts as a JSON array of {contract_id, blob}: inline,
        /// @file, or -.
        #[arg(long)]
        disclosed: Option<String>,
    },
    /// Revoke this node's own confirmation on an action.
    Revoke {
        #[command(flatten)]
        party: PartyArg,
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Archive a confirmation that has expired.
    Expire {
        #[command(flatten)]
        party: PartyArg,
        /// Contract id of the expired confirmation.
        #[arg(long)]
        confirmation: String,
    },
    /// Retract a proposal this node made.
    CancelProposal {
        #[command(flatten)]
        party: PartyArg,
        /// Contract id of the proposal.
        #[arg(long)]
        proposal: String,
    },
    /// Hide an action that cannot be archived, on this node only. Nothing is
    /// sent to the ledger.
    Hide {
        #[command(flatten)]
        party: PartyArg,
        #[command(flatten)]
        target: HideTargetArgs,
    },
    /// List a hidden action again.
    Unhide {
        #[command(flatten)]
        party: PartyArg,
        #[command(flatten)]
        target: HideTargetArgs,
    },
}

pub fn run_governance(client: &mut DecmanClient, command: GovernanceCommand) -> Result<Outcome> {
    match command {
        GovernanceCommand::State { party } => {
            let party = resolve_party(client, &party)?;
            get(client, "/governance/state", &[("party_id", party.id)])
        }
        GovernanceCommand::Pending {
            party,
            limit,
            cursor,
            include_hidden,
        } => {
            let party = resolve_party(client, &party)?;
            let mut query = vec![("party_id", party.id)];
            optional(&mut query, "limit", limit.map(|limit| limit.to_string()));
            optional(&mut query, "cursor", cursor);
            if include_hidden {
                query.push(("include_hidden", "true".to_owned()));
            }
            get(client, "/governance/confirmations", &query)
        }
        GovernanceCommand::Proposals {
            party,
            limit,
            cursor,
        } => {
            let party = resolve_party(client, &party)?;
            let mut query = vec![("party_id", party.id)];
            optional(&mut query, "limit", limit.map(|limit| limit.to_string()));
            optional(&mut query, "cursor", cursor);
            get(client, "/governance/proposals", &query)
        }
        GovernanceCommand::KnownMembers { party } => {
            let party = resolve_party(client, &party)?;
            get(
                client,
                "/governance/known-members",
                &[("party_id", party.id)],
            )
        }
        GovernanceCommand::Audit { party, limit } => {
            let party = resolve_party(client, &party)?;
            let mut query = vec![("party_id", party.id)];
            optional(&mut query, "limit", limit.map(|limit| limit.to_string()));
            get(client, "/governance/audit", &query)
        }
        GovernanceCommand::ChainAudit {
            party,
            limit,
            refresh,
        } => {
            let party = resolve_party(client, &party)?;
            let mut query = vec![("party_id", party.id)];
            optional(&mut query, "limit", limit.map(|limit| limit.to_string()));
            if refresh {
                query.push(("refresh", "true".to_owned()));
            }
            get(client, "/governance/chain-audit", &query)
        }
        GovernanceCommand::Propose { party, body } => {
            let proposal = input::read_json(&body)?;
            let party = resolve_party(client, &party)?;
            let rules_contract_id = rules_contract_id(&fetch(client, &party.id)?)?;
            let body = json!({
                "party_id": party.id,
                "rules_contract_id": rules_contract_id,
                "proposal": proposal,
            });
            post(client, "/governance/propose", Some(&body))
        }
        GovernanceCommand::Confirm { party, target } => {
            let target = target.target()?;
            let party = resolve_party(client, &party)?;
            let pending = fetch(client, &party.id)?;
            let rules = rules_contract_id(&pending)?;
            let body = confirm_body(&pending, &party.id, &rules, &target)?;
            post(client, "/governance/confirm", Some(&body))
        }
        GovernanceCommand::Execute {
            party,
            target,
            disclosed,
        } => {
            let target = target.target()?;
            let disclosed = match disclosed {
                Some(disclosed) => input::read_json(&disclosed)?,
                None => json!([]),
            };
            let party = resolve_party(client, &party)?;
            let pending = fetch(client, &party.id)?;
            let rules = rules_contract_id(&pending)?;
            let body = execute_body(&pending, &party.id, &rules, &target, disclosed)?;
            post(client, "/governance/execute", Some(&body))
        }
        GovernanceCommand::Revoke { party, target } => {
            let target = target.target()?;
            let party = resolve_party(client, &party)?;
            // Hiding an action only takes it off this node's list. Its
            // confirmations stay on the ledger, so they can still be archived.
            let pending = fetch_with_hidden(client, &party.id)?;
            let body = revoke_body(&pending, &party.id, &target)?;
            post(client, "/governance/cancel", Some(&body))
        }
        GovernanceCommand::Expire {
            party,
            confirmation,
        } => {
            let party = resolve_party(client, &party)?;
            let pending = fetch_with_hidden(client, &party.id)?;
            let rules = rules_contract_id(&pending)?;
            let body = expire_body(&pending, &party.id, &rules, &confirmation)?;
            post(client, "/governance/expire", Some(&body))
        }
        GovernanceCommand::CancelProposal { party, proposal } => {
            let party = resolve_party(client, &party)?;
            let pending = fetch(client, &party.id)?;
            let body = cancel_proposal_body(&pending, &party.id, &proposal)?;
            post(client, "/governance/cancel-proposal", Some(&body))
        }
        GovernanceCommand::Hide { party, target } => {
            let target = target.target()?;
            let party = resolve_party(client, &party)?;
            let pending = fetch_with_hidden(client, &party.id)?;
            let body = hide_body(&pending, &party.id, &target)?;
            post(client, "/governance/hide", Some(&body))
        }
        GovernanceCommand::Unhide { party, target } => {
            let target = target.target()?;
            let party = resolve_party(client, &party)?;
            let pending = fetch_with_hidden(client, &party.id)?;
            let body = unhide_body(&pending, &party.id, &target)?;
            post(client, "/governance/unhide", Some(&body))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEC: &str = "dec::1220dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    fn confirmations() -> GovernanceConfirmations {
        serde_json::from_value(json!({
            "threshold": 2,
            "rules_contract_id": "rules",
            "member_party_id": "me::1220",
            "actions": [{
                "action": { "type": "governance_set_threshold", "new_threshold": 2 },
                "confirmations": [
                    { "contract_id": "c-self-me", "confirming_party": "me::1220", "expires_at": 0 },
                    {
                        "contract_id": "c-self-you",
                        "confirming_party": "you::1220",
                        "expires_at": 0
                    }
                ],
                "executable_confirmation_cids": ["c-self-you"],
                "confirmation_count": 2,
                "can_execute": true
            }],
            "domain_actions": [{
                "proposal_cid": "p-1",
                "action_label": "SetupUtility",
                "confirmations": [
                    { "contract_id": "c-dom-you", "confirming_party": "you::1220", "expires_at": 0 }
                ],
                "confirmation_count": 1,
                "can_execute": false
            }]
        }))
        .unwrap()
    }

    #[test]
    fn typed_commands_preserve_party_normalization() {
        let party = DEC.to_uppercase().replace("DEC", "dec");
        let confirmations = confirmations();
        let bodies = [
            revoke_body(
                &confirmations,
                &party,
                &Target::Confirmation("c-self-you".into()),
            )
            .unwrap(),
            expire_body(&confirmations, &party, "rules", "c-dom-you").unwrap(),
            cancel_proposal_body(&confirmations, &party, "p-1").unwrap(),
        ];
        for body in bodies {
            assert_eq!(body["party_id"], DEC);
        }
    }

    #[test]
    fn confirm_on_a_proposal_sends_the_domain_placeholder() {
        // Act
        let body = confirm_body(
            &confirmations(),
            DEC,
            "rules",
            &Target::Proposal("p-1".to_owned()),
        )
        .unwrap();

        // Assert
        assert_eq!(
            body,
            json!({
                "party_id": DEC,
                "rules_contract_id": "rules",
                "action": placeholder_action(),
                "governance_type": "core_domain",
                "proposal_cid": "p-1",
            })
        );
    }

    #[test]
    fn confirm_with_a_new_action_needs_no_pending_entry() {
        // Arrange
        let action = json!({ "type": "governance_set_threshold", "new_threshold": 3 });

        // Act
        let body = confirm_body(
            &confirmations(),
            DEC,
            "rules",
            &Target::Action(action.clone()),
        )
        .unwrap();

        // Assert
        assert_eq!(body["action"], action);
        assert_eq!(body["governance_type"], "core_self");
    }

    #[test]
    fn confirm_on_an_unknown_proposal_is_an_error() {
        let result = confirm_body(
            &confirmations(),
            DEC,
            "rules",
            &Target::Proposal("missing".to_owned()),
        );
        assert!(result.is_err());
    }

    #[test]
    fn execute_by_confirmation_finds_the_self_action() {
        // Act
        let body = execute_body(
            &confirmations(),
            DEC,
            "rules",
            &Target::Confirmation("c-self-you".to_owned()),
            json!([]),
        )
        .unwrap();

        // Assert
        assert_eq!(body["governance_type"], "core_self");
        // Only the server's live subset, not every confirmation.
        assert_eq!(body["confirmation_cids"], json!(["c-self-you"]));
        assert_eq!(body["action"]["new_threshold"], 2);
        assert_eq!(body["disclosed_contracts"], json!([]));
    }

    #[test]
    fn execute_below_threshold_is_refused() {
        let error = execute_body(
            &confirmations(),
            DEC,
            "rules",
            &Target::Proposal("p-1".to_owned()),
            json!([]),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("not enough confirmations"),
            "{error}"
        );
    }

    #[test]
    fn execute_without_executable_subset_uses_every_confirmation() {
        // Arrange
        let mut confirmations = confirmations();
        confirmations.domain_actions[0].can_execute = true;

        // Act
        let body = execute_body(
            &confirmations,
            DEC,
            "rules",
            &Target::Proposal("p-1".to_owned()),
            json!([]),
        )
        .unwrap();

        // Assert
        assert_eq!(body["confirmation_cids"], json!(["c-dom-you"]));
        assert_eq!(body["proposal_cid"], "p-1");
    }

    #[test]
    fn revoke_picks_this_nodes_confirmation() {
        // Act
        let body = revoke_body(
            &confirmations(),
            DEC,
            &Target::Confirmation("c-self-you".to_owned()),
        )
        .unwrap();

        // Assert
        assert_eq!(body["confirmation_cid"], "c-self-me");
        assert_eq!(body["governance_type"], "core_self");
    }

    #[test]
    fn revoke_without_own_confirmation_is_an_error() {
        let result = revoke_body(&confirmations(), DEC, &Target::Proposal("p-1".to_owned()));
        assert!(result.is_err());
    }

    #[test]
    fn expire_takes_the_type_of_the_action_holding_the_confirmation() {
        // Act
        let body = expire_body(&confirmations(), DEC, "rules", "c-dom-you").unwrap();

        // Assert
        assert_eq!(body["governance_type"], "core_domain");
    }

    #[test]
    fn cancel_proposal_without_own_confirmation_sends_null() {
        // Act
        let body = cancel_proposal_body(&confirmations(), DEC, "p-1").unwrap();

        // Assert
        assert_eq!(body["confirmation_cid"], Value::Null);
        assert_eq!(body["proposal_cid"], "p-1");
    }

    /// A self action and an orphaned proposal that cannot be archived, and a
    /// live proposal that can.
    fn stuck_confirmations() -> GovernanceConfirmations {
        serde_json::from_value(json!({
            "threshold": 2,
            "rules_contract_id": "rules",
            "actions": [{
                "action_hash": "h-stuck",
                "action": { "type": "governance_set_threshold", "new_threshold": 2 },
                "confirmations": [
                    { "contract_id": "c-a", "confirming_party": "gone::1220", "expires_at": 1 },
                    { "contract_id": "c-b", "confirming_party": "gone::1220", "expires_at": 2 }
                ],
                "cannot_be_archived": true
            }],
            "domain_actions": [
                {
                    "proposal_cid": "p-orphan",
                    "confirmations": [
                        { "contract_id": "c-d", "confirming_party": "gone::1220", "expires_at": 1 }
                    ],
                    "orphaned": true,
                    "cannot_be_archived": true
                },
                {
                    "proposal_cid": "p-live",
                    "confirmations": [
                        { "contract_id": "c-e", "confirming_party": "gone::1220", "expires_at": 1 }
                    ]
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn hide_takes_every_confirmation_of_the_action() {
        // Act
        let by_hash = hide_body(
            &stuck_confirmations(),
            DEC,
            &Target::ActionHash("h-stuck".to_owned()),
        )
        .unwrap();
        let by_proposal = hide_body(
            &stuck_confirmations(),
            DEC,
            &Target::Proposal("p-orphan".to_owned()),
        )
        .unwrap();

        // Assert
        assert_eq!(
            by_hash,
            json!({ "party_id": DEC, "confirmation_cids": ["c-a", "c-b"] })
        );
        assert_eq!(by_proposal["confirmation_cids"], json!(["c-d"]));
    }

    #[test]
    fn hide_refuses_an_action_that_can_still_be_archived() {
        for (confirmations, target) in [
            (stuck_confirmations(), Target::Proposal("p-live".to_owned())),
            (confirmations(), Target::Proposal("p-1".to_owned())),
        ] {
            let error = hide_body(&confirmations, DEC, &target).unwrap_err();
            assert!(
                error.to_string().contains("can still be archived"),
                "{error}"
            );
            assert!(
                error.to_string().contains("run `governance expire`"),
                "{error}"
            );
        }
    }

    #[test]
    fn unhide_takes_every_confirmation_of_the_action() {
        // Act
        let body = unhide_body(
            &stuck_confirmations(),
            DEC,
            &Target::ActionHash("h-stuck".to_owned()),
        )
        .unwrap();

        // Assert
        assert_eq!(body["confirmation_cids"], json!(["c-a", "c-b"]));
    }

    #[test]
    fn an_unknown_action_hash_is_an_error() {
        let error = unhide_body(
            &stuck_confirmations(),
            DEC,
            &Target::ActionHash("h-missing".to_owned()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("h-missing"), "{error}");
    }
}
