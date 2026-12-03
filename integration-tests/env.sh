#!/bin/bash

# Integration test environment — shared variables and utility functions.
# Sourced by run.sh and all workflow scripts.

# Exit on error; treat unset variables as failure
set -eu

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"

# ============================================================================
# Constants
# ============================================================================

# Resolve project root (parent of integration-tests/)
SCRIPT_DIR="${SCRIPT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"

# Localnet's Canton is a single container, so topology settles in under a
# second and the 30s production default is pure sleep. devnet.env.sh
# deliberately does NOT set this — devnet is a real network.
export DECPM_TOPOLOGY_PROPAGATION_DELAY_SECS=3

# The reward-automation tick. Exported, not passed as a command prefix like
# common.sh's other node env, because the chaos phases respawn nodes from the
# Rust harness (tests/common/processes.rs), which inherits this process's
# environment. A prefix-only value silently left every respawned node on the
# 300s production default, so `coupon_reassignment` — which runs after the
# chaos block — waited on whichever tick that node happened to be on. That is
# the 48s/109s/219s spread this phase showed across runs.
export DECPM_REWARD_AUTOMATION_INTERVAL_SECS=3

# The External Parties snapshot TTL. The add-hosts phase polls
# /external-parties for a host count that changes after the first scan, and
# the 300s production default outlasts that step's 180s deadline. Exported for
# the same respawn reason as the reward tick above.
export DECPM_EXTERNAL_PARTIES_TTL_SECS=3

# The peer's coordinator-poll cadence, which quantizes every multi-step
# workflow: 100% of the suite's waits >=2s floored to an even second on the 2s
# default, and "onboarding reaches completed" was exactly 22.0s (11 polls) in
# five runs out of five. 500ms rather than something smaller because each poll
# is a fresh Noise connection, and this runner is CPU-sensitive enough that
# handshake pressure has stalled the mesh before. devnet keeps the 2s default —
# there a coordinator step is a real Canton round trip.
export DECPM_PEER_WAIT_POLL_DELAY_MS=500

# Localnet. CI runs the suite once per Splice version and sets this.
LOCALNET_VERSION="${LOCALNET_VERSION:-0.10.0}"
LOCALNET_BUNDLE_URL="https://github.com/digital-asset/decentralized-canton-sync/releases/download/v${LOCALNET_VERSION}/${LOCALNET_VERSION}_splice-node.tar.gz"
LOCALNET_CACHE_DIR="$SCRIPT_DIR/.localnet"
LOCALNET_COMPOSE_DIR="$LOCALNET_CACHE_DIR/splice-node/docker-compose/localnet"

# Canton ports (compose.yaml: prefix + suffix, e.g. "3" + "901" = 3901)
# dec-party-manager instance 1 → App Provider
P1_CANTON_LEDGER=3901
P1_CANTON_ADMIN=3902
# dec-party-manager instance 2 → App User
P2_CANTON_LEDGER=2901
P2_CANTON_ADMIN=2902
# dec-party-manager instance 3 → SV
P3_CANTON_LEDGER=4901
P3_CANTON_ADMIN=4902

# The canton_admin_auth phase turns on the SV participant's (P3's) Admin API
# check. The participant then accepts only HS256 tokens signed with this
# secret, for this audience, from these users. The phase's fake IdP issues
# DecMan's tokens, and Splice's SV apps sign their own. Exported for the phase.
export LOCALNET_ADMIN_AUTH_SECRET="decman-it-admin-api-hmac-secret"
export LOCALNET_ADMIN_AUTH_AUDIENCE="decman-it-admin-api"
export LOCALNET_ADMIN_AUTH_DECMAN_USER="decman-it-admin"
LOCALNET_ADMIN_AUTH_SPLICE_USER="localnet-sv-splice"

# The SV participant (P3) keeps its keys in a mock AWS KMS, which
# localnet-kms.yaml starts. The suite therefore runs DecMan's KMS path: the
# custody rule sees real KMS key ids, and P3 signs its deploys through
# AwsKmsSigner. DecMan reaches the mock on this host port. Exported for the
# chaos respawns, like the settings above. Only P3 holds KMS keys, so P1 and
# P2 never call the mock.
export LOCALNET_KMS_PORT="${LOCALNET_KMS_PORT:-4599}"
export AWS_ENDPOINT_URL_KMS="http://127.0.0.1:${LOCALNET_KMS_PORT}"
export AWS_REGION=us-east-1
export AWS_ACCESS_KEY_ID=localnet
export AWS_SECRET_ACCESS_KEY=localnet
# P1 and P2 keep their keys in the software vault, so they need the opt-out
# and keep copies in DecMan's key store. P3's keys are in the KMS, so it runs
# the strict rule.
export P1_ALLOW_SOFTWARE_PARTY_KEYS=true
export P2_ALLOW_SOFTWARE_PARTY_KEYS=true
export P3_ALLOW_SOFTWARE_PARTY_KEYS=false

# dec-party-manager HTTP and Noise ports
P1_HTTP=8081
P1_NOISE=9001
P2_HTTP=8082
P2_NOISE=9002
P3_HTTP=8083
P3_NOISE=9003

P1_METRICS=9464
P2_METRICS=9465
P3_METRICS=9466

# Paths
DEV_DIR=$(mktemp -d "${TMPDIR:-/tmp}/decman-it-XXXXXX")
DARS_DIR="$SCRIPT_DIR/releases/v0/rc4"
BINARY="$SCRIPT_DIR/target/release-ci/dec-party-manager"

# JWT token for Canton ledger access (HS256, secret "unsafe",
# aud "https://canton.network.global"). Shared by deploy-gov-core.sh and any
# workflow script that calls the JSON Ledger API or runs `dpm script` directly.
MOCK_TOKEN="eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJodHRwczovL2NhbnRvbi5uZXR3b3JrLmdsb2JhbCIsImlhdCI6MTc2Mzc0ODcwMiwic3ViIjoibGVkZ2VyLWFwaS11c2VyIn0.vpkfH4SoM9AZqbE38W4hrvl3xxy69jYs4u8gveskw9k"

# Process tracking
PIDS=()

# ============================================================================
# Cleanup
# ============================================================================

cleanup() {
    echo ""
    echo "Cleaning up..."

    # Kill dec-party-manager processes. The binary ignores SIGTERM today, so
    # plain `kill` without escalation leaks orphaned processes that hold the
    # Noise/HTTP ports until the host reboots. Send SIGTERM first (give the
    # process a chance to shut down cleanly if it ever starts honoring it),
    # wait briefly, then SIGKILL anything still alive.
    # Guard the array expansions: macOS ships bash 3.2, which treats
    # "${arr[@]}" on an EMPTY array as an unbound-variable error under `set -u`.
    # cleanup() runs as an EXIT trap, so on an early failure (before start_nodes
    # populates PIDS) an unguarded loop aborts here and masks the real error.
    if [ "${#PIDS[@]}" -gt 0 ]; then
        for pid in "${PIDS[@]}"; do
            if kill -0 "$pid" 2>/dev/null; then
                kill "$pid" 2>/dev/null || true
            fi
        done
        sleep 2
        for pid in "${PIDS[@]}"; do
            if kill -0 "$pid" 2>/dev/null; then
                kill -9 "$pid" 2>/dev/null || true
            fi
        done
    fi

    # Also kill any processes the Rust chaos phases respawned during the run.
    # Each restart appends one PID per line to $DEV_DIR/restarted-pids so the
    # cleanup() trap reaps them even if cargo test panics or aborts.
    if [ -n "${DEV_DIR:-}" ] && [ -f "$DEV_DIR/restarted-pids" ]; then
        while IFS= read -r pid; do
            if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
                kill -9 "$pid" 2>/dev/null || true
            fi
        done < "$DEV_DIR/restarted-pids"
    fi

    # run.sh may still have `docker compose up --wait` in flight (it backgrounds
    # the bring-up to overlap it with the build). Settle it first: stop_localnet's
    # `down -v` racing a live `up` leaves half-created containers and volumes
    # behind, which fails the next run's port checks.
    #
    # Deliberately NOT a plain `kill` on the pid: that pid is the subshell
    # wrapper, and `docker compose` is its child. Killing the wrapper orphans
    # compose and `down -v` still races a live `up` — the very thing this
    # guards. Signalling a process group is not an option either: a background
    # job in a non-interactive shell shares the script's own group (verified),
    # so `kill -- -$pid` would target this script.
    #
    # So: let it finish, bounded, and only then take down the whole subtree.
    if [ -n "${CANTON_BRINGUP_PID:-}" ] && kill -0 "$CANTON_BRINGUP_PID" 2>/dev/null; then
        echo "Letting the background Canton bring-up settle before teardown..."
        _bringup_waited=0
        while kill -0 "$CANTON_BRINGUP_PID" 2>/dev/null && [ "$_bringup_waited" -lt 240 ]; do
            sleep 1
            _bringup_waited=$((_bringup_waited + 1))
        done
        if kill -0 "$CANTON_BRINGUP_PID" 2>/dev/null; then
            echo "Bring-up overstayed ${_bringup_waited}s; terminating it and its compose child"
            pkill -P "$CANTON_BRINGUP_PID" 2>/dev/null || true
            sleep 2
            pkill -9 -P "$CANTON_BRINGUP_PID" 2>/dev/null || true
            kill -9 "$CANTON_BRINGUP_PID" 2>/dev/null || true
        fi
        wait "$CANTON_BRINGUP_PID" 2>/dev/null || true
    fi
    if [ -n "${CANTON_BRINGUP_LOG:-}" ] && [ -f "$CANTON_BRINGUP_LOG" ]; then
        cat "$CANTON_BRINGUP_LOG"
        rm -f "$CANTON_BRINGUP_LOG"
    fi

    # Stop localnet
    stop_localnet

    # Preserve the per-node stderr logs before wiping the temp directory —
    # they are the only record of node-side WARN/ERROR lines (each node's
    # output is redirected to $DEV_DIR/participant-N/stderr.log, invisible in
    # the runner's stdout). Set DECPM_IT_LOG_DIR (CI does, on failure-upload)
    # to copy them out; unset means the old wipe-everything behaviour.
    if [ -n "$DEV_DIR" ] && [ -d "$DEV_DIR" ] && [ -n "${DECPM_IT_LOG_DIR:-}" ]; then
        mkdir -p "$DECPM_IT_LOG_DIR"
        for i in 1 2 3; do
            cp "$DEV_DIR/participant-$i/stderr.log" \
                "$DECPM_IT_LOG_DIR/participant-$i.stderr.log" 2>/dev/null || true
        done
    fi

    # Remove temp directory
    if [ -n "$DEV_DIR" ] && [ -d "$DEV_DIR" ]; then
        rm -rf "$DEV_DIR"
    fi

    wait 2>/dev/null || true
    echo "Cleanup complete"
}

# ============================================================================
# Localnet management
# ============================================================================

download_localnet() {
    if [ -d "$LOCALNET_CACHE_DIR/splice-node" ]; then
        echo "Localnet bundle already cached"
        return 0
    fi

    echo "Downloading localnet bundle v${LOCALNET_VERSION}..."
    mkdir -p "$LOCALNET_CACHE_DIR"
    curl -fSL "$LOCALNET_BUNDLE_URL" -o "$LOCALNET_CACHE_DIR/splice-node.tar.gz"

    echo "Extracting..."
    tar xzf "$LOCALNET_CACHE_DIR/splice-node.tar.gz" -C "$LOCALNET_CACHE_DIR"
    rm -f "$LOCALNET_CACHE_DIR/splice-node.tar.gz"

    echo "Localnet bundle ready"
}

# The bundle founds the DSO with the MainNet ACS commitment interval of 1800s.
# The re-host phase checks P3's commitments, and a phase lasts minutes, so at
# that interval it never sees a compared period. The SV app keeps the
# synchronizer on the DsoRules value, so the interval is set where the DSO is
# founded. Idempotent: the bundle stays cached between runs.
LOCALNET_ACS_COMMITMENT_INTERVAL="30s"

configure_localnet_reconciliation() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/splice/sv/app.conf"
    if grep -q "acs-commitment-reconciliation-interval" "$conf"; then
        return 0
    fi
    awk -v interval="$LOCALNET_ACS_COMMITMENT_INTERVAL" '
        { print }
        /type = found-dso/ { print "      acs-commitment-reconciliation-interval = " interval }
    ' "$conf" > "$conf.tmp"
    mv "$conf.tmp" "$conf"
    grep -q "acs-commitment-reconciliation-interval" "$conf" || {
        echo "Failed to set the ACS commitment interval in $conf" >&2
        return 1
    }
}

# Canton turns the old ACS commitment processor off from protocol version 36,
# and the localnet founds the synchronizer on 36 or later. The re-host phase
# reads P3's commitments with LookupReceivedAcsCommitments, and only the old
# processor feeds that RPC. Every participant inherits `_participant`, and
# HOCON resolves `${_participant}` after the whole file merges, so one line at
# the end reaches all three. Idempotent: the bundle stays cached between runs.
configure_localnet_commitments() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    if grep -q "disable-old-acs-commitment-processor" "$conf"; then
        return 0
    fi
    printf '\n_participant.parameters.acs-commitments.disable-old-acs-commitment-processor = never\n' >> "$conf"
    grep -q "disable-old-acs-commitment-processor" "$conf" || {
        echo "Failed to keep the old ACS commitment processor on in $conf" >&2
        return 1
    }
}

# Splice 0.10 turns Canton's repair commands off by default, which removes
# PurgeContracts. DecMan's purge of a former party needs it, and an operator
# who purges turns it on the same way. Idempotent, like the patch above.
configure_localnet_repair() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    if grep -q "enable-repair-commands" "$conf"; then
        return 0
    fi
    printf '\ncanton.features.enable-repair-commands = yes\n' >> "$conf"
    grep -q "enable-repair-commands" "$conf" || {
        echo "Failed to turn on Canton's repair commands in $conf" >&2
        return 1
    }
}

# Splice 0.10 turns Canton's key export off by default. A party onboarded on
# a 0.10 node gets its Daml key from the participant's vault, and DecMan
# copies it into its own key store on the first deploy. An operator turns the
# export on the same way until DecMan holds every key. Idempotent.
configure_localnet_key_download() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    if grep -q "enable-key-download" "$conf"; then
        return 0
    fi
    printf '\ncanton.parameters.enable-key-download = yes\n' >> "$conf"
    grep -q "enable-key-download" "$conf" || {
        echo "Failed to turn on Canton's key export in $conf" >&2
        return 1
    }
}

# The SV participant (P3) uses Canton's AWS KMS crypto provider, pointed at
# the mock in localnet-kms.yaml. Canton cannot move a node with keys into a
# KMS, so the setting must be there at the first boot. Every run starts from
# `down -v`, so the node is always new. Idempotent.
configure_localnet_kms() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    if grep -q "endpoint-override" "$conf"; then
        return 0
    fi
    cat >> "$conf" <<'EOF'

canton.participants.sv.crypto {
  provider = kms
  kms {
    type = aws
    region = us-east-1
    endpoint-override = "http://kms:8080"
  }
}
EOF
    grep -q "endpoint-override" "$conf" || {
        echo "Failed to put the SV participant's keys into the mock KMS in $conf" >&2
        return 1
    }
}

# Wire the SV participant's Admin API auth, with the check off. Canton reads
# admin-auth.conf from its sv profile directory, which stays empty until the
# canton_admin_auth phase turns the check on. Splice's SV apps share one
# participant client, which signs a token for every Admin API call. A
# participant without the check ignores it, so the apps keep working when the
# check comes on. The bundle stays cached between runs, so every bring-up
# empties Canton's file again. Idempotent.
configure_localnet_admin_auth() {
    local canton_conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    local splice_conf="$LOCALNET_COMPOSE_DIR/conf/splice/app.conf"
    local include='include file("/app/sv/on/admin-auth.conf")'
    for conf in "$canton_conf" "$splice_conf"; do
        grep -qF "$include" "$conf" || printf '
%s
' "$include" >> "$conf"
    done
    : > "$LOCALNET_COMPOSE_DIR/conf/canton/sv/admin-auth.conf"
    cat > "$LOCALNET_COMPOSE_DIR/conf/splice/sv/admin-auth.conf" <<EOF
_sv_participant_client.admin-api.auth-config = {
  type = "self-signed"
  user = "$LOCALNET_ADMIN_AUTH_SPLICE_USER"
  audience = "$LOCALNET_ADMIN_AUTH_AUDIENCE"
  secret = "$LOCALNET_ADMIN_AUTH_SECRET"
}
EOF
    grep -qF "$include" "$canton_conf" && grep -qF "$include" "$splice_conf" || {
        echo "Failed to wire the SV participant's Admin API auth" >&2
        return 1
    }
}

# Turn on the SV participant's Admin API check and restart Canton. Both users
# get the services that Splice's participant image allows a listed user, so
# the phase shows that DecMan needs no more than that.
enable_localnet_admin_auth() {
    cat > "$LOCALNET_COMPOSE_DIR/conf/canton/sv/admin-auth.conf" <<EOF
_localnet_admin_api_services = [
  "com.digitalasset.canton.admin.participant.v30.PackageService",
  "com.digitalasset.canton.admin.participant.v30.ParticipantRepairService",
  "com.digitalasset.canton.admin.participant.v30.ParticipantStatusService",
  "com.digitalasset.canton.admin.participant.v30.PartyManagementService",
  "com.digitalasset.canton.admin.participant.v30.PruningService",
  "com.digitalasset.canton.admin.participant.v30.SynchronizerConnectivityService",
  "com.digitalasset.canton.admin.participant.v30.TrafficControlService",
  "com.digitalasset.canton.connection.v30.ApiInfoService",
  "com.digitalasset.canton.crypto.admin.v30.VaultService",
  "com.digitalasset.canton.time.admin.v30.SynchronizerTimeService",
  "com.digitalasset.canton.topology.admin.v30.IdentityInitializationService",
  "com.digitalasset.canton.topology.admin.v30.TopologyAggregationService",
  "com.digitalasset.canton.topology.admin.v30.TopologyManagerReadService",
  "com.digitalasset.canton.topology.admin.v30.TopologyManagerWriteService",
]
canton.participants.sv.admin-api.auth-services = [{
  type = unsafe-jwt-hmac-256
  secret = "$LOCALNET_ADMIN_AUTH_SECRET"
  target-audience = "$LOCALNET_ADMIN_AUTH_AUDIENCE"
  users = [
    { user-id = "$LOCALNET_ADMIN_AUTH_DECMAN_USER", allowed-services = \${_localnet_admin_api_services} },
    { user-id = "$LOCALNET_ADMIN_AUTH_SPLICE_USER", allowed-services = \${_localnet_admin_api_services} },
  ]
}]
EOF
    echo "Restarting Canton with the SV participant's Admin API check on..."
    localnet_compose restart canton
    localnet_compose up -d --wait canton splice postgres
}

# Turn Canton's key export off again and restart Canton, so its participants
# refuse every export. The key_download_off phase runs this last, to show that
# a deploy then signs from DecMan's key store.
disable_localnet_key_download() {
    local conf="$LOCALNET_COMPOSE_DIR/conf/canton/app.conf"
    sed -i.bak '/enable-key-download/d' "$conf"
    rm -f "$conf.bak"
    if grep -q "enable-key-download" "$conf"; then
        echo "Failed to turn off Canton's key export in $conf" >&2
        return 1
    fi
    echo "Restarting Canton without key download..."
    localnet_compose restart canton
    localnet_compose up -d --wait canton splice postgres
}

localnet_compose() {
    export IMAGE_TAG="$LOCALNET_VERSION"
    docker compose \
        --env-file "$LOCALNET_COMPOSE_DIR/compose.env" \
        --env-file "$LOCALNET_COMPOSE_DIR/env/common.env" \
        -f "$LOCALNET_COMPOSE_DIR/compose.yaml" \
        -f "$LOCALNET_COMPOSE_DIR/resource-constraints.yaml" \
        -f "$SCRIPT_DIR/integration-tests/localnet-kms.yaml" \
        --profile sv \
        --profile app-provider \
        --profile app-user \
        "$@"
}

start_localnet() {
    # Clean up any existing chain data from previous runs (keeps images)
    echo "Cleaning up previous localnet data..."
    localnet_compose down -v 2>/dev/null || true

    configure_localnet_reconciliation
    configure_localnet_commitments
    configure_localnet_repair
    configure_localnet_key_download
    configure_localnet_kms
    configure_localnet_admin_auth

    echo "Starting localnet..."
    # Only start the services our tests actually use. The 3 active profiles
    # (sv/app-provider/app-user) otherwise also bring up nginx + 7 web UI
    # containers (wallet/ans/scan/sv UIs) which are pure browser-facing UIs
    # — our tests hit Canton ledger/admin gRPC ports directly, never the
    # nginx-fronted UI ports. canton -> postgres and splice -> canton are
    # auto-started via depends_on; the UIs are not depended on by anything
    # we use, so naming the three core services here drops the rest.
    #
    # --wait blocks until canton + splice healthchecks pass. Splice healthy
    # means /api/validator/readyz returns OK, i.e. splice has registered the
    # global synchronizer with all 3 participants. Without it, DecMan processes
    # race ahead and get "No participant ID returned" / "synchronizer with
    # alias global is unknown" — the UIs used to incidentally pad the wall
    # clock during compose start; trimming them exposed the race.
    localnet_compose up -d --wait canton splice postgres
}

stop_localnet() {
    if [ -d "$LOCALNET_COMPOSE_DIR" ]; then
        echo "Stopping localnet..."
        localnet_compose down -v 2>/dev/null || true
    fi
}

# ============================================================================
# dec-party-manager instance management
# ============================================================================

stop_nodes() {
    # Same SIGTERM-ignoring problem as in `cleanup`: plain `kill` leaves the
    # processes alive, holding their HTTP/Noise ports. When `configure_peers`
    # then calls `start_nodes` to reload peer config, the new processes can't
    # bind, the test silently runs against the old (peer-config-stale)
    # instances, and Noise calls fail later with "Connection refused".
    # Send SIGTERM, give a 2s grace, then SIGKILL anything still alive.
    for pid in "${PIDS[@]}"; do
        if kill -0 "$pid" 2>/dev/null; then
            kill "$pid" 2>/dev/null || true
        fi
    done
    sleep 2
    for pid in "${PIDS[@]}"; do
        if kill -0 "$pid" 2>/dev/null; then
            kill -9 "$pid" 2>/dev/null || true
        fi
    done
    wait 2>/dev/null || true
    PIDS=()
}

# ============================================================================
# Workflow helpers
# ============================================================================

poll_status() {
    local port=$1
    local endpoint=$2
    local max_attempts=120
    local attempt=0

    echo "Polling $endpoint on port $port..."
    while true; do
        attempt=$((attempt + 1))
        if [ $attempt -ge $max_attempts ]; then
            echo "ERROR: $endpoint timed out after $max_attempts attempts"
            exit 1
        fi

        local response
        response=$(curl -s "http://localhost:$port/$endpoint")
        local status
        status=$(echo "$response" | jq -r '.status // empty')

        case "$status" in
            "completed"|"Completed")
                echo "$endpoint completed successfully"
                return 0
                ;;
            "failed"|"Failed")
                local error
                error=$(echo "$response" | jq -r '.error // "Unknown error"')
                echo "ERROR: $endpoint failed: $error"
                exit 1
                ;;
            *)
                sleep 2
                ;;
        esac
    done
}

# Poll the `workflow_runs` row's persisted status until it reaches a terminal
# state (or timeout). This is the source of truth — preferred over
# `/<kind>/status` for restart/retry tests because the in-memory
# `<Kind>WorkflowState` is reset across a process restart and only catches
# updates from spawned tasks running in that fresh process. The DB row is
# durable across restarts.
#
# Args: db_file instance_name [max_attempts=120]
# Exits 1 with a clear message on timeout, "failed", or "cancelled".
poll_workflow_run_status() {
    local db_file=$1
    local instance_name=$2
    local max_attempts=${3:-120}
    local attempt=0

    echo "Polling workflow_runs row for $instance_name..."
    while true; do
        attempt=$((attempt + 1))
        if [ $attempt -ge $max_attempts ]; then
            local actual
            actual=$(sqlite3 "$db_file" \
                "SELECT status FROM workflow_runs WHERE instance_name='$instance_name';" \
                2>/dev/null || echo "?")
            echo "ERROR: workflow_runs row $instance_name did not reach a terminal status (last: $actual)"
            exit 1
        fi
        local status
        status=$(sqlite3 "$db_file" \
            "SELECT status FROM workflow_runs WHERE instance_name='$instance_name';" \
            2>/dev/null || echo "")
        case "$status" in
            completed)
                echo "workflow_runs $instance_name reached Completed"
                return 0
                ;;
            failed|cancelled)
                local err
                err=$(sqlite3 "$db_file" \
                    "SELECT error FROM workflow_runs WHERE instance_name='$instance_name';" \
                    2>/dev/null || echo "")
                echo "ERROR: workflow_runs $instance_name reached terminal $status: $err"
                exit 1
                ;;
        esac
        sleep 2
    done
}

# Assert that a Completed workflow run of the given kind is visible in the
# unified notification feed (`GET /workflows`) on every relevant node:
# - exactly one Coordinator row on the coordinator's port
# - exactly one Peer row on each peer's port
#
# Args: kind coord_port [peer_port ...]
# Example: assert_workflow_completed_visible "Onboarding" $P1_HTTP $P2_HTTP $P3_HTTP
assert_workflow_completed_visible() {
    local kind=$1
    local coord_port=$2
    shift 2

    local coord_count
    coord_count=$(curl -s "http://localhost:$coord_port/workflows" \
        | jq -r --arg k "$kind" \
            '[.runs[] | select(.kind == $k and .role == "Coordinator" and .status == "completed")] | length')
    if [ "$coord_count" -lt 1 ]; then
        echo "ERROR: $kind/Coordinator completed row missing from /workflows on port $coord_port"
        exit 1
    fi

    local peer_port
    for peer_port in "$@"; do
        local peer_count
        peer_count=$(curl -s "http://localhost:$peer_port/workflows" \
            | jq -r --arg k "$kind" \
                '[.runs[] | select(.kind == $k and .role == "Peer" and .status == "completed")] | length')
        if [ "$peer_count" -lt 1 ]; then
            echo "ERROR: $kind/Peer completed row missing from /workflows on port $peer_port"
            exit 1
        fi
    done

    echo "$kind run visible in /workflows on coordinator + ${#} peer(s)"
}

# Assert that a governance proposal_cid is visible in
# `GET /governance/confirmations?party_id=...` on every listed node.
#
# Args: party_id proposal_cid port [port ...]
assert_governance_action_visible_on_all_nodes() {
    local party_id=$1
    local proposal_cid=$2
    shift 2

    local port
    for port in "$@"; do
        local seen
        seen=$(curl -s "http://localhost:$port/governance/confirmations?party_id=$party_id" \
            | jq -r --arg cid "$proposal_cid" \
                '[.domain_actions[] | select(.proposal_cid == $cid)] | length')
        if [ "$seen" -lt 1 ]; then
            echo "ERROR: proposal $proposal_cid not visible in /governance/confirmations on port $port"
            exit 1
        fi
    done

    echo "Proposal $proposal_cid visible on $# node(s)"
}

accept_invitation() {
    local port=$1
    local name=$2
    local invitation_type=$3
    local max_attempts=30
    local attempt=0

    echo "Waiting for $invitation_type invitation on $name..."
    while true; do
        attempt=$((attempt + 1))
        if [ $attempt -ge $max_attempts ]; then
            echo "ERROR: No $invitation_type invitation received on $name after $max_attempts attempts"
            exit 1
        fi

        local response
        response=$(curl -s "http://localhost:$port/invitations")
        local invitation_id
        invitation_id=$(echo "$response" | jq -r --arg type "$invitation_type" \
            '.invitations[] | select(.invitation_type == $type) | .id // empty' | head -1)

        if [ -n "$invitation_id" ]; then
            echo "Accepting $invitation_type invitation on $name (id: $invitation_id)..."
            curl -s -X POST "http://localhost:$port/invitations/accept" \
                -H "Content-Type: application/json" \
                -d "{\"id\": \"$invitation_id\"}" > /dev/null
            echo "$invitation_type invitation accepted on $name"
            return 0
        fi

        sleep 1
    done
}
