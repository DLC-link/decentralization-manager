/// Maximum number of retry attempts for topology propagation checks.
/// Default value; the actual budget is read via [`topology_retry_max_attempts`].
pub const TOPOLOGY_RETRY_MAX_ATTEMPTS: usize = 30;

/// Delay in seconds between retry attempts for topology operations.
/// Default value; the actual delay is read via [`topology_retry_delay_secs`].
pub const TOPOLOGY_RETRY_DELAY_SECS: u64 = 2;

/// Maximum retry attempts for topology propagation, configurable at runtime
/// via the `DECPM_TOPOLOGY_RETRY_MAX_ATTEMPTS` env var. Defaults to
/// [`TOPOLOGY_RETRY_MAX_ATTEMPTS`] (30) when unset or unparseable.
///
/// On devnet, Canton's topology read API response time varies significantly
/// across runs — a 60s budget (30 × 2s) sometimes covers the worst case,
/// sometimes doesn't. Operators running against a slow synchronizer can
/// raise this without recompiling.
pub fn topology_retry_max_attempts() -> usize {
    std::env::var("DECPM_TOPOLOGY_RETRY_MAX_ATTEMPTS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(TOPOLOGY_RETRY_MAX_ATTEMPTS)
}

/// Delay between topology-poll attempts, configurable via the
/// `DECPM_TOPOLOGY_RETRY_DELAY_SECS` env var. Defaults to
/// [`TOPOLOGY_RETRY_DELAY_SECS`] (2) when unset or unparseable.
pub fn topology_retry_delay_secs() -> u64 {
    std::env::var("DECPM_TOPOLOGY_RETRY_DELAY_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(TOPOLOGY_RETRY_DELAY_SECS)
}

/// How many times a broken ACS transfer is restarted from block 1 inside one
/// disconnect window. Default; read via [`acs_import_attempts_in_window`].
///
/// Deliberately small: `ExportPartyAcs` cannot resume, so every restart
/// re-streams the whole snapshot — on a terabyte-scale party that is hours to
/// days, all of it with the participant disconnected. Resilience against
/// blips belongs in the per-block re-asks ([`acs_block_fetch_attempts`]),
/// which lose nothing; a full restart is the last resort.
pub const ACS_IMPORT_ATTEMPTS_IN_WINDOW: usize = 2;

/// How many times one ACS block is re-asked, with doubling backoff capped at
/// [`ACS_BLOCK_FETCH_MAX_DELAY_SECS`], before the transfer counts as broken.
/// Default; read via [`acs_block_fetch_attempts`]. The source replays the
/// block it served last, so a re-ask is always safe and costs nothing but
/// time: 12 attempts is roughly nine minutes of patience, enough for a
/// load-balancer blip or a coordinator pod coming back.
pub const ACS_BLOCK_FETCH_ATTEMPTS: u32 = 12;

/// Upper bound on the backoff between two re-asks of the same ACS block.
pub const ACS_BLOCK_FETCH_MAX_DELAY_SECS: u64 = 60;

/// Whole-transfer restarts inside the disconnect window, configurable via
/// `DECPM_ACS_IMPORT_ATTEMPTS`. Defaults to [`ACS_IMPORT_ATTEMPTS_IN_WINDOW`].
pub fn acs_import_attempts_in_window() -> usize {
    std::env::var("DECPM_ACS_IMPORT_ATTEMPTS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(ACS_IMPORT_ATTEMPTS_IN_WINDOW)
}

/// Re-asks of one ACS block, configurable via `DECPM_ACS_BLOCK_FETCH_ATTEMPTS`.
/// Defaults to [`ACS_BLOCK_FETCH_ATTEMPTS`].
pub fn acs_block_fetch_attempts() -> u32 {
    std::env::var("DECPM_ACS_BLOCK_FETCH_ATTEMPTS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(ACS_BLOCK_FETCH_ATTEMPTS)
}

/// Maximum number of consecutive failures before a peer-side workflow step
/// aborts the whole workflow.
///
/// The peer event loop in `src/workflow/peer/run.rs` retries each step on
/// Canton-side errors (the most common being
/// `TOPOLOGY_NO_APPROPRIATE_SIGNING_KEY_IN_STORE` when the synchronizer
/// hasn't fully reconciled a freshly-restarted participant's signing keys
/// yet). The previous hardcoded 3-attempt × 2s budget (6s window) was
/// tuned for localnet's docker-compose Canton, which reconciles in ms.
/// On devnet's kubectl-tunneled Canton — especially right after a chaos
/// phase restart — the reconciliation can take 10–20s; all three attempts
/// can land inside the same slow window and the peer aborts unnecessarily.
///
/// 6 attempts × 2s = 12s gives the same retry cadence with twice the
/// total window, which has comfortably covered the observed Canton
/// reconciliation lag in lived devnet runs. Production behavior on a
/// healthy synchronizer is unchanged because the first attempt continues
/// to succeed the vast majority of the time.
pub const MAX_CONSECUTIVE_STEP_FAILURES: usize = 6;

/// How many consecutive "no active workflow" replies (HTTP 503 from the
/// coordinator's always-on listener) a peer tolerates before abandoning a
/// resumed run.
///
/// A peer reaches the listener but finds no workflow registered in two cases:
///   1. Transient — the coordinator restarted and `recover_in_progress_workflows`
///      hasn't re-registered the active-workflow slot yet (a sub-second-to-a-few-
///      seconds window after the listener starts accepting).
///   2. Permanent — the coordinator's workflow was cancelled or dismissed while
///      this peer was offline, so the slot will never be populated.
///
/// Replying `Wait` to case 2 would leave the peer polling forever, keeping its
/// run InProgress and the node perpetually "busy" to invite / pre-flight checks.
/// We instead give up after this many polls. The counter resets on any real
/// reply, so case 1 rides through. 4 polls × 5s ≈ 20s: long enough to cover a
/// slow resume, short enough that a dismissed run is cleaned up promptly.
/// Minimum dec-party-manager version every workflow participant must run.
///
/// 0.1.9 introduced concurrent multi-instance workflows with a breaking Noise
/// wire format (version byte + instance routing); older builds cannot even
/// parse the new frames. Workflow starts probe every invitee's `Health` and
/// refuse to send invites unless each one POSITIVELY reports a version >= this
/// — an old build answers the (unparseable-to-it) probe with a 503, so
/// "no verifiable version" is treated as incompatible rather than assumed OK.
pub const MIN_PEER_VERSION: &str = "0.1.9";

/// A peer signs a kick of an owner that hosts no participant. Older peers
/// refuse one, so a coordinator checks every invitee lists this first.
pub const OWNER_ONLY_KICK: &str = "owner-only-kick";

/// A peer reads a rotate-key invitation. Older peers cannot decode one, so
/// a coordinator checks every invitee lists this first.
pub const ROTATE_KEY: &str = "rotate-key";

/// A peer reads each DAR of a Dars run with `RequestDar` and leaves the
/// bundle on the coordinator. It pulls only when the accepted invitation
/// carries the coordinator's run instance and one hash for each DAR; without
/// them it takes the bundle. A coordinator checks every invitee lists this
/// before it starts a run whose bundle is above the chunked limit.
///
/// The flag also implies the cap: a peer that lists it accepts at most
/// [`MAX_DAR_PULL_TOTAL`] bytes of DARs in one run. A later change to the cap
/// therefore needs a new feature name, so a coordinator can tell the peers
/// apart.
pub const PER_DAR_PULL: &str = "per-dar-pull";

/// The most bytes a peer pulls for one Dars run, summed over the sizes the
/// coordinator announces for its DARs. It is far above any real package set.
///
/// Each DAR stays in memory until the whole set passes its hash check. The
/// peer refuses the run once the sum passes this cap. For a chunked DAR it
/// checks before it reads the chunks of that DAR. An inline DAR, at most
/// 1 MiB, arrives whole before the check. A run therefore holds at most this
/// many DAR bytes plus one reply of at most `noise::MAX_REPLY_SIZE`.
pub const MAX_DAR_PULL_TOTAL: usize = 256 * 1024 * 1024;

/// Workflow features this build supports beyond [`MIN_PEER_VERSION`]. The
/// Health reply lists them, so a coordinator can refuse a run that a peer
/// would refuse, before it invites anyone. Every build reports the same
/// version until a release bumps it, so the version cannot tell them apart.
pub const ADD_PARTY_DISCONNECT_ACK: &str = "add-party-disconnect-ack";

pub const FEATURES: &[&str] = &[
    OWNER_ONLY_KICK,
    ROTATE_KEY,
    ADD_PARTY_DISCONNECT_ACK,
    PER_DAR_PULL,
];

/// Retry budget for the peer's decline notification to the coordinator.
///
/// Deliberately NOT the fast-transport `noise_retry` profile (2 attempts,
/// 250 ms backoff): a coordinator run only becomes routable once its spawned
/// task has sent invites, slept its peer-grace period, and called
/// `set_active` — ~2s after start. A peer declining the moment the invite
/// card appears (a real operator pattern, reproduced by G14 in CI) hits that
/// window and gets 503s; the fast profile's retries are exhausted inside it
/// and the coordinator's human-paced run then hangs forever. 5 attempts at
/// 2s spacing rides out any plausible init window.
pub const DECLINE_NOTIFY_MAX_ATTEMPTS: usize = 5;
pub const DECLINE_NOTIFY_BACKOFF_SECS: u64 = 2;

pub const MAX_CONSECUTIVE_NO_WORKFLOW_POLLS: usize = 4;

/// How long a coordinator waits on a peer it cannot hear from before it counts
/// the peer out of a run, and how long a peer that gave up keeps trying to tell
/// the coordinator.
///
/// "Hear from" means authenticated Noise traffic in either direction: the
/// peer's own requests, or a heartbeat ping the coordinator sends and the peer
/// answers. Heartbeats run on their own task, so a peer busy in a long step
/// (DAR vetting, a multi-hour ACS import) is still heard. A live peer is never
/// silent for much more than 30s: 15s until the entry goes stale, one 5s tick,
/// and a 10s ping timeout.
///
/// Ten minutes outlasts the longest outage a peer rides out on its own side,
/// the ~9-minute ACS block re-ask budget ([`ACS_BLOCK_FETCH_ATTEMPTS`]), so the
/// coordinator never gives up on a peer that has not yet given up on it. It
/// also outlasts a pod restart, after which a peer resumes its run.
pub const PEER_SILENCE_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

/// How long a DAR distribution run waits for its peers to join before it
/// fails.
///
/// A peer's operator accepts the invitation by hand, so the limit covers a
/// weekend. Without a limit, runs whose peers never accept stay in progress
/// for good and pile up. A retry starts the wait again.
pub const DARS_PEER_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(72 * 60 * 60);

/// Delay before a peer re-polls the coordinator after a `Wait` reply, in
/// milliseconds.
/// Default value; the actual delay is read via [`peer_wait_poll_delay_ms`].
pub const PEER_WAIT_POLL_DELAY_MS: u64 = 2000;

/// How long a peer waits before asking the coordinator for its next command
/// again, configurable via the `DECPM_PEER_WAIT_POLL_DELAY_MS` env var.
/// Defaults to [`PEER_WAIT_POLL_DELAY_MS`] (2000) when unset or unparseable.
///
/// This is the cadence of the peer event loop in `workflow/peer/run.rs`: whenever
/// the coordinator has no command ready it answers `Wait`, and the peer sleeps
/// this long before asking again. It therefore quantizes every multi-step
/// workflow — a run that needs N polls cannot finish faster than N times this
/// value, whatever the work actually costs.
///
/// 2s is right against a real synchronizer, where each coordinator step is a
/// 10-30s Canton round trip and the poll is noise. On a single-container
/// localnet the step lands in milliseconds, so the quantization *is* the
/// runtime; the integration-test harness lowers it.
pub fn peer_wait_poll_delay_ms() -> u64 {
    std::env::var("DECPM_PEER_WAIT_POLL_DELAY_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(PEER_WAIT_POLL_DELAY_MS)
}

/// Additional wait time in seconds for Canton topology propagation
/// After topology becomes effective, Canton needs time to propagate updates
/// to the sequencer's topology state. Without this wait, transactions may be
/// rejected with LOCAL_VERDICT_TIMEOUT.
///
/// Default value; the actual delay is read via
/// [`topology_propagation_delay_secs`].
pub const TOPOLOGY_PROPAGATION_DELAY_SECS: u64 = 30;

/// Post-submission topology propagation wait, configurable via the
/// `DECPM_TOPOLOGY_PROPAGATION_DELAY_SECS` env var. Defaults to
/// [`TOPOLOGY_PROPAGATION_DELAY_SECS`] (30) when unset or unparseable.
///
/// The 30s default is sized for a real multi-node synchronizer, where the
/// sequencer's topology state settles well after the transaction becomes
/// effective. A single-container localnet settles in under a second, so the
/// integration-test harness lowers it.
pub fn topology_propagation_delay_secs() -> u64 {
    std::env::var("DECPM_TOPOLOGY_PROPAGATION_DELAY_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(TOPOLOGY_PROPAGATION_DELAY_SECS)
}

// Base directory names (relative to root directory)
/// Data directory name (contains the Noise key, SQLite database, and DARs)
pub const DATA_DIR: &str = "data";

/// Noise private key filename (inside data/)
pub const NOISE_KEY_FILENAME: &str = "noise.key";

/// SQLite database filename (inside data/)
pub const DB_FILENAME: &str = "decpm.db";
