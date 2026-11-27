//! The hosting-approval background task.
//!
//! Each pass reads the operator's mode first. In off mode it reads nothing
//! else. Otherwise it lists every `PartyToParticipant` proposal that names
//! this participant, checks each new one, and decides it: manual mode queues
//! it for an operator, and automatic mode signs it when it passes the policy.
//! The pass then follows each signed proposal until the party is active here.
//!
//! A request moves out of `waiting` once, through a conditional update, so a
//! restart or an operator acting at the same moment cannot sign it twice.
//!
//! The operator's approve and decline actions live here too, so the task and
//! the endpoints share one set of state moves.

use std::{collections::HashSet, sync::LazyLock, time::Duration};

use actix_web::web;
use common::api::{
    HostingApprovalConfig, HostingApprovalMode, HostingRequestDetails,
    HostingRequestState as State, OnPolicyFail,
};
use prometheus::{IntCounterVec, IntGaugeVec};
use sqlx::SqlitePool;

use super::AppState;
use crate::{
    config::NodeConfig,
    error::Result,
    utils,
    workflow::{
        external_party::steps::{HostOnboardingStatus, host_onboarding_status},
        hosting_approval::{
            checks::Outcome,
            db::{
                self, DAY_SECS, DECIDED_BY_POLICY, Decision, HostingRequestRow, NewDecision,
                NewRequest,
            },
            inspect,
            policy::{self, PolicyInput, Verdict},
        },
        topology::{self, ListedProposal},
    },
};

static PASSES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        "decman_hosting_approval_pass_total",
        "Passes of the hosting-approval task. off means the mode was off and nothing was read; error means a read or a write failed during the pass.",
        &["outcome"]
    )
    .expect("metric name is a unique literal")
});

static DECISIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        "decman_hosting_approval_decisions_total",
        "Hosting decisions this node recorded. failed means the signature an approval asked for did not go through.",
        &["decision", "decided_by", "result"]
    )
    .expect("metric name is a unique literal")
});

static REQUESTS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    prometheus::register_int_gauge_vec!(
        "decman_hosting_requests",
        "Hosting requests in each state at the end of the last pass that read them.",
        &["state"]
    )
    .expect("metric name is a unique literal")
});

/// How one pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassOutcome {
    Off,
    Ok,
    Error,
}

impl PassOutcome {
    const ALL: [Self; 3] = [Self::Off, Self::Ok, Self::Error];

    fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

/// Registers every family at startup and exports each pass outcome at zero.
pub(crate) fn register_metrics() {
    LazyLock::force(&DECISIONS);
    for outcome in PassOutcome::ALL {
        PASSES.with_label_values(&[outcome.label()]).inc_by(0);
    }
    for state in State::ALL {
        REQUESTS.with_label_values(&[state.as_str()]).set(0);
    }
}

/// Runs one pass per `hosting_approval_interval_secs`, and counts each.
pub(crate) async fn run_hosting_approval(data: web::Data<AppState>) {
    let secs = data.config.hosting_approval_interval_secs.max(1);
    let mut interval = tokio::time::interval(Duration::from_secs(secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let outcome = match pass(&data.config, &data.db).await {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "hosting approval: the pass failed"
                );
                PassOutcome::Error
            }
        };
        PASSES.with_label_values(&[outcome.label()]).inc();
    }
}

/// One pass of the task.
///
/// # Errors
/// Returns an error if the settings, the listing or the settling of the
/// stored requests fails. A failure on one proposal is logged and counted in
/// the outcome, and the pass goes on with the next.
pub(crate) async fn pass(config: &NodeConfig, db: &SqlitePool) -> Result<PassOutcome> {
    let settings = db::read_settings(db).await?.config;
    if settings.mode == HostingApprovalMode::Off {
        return Ok(PassOutcome::Off);
    }
    let synchronizer_id = utils::get_synchronizer_id(config).await?;
    let me = config.participant_id().to_string();
    let listed = topology::list_hosting_proposals(config, &synchronizer_id, &me).await?;

    let context = Context {
        config,
        db,
        settings: &settings,
        synchronizer_id: &synchronizer_id,
        me: &me,
    };
    let mut outcome = PassOutcome::Ok;
    let mut present = HashSet::with_capacity(listed.len());
    for proposal in &listed {
        let hash = hex::encode(&proposal.transaction_hash);
        present.insert(hash.clone());
        if let Err(error) = context.consider(proposal, &hash).await {
            tracing::warn!(
                party_id = %proposal.mapping.party,
                transaction_hash = %hash,
                error = format!("{error:#}"),
                "hosting approval: a proposal could not be decided"
            );
            outcome = PassOutcome::Error;
        }
    }
    db::settle_missing(db, &present).await?;
    if !context.follow(&present).await? {
        outcome = PassOutcome::Error;
    }
    report_states(db).await?;
    Ok(outcome)
}

async fn report_states(db: &SqlitePool) -> Result {
    let counts = db::count_by_state(db).await?;
    for state in State::ALL {
        let count = counts
            .iter()
            .find(|(counted, _)| *counted == state)
            .map_or(0, |(_, count)| *count);
        REQUESTS
            .with_label_values(&[state.as_str()])
            .set(i64::try_from(count).unwrap_or(i64::MAX));
    }
    Ok(())
}

/// What one pass reads through.
struct Context<'a> {
    config: &'a NodeConfig,
    db: &'a SqlitePool,
    settings: &'a HostingApprovalConfig,
    synchronizer_id: &'a str,
    me: &'a str,
}

impl Context<'_> {
    /// Check and decide one listed proposal. A request already decided is
    /// not read again; only a new one or a waiting one is.
    async fn consider(&self, proposal: &ListedProposal, hash: &str) -> Result {
        let existing = db::get_request(self.db, hash).await?;
        if existing
            .as_ref()
            .is_some_and(|row| row.state != State::Waiting)
        {
            return Ok(());
        }
        let Some(checked) = inspect(self.config, self.synchronizer_id, self.me, proposal).await?
        else {
            return Ok(());
        };
        let seen = existing.is_some();
        match checked.outcome {
            Outcome::Invalid(reason) => {
                if self
                    .store(hash, seen, &checked.details, &reason, State::Invalid)
                    .await?
                {
                    tracing::info!(
                        party_id = %checked.details.party_id,
                        transaction_hash = %hash,
                        reason = %reason,
                        "hosting approval: a proposal failed a check and will not be signed"
                    );
                }
            }
            Outcome::Waiting(reason) => {
                self.store(hash, seen, &checked.details, &reason, State::Waiting)
                    .await?;
            }
            Outcome::Valid => self.decide(proposal, hash, seen, &checked.details).await?,
        }
        Ok(())
    }

    /// Insert a new request, or move a waiting one. Returns whether the row
    /// now holds `state` because of this call.
    async fn store(
        &self,
        hash: &str,
        seen: bool,
        details: &HostingRequestDetails,
        check_result: &str,
        state: State,
    ) -> Result<bool> {
        if seen {
            db::transition(
                self.db,
                hash,
                &[State::Waiting],
                state,
                check_result,
                Some(details),
            )
            .await
        } else {
            db::insert_request(
                self.db,
                &NewRequest {
                    transaction_hash: hash,
                    details,
                    check_result,
                    state,
                },
            )
            .await
        }
    }

    async fn decide(
        &self,
        proposal: &ListedProposal,
        hash: &str,
        seen: bool,
        details: &HostingRequestDetails,
    ) -> Result {
        if self.settings.mode == HostingApprovalMode::Manual {
            let moved = self
                .store(hash, seen, details, QUEUED_FOR_OPERATOR, State::Queued)
                .await?;
            if moved {
                self.record(hash, details, Decision::Queue, "manual", None)
                    .await?;
            }
            return Ok(());
        }

        let verdict = policy::evaluate(
            self.settings,
            &PolicyInput {
                this_participant: self.me,
                details,
                approved_parties: db::approved_party_count(self.db).await?,
                approvals_last_day: db::automatic_approvals_since(
                    self.db,
                    db::now_secs() - DAY_SECS,
                )
                .await?,
            },
        );
        let rule = verdict.rule_label();
        match verdict {
            Verdict::Pass { .. } => self.sign(proposal, hash, seen, details, &rule).await,
            Verdict::Fail { reason, .. } => {
                let (state, decision, check_result) = match self.settings.on_policy_fail {
                    OnPolicyFail::Manual => (
                        State::Queued,
                        Decision::Queue,
                        format!(
                            "The policy rule {rule} failed: {reason}. Waiting for an operator."
                        ),
                    ),
                    OnPolicyFail::Ignore => (
                        State::Ignored,
                        Decision::Ignore,
                        format!("The policy rule {rule} failed: {reason}. Ignored."),
                    ),
                };
                if self
                    .store(hash, seen, details, &check_result, state)
                    .await?
                {
                    self.record(hash, details, decision, &rule, None).await?;
                }
                Ok(())
            }
        }
    }

    /// Claim the request and sign it. A failed signature returns it to
    /// `waiting`, so the next pass checks it and tries again.
    async fn sign(
        &self,
        proposal: &ListedProposal,
        hash: &str,
        seen: bool,
        details: &HostingRequestDetails,
        rule: &str,
    ) -> Result {
        if !self
            .store(hash, seen, details, SIGNED_BY_POLICY, State::Approved)
            .await?
        {
            return Ok(());
        }
        match topology::authorize_by_hash(
            self.config,
            self.synchronizer_id,
            &proposal.transaction_hash,
            "hosting approval",
        )
        .await
        {
            Ok(_) => {
                tracing::info!(
                    party_id = %details.party_id,
                    transaction_hash = %hash,
                    rule,
                    "hosting approval: signed a proposal under the policy"
                );
                self.record(hash, details, Decision::Approve, rule, None)
                    .await
            }
            Err(error) => {
                let error = format!("{error:#}");
                tracing::warn!(
                    party_id = %details.party_id,
                    transaction_hash = %hash,
                    error = %error,
                    "hosting approval: the signature failed; the next pass tries again"
                );
                db::transition(
                    self.db,
                    hash,
                    &[State::Approved],
                    State::Waiting,
                    &format!("The signature failed: {error}. The next pass tries again."),
                    None,
                )
                .await?;
                self.record(hash, details, Decision::Approve, rule, Some(&error))
                    .await
            }
        }
    }

    async fn record(
        &self,
        hash: &str,
        details: &HostingRequestDetails,
        decision: Decision,
        rule: &str,
        error: Option<&str>,
    ) -> Result {
        record_decision(
            self.db,
            &NewDecision {
                decided_at: db::now_secs(),
                transaction_hash: hash,
                party_id: &details.party_id,
                mode: self.settings.mode,
                decision,
                rule,
                decided_by: DECIDED_BY_POLICY,
                error,
            },
        )
        .await
    }

    /// Read each signed request's party until it is active here. Returns
    /// whether every read succeeded.
    async fn follow(&self, present: &HashSet<String>) -> Result<bool> {
        let mut all_read = true;
        for row in db::requests_in(self.db, &[State::Approved]).await? {
            match host_onboarding_status(self.config, &row.party_id).await {
                Ok(HostOnboardingStatus::Hosted) => {
                    if self.settle(&row, State::Active, ACTIVE_HERE).await? {
                        tracing::info!(
                            party_id = %row.party_id,
                            transaction_hash = %row.transaction_hash,
                            "hosting approval: the party is active on this node"
                        );
                    }
                }
                Ok(HostOnboardingStatus::Absent) if !present.contains(&row.transaction_hash) => {
                    self.settle(&row, State::Superseded, LEFT_BEFORE_ACTIVE)
                        .await?;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        party_id = %row.party_id,
                        error = format!("{error:#}"),
                        "hosting approval: could not read whether the party is active"
                    );
                    all_read = false;
                }
            }
        }
        Ok(all_read)
    }

    async fn settle(&self, row: &HostingRequestRow, to: State, check_result: &str) -> Result<bool> {
        db::transition(
            self.db,
            &row.transaction_hash,
            &[State::Approved],
            to,
            check_result,
            None,
        )
        .await
    }
}

const QUEUED_FOR_OPERATOR: &str = "Passed the structure checks. Waiting for an operator.";
const SIGNED_BY_POLICY: &str = "Passed the structure checks and the policy. Signed.";
const ACTIVE_HERE: &str = "The party is active on this node.";
const LEFT_BEFORE_ACTIVE: &str = "The proposal left the store before the party became active.";

/// Append a decision and count it.
///
/// # Errors
/// Returns an error if the write fails.
pub(crate) async fn record_decision(db: &SqlitePool, decision: &NewDecision<'_>) -> Result {
    db::record_decision(db, decision).await?;
    let decided_by = if decision.decided_by == DECIDED_BY_POLICY {
        "policy"
    } else {
        "operator"
    };
    let result = if decision.error.is_some() {
        "failed"
    } else {
        "ok"
    };
    DECISIONS
        .with_label_values(&[decision.decision.as_str(), decided_by, result])
        .inc();
    Ok(())
}

/// The rule a decision by an operator records.
const OPERATOR_RULE: &str = "manual";

/// Why an operator action did not go through.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ActionError {
    /// No request has this hash (404).
    #[error("no hosting request has hash {0}")]
    NotFound(String),
    /// The request is not in a state the action applies to (409).
    #[error("{0}")]
    Conflict(String),
    /// The proposal fails a structure check now (422).
    #[error("{0}")]
    Refused(String),
    /// A read, a write or the signature failed (500).
    #[error("{0:#}")]
    Internal(#[source] anyhow::Error),
}

impl From<anyhow::Error> for ActionError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

async fn existing(db: &SqlitePool, hash: &str) -> Result<HostingRequestRow, ActionError> {
    db::get_request(db, hash)
        .await?
        .ok_or_else(|| ActionError::NotFound(hash.to_string()))
}

async fn operator_decision(
    db: &SqlitePool,
    row: &HostingRequestRow,
    decision: Decision,
    decided_by: &str,
    error: Option<&str>,
) -> Result {
    let mode = db::read_settings(db).await?.config.mode;
    record_decision(
        db,
        &NewDecision {
            decided_at: db::now_secs(),
            transaction_hash: &row.transaction_hash,
            party_id: &row.party_id,
            mode,
            decision,
            rule: OPERATOR_RULE,
            decided_by,
            error,
        },
    )
    .await
}

/// Sign a queued request for an operator.
///
/// The proposal is read from the store again and every structure check runs
/// on it, so the node signs only what it checked just now. The request is
/// claimed before the signature, so the task cannot act on it as well.
///
/// # Errors
/// See [`ActionError`].
pub(crate) async fn approve(
    config: &NodeConfig,
    db: &SqlitePool,
    hash: &str,
    decided_by: &str,
) -> Result<HostingRequestRow, ActionError> {
    let row = existing(db, hash).await?;
    if row.state != State::Queued {
        return Err(ActionError::Conflict(format!(
            "The request is {state}; only a queued request can be approved",
            state = row.state.as_str()
        )));
    }
    let synchronizer_id = utils::get_synchronizer_id(config).await?;
    let me = config.participant_id().to_string();
    let listed = topology::list_hosting_proposals(config, &synchronizer_id, &me).await?;
    let Some(proposal) = listed
        .iter()
        .find(|proposal| hex::encode(&proposal.transaction_hash) == hash)
    else {
        db::transition(
            db,
            hash,
            &[State::Queued],
            State::Superseded,
            "The proposal left the store before this node signed it.",
            None,
        )
        .await?;
        return Err(ActionError::Conflict(
            "The proposal is no longer pending in this node's store".to_string(),
        ));
    };
    let Some(checked) = inspect(config, &synchronizer_id, &me, proposal).await? else {
        return Err(ActionError::Conflict(
            "This node already hosts the party".to_string(),
        ));
    };
    match checked.outcome {
        Outcome::Valid => {}
        Outcome::Waiting(reason) => return Err(ActionError::Refused(reason)),
        Outcome::Invalid(reason) => {
            db::transition(
                db,
                hash,
                &[State::Queued],
                State::Invalid,
                &reason,
                Some(&checked.details),
            )
            .await?;
            return Err(ActionError::Refused(reason));
        }
    }
    let claimed = db::transition(
        db,
        hash,
        &[State::Queued],
        State::Approved,
        &format!("Approved by {decided_by}. Signed."),
        Some(&checked.details),
    )
    .await?;
    if !claimed {
        return Err(ActionError::Conflict(
            "The request changed while this node checked it".to_string(),
        ));
    }
    if let Err(error) = topology::authorize_by_hash(
        config,
        &synchronizer_id,
        &proposal.transaction_hash,
        "hosting approval",
    )
    .await
    {
        let message = format!("{error:#}");
        db::transition(
            db,
            hash,
            &[State::Approved],
            State::Queued,
            &format!("The signature failed: {message}"),
            None,
        )
        .await?;
        operator_decision(db, &row, Decision::Approve, decided_by, Some(&message)).await?;
        return Err(ActionError::Internal(error));
    }
    operator_decision(db, &row, Decision::Approve, decided_by, None).await?;
    tracing::info!(
        party_id = %row.party_id,
        transaction_hash = %hash,
        decided_by,
        "hosting approval: an operator signed a proposal"
    );
    existing(db, hash).await
}

/// Decline a request for an operator. This node never signs its hash.
///
/// # Errors
/// See [`ActionError`].
pub(crate) async fn decline(
    db: &SqlitePool,
    hash: &str,
    decided_by: &str,
) -> Result<HostingRequestRow, ActionError> {
    let row = existing(db, hash).await?;
    let declined = db::transition(
        db,
        hash,
        &[State::Waiting, State::Queued, State::Ignored],
        State::Declined,
        &format!("Declined by {decided_by}. This node never signs this proposal."),
        None,
    )
    .await?;
    if !declined {
        return Err(ActionError::Conflict(format!(
            "The request is {state}; it can no longer be declined",
            state = row.state.as_str()
        )));
    }
    operator_decision(db, &row, Decision::Decline, decided_by, None).await?;
    tracing::info!(
        party_id = %row.party_id,
        transaction_hash = %hash,
        decided_by,
        "hosting approval: an operator declined a proposal"
    );
    existing(db, hash).await
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::{
        crypto::v30::{Signature, SigningKeysWithThreshold},
        protocol::v30::{
            DecentralizedNamespaceDefinition, PartyToParticipant, SignedTopologyTransaction,
            TopologyMapping, TopologyTransaction,
            enums::{ParticipantPermission, TopologyChangeOp},
            party_to_participant::HostingParticipant,
            topology_mapping,
        },
        topology::admin::v30::authorize_request,
        version::v1::{UntypedVersionedMessage, untyped_versioned_message},
    };
    use prost::Message as _;

    use super::*;
    use crate::{
        db::MIGRATOR,
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode, VaultKey},
            key_store::topology_transaction_hash,
        },
        workflow::external_party::steps::party_signing_key,
    };

    fn owner(tag: u8) -> String {
        format!("1220{}", format!("e{tag}").repeat(32))
    }

    fn namespace() -> String {
        format!("1220{}", "dd".repeat(32))
    }

    fn party() -> String {
        format!("dapp-party::{}", namespace())
    }

    fn host(uid: &str, permission: ParticipantPermission) -> HostingParticipant {
        HostingParticipant {
            participant_uid: uid.to_string(),
            permission: permission as i32,
            onboarding: None,
        }
    }

    /// A 2-of-3 signing-key party on this participant and two others, at
    /// confirmation threshold 2.
    fn mapping() -> PartyToParticipant {
        PartyToParticipant {
            party: party(),
            threshold: 2,
            participants: vec![
                host(
                    FakeAdminApi::participant_id(),
                    ParticipantPermission::Confirmation,
                ),
                host("other-1::1220bb", ParticipantPermission::Confirmation),
                host("other-2::1220cc", ParticipantPermission::Confirmation),
            ],
            party_signing_keys: Some(SigningKeysWithThreshold {
                keys: (1..=3).map(|i| party_signing_key(&[i; 32])).collect(),
                threshold: 2,
            }),
        }
    }

    fn proposal(mapping: PartyToParticipant, signers: &[String]) -> SignedTopologyTransaction {
        let transaction = TopologyTransaction {
            operation: TopologyChangeOp::AddReplace as i32,
            serial: 1,
            mapping: Some(TopologyMapping {
                mapping: Some(topology_mapping::Mapping::PartyToParticipant(mapping)),
            }),
        };
        SignedTopologyTransaction {
            transaction: UntypedVersionedMessage {
                wrapper: Some(untyped_versioned_message::Wrapper::Data(
                    transaction.encode_to_vec(),
                )),
                version: 30,
            }
            .encode_to_vec(),
            signatures: signers
                .iter()
                .map(|signer| Signature {
                    signed_by: signer.clone(),
                    ..Default::default()
                })
                .collect(),
            proposal: true,
            multi_transaction_signatures: vec![],
        }
    }

    fn owners_signed() -> SignedTopologyTransaction {
        proposal(mapping(), &[owner(1), owner(2)])
    }

    fn hash_of(proposal: &SignedTopologyTransaction) -> String {
        hex::encode(topology_transaction_hash(&proposal.transaction))
    }

    /// A participant whose store holds the party's 2-of-3 namespace.
    async fn participant(vault: Vec<VaultKey>) -> Result<(FakeAdminApi, TestNode)> {
        let fake = FakeAdminApi::start(vault).await?;
        fake.publish_namespace(
            1,
            DecentralizedNamespaceDefinition {
                decentralized_namespace: namespace(),
                threshold: 2,
                owners: vec![owner(1), owner(2), owner(3)],
            },
        );
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        Ok((fake, node))
    }

    async fn set_mode(db: &SqlitePool, mode: HostingApprovalMode) -> Result {
        set_config(
            db,
            HostingApprovalConfig {
                mode,
                ..Default::default()
            },
        )
        .await
    }

    async fn set_config(db: &SqlitePool, config: HostingApprovalConfig) -> Result {
        db::write_settings(db, &config, "admin@example.com").await
    }

    async fn state_of(db: &SqlitePool, hash: &str) -> Result<Option<State>> {
        Ok(db::get_request(db, hash).await?.map(|row| row.state))
    }

    fn hash_authorizations(fake: &FakeAdminApi) -> usize {
        fake.authorized()
            .iter()
            .filter(|request| {
                matches!(
                    request.r#type,
                    Some(authorize_request::Type::TransactionHash(_))
                )
            })
            .count()
    }

    /// The default mode reads nothing from the participant, so a node that
    /// never turns the feature on pays nothing for it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn off_mode_reads_nothing(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        fake.propose(owners_signed());

        let outcome = pass(&node.config, &db).await?;

        assert_eq!(outcome, PassOutcome::Off);
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert!(db::list_requests(&db, None, 10).await?.is_empty());
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn manual_mode_queues_a_valid_proposal(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Manual).await?;

        assert_eq!(pass(&node.config, &db).await?, PassOutcome::Ok);

        let hash = hash_of(&pending);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Queued));
        assert_eq!(
            hash_authorizations(&fake),
            0,
            "manual mode never signs alone"
        );
        let decisions = db::decisions_for(&db, &hash).await?;
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].decision, "queue");
        assert_eq!(decisions[0].mode, "manual");
        assert_eq!(decisions[0].rule, "manual");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn automatic_mode_signs_and_follows_the_party_until_active(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        fake.sign_last();
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        assert_eq!(pass(&node.config, &db).await?, PassOutcome::Ok);

        let hash = hash_of(&pending);
        assert_eq!(hash_authorizations(&fake), 1);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Active));
        let decisions = db::decisions_for(&db, &hash).await?;
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].decision, "approve");
        assert_eq!(decisions[0].decided_by, DECIDED_BY_POLICY);
        assert_eq!(decisions[0].rule, policy::NO_RULE_SET);
        assert_eq!(decisions[0].error, None);
        Ok(())
    }

    /// A signed request stays `approved` while other hosts still have to
    /// sign, and the next pass does not sign it again, even after a restart.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_restart_does_not_sign_twice(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        pass(&node.config, &db).await?;
        pass(&node.config, &db).await?;

        assert_eq!(hash_authorizations(&fake), 1);
        assert_eq!(
            state_of(&db, &hash_of(&pending)).await?,
            Some(State::Approved)
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_policy_failure_queues_by_default(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_config(
            &db,
            HostingApprovalConfig {
                mode: HostingApprovalMode::Automatic,
                allowed_owners: vec![owner(1)],
                ..Default::default()
            },
        )
        .await?;

        pass(&node.config, &db).await?;

        let hash = hash_of(&pending);
        assert_eq!(hash_authorizations(&fake), 0);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Queued));
        let decisions = db::decisions_for(&db, &hash).await?;
        assert_eq!(decisions[0].decision, "queue");
        assert_eq!(decisions[0].rule, "allowed_owners");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_policy_failure_is_ignored_when_the_setting_says_so(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_config(
            &db,
            HostingApprovalConfig {
                mode: HostingApprovalMode::Automatic,
                on_policy_fail: OnPolicyFail::Ignore,
                min_hosts: Some(4),
                ..Default::default()
            },
        )
        .await?;

        pass(&node.config, &db).await?;

        let hash = hash_of(&pending);
        assert_eq!(hash_authorizations(&fake), 0);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Ignored));
        assert_eq!(db::decisions_for(&db, &hash).await?[0].rule, "min_hosts");
        Ok(())
    }

    /// A decline is final for its hash: automatic mode never signs it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_declined_hash_is_never_signed(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Manual).await?;
        pass(&node.config, &db).await?;
        let hash = hash_of(&pending);
        db::transition(
            &db,
            &hash,
            &[State::Queued],
            State::Declined,
            "declined",
            None,
        )
        .await?;

        set_mode(&db, HostingApprovalMode::Automatic).await?;
        pass(&node.config, &db).await?;

        assert_eq!(hash_authorizations(&fake), 0);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Declined));
        Ok(())
    }

    /// Any participant can name this one. Without the owners' signatures the
    /// request waits, and it is signed once they arrive.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_proposal_waits_for_its_owners(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let unsigned = proposal(mapping(), &["other-1-key".to_string()]);
        fake.propose(unsigned.clone());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        pass(&node.config, &db).await?;
        pass(&node.config, &db).await?;

        let hash = hash_of(&unsigned);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Waiting));
        assert_eq!(hash_authorizations(&fake), 0);
        assert!(db::decisions_for(&db, &hash).await?.is_empty());

        fake.withdraw_proposals();
        fake.propose(proposal(
            mapping(),
            &["other-1-key".to_string(), owner(1), owner(3)],
        ));
        pass(&node.config, &db).await?;

        assert_eq!(state_of(&db, &hash).await?, Some(State::Approved));
        assert_eq!(hash_authorizations(&fake), 1);
        Ok(())
    }

    /// Submission would let this node act for the party.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_invalid_proposal_is_never_signed_and_goes_with_its_proposal(
        db: SqlitePool,
    ) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let mut submitting = mapping();
        submitting.participants[0] = host(
            FakeAdminApi::participant_id(),
            ParticipantPermission::Submission,
        );
        let invalid = proposal(submitting, &[owner(1), owner(2)]);
        fake.propose(invalid.clone());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        pass(&node.config, &db).await?;

        let hash = hash_of(&invalid);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Invalid));
        assert_eq!(hash_authorizations(&fake), 0);

        fake.withdraw_proposals();
        pass(&node.config, &db).await?;
        assert_eq!(state_of(&db, &hash).await?, None);
        Ok(())
    }

    /// A hash authorize lets Canton pick the key, so a node holding an owner's
    /// key would sign as that owner too.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_co_owned_party_is_refused(db: SqlitePool) -> Result {
        let owner_key = VaultKey::software("owner", 21);
        let fake = FakeAdminApi::start(vec![owner_key.clone()]).await?;
        fake.publish_namespace(
            1,
            DecentralizedNamespaceDefinition {
                decentralized_namespace: namespace(),
                threshold: 2,
                owners: vec![owner(1), owner(2), owner_key.fingerprint().to_string()],
            },
        );
        let node = fake.node(SoftwareKeys::Allowed, false).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        pass(&node.config, &db).await?;

        let row = db::get_request(&db, &hash_of(&pending)).await?;
        assert_eq!(row.as_ref().map(|r| r.state), Some(State::Invalid));
        assert!(
            row.is_some_and(|r| r.check_result.contains("holds a key")),
            "the refusal names the reason"
        );
        assert_eq!(hash_authorizations(&fake), 0);
        Ok(())
    }

    /// A change to a party this node already hosts needs no signature from
    /// it, so it is no hosting request.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_change_to_a_hosted_party_is_not_a_request(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        fake.publish_p2p(1, mapping());
        fake.propose(owners_signed());
        set_mode(&db, HostingApprovalMode::Automatic).await?;

        pass(&node.config, &db).await?;

        assert!(db::list_requests(&db, None, 10).await?.is_empty());
        assert_eq!(hash_authorizations(&fake), 0);
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_queued_request_whose_proposal_left_is_superseded(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(&db, HostingApprovalMode::Manual).await?;
        pass(&node.config, &db).await?;

        fake.withdraw_proposals();
        pass(&node.config, &db).await?;

        assert_eq!(
            state_of(&db, &hash_of(&pending)).await?,
            Some(State::Superseded)
        );
        Ok(())
    }

    /// Queue the owners' proposal in manual mode, and return its hash.
    async fn queued(fake: &FakeAdminApi, node: &TestNode, db: &SqlitePool) -> Result<String> {
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_mode(db, HostingApprovalMode::Manual).await?;
        pass(&node.config, db).await?;
        Ok(hash_of(&pending))
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_operator_approval_signs_a_queued_request(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let hash = queued(&fake, &node, &db).await?;

        let Ok(row) = approve(&node.config, &db, &hash, "admin@example.com").await else {
            panic!("a valid queued request must be signed");
        };

        assert_eq!(row.state, State::Approved);
        assert_eq!(hash_authorizations(&fake), 1);
        let decisions = db::decisions_for(&db, &hash).await?;
        assert_eq!(decisions[0].decision, "approve");
        assert_eq!(decisions[0].decided_by, "admin@example.com");
        assert_eq!(decisions[0].mode, "manual");
        assert_eq!(decisions[0].rule, OPERATOR_RULE);
        Ok(())
    }

    /// The checks run again at approval: a mapping that went in force since
    /// the request was queued makes the proposal invalid.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_operator_approval_runs_the_checks_again(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let hash = queued(&fake, &node, &db).await?;
        let mut elsewhere = mapping();
        elsewhere.participants.remove(0);
        elsewhere.threshold = 1;
        fake.publish_p2p(1, elsewhere);

        let result = approve(&node.config, &db, &hash, "admin@example.com").await;

        assert!(matches!(result, Err(ActionError::Refused(_))), "{result:?}");
        assert_eq!(hash_authorizations(&fake), 0);
        assert_eq!(state_of(&db, &hash).await?, Some(State::Invalid));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_approval_after_a_decline_is_a_conflict(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let hash = queued(&fake, &node, &db).await?;

        let declined = decline(&db, &hash, "admin@example.com").await;
        let approved = approve(&node.config, &db, &hash, "admin@example.com").await;

        assert!(matches!(declined, Ok(ref row) if row.state == State::Declined));
        assert!(
            matches!(approved, Err(ActionError::Conflict(_))),
            "{approved:?}"
        );
        assert_eq!(hash_authorizations(&fake), 0);
        let decisions = db::decisions_for(&db, &hash).await?;
        assert_eq!(decisions[0].decision, "decline");
        assert_eq!(decisions[0].decided_by, "admin@example.com");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_approval_of_a_proposal_that_left_is_a_conflict(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let hash = queued(&fake, &node, &db).await?;
        fake.withdraw_proposals();

        let result = approve(&node.config, &db, &hash, "admin@example.com").await;

        assert!(
            matches!(result, Err(ActionError::Conflict(_))),
            "{result:?}"
        );
        assert_eq!(state_of(&db, &hash).await?, Some(State::Superseded));
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_signed_request_cannot_be_declined(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let hash = queued(&fake, &node, &db).await?;
        approve(&node.config, &db, &hash, "admin@example.com")
            .await
            .map_err(anyhow::Error::from)?;

        let result = decline(&db, &hash, "admin@example.com").await;

        assert!(
            matches!(result, Err(ActionError::Conflict(_))),
            "{result:?}"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unknown_hash_is_not_found(db: SqlitePool) -> Result {
        let (_fake, node) = participant(Vec::new()).await?;

        let approved = approve(&node.config, &db, "1220ff", "admin@example.com").await;
        let declined = decline(&db, "1220ff", "admin@example.com").await;

        assert!(matches!(approved, Err(ActionError::NotFound(_))));
        assert!(matches!(declined, Err(ActionError::NotFound(_))));
        Ok(())
    }

    /// The daily limit stops automatic approvals once reached.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_daily_limit_holds_back_the_next_approval(db: SqlitePool) -> Result {
        let (fake, node) = participant(Vec::new()).await?;
        let pending = owners_signed();
        fake.propose(pending.clone());
        set_config(
            &db,
            HostingApprovalConfig {
                mode: HostingApprovalMode::Automatic,
                max_approvals_per_day: Some(1),
                ..Default::default()
            },
        )
        .await?;
        record_decision(
            &db,
            &NewDecision {
                decided_at: db::now_secs() - 60,
                transaction_hash: "1220ab",
                party_id: "earlier::1220dd",
                mode: HostingApprovalMode::Automatic,
                decision: Decision::Approve,
                rule: policy::NO_RULE_SET,
                decided_by: DECIDED_BY_POLICY,
                error: None,
            },
        )
        .await?;

        pass(&node.config, &db).await?;

        assert_eq!(hash_authorizations(&fake), 0);
        assert_eq!(
            state_of(&db, &hash_of(&pending)).await?,
            Some(State::Queued)
        );
        Ok(())
    }
}
