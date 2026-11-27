//! The operator's policy for automatic mode.
//!
//! A proposal passes when it passes every rule that is set. With no rule set,
//! automatic mode approves every valid proposal. Evaluation is pure: the
//! caller reads the counts from the database and hands them in.

use std::fmt;

use common::api::{HostingApprovalConfig, HostingRequestDetails};

/// One policy rule, as a decision row names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    AllowedOwners,
    AllowedCohosts,
    MinHosts,
    MaxParties,
    MaxApprovalsPerDay,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllowedOwners => "allowed_owners",
            Self::AllowedCohosts => "allowed_cohosts",
            Self::MinHosts => "min_hosts",
            Self::MaxParties => "max_parties",
            Self::MaxApprovalsPerDay => "max_approvals_per_day",
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The label a decision row carries when no rule is set.
pub const NO_RULE_SET: &str = "no_rule_set";

/// What the policy reads besides the proposal.
pub struct PolicyInput<'a> {
    pub this_participant: &'a str,
    pub details: &'a HostingRequestDetails,
    /// Parties this node already approved or hosts through hosting approval.
    pub approved_parties: u64,
    /// Automatic approvals in the last 24 hours.
    pub approvals_last_day: u64,
}

/// The result of the policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every rule that is set passed. `matched` lists them, and is empty when
    /// no rule is set.
    Pass { matched: Vec<Rule> },
    /// `rule` failed, for `reason`.
    Fail { rule: Rule, reason: String },
}

impl Verdict {
    /// The rule label a decision row records.
    pub fn rule_label(&self) -> String {
        match self {
            Self::Pass { matched } if matched.is_empty() => NO_RULE_SET.to_string(),
            Self::Pass { matched } => matched
                .iter()
                .map(|rule| rule.as_str())
                .collect::<Vec<_>>()
                .join(","),
            Self::Fail { rule, .. } => rule.to_string(),
        }
    }
}

/// Evaluate every rule that `config` sets, in a fixed order, and stop at the
/// first that fails.
pub fn evaluate(config: &HostingApprovalConfig, input: &PolicyInput<'_>) -> Verdict {
    let details = input.details;
    let mut matched = Vec::new();

    if !config.allowed_owners.is_empty() {
        if let Some(owner) = details
            .owners
            .iter()
            .find(|owner| !config.allowed_owners.contains(owner))
        {
            return Verdict::Fail {
                rule: Rule::AllowedOwners,
                reason: format!("the owner {owner} is not in the allowed owners"),
            };
        }
        matched.push(Rule::AllowedOwners);
    }

    if !config.allowed_cohosts.is_empty() {
        if let Some(host) = details
            .hosts
            .iter()
            .map(|host| &host.participant_uid)
            .filter(|uid| *uid != input.this_participant)
            .find(|uid| !config.allowed_cohosts.contains(uid))
        {
            return Verdict::Fail {
                rule: Rule::AllowedCohosts,
                reason: format!("the host {host} is not in the allowed co-hosts"),
            };
        }
        matched.push(Rule::AllowedCohosts);
    }

    if let Some(min) = config.min_hosts {
        let hosts = details.hosts.len();
        if hosts < min as usize {
            return Verdict::Fail {
                rule: Rule::MinHosts,
                reason: format!("the party has {hosts} hosts, fewer than the minimum of {min}"),
            };
        }
        matched.push(Rule::MinHosts);
    }

    if let Some(max) = config.max_parties {
        if input.approved_parties >= u64::from(max) {
            return Verdict::Fail {
                rule: Rule::MaxParties,
                reason: format!(
                    "this node already hosts {count} approved parties, and the limit is {max}",
                    count = input.approved_parties
                ),
            };
        }
        matched.push(Rule::MaxParties);
    }

    if let Some(max) = config.max_approvals_per_day {
        if input.approvals_last_day >= u64::from(max) {
            return Verdict::Fail {
                rule: Rule::MaxApprovalsPerDay,
                reason: format!(
                    "this node approved {count} proposals automatically in the last 24 hours, \
                     and the limit is {max}",
                    count = input.approvals_last_day
                ),
            };
        }
        matched.push(Rule::MaxApprovalsPerDay);
    }

    Verdict::Pass { matched }
}

#[cfg(test)]
mod tests {
    use common::{api::ExternalPartyHost, types::Permission};

    use super::*;

    const ME: &str = "participant-1::1220aa";
    const OTHER: &str = "participant-2::1220bb";
    const OWNER_A: &str = "1220e1";
    const OWNER_B: &str = "1220e2";

    fn host(uid: &str) -> ExternalPartyHost {
        ExternalPartyHost {
            participant_uid: uid.to_string(),
            permission: Permission::Confirmation,
        }
    }

    fn details() -> HostingRequestDetails {
        HostingRequestDetails {
            party_id: "dapp-party::1220dd".to_string(),
            serial: 1,
            owners: vec![OWNER_A.to_string(), OWNER_B.to_string()],
            owner_threshold: 2,
            owner_signatures: vec![OWNER_A.to_string(), OWNER_B.to_string()],
            hosts: vec![host(ME), host(OTHER)],
            confirmation_threshold: 1,
            signing_keys: vec!["1220k1".to_string()],
            signing_threshold: 1,
            warning: None,
        }
    }

    fn evaluate_with(config: &HostingApprovalConfig, parties: u64, approvals: u64) -> Verdict {
        evaluate(
            config,
            &PolicyInput {
                this_participant: ME,
                details: &details(),
                approved_parties: parties,
                approvals_last_day: approvals,
            },
        )
    }

    fn failed_rule(verdict: Verdict) -> Rule {
        match verdict {
            Verdict::Fail { rule, .. } => rule,
            pass => panic!("expected a failed rule, got {pass:?}"),
        }
    }

    /// The open default: with no rule set, every valid proposal passes.
    #[test]
    fn no_rule_set_passes_everything() {
        let verdict = evaluate_with(&HostingApprovalConfig::default(), 1000, 1000);
        assert_eq!(verdict, Verdict::Pass { matched: vec![] });
        assert_eq!(verdict.rule_label(), NO_RULE_SET);
    }

    #[test]
    fn allowed_owners_needs_every_owner_in_the_list() {
        let mut config = HostingApprovalConfig {
            allowed_owners: vec![OWNER_A.to_string(), OWNER_B.to_string(), "1220e3".into()],
            ..Default::default()
        };
        assert_eq!(
            evaluate_with(&config, 0, 0),
            Verdict::Pass {
                matched: vec![Rule::AllowedOwners]
            }
        );

        config.allowed_owners = vec![OWNER_A.to_string()];
        let verdict = evaluate_with(&config, 0, 0);
        assert_eq!(verdict.rule_label(), "allowed_owners");
        let Verdict::Fail { reason, .. } = verdict else {
            panic!("an owner outside the list must fail");
        };
        assert!(reason.contains(OWNER_B), "{reason}");
    }

    /// This node is a host too, and needs no place in its own list.
    #[test]
    fn allowed_cohosts_needs_every_other_host_in_the_list() {
        let mut config = HostingApprovalConfig {
            allowed_cohosts: vec![OTHER.to_string()],
            ..Default::default()
        };
        assert_eq!(
            evaluate_with(&config, 0, 0),
            Verdict::Pass {
                matched: vec![Rule::AllowedCohosts]
            }
        );

        config.allowed_cohosts = vec!["participant-3::1220cc".to_string()];
        assert_eq!(
            failed_rule(evaluate_with(&config, 0, 0)),
            Rule::AllowedCohosts
        );
    }

    #[test]
    fn min_hosts_counts_every_host() {
        let mut config = HostingApprovalConfig {
            min_hosts: Some(2),
            ..Default::default()
        };
        assert!(matches!(evaluate_with(&config, 0, 0), Verdict::Pass { .. }));

        config.min_hosts = Some(3);
        assert_eq!(failed_rule(evaluate_with(&config, 0, 0)), Rule::MinHosts);
    }

    /// The node must host fewer approved parties than the limit.
    #[test]
    fn max_parties_is_an_exclusive_limit() {
        let config = HostingApprovalConfig {
            max_parties: Some(5),
            ..Default::default()
        };
        assert!(matches!(evaluate_with(&config, 4, 0), Verdict::Pass { .. }));
        assert_eq!(failed_rule(evaluate_with(&config, 5, 0)), Rule::MaxParties);
    }

    #[test]
    fn max_approvals_per_day_limits_the_rate() {
        let config = HostingApprovalConfig {
            max_approvals_per_day: Some(3),
            ..Default::default()
        };
        assert!(matches!(evaluate_with(&config, 0, 2), Verdict::Pass { .. }));
        assert_eq!(
            failed_rule(evaluate_with(&config, 0, 3)),
            Rule::MaxApprovalsPerDay
        );
    }

    #[test]
    fn every_rule_set_must_pass_and_all_are_named() {
        let config = HostingApprovalConfig {
            allowed_owners: vec![OWNER_A.to_string(), OWNER_B.to_string()],
            allowed_cohosts: vec![OTHER.to_string()],
            min_hosts: Some(2),
            max_parties: Some(10),
            max_approvals_per_day: Some(10),
            ..Default::default()
        };
        let verdict = evaluate_with(&config, 0, 0);
        assert_eq!(
            verdict.rule_label(),
            "allowed_owners,allowed_cohosts,min_hosts,max_parties,max_approvals_per_day"
        );
        assert_eq!(failed_rule(evaluate_with(&config, 10, 0)), Rule::MaxParties);
    }
}
