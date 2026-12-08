-- The receiver's proof that its invitation history is complete. The history
-- may lack an answer given at or before `complete_after`: builds before this
-- migration deleted or pruned answers without a record, and a prune or a
-- replacement of an answered invitation moves the value forward. A receiver
-- reports a missing invitation as absent only for a run created later.
CREATE TABLE invitation_history_floor (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    complete_after INTEGER NOT NULL
);

INSERT INTO invitation_history_floor (id, complete_after)
VALUES (1, CAST(strftime('%s', 'now') AS INTEGER));
