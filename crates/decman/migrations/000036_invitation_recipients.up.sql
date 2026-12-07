-- The coordinator's record of each recipient's invitation for a run. Delivery
-- and acceptance are separate, because a delivery acknowledgement does not
-- prove that the recipient accepted.
CREATE TABLE workflow_invitation_recipients (
    instance_name   TEXT NOT NULL REFERENCES workflow_runs(instance_name) ON DELETE CASCADE,
    participant_id  TEXT NOT NULL,
    delivery        TEXT NOT NULL,
    acceptance      TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    last_attempt_at INTEGER,
    delivered_at    INTEGER,
    last_error      TEXT,
    updated_at      INTEGER NOT NULL,
    PRIMARY KEY (instance_name, participant_id)
);
