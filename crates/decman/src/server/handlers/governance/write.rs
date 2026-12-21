//! Governance writes that run to their end on their own task.

use std::time::{Duration, Instant};

use actix_web::{HttpResponse, http::StatusCode};
use sqlx::SqlitePool;
use tracing::Instrument;

use super::metrics::{ActionOutcome, ActionStep, count_action};
// The mediator-timeout tests use test helpers from the other endpoint
// groups.
#[cfg(test)]
use super::{credentials::get_party_credentials_tests, metrics::action_metrics_tests};
use crate::{
    canton_id::CantonId,
    error::Result,
    server::{
        audit::{AuditParams, log_governance_audit, with_proposal_cid},
        ledger_rejection::ReadTimedOut,
        types::{ErrorResponse, GovernanceType, MessageResponse},
    },
};

/// How long a governance write waits for the ledger, across the reads before
/// it and all its submissions. Without a deadline, a write whose caller hung up waits until
/// Canton stops tracking the command. The deployment guide asks a proxy to
/// wait longer than this, so DecMan's own answer reaches the caller.
const SUBMISSION_DEADLINE: Duration = Duration::from_secs(130);

/// When a write that starts now stops waiting.
pub(super) fn write_deadline() -> Instant {
    Instant::now() + SUBMISSION_DEADLINE
}

/// `read` bounded by what is left of the write's `deadline`. A read that does
/// not answer in time ends the write before it sends anything.
pub(super) async fn read_before_write<T>(
    deadline: Instant,
    read: impl Future<Output = T>,
) -> Result<T> {
    tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), read)
        .await
        .map_err(|_| ReadTimedOut.into())
}

/// A Ledger API request as `token` that waits for the ledger until
/// `deadline`. A write's later submissions get only what is left of it.
pub(super) fn ledger_request<T>(
    message: T,
    token: &str,
    deadline: Instant,
) -> Result<tonic::Request<T>> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse()?);
    request.set_timeout(deadline.saturating_duration_since(Instant::now()));
    Ok(request)
}

/// The audit row of a governance write, before its outcome is known.
pub(super) struct WriteRecord {
    pub(super) step: ActionStep,
    pub(super) party_id: CantonId,
    pub(super) member_party_id: CantonId,
    pub(super) governance_type: GovernanceType,
    pub(super) action_summary: String,
    pub(super) details: String,
}

impl WriteRecord {
    /// Counts the write, logs its failure, and writes its audit row. Returns
    /// the failure for the caller once the row is written, so a caller that
    /// reads the audit trail right after the answer finds it.
    async fn finish(self, db: SqlitePool, submitted: Submitted) -> Option<(StatusCode, String)> {
        let (outcome, status) = match submitted.failure {
            Some(_) => (ActionOutcome::Error, "failed"),
            None => (ActionOutcome::Ok, "success"),
        };
        count_action(self.step, outcome);
        if let Some((_, error)) = &submitted.failure {
            tracing::error!("{error}");
        }
        let details = match &submitted.proposal_cid {
            Some(cid) => with_proposal_cid(&self.details, cid),
            None => self.details,
        };
        log_governance_audit(
            &db,
            AuditParams {
                event_type: self.step.audit_event(),
                party_id: self.party_id,
                member_party_id: self.member_party_id,
                governance_type: self.governance_type,
                action_summary: self.action_summary,
                details,
                status,
                error_message: submitted.failure.as_ref().map(|(_, error)| error.clone()),
            },
        )
        .await;
        submitted.failure
    }
}

/// How a governance write's submission ended.
pub(super) struct Submitted {
    /// The status and message for the caller when the write failed.
    pub(super) failure: Option<(StatusCode, String)>,
    /// The proposal a propose created. Its audit row names it even when the
    /// proposer's own confirmation failed afterwards.
    pub(super) proposal_cid: Option<String>,
}

impl Submitted {
    pub(super) fn failed(status: StatusCode, error: String) -> Self {
        Self {
            failure: Some((status, error)),
            proposal_cid: None,
        }
    }

    /// The end of a submission whose error `failure` turns into the caller's
    /// status and message.
    pub(super) fn of(
        result: Result,
        failure: impl FnOnce(&anyhow::Error) -> (StatusCode, String),
    ) -> Self {
        Self {
            failure: result.err().map(|e| failure(&e)),
            proposal_cid: None,
        }
    }

    pub(super) fn of_proposal(self, proposal_cid: String) -> Self {
        Self {
            proposal_cid: Some(proposal_cid),
            ..self
        }
    }
}

/// Runs a governance write to its end on its own task, then counts it and
/// writes its audit row. Answers with `success`, or with the failure.
///
/// A proxy can hang up before the mediator decides, and the server then drops
/// the handler. The write still ends, so its audit row records the cause. The
/// submission runs on a further task, so a panic in it still leaves a failed
/// row.
pub(super) async fn run_write<F>(
    db: SqlitePool,
    record: WriteRecord,
    success: &'static str,
    submission: F,
) -> HttpResponse
where
    F: Future<Output = Submitted> + Send + 'static,
{
    let step = record.step.label();
    // Every line the submission logs, the full error chain among them, then
    // names the party and the write, so an operator can find it.
    let span = tracing::warn_span!(
        "governance_write",
        party_id = %record.party_id,
        write = %step
    );
    let submission = submission.instrument(span);
    let write = tokio::spawn(async move {
        let submitted = tokio::spawn(submission).await.unwrap_or_else(|e| {
            tracing::error!("The {step} submission ended without an outcome: {e}");
            Submitted::failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "The {step} submission ended without an outcome. See the DecMan server log."
                ),
            )
        });
        record.finish(db, submitted).await
    });
    let failure = write.await.unwrap_or_else(|e| {
        tracing::error!("The {step} write ended without an outcome: {e}");
        Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The {step} write ended without an outcome. See the DecMan server log."),
        ))
    });
    match failure {
        None => HttpResponse::Ok().json(MessageResponse {
            message: success.to_string(),
        }),
        Some((status, error)) => HttpResponse::build(status).json(ErrorResponse { error }),
    }
}

#[cfg(test)]
pub(super) mod mediator_timeout_tests {
    use std::{
        convert::Infallible,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use actix_web::{App, http::header::AUTHORIZATION, test as actix_test, web};
    use anyhow::Context;
    use canton_proto_rs::com::daml::ledger::api::v2::{
        Commands, CreatedEvent, Event, SubmitAndWaitForTransactionRequest,
        SubmitAndWaitForTransactionResponse, SubmitAndWaitRequest, SubmitAndWaitResponse,
        Transaction, command_service_client::CommandServiceClient, event,
    };
    use sqlx::SqlitePool;
    use tokio::sync::Notify;
    use tonic::{
        body::Body,
        codegen::{BoxFuture, Context as TaskContext, Poll, Service, http},
        server::NamedService,
        transport::{Server, server::TcpIncoming},
    };

    use super::{
        super::{
            actions::{
                cancel_confirmation, cancel_proposal, confirm_action, execute_action,
                expire_confirmation, remember_expire_outcome,
            },
            credentials::packages,
            propose::{propose_action, submit_proposal},
            submit::{
                execute_cancel_confirmation, execute_cancel_proposal, execute_confirm_action,
                execute_confirmed_action, execute_expire_confirmation,
            },
        },
        *,
    };
    use crate::{
        auth::{MockAuthRegistry, WorkflowAuth},
        canton_id::CantonId,
        db::{
            MIGRATOR,
            rows::GovernanceMediatorTimeoutRow,
            schema::{SchemaRead, SchemaWrite},
        },
        error::Result,
        server::{
            AppState,
            audit::AuditEvent,
            ledger_rejection::{fixtures, submission_failure},
            middleware::AuthMiddleware,
            types::ProposeActionRequest,
        },
        signing::fake_admin_api::unary,
    };

    const OFFLINE_MEMBER: &str = "member-c::1220cccc";

    /// The Ledger API command service of a participant whose submissions the
    /// mediator rejects. Each `SubmitAndWait` signals `submitted`, then
    /// answers with `rejection` once `release` is notified. A
    /// `SubmitAndWaitForTransaction` is rejected the same way, unless
    /// `created_proposal` is set: then it answers with a transaction that
    /// creates that contract. Without a `rejection`, every `SubmitAndWait`
    /// succeeds at once. `deadlines` keeps the `grpc-timeout` header of every
    /// submission. The router answers every other service as
    /// unimplemented, so the package-ref lookup falls back to the configured
    /// package.
    #[derive(Clone)]
    pub(in super::super) struct RejectingLedger {
        pub(in super::super) rejection: Option<tonic::Status>,
        created_proposal: Option<String>,
        submitted: Arc<Notify>,
        pub(in super::super) release: Arc<Notify>,
        deadlines: Arc<Mutex<Vec<Option<String>>>>,
        /// How long the answer that creates `created_proposal` takes.
        create_delay: Duration,
        /// Whether that answer leaves out the created contract, as a
        /// transaction without events does.
        hide_created_contract: bool,
    }

    impl RejectingLedger {
        pub(in super::super) fn new() -> Self {
            Self {
                rejection: Some(fixtures::mediator_timeout(OFFLINE_MEMBER)),
                created_proposal: None,
                submitted: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                deadlines: Arc::default(),
                create_delay: Duration::ZERO,
                hide_created_contract: false,
            }
        }

        /// A ledger whose participants all answer, so every submission
        /// succeeds.
        fn accepting() -> Self {
            Self {
                rejection: None,
                ..Self::new()
            }
        }

        /// The milliseconds each submission's `grpc-timeout` allowed.
        fn deadline_millis(&self) -> Result<Vec<u64>> {
            let deadlines = self.deadlines.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
            deadlines
                .iter()
                .map(|header| {
                    let header = header.as_deref().context("a submission had no deadline")?;
                    let (value, unit) = header.split_at(header.len() - 1);
                    let value: u64 = value.parse()?;
                    Ok(match unit {
                        "S" => value * 1_000,
                        "m" => value,
                        "u" => value / 1_000,
                        "n" => value / 1_000_000,
                        other => anyhow::bail!("unexpected grpc-timeout unit {other}"),
                    })
                })
                .collect()
        }

        /// Serves the ledger on a free local port and returns the port.
        fn serve(&self) -> Result<u16> {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
            let port = incoming.local_addr()?.port();
            tokio::spawn(
                Server::builder()
                    .add_service(self.clone())
                    .serve_with_incoming(incoming),
            );
            Ok(port)
        }
    }

    impl Service<http::Request<Body>> for RejectingLedger {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Infallible>;

        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
            let ledger = self.clone();
            Box::pin(async move {
                let path = request.uri().path().to_string();
                let method = path.strip_prefix(&format!("/{}/", Self::NAME));
                if let (Some("SubmitAndWait" | "SubmitAndWaitForTransaction"), Ok(mut deadlines)) =
                    (method, ledger.deadlines.lock())
                {
                    let deadline = request.headers().get("grpc-timeout");
                    deadlines.push(deadline.and_then(|v| v.to_str().ok()).map(String::from));
                }
                match (method, ledger.created_proposal) {
                    (Some("SubmitAndWaitForTransaction"), Some(contract_id)) => {
                        tokio::time::sleep(ledger.create_delay).await;
                        let mut response = created_transaction(contract_id);
                        if let (true, Some(transaction)) =
                            (ledger.hide_created_contract, response.transaction.as_mut())
                        {
                            transaction.events.clear();
                        }
                        return Ok(
                            unary(request, move |_: SubmitAndWaitForTransactionRequest| {
                                Ok(response.clone())
                            })
                            .await,
                        );
                    }
                    (Some("SubmitAndWait" | "SubmitAndWaitForTransaction"), _) => {}
                    _ => return Ok(tonic::Status::unimplemented("").into_http()),
                }
                let Some(rejection) = ledger.rejection else {
                    return Ok(unary(request, |_: SubmitAndWaitRequest| {
                        Ok(SubmitAndWaitResponse::default())
                    })
                    .await);
                };
                ledger.submitted.notify_one();
                ledger.release.notified().await;
                Ok(rejection.into_http())
            })
        }
    }

    impl NamedService for RejectingLedger {
        const NAME: &'static str = "com.daml.ledger.api.v2.CommandService";
    }

    /// The answer to a submission whose transaction creates `contract_id`.
    fn created_transaction(contract_id: String) -> SubmitAndWaitForTransactionResponse {
        SubmitAndWaitForTransactionResponse {
            transaction: Some(Transaction {
                update_id: "00update".to_string(),
                events: vec![Event {
                    event: Some(event::Event::Created(CreatedEvent {
                        contract_id,
                        ..Default::default()
                    })),
                }],
                ..Default::default()
            }),
        }
    }

    /// Mock credentials, and the Ledger API at `ledger_port`.
    async fn state(pool: SqlitePool, ledger_port: u16) -> Result<web::Data<AppState>> {
        let mut state = AppState::for_test_on(None, pool).into_inner();
        Arc::get_mut(&mut state)
            .context("a fresh test state has one owner")?
            .config
            .canton
            .ledger_api_port = ledger_port;
        let mock = MockAuthRegistry::new(state.party_credentials.clone());
        *state.auth.write().await = Some(WorkflowAuth::Mock(Arc::new(mock)));
        Ok(web::Data::from(state))
    }

    fn party() -> String {
        format!("dec::1220{}", "ab".repeat(32))
    }

    fn expire() -> actix_test::TestRequest {
        actix_test::TestRequest::post()
            .uri("/governance/expire")
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .set_json(serde_json::json!({
                "party_id": party(),
                "rules_contract_id": "00rules",
                "confirmation_cid": "00c0ffee",
            }))
    }

    /// The `(status, error_message)` of the audit row of `event`, once the
    /// detached write lands.
    async fn audit_row(pool: &SqlitePool, event: AuditEvent) -> Result<(String, Option<String>)> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let row = sqlx::query_as(
                    "SELECT status, error_message FROM governance_audit WHERE event_type = ?",
                )
                .bind(event.as_str())
                .fetch_optional(pool)
                .await?;
                if let Some(row) = row {
                    return Ok(row);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("no audit row was written")?
    }

    /// The latest expire attempt wins. A failure that never reached the
    /// mediator says nothing about the confirmer, so it keeps the record.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn expire_outcomes_keep_the_latest_timeout_until_the_confirmation_is_archived(
        pool: SqlitePool,
    ) -> Result {
        let party = CantonId::parse(&party())?;
        let timeout = Err(anyhow::Error::new(fixtures::mediator_timeout(
            OFFLINE_MEMBER,
        )));
        remember_expire_outcome(&pool, &party, "00conf", &timeout).await;
        remember_expire_outcome(&pool, &party, "00other", &timeout).await;

        let unrelated_failure = Err(anyhow::anyhow!("connection refused"));
        remember_expire_outcome(&pool, &party, "00conf", &unrelated_failure).await;
        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].contract_id, "00conf");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&rows[0].unresponsive)?,
            vec![OFFLINE_MEMBER]
        );

        let later_timeout = Err(anyhow::Error::new(fixtures::mediator_timeout(
            "member-d::1220dddd",
        )));
        remember_expire_outcome(&pool, &party, "00conf", &later_timeout).await;
        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&rows[0].unresponsive)?,
            vec!["member-d::1220dddd"]
        );

        remember_expire_outcome(&pool, &party, "00conf", &Ok(())).await;

        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].contract_id, "00other");
        Ok(())
    }

    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_mediator_timeout_answers_504_and_names_the_party(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let ledger = RejectingLedger::new();
        ledger.release.notify_one();
        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool.clone(), ledger.serve()?).await?)
                .wrap(AuthMiddleware)
                .service(expire_confirmation),
        )
        .await;

        let response = actix_test::call_service(&app, expire().to_request()).await;

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        let error = body["error"].as_str().context("no error in the body")?;
        assert!(
            error.starts_with("Failed to expire confirmation: the mediator timed out"),
            "{error}"
        );
        assert!(
            error.contains(&format!("Unresponsive: {OFFLINE_MEMBER}.")),
            "{error}"
        );
        let (status, message) = audit_row(&pool, AuditEvent::Expire).await?;
        assert_eq!(status, "failed");
        assert_eq!(message.as_deref(), Some(error));
        Ok(())
    }

    /// A proxy that hangs up makes the server drop the handler. Every write
    /// still ends, and its audit row names the unresponsive party.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_dropped_request_still_writes_the_audit_row(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        for (event, uri, _, body) in writes() {
            let ledger = RejectingLedger::new();
            let app = actix_test::init_service(
                App::new()
                    .app_data(state(pool.clone(), ledger.serve()?).await?)
                    .wrap(AuthMiddleware)
                    .service(propose_action)
                    .service(confirm_action)
                    .service(execute_action)
                    .service(expire_confirmation)
                    .service(cancel_confirmation)
                    .service(cancel_proposal),
            )
            .await;
            let request = actix_test::TestRequest::post()
                .uri(uri)
                .insert_header((AUTHORIZATION, "Bearer any-token"))
                .set_json(body);

            // Dropping the request future is what the server does to a
            // handler whose client hung up.
            tokio::select! {
                _ = actix_test::call_service(&app, request.to_request()) => {
                    anyhow::bail!("{event:?} answered before the ledger did");
                }
                () = ledger.submitted.notified() => {}
            }
            ledger.release.notify_one();

            let (status, message) = audit_row(&pool, event).await?;
            assert_eq!(status, "failed", "{event:?}");
            let message = message.unwrap_or_default();
            assert!(
                message.contains(&format!("Unresponsive: {OFFLINE_MEMBER}.")),
                "{event:?}: {message}"
            );
            let party = CantonId::parse(&party())?;
            let rows = pool.get_mediator_timeouts(&party).await?;
            // Only an expire keeps its timeout.
            if !matches!(event, AuditEvent::Expire) {
                assert!(rows.is_empty(), "{event:?}");
                continue;
            }
            assert_eq!(rows.len(), 1, "{event:?}");
            assert_eq!(rows[0].contract_id, "00c0ffee", "{event:?}");
            assert_eq!(
                serde_json::from_str::<Vec<String>>(&rows[0].unresponsive)?,
                vec![OFFLINE_MEMBER],
                "{event:?}"
            );
            pool.clear_mediator_timeout(&party, "00c0ffee").await?;
        }
        Ok(())
    }

    /// Posts `body` to `uri` as an admin through all six governance write
    /// handlers, against `ledger`. Returns the status and the `error` field.
    pub(in super::super) async fn post_to_writes(
        pool: &SqlitePool,
        ledger: &RejectingLedger,
        uri: &str,
        body: serde_json::Value,
    ) -> Result<(StatusCode, String)> {
        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool.clone(), ledger.serve()?).await?)
                .wrap(AuthMiddleware)
                .service(propose_action)
                .service(confirm_action)
                .service(execute_action)
                .service(expire_confirmation)
                .service(cancel_confirmation)
                .service(cancel_proposal),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri(uri)
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .set_json(body)
            .to_request();
        let response = actix_test::call_service(&app, request).await;
        let status = response.status();
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        let error = body["error"].as_str().context("no error in the body")?;
        Ok((status, error.to_string()))
    }

    /// Every governance write: its audit event, its path, the context its
    /// failure message starts with, and a body the handler accepts.
    fn writes() -> [(AuditEvent, &'static str, &'static str, serde_json::Value); 6] {
        let party = party();
        let action = serde_json::json!({ "type": "governance_set_threshold", "new_threshold": 2 });
        [
            (
                AuditEvent::Propose,
                "/governance/propose",
                "Failed to create proposal",
                serde_json::json!({
                    "party_id": party,
                    "rules_contract_id": "00rules",
                    "proposal": { "type": "generic_vote", "description": "timeout" },
                }),
            ),
            (
                AuditEvent::Confirm,
                "/governance/confirm",
                "Failed to submit confirmation",
                serde_json::json!({
                    "party_id": party,
                    "rules_contract_id": "00rules",
                    "action": action,
                }),
            ),
            (
                AuditEvent::Execute,
                "/governance/execute",
                "Failed to execute action",
                serde_json::json!({
                    "party_id": party,
                    "rules_contract_id": "00rules",
                    "action": action,
                    "confirmation_cids": ["00c0ffee"],
                }),
            ),
            (
                AuditEvent::Expire,
                "/governance/expire",
                "Failed to expire confirmation",
                serde_json::json!({
                    "party_id": party,
                    "rules_contract_id": "00rules",
                    "confirmation_cid": "00c0ffee",
                }),
            ),
            (
                AuditEvent::Cancel,
                "/governance/cancel",
                "Failed to cancel confirmation",
                serde_json::json!({ "party_id": party, "confirmation_cid": "00c0ffee" }),
            ),
            (
                AuditEvent::CancelProposal,
                "/governance/cancel-proposal",
                "Failed to cancel proposal",
                serde_json::json!({ "party_id": party, "proposal_cid": "00p" }),
            ),
        ]
    }

    /// Issue #615 asks that every governance submission the mediator times
    /// out names the unresponsive party, not only expire and cancel.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn every_governance_write_names_the_unresponsive_party(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        for (event, uri, context, body) in writes() {
            let ledger = RejectingLedger::new();
            ledger.release.notify_one();

            let (status, error) = post_to_writes(&pool, &ledger, uri, body).await?;

            assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{event:?}: {error}");
            assert_eq!(
                error,
                format!(
                    "{context}: the mediator timed out waiting for confirmations \
                     (MEDIATOR_SAYS_TX_TIMED_OUT). Unresponsive: {OFFLINE_MEMBER}. The \
                     participant that hosts each of these parties must be online to confirm."
                ),
                "{event:?}"
            );
            let (audit_status, audit_message) = audit_row(&pool, event).await?;
            assert_eq!(audit_status, "failed", "{event:?}");
            assert_eq!(audit_message, Some(error), "{event:?}");
        }
        Ok(())
    }

    /// A submission without a deadline keeps its task alive until Canton
    /// stops tracking the command, long after the caller hung up.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn every_governance_submission_carries_a_deadline(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        for (event, uri, _, body) in writes() {
            let mut ledger = RejectingLedger::new();
            // The proposer's confirmation is a second submission; reach it.
            ledger.created_proposal = Some("00proposal".to_string());
            ledger.release.notify_one();

            post_to_writes(&pool, &ledger, uri, body).await?;

            let deadlines = ledger.deadline_millis()?;
            let expected = if matches!(event, AuditEvent::Propose) {
                2
            } else {
                1
            };
            assert_eq!(deadlines.len(), expected, "{event:?}");
            for millis in deadlines {
                assert!(
                    (129_000..=130_000).contains(&millis),
                    "{event:?}: {millis} ms"
                );
            }
        }
        Ok(())
    }

    /// A propose makes two submissions. They share one budget, so the whole
    /// write waits no longer than any other.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_propose_shares_one_deadline_across_its_submissions(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let mut ledger = RejectingLedger::new();
        ledger.created_proposal = Some("00proposal".to_string());
        ledger.create_delay = Duration::from_millis(1_500);
        ledger.release.notify_one();
        let (_, uri, _, body) = writes()
            .into_iter()
            .find(|(event, ..)| matches!(event, AuditEvent::Propose))
            .context("no propose case")?;

        post_to_writes(&pool, &ledger, uri, body).await?;

        let [create, confirm] = ledger.deadline_millis()?[..] else {
            anyhow::bail!("expected two submissions");
        };
        assert!(create <= 130_000, "{create} ms");
        assert!(
            confirm <= 128_500,
            "the confirmation got a fresh budget: {confirm} ms"
        );
        Ok(())
    }

    /// A submission that stopped waiting before the ledger answered may still
    /// land. A propose retried then would create a second proposal, so the
    /// answer must say that the outcome is unknown.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_submission_that_ran_out_of_time_has_an_unknown_outcome(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let rejections = [
            (
                tonic::Status::deadline_exceeded("deadline passed"),
                "DEADLINE_EXCEEDED",
            ),
            // The gRPC client's answer when DecMan's own deadline passes.
            (tonic::Status::cancelled("Timeout expired"), "CANCELLED"),
            (fixtures::request_timeout(), "REQUEST_TIME_OUT"),
        ];
        for (rejection, cause) in rejections {
            for (event, uri, context, body) in writes() {
                let mut ledger = RejectingLedger::new();
                ledger.rejection = Some(rejection.clone());
                ledger.release.notify_one();

                let (status, error) = post_to_writes(&pool, &ledger, uri, body).await?;

                assert_eq!(
                    status,
                    StatusCode::GATEWAY_TIMEOUT,
                    "{event:?} {cause}: {error}"
                );
                assert_eq!(
                    error,
                    format!(
                        "{context}: the outcome is unknown. DecMan stopped waiting before the \
                         ledger answered ({cause}), and the write may still complete. Run \
                         `governance pending` before you retry."
                    ),
                    "{event:?}"
                );
                let (audit_status, audit_message) = audit_row(&pool, event).await?;
                assert_eq!(audit_status, "failed", "{event:?}");
                assert_eq!(audit_message, Some(error), "{event:?}");
                sqlx::query("DELETE FROM governance_audit")
                    .execute(&pool)
                    .await?;
            }
        }
        Ok(())
    }

    async fn a_panicking_submission() -> Submitted {
        panic!("the submission failed in a way no handler maps")
    }

    /// A submission that ends without an outcome still leaves a failed row,
    /// so the audit trail never misses a write the node attempted.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_submission_that_panics_still_writes_a_failed_audit_row(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let record = WriteRecord {
            step: ActionStep::Execute,
            party_id: CantonId::parse(&party())?,
            member_party_id: CantonId::parse(&party())?,
            governance_type: GovernanceType::CoreSelf,
            action_summary: "governance_set_threshold".to_string(),
            details: "{}".to_string(),
        };

        let response = run_write(pool.clone(), record, "unused", a_panicking_submission()).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let (status, message) = audit_row(&pool, AuditEvent::Execute).await?;
        assert_eq!(status, "failed");
        let message = message.unwrap_or_default();
        assert!(
            message.starts_with("The execute submission ended without an outcome"),
            "{message}"
        );
        // The panic text is internal and goes to the server log only.
        assert!(!message.contains("no handler maps"), "{message}");
        Ok(())
    }

    /// A client may read the audit trail as soon as it has the answer, so the
    /// row must be written by then.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_audit_row_is_written_before_the_answer(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        for (event, uri, _, body) in writes() {
            let ledger = RejectingLedger::new();
            ledger.release.notify_one();

            let (status, error) = post_to_writes(&pool, &ledger, uri, body).await?;

            let row: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT status, error_message FROM governance_audit WHERE event_type = ?",
            )
            .bind(event.as_str())
            .fetch_optional(&pool)
            .await?;
            assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{event:?}");
            assert_eq!(row, Some(("failed".to_string(), Some(error))), "{event:?}");
        }
        Ok(())
    }

    /// The Ledger API error names its address. Any signed-in user can read
    /// the audit trail, so the answer and the row keep only the category.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_failed_ledger_connection_hides_its_address(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        for (event, uri, context, body) in writes() {
            let app = actix_test::init_service(
                App::new()
                    .app_data(state(pool.clone(), 1).await?)
                    .wrap(AuthMiddleware)
                    .service(propose_action)
                    .service(confirm_action)
                    .service(execute_action)
                    .service(expire_confirmation)
                    .service(cancel_confirmation)
                    .service(cancel_proposal),
            )
            .await;
            let request = actix_test::TestRequest::post()
                .uri(uri)
                .insert_header((AUTHORIZATION, "Bearer any-token"))
                .set_json(body)
                .to_request();

            let response = actix_test::call_service(&app, request).await;

            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{event:?}"
            );
            let body: serde_json::Value = actix_test::read_body_json(response).await;
            let error = body["error"].as_str().context("no error in the body")?;
            let context = if matches!(event, AuditEvent::Propose) {
                "Failed to create proposal"
            } else {
                context
            };
            assert_eq!(
                error,
                format!("{context}: the Ledger API connection failed. See the DecMan server log."),
                "{event:?}"
            );
            let (_, message) = audit_row(&pool, event).await?;
            assert_eq!(message.as_deref(), Some(error), "{event:?}");
        }
        Ok(())
    }

    /// The server log keeps the whole error chain. Its line names the party
    /// and the write, so an operator can find the failure a caller reports.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_logged_failure_names_the_party_and_the_write(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        // Other tests hit the same log line at the same time. With one live
        // dispatcher, tracing decides whether a line is on from the default
        // of the thread that hits it first, and caches "off" for this test
        // too. A second live dispatcher makes it ask every live one.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        for (event, uri, _, body) in writes() {
            let write = match event {
                AuditEvent::Propose => "propose",
                AuditEvent::Confirm => "confirm",
                AuditEvent::Execute => "execute",
                AuditEvent::Expire => "expire",
                AuditEvent::Cancel => "cancel_confirmation",
                AuditEvent::CancelProposal => "cancel_proposal",
                other => anyhow::bail!("{other:?} is not a write"),
            };
            let app = actix_test::init_service(
                App::new()
                    .app_data(state(pool.clone(), 1).await?)
                    .wrap(AuthMiddleware)
                    .service(propose_action)
                    .service(confirm_action)
                    .service(execute_action)
                    .service(expire_confirmation)
                    .service(cancel_confirmation)
                    .service(cancel_proposal),
            )
            .await;
            let request = actix_test::TestRequest::post()
                .uri(uri)
                .insert_header((AUTHORIZATION, "Bearer any-token"))
                .set_json(body)
                .to_request();

            let buffer = super::get_party_credentials_tests::LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(buffer.clone())
                .with_ansi(false)
                .finish();
            let response = {
                let _guard = tracing::subscriber::set_default(subscriber);
                actix_test::call_service(&app, request).await
            };

            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{event:?}"
            );
            let logs = buffer.captured()?;
            let line = logs
                .lines()
                .find(|line| line.contains("127.0.0.1:1"))
                .with_context(|| format!("{event:?} logged no error chain: {logs}"))?;
            assert!(line.contains(" WARN "), "{event:?}: {line}");
            assert!(
                line.contains(&format!("party_id={}", party())),
                "{event:?}: {line}"
            );
            assert!(
                line.contains(&format!("write={write}")),
                "{event:?}: {line}"
            );
        }
        Ok(())
    }

    /// A timeout's answer names only the Canton error id. The server log keeps
    /// the whole rejection, with Canton's correlation id, on a line that
    /// names the party and the write.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_timed_out_write_logs_the_whole_rejection(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        // As in `the_logged_failure_names_the_party_and_the_write`.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let (_, uri, _, body) = writes()
            .into_iter()
            .find(|(event, ..)| matches!(event, AuditEvent::Expire))
            .context("no expire write")?;
        let ledger = RejectingLedger::new();
        ledger.release.notify_one();

        let buffer = super::get_party_credentials_tests::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .finish();
        let (status, error) = {
            let _guard = tracing::subscriber::set_default(subscriber);
            post_to_writes(&pool, &ledger, uri, body).await?
        };

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");
        assert!(!error.contains("5e3c1a7b"), "{error}");
        let logs = buffer.captured()?;
        let line = logs
            .lines()
            .find(|line| line.contains("MEDIATOR_SAYS_TX_TIMED_OUT(2,5e3c1a7b)"))
            .with_context(|| format!("the timeout logged no rejection: {logs}"))?;
        assert!(line.contains(" WARN "), "{line}");
        assert!(line.contains(&format!("party_id={}", party())), "{line}");
        assert!(line.contains("write=expire"), "{line}");
        Ok(())
    }

    /// A Ledger API TLS file that DecMan cannot read fails every write. Its
    /// path stays out of the answer and the audit row, which any signed-in
    /// user can read.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn an_unreadable_tls_file_stays_out_of_the_answer(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let mut state = state(pool.clone(), 1).await?.into_inner();
        let tls = &mut Arc::get_mut(&mut state)
            .context("a fresh test state has one owner")?
            .config
            .canton
            .ledger_api_tls;
        tls.enabled = true;
        tls.ca_cert = Some("/nonexistent/decman-test/ca.pem".to_string());
        let app = actix_test::init_service(
            App::new()
                .app_data(web::Data::from(state))
                .wrap(AuthMiddleware)
                .service(expire_confirmation),
        )
        .await;

        let response = actix_test::call_service(&app, expire().to_request()).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value = actix_test::read_body_json(response).await;
        let error = body["error"].as_str().context("no error in the body")?;
        assert_eq!(
            error,
            "Failed to expire confirmation: the Ledger API connection failed. See the DecMan \
             server log."
        );
        let (_, audit_message) = audit_row(&pool, AuditEvent::Expire).await?;
        assert_eq!(audit_message.as_deref(), Some(error));
        Ok(())
    }

    /// The Ledger API event service of a participant that never answers.
    #[derive(Clone)]
    struct SilentEvents;

    impl Service<http::Request<Body>> for SilentEvents {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Infallible>;

        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Request<Body>) -> Self::Future {
            Box::pin(std::future::pending())
        }
    }

    impl NamedService for SilentEvents {
        const NAME: &'static str = "com.daml.ledger.api.v2.EventQueryService";
    }

    /// A propose reads the rules contract's package between its two
    /// submissions. That read shares the write's deadline, so a ledger that
    /// never answers it cannot stretch the write.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_propose_stops_at_its_deadline_during_the_rules_read(pool: SqlitePool) -> Result {
        let mut ledger = RejectingLedger::new();
        ledger.created_proposal = Some("00proposal".to_string());
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
        let port = incoming.local_addr()?.port();
        tokio::spawn(
            Server::builder()
                .add_service(ledger)
                .add_service(SilentEvents)
                .serve_with_incoming(incoming),
        );
        let data = state(pool, port).await?;
        let body: ProposeActionRequest = serde_json::from_value(serde_json::json!({
            "party_id": party(),
            "rules_contract_id": "00rules",
            "proposal": { "type": "generic_vote", "description": "deadline" },
        }))?;
        let member = CantonId::parse(&format!("member::1220{}", "cd".repeat(32)))?;

        let proposing = submit_proposal(
            data,
            Commands::default(),
            "any-token".to_string(),
            member,
            body,
            Instant::now() + Duration::from_millis(500),
        );
        let submitted = tokio::time::timeout(Duration::from_secs(5), proposing)
            .await
            .context("the propose outlived its deadline")?;

        let (status, error) = submitted.failure.context("the propose succeeded")?;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");
        assert!(
            error.ends_with("Confirm proposal 00proposal; do not re-propose."),
            "{error}"
        );
        assert_eq!(submitted.proposal_cid.as_deref(), Some("00proposal"));
        Ok(())
    }

    /// Confirm, execute, expire and both cancels read a contract's package
    /// before they submit. That read shares the write's deadline, so a ledger
    /// that never answers it ends the write at its deadline, before anything
    /// is sent.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_write_stops_at_its_deadline_during_a_read_before_it(pool: SqlitePool) -> Result {
        let ledger = RejectingLedger::new();
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
        let port = incoming.local_addr()?.port();
        tokio::spawn(
            Server::builder()
                .add_service(ledger.clone())
                .add_service(SilentEvents)
                .serve_with_incoming(incoming),
        );
        let data = state(pool, port).await?;
        let config = &data.config;
        let package_config = packages();
        let member = CantonId::parse(&format!("member::1220{}", "cd".repeat(32)))?;
        let token = "any-token";

        for (event, _, context, mut body) in writes() {
            if matches!(event, AuditEvent::Propose) {
                continue;
            }
            let deadline = Instant::now() + Duration::from_millis(300);
            let writing = async {
                match event {
                    AuditEvent::Confirm => {
                        let request = serde_json::from_value(body)?;
                        execute_confirm_action(
                            config,
                            &request,
                            token,
                            &member,
                            &package_config,
                            deadline,
                        )
                        .await
                    }
                    AuditEvent::Execute => {
                        let request = serde_json::from_value(body)?;
                        execute_confirmed_action(
                            config,
                            &data.http_client,
                            &request,
                            token,
                            &member,
                            &package_config,
                            deadline,
                        )
                        .await
                    }
                    AuditEvent::Expire => {
                        let request = serde_json::from_value(body)?;
                        execute_expire_confirmation(
                            config,
                            &request,
                            token,
                            &member,
                            &package_config,
                            deadline,
                        )
                        .await
                    }
                    AuditEvent::Cancel => {
                        let request = serde_json::from_value(body)?;
                        execute_cancel_confirmation(
                            config,
                            &request,
                            token,
                            &member,
                            &package_config,
                            deadline,
                        )
                        .await
                    }
                    AuditEvent::CancelProposal => {
                        // Without its own confirmation, a cancel reads nothing first.
                        body["confirmation_cid"] = serde_json::json!("00c0ffee");
                        let request = serde_json::from_value(body)?;
                        execute_cancel_proposal(
                            config,
                            &request,
                            token,
                            &member,
                            &package_config,
                            deadline,
                        )
                        .await
                    }
                    other => anyhow::bail!("{other:?} is not a write"),
                }
            };
            let written = tokio::time::timeout(Duration::from_secs(5), writing)
                .await
                .with_context(|| format!("{event:?} outlived its deadline"))?;

            let error = written
                .err()
                .with_context(|| format!("{event:?} succeeded"))?;
            let (status, message) = submission_failure(context, &error);
            assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{event:?}: {message}");
            assert_eq!(
                message,
                format!(
                    "{context}: a read that the write needs did not answer in time. DecMan sent \
                     nothing to the ledger, so you can retry."
                )
            );
        }
        assert!(
            ledger.deadline_millis()?.is_empty(),
            "a write reached the ledger"
        );
        Ok(())
    }

    /// The proposer's own confirmation can time out after the proposal is on
    /// the ledger. The answer must give the new proposal's id, so the operator
    /// confirms it instead of proposing a second time.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_timed_out_proposer_confirmation_names_the_created_proposal(
        pool: SqlitePool,
    ) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let mut ledger = RejectingLedger::new();
        ledger.created_proposal = Some("00proposal".to_string());
        ledger.release.notify_one();

        let (status, error) = post_to_writes(
            &pool,
            &ledger,
            "/governance/propose",
            serde_json::json!({
                "party_id": party(),
                "rules_contract_id": "00rules",
                "proposal": { "type": "generic_vote", "description": "timeout" },
            }),
        )
        .await?;

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{error}");
        assert!(
            error.starts_with(
                "Proposal created (CID: 00proposal) but confirmation failed: the mediator \
                 timed out"
            ),
            "{error}"
        );
        assert!(
            error.contains(&format!("Unresponsive: {OFFLINE_MEMBER}.")),
            "{error}"
        );
        assert!(
            error.ends_with("Confirm proposal 00proposal; do not re-propose."),
            "{error}"
        );
        let (audit_status, audit_message) = audit_row(&pool, AuditEvent::Propose).await?;
        assert_eq!(audit_status, "failed");
        assert_eq!(audit_message, Some(error));
        Ok(())
    }

    /// The proposal exists even when the answer does not name it, so the
    /// operator must find it rather than propose again.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_created_proposal_without_its_id_says_not_to_re_propose(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let mut ledger = RejectingLedger::new();
        ledger.created_proposal = Some("00proposal".to_string());
        ledger.hide_created_contract = true;

        let (status, error) = post_to_writes(
            &pool,
            &ledger,
            "/governance/propose",
            serde_json::json!({
                "party_id": party(),
                "rules_contract_id": "00rules",
                "proposal": { "type": "generic_vote", "description": "no id" },
            }),
        )
        .await?;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error}");
        assert_eq!(
            error,
            "Proposal created in update 00update but could not extract its contract ID. Find \
             it in `governance pending` and confirm it there; do not re-propose."
        );
        let (audit_status, audit_message) = audit_row(&pool, AuditEvent::Propose).await?;
        assert_eq!(audit_status, "failed");
        assert_eq!(audit_message, Some(error));
        Ok(())
    }

    /// The other tests have the ledger answer with a status. Here the ledger
    /// never answers, so only DecMan's own deadline ends the submission. The
    /// gRPC client must stop at that deadline, and its error must read as an
    /// unknown outcome, not as a failed write.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn decmans_own_deadline_ends_a_silent_submission_as_unknown(pool: SqlitePool) -> Result {
        let ledger = RejectingLedger::new();
        let data = state(pool, ledger.serve()?).await?;
        let mut client = CommandServiceClient::new(data.config.ledger_channel().await?);
        let request = ledger_request(
            SubmitAndWaitRequest::default(),
            "any-token",
            Instant::now() + Duration::from_millis(300),
        )?;

        let started = Instant::now();
        let submitted =
            tokio::time::timeout(Duration::from_secs(10), client.submit_and_wait(request))
                .await
                .context("the submission outlived its deadline")?;

        assert!(started.elapsed() < Duration::from_secs(5));
        let error = anyhow::Error::new(
            submitted
                .err()
                .context("a ledger that never answers cannot accept")?,
        );
        let (status, message) = submission_failure("Failed to expire confirmation", &error);
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{message}");
        assert!(message.contains("the outcome is unknown"), "{message}");
        Ok(())
    }

    /// The record follows the latest expire attempt through the handler: a
    /// timeout that names another party replaces it, and a success, for
    /// example after the confirmer's participant came back, forgets it.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn the_latest_expire_attempt_decides_the_recorded_timeout(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let party = CantonId::parse(&party())?;
        let body = serde_json::json!({
            "party_id": party,
            "rules_contract_id": "00rules",
            "confirmation_cid": "00c0ffee",
        });
        let unresponsive = |rows: &[GovernanceMediatorTimeoutRow]| -> Result<Vec<String>> {
            let [row] = rows else {
                anyhow::bail!("expected one record, found {}", rows.len());
            };
            assert_eq!(row.contract_id, "00c0ffee");
            Ok(serde_json::from_str(&row.unresponsive)?)
        };

        let offline = RejectingLedger::new();
        offline.release.notify_one();
        let (status, _) =
            post_to_writes(&pool, &offline, "/governance/expire", body.clone()).await?;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(unresponsive(&rows)?, vec![OFFLINE_MEMBER]);

        let mut another = RejectingLedger::new();
        another.rejection = Some(fixtures::mediator_timeout("member-d::1220dddd"));
        another.release.notify_one();
        let (status, _) =
            post_to_writes(&pool, &another, "/governance/expire", body.clone()).await?;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let rows = pool.get_mediator_timeouts(&party).await?;
        assert_eq!(unresponsive(&rows)?, vec!["member-d::1220dddd"]);

        let app = actix_test::init_service(
            App::new()
                .app_data(state(pool.clone(), RejectingLedger::accepting().serve()?).await?)
                .wrap(AuthMiddleware)
                .service(expire_confirmation),
        )
        .await;
        let request = actix_test::TestRequest::post()
            .uri("/governance/expire")
            .insert_header((AUTHORIZATION, "Bearer any-token"))
            .set_json(body)
            .to_request();
        let response = actix_test::call_service(&app, request).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(pool.get_mediator_timeouts(&party).await?.is_empty());
        Ok(())
    }

    /// `_Cancel` is controlled by the confirmer, this node's own member. A
    /// cancel timeout therefore never shows that the confirmer is gone.
    #[sqlx::test(migrator = "MIGRATOR")]
    async fn a_cancel_timeout_is_not_recorded(pool: SqlitePool) -> Result {
        let _serial = super::action_metrics_tests::SERIAL.lock().await;
        let party = CantonId::parse(&party())?;
        let ledger = RejectingLedger::new();
        ledger.release.notify_one();

        let (status, _) = post_to_writes(
            &pool,
            &ledger,
            "/governance/cancel",
            serde_json::json!({ "party_id": party, "confirmation_cid": "00c0ffee" }),
        )
        .await?;

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(pool.get_mediator_timeouts(&party).await?.is_empty());
        Ok(())
    }
}
