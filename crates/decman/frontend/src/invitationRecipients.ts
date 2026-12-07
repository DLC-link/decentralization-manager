// Invitation delivery and acceptance per recipient of a DAR run. The
// backend records them; these helpers decide what the run card shows.

import type { InvitationRecipient, WorkflowRun } from "./types";

const FINAL: ReadonlyArray<InvitationRecipient["acceptance"]> = [
  "accepted",
  "declined",
  "cancelled",
];

/** Whether the run card can resend this run's invitation. */
export const canResendInvitations = (run: WorkflowRun): boolean =>
  run.kind === "Dars" &&
  run.role === "Coordinator" &&
  run.status === "inprogress" &&
  run.current_step === "WaitingForPeers";

/**
 * Whether nothing confirms that the recipient holds the invitation while the
 * run waits on it. Matches `InvitationRecipient::needs_attention` in Rust.
 */
export const needsAttention = (recipient: InvitationRecipient): boolean => {
  if (FINAL.includes(recipient.acceptance)) return false;
  return (
    recipient.delivery !== "delivered" ||
    recipient.acceptance === "absent" ||
    recipient.acceptance === "unknown"
  );
};

/** The recipients of a waiting DAR run that need the operator. */
export const recipientsNeedingAttention = (
  run: WorkflowRun,
): InvitationRecipient[] =>
  canResendInvitations(run)
    ? (run.invitation_recipients ?? []).filter(needsAttention)
    : [];

/** A short description of one recipient's invitation. */
export const recipientStatusLabel = (
  recipient: InvitationRecipient,
): string => {
  switch (recipient.acceptance) {
    case "accepted":
      return "accepted";
    case "declined":
      return "declined";
    case "cancelled":
      return "cancelled";
    case "absent":
      return "holds no invitation";
    default:
      break;
  }
  switch (recipient.delivery) {
    case "not_sent":
      return "not sent yet";
    case "failed":
      return "delivery failed";
    case "unknown":
      return "delivery unknown";
    case "delivered":
      return recipient.acceptance === "pending"
        ? "delivered, waiting for an answer"
        : "delivered, status unknown";
  }
};
