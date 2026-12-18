use crate::{
    consts::{MAX_CONSECUTIVE_STEP_FAILURES, PEER_SILENCE_LIMIT},
    error::Result,
    noise::{MessageType, NoiseError, client::NoiseClient, is_transient},
    server::DeclineInvitationPayload,
    utils,
    workflow::validation,
};

/// Tell the coordinator this peer gave up on the run, so it stops waiting for a
/// completion that will never come (#442).
///
/// Sent as an abandoned `DeclineInvitation`, which a coordinator that predates
/// the flag still handles by failing the run. Retried for
/// [`PEER_SILENCE_LIMIT`]: a coordinator that cannot hear from this peer for
/// that long counts it out anyway, so only a report lost to a shorter outage
/// needs the retries. A 503 means the coordinator no longer has the run.
pub(super) async fn report_departure(client: NoiseClient, report: DeclineInvitationPayload) {
    let payload = match serde_json::to_vec(&report) {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!("Could not encode this peer's failure report: {e}");
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + PEER_SILENCE_LIMIT;
    loop {
        match client.report_failure(payload.clone()).await {
            Ok(()) => return,
            Err(NoiseError::BadStatusCode(code, _)) if code.as_u16() == 503 => {
                tracing::info!("Coordinator no longer runs this workflow; nothing to report");
                return;
            }
            Err(e)
                if is_transient(&e)
                    && tokio::time::Instant::now() + FAILURE_REPORT_BACKOFF < deadline =>
            {
                tracing::warn!("Could not report this peer's failure to the coordinator: {e}");
                tokio::time::sleep(FAILURE_REPORT_BACKOFF).await;
            }
            Err(e) => {
                tracing::warn!("Gave up reporting this peer's failure to the coordinator: {e}");
                return;
            }
        }
    }
}

/// Pause between attempts to report a peer's failure.
const FAILURE_REPORT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);

// Five pauses give uploads a sixty-second recovery window before the sixth attempt.
const SIGNATURE_UPLOAD_BACKOFF: std::time::Duration = std::time::Duration::from_secs(12);

const PEER_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Run `check`, and when it refuses on this node's owner-key records, run
/// `refresh` and `check` again. `refreshed` keeps the refresh to once per
/// run, so the refusals of one run cost at most one round of owner-key
/// requests.
pub(super) async fn check_with_one_owner_refresh<C, CheckFut, R, RefreshFut>(
    refreshed: &mut bool,
    mut check: C,
    refresh: R,
) -> Result
where
    C: FnMut() -> CheckFut,
    CheckFut: Future<Output = Result>,
    R: FnOnce() -> RefreshFut,
    RefreshFut: Future<Output = ()>,
{
    match check().await {
        Err(e) if !*refreshed && validation::is_owner_record_refusal(&e) => {
            *refreshed = true;
            tracing::info!(
                "{e:#}. Asking the peers for their owner keys once, then checking again"
            );
            refresh().await;
            check().await
        }
        outcome => outcome,
    }
}

/// Apply one retry budget to decoding, authorization, and execution failures.
/// Control messages do not reset it; only completing (or legitimately skipping)
/// a step does. The last failure returns immediately without another delay.
pub(super) async fn retry_peer_step(
    consecutive_failures: &mut usize,
    command: MessageType,
    reason: String,
) -> Result {
    *consecutive_failures += 1;
    // The retry below then resolves the successor synchronizer after an LSU.
    utils::forget_synchronizer_id_on_unknown_store(&reason);
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        error = %reason,
        "Peer step failed"
    );
    if *consecutive_failures >= MAX_CONSECUTIVE_STEP_FAILURES {
        anyhow::bail!(
            "Aborting peer after {MAX_CONSECUTIVE_STEP_FAILURES} consecutive step failures \
             ({command:?}): {reason}"
        );
    }
    tokio::time::sleep(PEER_RETRY_BACKOFF).await;
    Ok(())
}

/// Upload failures have their own budget: successful polling or signing cannot reset it.
pub(super) async fn record_signature_upload(
    consecutive_failures: &mut usize,
    command: MessageType,
    outcome: Result,
) -> Result {
    let Err(error) = outcome else {
        *consecutive_failures = 0;
        return Ok(());
    };
    *consecutive_failures += 1;
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        error = %error,
        "Signature upload failed"
    );
    if *consecutive_failures >= MAX_CONSECUTIVE_STEP_FAILURES {
        anyhow::bail!(
            "Peer failed: signature upload failed after {count} consecutive attempts ({command:?}): {error}",
            count = *consecutive_failures
        );
    }
    tracing::warn!(
        ?command,
        attempt = *consecutive_failures,
        backoff_seconds = SIGNATURE_UPLOAD_BACKOFF.as_secs(),
        "Retrying signature upload"
    );
    tokio::time::sleep(SIGNATURE_UPLOAD_BACKOFF).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signature_upload_recovers_and_resets_budget() {
        let mut failures = 0;
        let start = tokio::time::Instant::now();
        record_signature_upload(
            &mut failures,
            MessageType::SignAddParty,
            Err(anyhow::anyhow!("temporary storage outage")),
        )
        .await
        .unwrap();
        assert_eq!(failures, 1);
        assert!(start.elapsed() >= SIGNATURE_UPLOAD_BACKOFF);
        record_signature_upload(&mut failures, MessageType::SignAddParty, Ok(()))
            .await
            .unwrap();
        assert_eq!(failures, 0);
        record_signature_upload(
            &mut failures,
            MessageType::SignAddParty,
            Err(anyhow::anyhow!("another outage")),
        )
        .await
        .unwrap();
        assert_eq!(failures, 1);
    }

    #[tokio::test]
    async fn signature_upload_exhaustion_reports_cause() {
        let mut failures = 0;
        let start = tokio::time::Instant::now();
        for attempt in 1..MAX_CONSECUTIVE_STEP_FAILURES {
            record_signature_upload(
                &mut failures,
                MessageType::SignChangeThreshold,
                Err(anyhow::anyhow!("local artifact missing")),
            )
            .await
            .unwrap();
            assert_eq!(failures, attempt);
        }
        let error = record_signature_upload(
            &mut failures,
            MessageType::SignChangeThreshold,
            Err(anyhow::anyhow!("local artifact missing")),
        )
        .await
        .unwrap_err();
        assert_eq!(failures, MAX_CONSECUTIVE_STEP_FAILURES);
        assert!(start.elapsed() >= std::time::Duration::from_secs(60));
        let report = format!("{error:#}");
        assert!(report.contains("SignChangeThreshold"));
        assert!(report.contains(&failures.to_string()));
        assert!(report.contains("local artifact missing"));
    }

    fn record_refusal() -> anyhow::Error {
        anyhow::Error::new(validation::OwnerRecordRefusal(
            "no owner key on record".to_string(),
        ))
    }

    /// The case of #624: the first check refuses on a missing record, the
    /// refresh fills it, and the second check passes.
    #[tokio::test]
    async fn a_record_refusal_refreshes_once_and_checks_again() -> Result {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                let refused = refreshes.get() == 0;
                async move {
                    if refused {
                        Err(record_refusal())
                    } else {
                        Ok(())
                    }
                }
            },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await?;
        assert_eq!((checks.get(), refreshes.get()), (2, 1));
        assert!(refreshed);
        Ok(())
    }

    /// A refresh that cannot fill the record leaves the refusal in place.
    /// A later attempt of the same run does not refresh again.
    #[tokio::test]
    async fn a_run_refreshes_its_owner_records_only_once() {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        for expected_checks in [2, 3, 4] {
            let outcome = check_with_one_owner_refresh(
                &mut refreshed,
                || {
                    checks.set(checks.get() + 1);
                    async { Err(record_refusal()) }
                },
                || async { refreshes.set(refreshes.get() + 1) },
            )
            .await;
            let refusal = outcome.expect_err("a record that stays missing still refuses");
            assert!(validation::is_owner_record_refusal(&refusal));
            // The first attempt checks twice around its refresh. Each later
            // attempt checks once, with no refresh.
            assert_eq!(checks.get(), expected_checks);
        }
        assert_eq!(refreshes.get(), 1);
    }

    /// A check that passes costs no refresh and keeps the run's one refresh
    /// for later.
    #[tokio::test]
    async fn a_passing_check_neither_refreshes_nor_checks_twice() -> Result {
        let checks = std::cell::Cell::new(0);
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                async { Ok(()) }
            },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await?;
        assert_eq!((checks.get(), refreshes.get()), (1, 0));
        assert!(!refreshed);
        Ok(())
    }

    /// After the refresh, the second check decides. A record refusal that
    /// turns into another refusal reports the other refusal, not the stale
    /// first one.
    #[tokio::test]
    async fn the_check_after_the_refresh_decides_the_outcome() {
        let checks = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || {
                checks.set(checks.get() + 1);
                let first = checks.get() == 1;
                async move {
                    if first {
                        Err(record_refusal())
                    } else {
                        Err(anyhow::anyhow!("DNS proposal repeats an owner namespace"))
                    }
                }
            },
            || async {},
        )
        .await;
        let error = outcome.expect_err("the second check refused");
        assert_eq!(error.to_string(), "DNS proposal repeats an owner namespace");
        assert!(!validation::is_owner_record_refusal(&error));
        assert_eq!(checks.get(), 2);
    }

    /// A refusal that is not about the records does not use up the run's
    /// one refresh. A record refusal later in the same run still refreshes.
    #[tokio::test]
    async fn another_refusal_keeps_the_runs_refresh_for_a_record_refusal() {
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(anyhow::anyhow!("DNS proposal repeats an owner namespace")) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 0);

        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(record_refusal()) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 1);
        assert!(refreshed);
    }

    /// A refusal that the records do not decide gains nothing from a refresh.
    #[tokio::test]
    async fn another_refusal_does_not_refresh() {
        let refreshes = std::cell::Cell::new(0);
        let mut refreshed = false;
        let outcome = check_with_one_owner_refresh(
            &mut refreshed,
            || async { Err(anyhow::anyhow!("DNS proposal repeats an owner namespace")) },
            || async { refreshes.set(refreshes.get() + 1) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(refreshes.get(), 0);
        assert!(!refreshed);
    }
}
