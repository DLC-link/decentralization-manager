-- The operator's hosting-approval mode and policy, as one row.
--
-- No row means the defaults: mode off, and no rule set. The two lists hold
-- JSON arrays, where an empty array means the rule is not set. A NULL limit
-- means that rule is not set.
CREATE TABLE hosting_approval_settings (
    id                    INTEGER PRIMARY KEY CHECK (id = 1),
    mode                  TEXT NOT NULL DEFAULT 'off'
                          CHECK (mode IN ('off', 'manual', 'automatic')),
    on_policy_fail        TEXT NOT NULL DEFAULT 'manual'
                          CHECK (on_policy_fail IN ('manual', 'ignore')),
    allowed_owners        TEXT NOT NULL DEFAULT '[]',
    allowed_cohosts       TEXT NOT NULL DEFAULT '[]',
    min_hosts             INTEGER,
    max_parties           INTEGER,
    max_approvals_per_day INTEGER,
    updated_at            INTEGER NOT NULL,
    updated_by            TEXT NOT NULL
);

-- One row per hosting proposal that names this participant, keyed by the hex
-- transaction hash. `details` holds the decoded proposal as JSON for the UI,
-- and `check_result` says why the proposal is in its state.
CREATE TABLE hosting_requests (
    transaction_hash TEXT PRIMARY KEY NOT NULL,
    party_id         TEXT NOT NULL,
    serial           INTEGER NOT NULL,
    first_seen_at    INTEGER NOT NULL,
    details          TEXT NOT NULL,
    check_result     TEXT NOT NULL,
    state            TEXT NOT NULL
                     CHECK (state IN ('waiting', 'queued', 'approved', 'active', 'declined',
                                      'ignored', 'invalid', 'superseded')),
    updated_at       INTEGER NOT NULL
);

CREATE INDEX idx_hosting_requests_state ON hosting_requests(state, first_seen_at DESC);

-- Every hosting decision, append-only. `decided_by` is `policy` for the
-- background task, or the admin user. `rule` names the policy rule that
-- matched or failed. `error` is set when the signature the decision asked for
-- failed.
CREATE TABLE hosting_decisions (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    decided_at       INTEGER NOT NULL,
    transaction_hash TEXT NOT NULL,
    party_id         TEXT NOT NULL,
    mode             TEXT NOT NULL,
    decision         TEXT NOT NULL,
    rule             TEXT NOT NULL,
    decided_by       TEXT NOT NULL,
    error            TEXT
);

CREATE INDEX idx_hosting_decisions_hash ON hosting_decisions(transaction_hash, id DESC);
CREATE INDEX idx_hosting_decisions_rate ON hosting_decisions(decided_by, decision, decided_at);
