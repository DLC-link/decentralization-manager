# DAR invitation reconciliation

This document records the design of DAR invitation reconciliation as implemented.

## Requirements

The coordinator persists delivery, acceptance, and the latest delivery error for each recipient of a DAR run.
The operator can resend an invitation for the same run instance.
Startup reconciliation asks each receiver about its invitation before it sends anything.
Reconciliation never revives a cancelled run and never duplicates accepted work.
The run card warns when a waiting recipient lacks confirmed delivery.
The run card shows a waiting run with a declined or cancelled recipient as blocked, because only a new run can finish the distribution.

A receiver without status support reports unknown status.
Receiver history without proof of the answer also gives unknown status.
The operator resends manually in both cases.
Abel Kocsis, the PR author, approved this rule in the author's factory session ("recommended is good").

## Coordinator records

Migration `000036` adds `workflow_invitation_recipients`, keyed by run instance and participant ID.
Delivery and acceptance are separate fields, because a delivery acknowledgement does not prove acceptance.
Each record stores the attempt count, the latest attempt time, the delivery time, and the latest error.
A successful delivery clears the previous error.
A failed resend keeps an earlier confirmed delivery and records the new error.
An accepted, declined, or cancelled answer is final, and no later write replaces it.

The coordinator records acceptance when a peer first polls the run.
It records a decline when a peer declines the invitation.
`GET /workflows` returns the records of each DAR coordinator run as `invitation_recipients`.

## Receiver status query

The coordinator sends `QueryInvitationStatus` with the run kind, the run instance, and the run creation time.
The receiver scopes the lookup to the authenticated sender and answers `InvitationStatus`.
The receiver answers unknown to a query for any kind other than a DAR run, because only DAR runs record recipients.
A peer run for the coordinator run proves acceptance, or cancellation when the peer run was cancelled.
The peer run outlives the pruned invitation history.
The receiver then checks its invitation rows and its in-memory pending cards.

The receiver reports absence only when its history provably reaches back past the run's start.
Migration `000037` adds `invitation_history_floor`, which holds one time, `complete_after`.
The history may lack an answer that the receiver gave at or before that time.
The migration sets the time to the upgrade time, because older builds deleted answered invitations.
A prune sets it to the newest answer that the prune deletes.
A write that replaces an answered invitation sets it to that answer's time.
The value only moves forward.
The receiver reports absence only for a run created more than one day after `complete_after`.
The margin absorbs clock skew between the two nodes.
Otherwise the receiver reports unknown.

A receiver that predates the query does not answer with `InvitationStatus`.
A transport failure also gives no answer.
The coordinator records both cases as unknown.

## Resend

`POST /workflows/{instance_name}/invitations/resend` resends the run's invitation.
The invitation keeps the run instance, so the receiver keys it with the same ID.
The endpoint skips recipients that joined or answered for good.
It accepts only an active DAR coordinator run that waits for its peers.

The endpoint asks each remaining recipient about its invitation before it sends.
A receiver acknowledges a resend that it ignores, so a send alone cannot show a lost decline.
The coordinator records the answer.
It sends nothing to a recipient that answered for good or still holds the invitation.
It resends to a recipient that reports absence or unknown status, because the operator asked for the resend.
A receiver that predates the query therefore gets the invitation again, and its acknowledgement reads as pending.

The response lists an outcome for each recipient: delivered, failed, still pending, answered, joined, or not sent.
The run card reports the resend from these outcomes.
It reports an error when a resent invitation did not reach its recipient.
It says that nothing was resent when no recipient needed the invitation.
An internal error returns a generic message, and the node log holds the detail.

The receiver stores a DAR invitation that carries a run instance with one conditional statement.
The statement refuses the write when a DAR peer run exists for the coordinator run.
It keeps the status of a handled row with the same ID.
An accepted or declined DAR invitation therefore never becomes pending again.
Every other invitation keeps the plain upsert, as before this change.
The coordinator resends only DAR invitations, so only DAR invitations need the guard.

The guard keys a run by its coordinator, its kind, and its run name.
A coordinator never reuses the name of a DAR run.
A timed run name ends in the start time in seconds.
A new timed run takes the first second from now on that no stored run uses.

| Run kind | Run name | Unique per run | Receiver guard |
|---|---|---|---|
| DAR distribution | `dars-distribute-{seconds}` | Yes | Yes |
| Kick | `{prefix}-kick-{seconds}` | Yes | No |
| Add party | `{prefix}-add-party-{seconds}` | Yes | No |
| Change threshold | `{prefix}-change-threshold-{seconds}` | Yes | No |
| Contracts | `{prefix}-contracts-{seconds}` | Yes | No |
| Rotate key | `{prefix}-rotate-key-{seconds}` | Yes | No |
| Party creation | `{prefix}-creation` | No | No |
| Coordinator without run instances | none | No | No |

A party creation reuses `{prefix}-creation` for each attempt with the same prefix.
The upsert therefore shows a second attempt to a peer that answered the first one.

## Restart reconciliation

Startup waits ten seconds, then reconciles each resumed DAR coordinator run at `WaitingForPeers`.
A run that predates the records gets records with unknown delivery.
The coordinator queries each recipient that has not joined and has not answered for good.
It resends only when the receiver confirms absence.
It keeps unknown status and logs a warning otherwise.

## Retry

A retry of a failed DAR run sets each open record to unknown delivery and unknown acceptance.
After a decline, the coordinator tells other peers to drop their invitations.
After other failures, the reset is a precaution because the old records may be stale.
The run card therefore warns, and the operator can resend.
A final answer stays.
A declined or cancelled recipient therefore shows that the retried run cannot finish.

## Cancellation ordering

Each run instance holds an `invitation_send` lock.
The initial send, a resend, and reconciliation hold the lock while they send.
An operator cancel takes the lock before it records the cancellation.
A DAR decline takes the lock before it fails the run and sends `CancelInvite` to the other peers.
The listener handles the decline in its own task, so the decline completes after the declining peer stops waiting for the reply.
A resend and reconciliation re-read the run status under the lock before each send.
The initial send does not re-read the status.
A cancel stops the initial send because it aborts the run's task.
An invitation therefore reaches a receiver before the `CancelInvite`, or is never sent.

## Considered approaches

Blind startup resend is rejected, because older receivers cannot tell whether they handled an invitation.
Transport acknowledgement alone is rejected as evidence of acceptance.
Handled invitation history alone is rejected, because the database prunes that history.

## Known limits

A receiver keeps at most 16 pending invitations per coordinator and evicts the oldest.
The receiver acknowledges the new invitation first, so the coordinator records the evicted one as delivered and pending.
The run card therefore gives no warning for an evicted invitation.
A status query reports an evicted invitation as absent, which is accurate.
A resend or a reconciliation resend can evict the invitation of another waiting run.
The warning is therefore not reliable when a coordinator has more than 16 waiting runs for one receiver.
Issue #727 tracks this limit.

Retrying a failed DAR run does not resend its invitations.
The card warns instead, and the operator can resend.

A receiver that predates the query refuses each `QueryInvitationStatus`.
Its log then shows an "Unknown message type" warning for each query.
This warning is expected until the receiver upgrades.

A configured peer can send many declines for one run.
The listener starts one task for each decline, and each task waits for the run's `invitation_send` lock.
The security review accepted this, because only configured peers reach the listener.

A resend can fail with an internal error after it reached some recipients.
The endpoint then returns the generic error and no outcome for each recipient.
The recipient records still show each delivery, and the run card shows them.

An operator cancel waits while a resend or a reconciliation sends.
A resend queries each recipient and then sends to it, one recipient at a time.
Each unreachable recipient adds about 20 seconds.

## Verification

Store tests cover delivery failure, retry that clears the error, and final answers that survive resends.
End-to-end tests run a coordinator and a receiver with separate databases and real Noise listeners.
They cover a failed delivery resent after a coordinator restart.
They cover a pending invitation that survives receiver and coordinator restarts without a resend.
They cover an accepted run whose invitation history was pruned.
They cover pruned history without proof, an unreachable receiver, and an older receiver reply.
They cover the history floor after an upgrade, after a prune, and after a replaced answer.
They cover a status query for a run kind other than DAR.
They cover repeated resends, a resend after acceptance, a declined invitation, and a resend behind a cancel.
They cover a manual resend that finds a lost decline or a cancelled peer run, and a manual resend that fails.
They cover a decline that waits for an invitation send.
A store test covers the retry reset.
Handler tests cover a cancel that waits for an invitation send, and the resend endpoint's admin check and refusals.
A handler test covers a new run that starts in the same second as a stored run.
Another handler test covers a rotate-key run that starts in the same second as a cancelled one.
End-to-end tests cover a second party creation with the same prefix after the peer accepted or declined the first.
They also cover a DAR peer run that blocks its invitation, and a peer run of another kind that does not.
Frontend tests cover the warning, the blocker, the recipient list, the resend button, and the resend message.
