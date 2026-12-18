mod common;

use tracing::field::{Field, Visit};
use tracing_subscriber::{
    EnvFilter,
    field::RecordFields,
    fmt::{FormatFields, format::Writer},
};

use common::{Fixture, phases};

/// Initializes the tracing subscriber with one of two formats:
///
/// - **Full format** (when running under CI, or when
///   `INTEGRATION_TEST_FULL_LOG` is set): timestamp, level, target, message,
///   and structured fields. Useful for CI log archives and JSON parsing.
/// - **Minimal format** (the default for local runs): just the formatted
///   message text. The Given-When-Then DSL's message already encodes step
///   kind and name (e.g. `  GIVEN no party at this prefix yet`); timestamps,
///   targets, levels, and structured fields are stripped so the trace reads
///   like the spec sample in #56.
///
/// `try_init` is used so reruns in the same process don't double-init.
fn init_tracing() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let full_log =
        std::env::var("CI").is_ok() || std::env::var("INTEGRATION_TEST_FULL_LOG").is_ok();

    if full_log {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_target(false)
            .with_level(false)
            .without_time()
            .fmt_fields(MessageOnlyFields)
            .try_init();
    }
}

/// Field formatter that emits only the `message` field. Used by the minimal
/// (local) format to suppress structured fields like `step_kind=Given`,
/// `step_name=...`, `scenario=...` that the DSL attaches for JSON-formatter
/// consumption in CI.
struct MessageOnlyFields;

impl<'w> FormatFields<'w> for MessageOnlyFields {
    fn format_fields<R: RecordFields>(
        &self,
        mut writer: Writer<'w>,
        fields: R,
    ) -> std::fmt::Result {
        let mut visitor = MessageOnlyVisitor {
            writer: &mut writer,
        };
        fields.record(&mut visitor);
        Ok(())
    }
}

struct MessageOnlyVisitor<'a, 'w> {
    writer: &'a mut Writer<'w>,
}

impl<'a, 'w> Visit for MessageOnlyVisitor<'a, 'w> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            let _ = write!(self.writer, "{value}");
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.writer, "{value:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires localnet — set DECPM_E2E_TEST=add_hosts_archived_contracts_e2e in integration-tests/run.sh"]
async fn add_hosts_archived_contracts_e2e() -> anyhow::Result<()> {
    init_tracing();
    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    phases::external_party_add_hosts::run(&mut f).await?;
    phases::local_party_decentralization::run(&mut f).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires running localnet — invoke via integration-tests/run.sh"]
async fn governance_workflows_e2e() -> anyhow::Result<()> {
    init_tracing();

    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    // Regression guard for the subset-party hang: onboard a party with a
    // single invited peer (1 coordinator + 1 regular peer) before the
    // full-mesh happy path, which can't catch it because it invites everyone.
    phases::two_member_party::run(&mut f).await?;
    // Regression guard for #261: a party whose threshold equals its owner
    // count. The happy-path phases all use the majority default, where the
    // peers' namespace signatures alone satisfy the P2P and the coordinator's
    // missing one goes unnoticed.
    phases::unanimous_threshold_party::run(&mut f).await?;
    // #260: DecMan against a TLS-enabled Canton admin API. Runs here, before
    // any party includes P3, because it restarts that node against a TLS
    // terminator — this is the point in the suite where P3 is idle. It puts
    // P3 back on the plaintext port before returning.
    phases::canton_admin_tls::run(&mut f).await?;
    // Decentrally-hosted external-party onboarding, wallet-driven via the
    // /v0/tenant/* API: the key is generated + each transaction hash signed client-side
    // and the wallet calls /onboard on each host itself, hosting it across
    // P1+P2+P3 at a 2-of-3 confirmation threshold. No Noise mesh is involved (the
    // calls are plain HTTP to each host), so it can run anywhere in the suite.
    phases::external_party_tenant::run(&mut f).await?;
    // A host leaving on its own key: a fresh 2-of-3 party loses P3 through
    // /v0/tenant/unhost, then transacts on P1+P2. Same plain-HTTP path. It
    // uploads orphan-marker to P1 and P2 only, which the phases below already do.
    phases::external_party_unhost::run(&mut f).await?;
    // Serial-N+1 against a party that already exists: onboards on P1+P2, then
    // adds P3. Same plain-HTTP path, so it sits here with its sibling.
    phases::external_party_add_hosts::run(&mut f).await?;
    // The dApp's party creation: two owners and a covalidator, created through
    // the JSON Ledger API with the dApp's Rust. It touches only its own party.
    phases::dapp_party_onboarding::run(&mut f).await?;
    // A shared party's Canton Coin transfer through the dApp's transaction
    // requests. It creates its own owners and party.
    phases::dapp_shared_party_transfer::run(&mut f).await?;
    // Plan B1: an ordinary local party on P1 adopts a wallet-held key through
    // the adopt-key endpoints. Same plain-HTTP path, and it touches only its own
    // freshly allocated party, so it sits with the other two.
    phases::local_party_adopt_endpoints::run(&mut f).await?;
    // Spike: does Canton let an existing local party adopt a wallet key? The
    // answer decides whether Plan B1 exists at all.
    phases::local_party_adopt_key::run(&mut f).await?;
    // The two above, joined: convert a local party, add a second host to it,
    // replicate, and transact from both. P2 joins rather than P3, because
    // add_party_missing_dar needs P3 to stay without orphan-marker.
    phases::local_party_decentralization::run(&mut f).await?;
    phases::create_dec_party::run(&mut f).await?;
    // The tenant unhost must refuse a decentralized party, so it needs one.
    phases::external_party_unhost::refuses_a_decentralized_party(&mut f).await?;
    phases::distribute_dars::run(&mut f).await?;
    phases::check_peer_dars::run(&mut f).await?;
    phases::deploy_gov_core::run(&mut f).await?;
    phases::token_custody::run(&mut f).await?;
    phases::utility_onboarding::run(&mut f).await?;
    // Dual-decparty onboarding. Runs here for three reasons. It needs the
    // ProviderService that utility_onboarding sets. It must precede
    // contracts_quorum_completes, which leaves an unaccepted Contracts
    // invitation that this phase would accept by mistake. It must precede
    // kick, because the provider decparty needs all three members.
    //
    // Devnet is a shared network. Each run leaves a second decparty on it.
    // Devnet is therefore opt-in, through DECPM_IT_DUAL_GOV.
    match f.target {
        common::TestTarget::Localnet => {
            phases::dual_governance_onboarding::run(&mut f).await?;
        }
        common::TestTarget::Devnet => {
            if std::env::var("DECPM_IT_DUAL_GOV").is_ok() {
                phases::dual_governance_onboarding::run(&mut f).await?;
            }
        }
    }
    phases::generic_vote::run(&mut f).await?;
    phases::notification_feed::run(&mut f).await?;
    phases::owner_key_resilience::run(&mut f).await?;
    // Threshold/quorum coverage (signing-step hang fix + uncancellable stuck
    // run). Runs after the happy-path contracts/governance phases (so the extra
    // GovernanceRules deploy + workflow rows can't perturb their assertions) but
    // BEFORE `kick`, which removes a participant: the quorum case needs the
    // intact 3-member party (2 peers — one accepts, one stays absent). Both
    // phases clean up after themselves.
    phases::contracts_quorum_completes::run(&mut f).await?;
    phases::cancel_stuck_contracts::run(&mut f).await?;
    phases::kick::run(&mut f).await?;
    // Add-party edge cases must run while P3 is still OUT of the party
    // (validation 400s/409s, decline cascade, cancel cascade) — both
    // teardown paths leave P3 un-added for the happy-path phase below.
    phases::add_party_edge_cases::run(&mut f).await?;
    // Re-add the member kick just removed: full add flow (P3 key generation,
    // threshold signatures, topology growth, ACS sync, onboarding-flag
    // clearing) + the already-member and same-party 409 guards.
    phases::add_party::run(&mut f).await?;
    // Host P3 again after it un-hosts itself, with the party transacting the
    // whole time: the target must leave the synchronizer before the mapping
    // that hosts it is authorized (the 2026-09-16 MainNet incident, fixed).
    // Leaves the party as add_party left it: P1 + P2 + P3, threshold 2.
    phases::add_party_rehost_disconnect_first::run(&mut f).await?;
    // Threshold change on the restored 3-member party: down to 1 and back to
    // 2, so later phases still find the party at threshold 2.
    phases::change_threshold::run(&mut f).await?;
    // P1 swaps its Daml key for a new one, and the other members record it.
    // The rotation also retires a seeded legacy PartyToKeyMapping. P1 then
    // coordinates a deploy, which only completes with the new key. Localnet
    // only: the legacy seed writes topology directly.
    phases::rotate_key::run(&mut f).await?;
    // P3's participant keeps its keys in the localnet's mock AWS KMS. P3's
    // party key carries a KMS key id, P3 signs a deploy through AwsKmsSigner,
    // and then rotates its key to a new KMS key and signs again. Localnet only.
    phases::kms_party_keys::run(&mut f).await?;
    // A rotation that must stop: a node without KMS or the opt-out refuses to
    // start one, a cancelled run changes nothing, and the peers refuse a
    // proposal that replaces another member's key. Localnet only.
    phases::rotate_key_refusals::run(&mut f).await?;
    // A fresh party in the MainNet shape: P3 removes its own hosting entry and
    // stays a namespace owner. P1 lists P3's key as an owner that hosts
    // nothing, then kicks it with P2. Its own party, so the shared one stays
    // as change_threshold left it.
    phases::kick_owner_only::run(&mut f).await?;

    // ----------------------------------------------------------------------
    // Negative-path / chaos tests. They mutate workflow_runs (cancel/dismiss)
    // and intentionally kill+restart dec-party-manager processes, so they
    // run after the happy-path flow. Each generates its own fresh prefix and
    // dismisses the rows it creates. PIDs are tracked in `f.current_pids` so
    // restarts compose across phases.
    // ----------------------------------------------------------------------
    // Peer-health flip (kill a peer, assert P1 reports it Unreachable, restart,
    // assert Connected again). Runs first in the chaos block, where the mesh is
    // known healthy; it respawns P2 before returning so later phases see all
    // three nodes.
    phases::peer_health_flip::run(&mut f).await?;
    phases::identity_survives_dismiss::run(&mut f).await?;
    phases::cancel_cascades::run(&mut f).await?;
    phases::start_handler_conflict_409::run(&mut f).await?;
    phases::restart_coordinator_resume::run(&mut f).await?; // G1
    phases::restart_peer_resume::run(&mut f).await?; // G2
    phases::retry_coordinator_broadcast::run(&mut f).await?; // G3
    phases::dismiss_failed_cleans_artifacts::run(&mut f).await?; // G4
    phases::generate_keys_idempotent::run(&mut f).await?; // G7
    // G8 (peer 3-strikes abort) is intentionally NOT run. The
    // `peer_3_strikes_abort` phase is an unimplemented stub: exercising it
    // needs a raw-Noise-frame injection harness to feed a peer three
    // undeserializable payloads, which doesn't exist yet. Previously it was
    // called here and returned Ok(()) without asserting anything — a phase
    // that always "passed", i.e. misleading coverage — so it's left out of the
    // sequence until the harness lands. (Tracked by the TODO in that module.)
    // G9: restart with two concurrent kinds in flight — under the registry
    // model the recovery path must resume BOTH InProgress coordinator rows
    // (the old single-slot model resumed only the newest). Its original
    // disable reason (the shared per-kind dars_state singleton) no longer
    // exists.
    phases::restart_with_concurrent_kinds::run(&mut f).await?; // G9
    phases::retry_with_offline_peer::run(&mut f).await?; // P2
    // G12: cancelling one of two concurrent sibling runs must leave the
    // other's invites and peer rows untouched (instance-scoped CancelInvite +
    // per-instance cancel endpoint).
    phases::concurrent_sibling_cancel::run(&mut f).await?; // G12
    // G13: a delivered invitation must survive a peer restart (persisted +
    // reloaded at boot) and still be acceptable afterwards.
    phases::invite_survives_peer_restart::run(&mut f).await?; // G13
    // G14: declining one of two sibling invites fails only that run — the
    // peer-side mirror of G12 (decline routing + instance-stamped teardown).
    phases::concurrent_sibling_decline::run(&mut f).await?; // G14
    // G15: pending invitations from one coordinator are capped at 16, oldest
    // evicted — the only bound on invite intake now that busy-gating is gone.
    phases::invite_cap::run(&mut f).await?; // G15
    // G11 runs LAST: it is the heaviest phase (six concurrent coordinator
    // runs, twelve peer runs) and the full-feature test of concurrent
    // multi-instance workflows — full-mesh cross-acceptance of simultaneous
    // Onboarding + DARs coordinators on every node.
    phases::concurrent_cross_workflows::run(&mut f).await?; // G11

    // CIP-104 Mode A coupon-reassignment e2e (delegation model). The harness
    // seeds its own unassigned RewardCouponV2 coupons on localnet, so the assign
    // + 0.8/0.2 split run and assert on EVERY CI run. Devnet cannot synthesize
    // coupons, and the decparty this suite creates earns none. The devnet check
    // is therefore its own entrypoint, `devnet_reward_e2e`, which uses the
    // deployed cbtc-network decparty.
    if f.target == common::TestTarget::Localnet {
        phases::seed_reward_coupons::run(&mut f).await?;
        phases::coupon_reassignment::run(&mut f).await?;
    }

    // Kicks P3, seeds contracts of a package P3 lacks, and drives a re-add
    // that the DAR-preflight must reject — leaving P3 out of the party, so only
    // phases that want P3 out may run after it (the CIP-104 phases above need
    // P3 in).
    phases::add_party_missing_dar::run(&mut f).await?;
    // Purges what P3 still holds for the party it was just kicked from. It
    // reads P3's JSON Ledger API, which only localnet exposes, and relies on
    // the registrar party that dual_governance_onboarding creates there.
    if matches!(f.target, common::TestTarget::Localnet) {
        phases::purge_former_party::run(&mut f).await?;
    }
    // Restarts Canton with key download off and deploys once more for the
    // party, which must sign from DecMan's key store (#608). Key download
    // stays off, so only the Admin API auth phase may follow. Localnet only.
    phases::key_download_off::run(&mut f).await?;
    // Restarts Canton with the SV participant's Admin API check on, then
    // restarts P3 with Admin API credentials. It runs last because the check
    // stays on. Localnet only.
    phases::canton_admin_auth::run(&mut f).await?;
    Ok(())
}

/// Runs ONLY the wallet-driven external-party onboarding phase against a running
/// localnet. This is the whole-suite's `external_party_tenant` phase in
/// isolation, so you can iterate on that one workflow without the full sequence
/// above.
///
/// Invoke via `integration-tests/run-external-party.sh`, which brings up the
/// localnet + 3 dec-party-manager nodes and runs just this test. The phase talks
/// to each host over plain HTTP (no Noise mesh), so all it needs is fixture setup
/// + `discover_network_parties`, no earlier phases.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires running localnet — invoke via integration-tests/run-external-party.sh"]
async fn external_party_e2e() -> anyhow::Result<()> {
    init_tracing();

    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    phases::external_party_tenant::run(&mut f).await?;
    phases::external_party_unhost::run(&mut f).await?;
    phases::external_party_add_hosts::run(&mut f).await?;
    phases::dapp_party_onboarding::run(&mut f).await?;
    phases::dapp_shared_party_transfer::run(&mut f).await?;
    phases::local_party_adopt_endpoints::run(&mut f).await?;
    phases::local_party_decentralization::run(&mut f).await?;
    Ok(())
}

/// Runs ONLY the dual-decparty onboarding phase, plus the shortest chain that
/// reaches it. Use this to work on that phase without the full sequence.
///
/// `distribute_dars` is required: Canton must vet the DARs before `/contracts`
/// can create a `GovernanceRules` from `#governance-core-v1`. The chain omits
/// `check_peer_dars`, which only asserts, and `token_custody`, which is
/// unrelated. It therefore skips the chaos block, which is most of the suite's
/// run time.
///
/// Invoke with `DECPM_E2E_TEST=dual_governance_e2e ./integration-tests/run.sh`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires running localnet — invoke via integration-tests/run.sh"]
async fn dual_governance_e2e() -> anyhow::Result<()> {
    init_tracing();

    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    phases::create_dec_party::run(&mut f).await?;
    phases::distribute_dars::run(&mut f).await?;
    phases::deploy_gov_core::run(&mut f).await?;
    phases::utility_onboarding::run(&mut f).await?;
    phases::dual_governance_onboarding::run(&mut f).await?;
    Ok(())
}

/// Run the early and final add-member package guards with only their setup.
/// Invoke with `DECPM_E2E_TEST=add_party_package_validation_e2e ./integration-tests/run.sh`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires running localnet — invoke via integration-tests/run.sh"]
async fn add_party_package_validation_e2e() -> anyhow::Result<()> {
    init_tracing();
    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    phases::create_dec_party::run(&mut f).await?;
    phases::distribute_dars::run(&mut f).await?;
    phases::deploy_gov_core::run(&mut f).await?;
    phases::add_party_missing_dar::run(&mut f).await
}

/// Runs ONLY the CIP-104 reward phase, against a decparty that is already
/// deployed on devnet (`cbtc-network`). It onboards nothing and votes nothing.
/// The harness nodes assign the decparty's live coupons through its active
/// delegation, and the phase checks the split by value in PQS.
///
/// Devnet only, and opt-in twice over: it acts on a shared decparty's coupons.
/// The README's devnet section lists the inputs and the operational
/// preconditions.
///
/// Invoke with `DECPM_IT_REWARD=1 DECPM_E2E_TEST=devnet_reward_e2e
/// ./integration-tests/run.sh --target devnet`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires devnet and live cbtc-network coupons — invoke via integration-tests/run.sh --target devnet"]
async fn devnet_reward_e2e() -> anyhow::Result<()> {
    init_tracing();

    let mut f = Fixture::from_env()?;
    anyhow::ensure!(
        f.target == common::TestTarget::Devnet,
        "devnet_reward_e2e runs against devnet only; set DECPM_IT_TARGET=devnet \
         (./integration-tests/run.sh --target devnet)"
    );
    anyhow::ensure!(
        std::env::var("DECPM_IT_REWARD").is_ok_and(|v| !v.is_empty()),
        "devnet_reward_e2e assigns a shared decparty's live coupons; set DECPM_IT_REWARD=1 to \
         confirm"
    );
    f.discover_network_parties().await?;
    phases::coupon_reassignment_deployed::run(&mut f).await
}

/// Runs ONLY the former-party purge, plus the shortest chain that reaches it:
/// the chain that `dual_governance_e2e` uses, then a kick of P3. The kick
/// leaves P3 holding the main party's contracts while it still hosts the
/// registrar party, which is the state the purge phase needs.
///
/// Invoke with `DECPM_E2E_TEST=purge_former_party_e2e ./integration-tests/run.sh`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires running localnet — invoke via integration-tests/run.sh"]
async fn purge_former_party_e2e() -> anyhow::Result<()> {
    init_tracing();

    let mut f = Fixture::from_env()?;
    f.discover_network_parties().await?;
    phases::create_dec_party::run(&mut f).await?;
    phases::distribute_dars::run(&mut f).await?;
    phases::deploy_gov_core::run(&mut f).await?;
    phases::utility_onboarding::run(&mut f).await?;
    phases::dual_governance_onboarding::run(&mut f).await?;
    phases::kick::run(&mut f).await?;
    phases::purge_former_party::run(&mut f).await?;
    Ok(())
}
