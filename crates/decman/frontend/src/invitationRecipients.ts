// Invitation delivery and acceptance per recipient of a DAR run. The
// backend records them; these helpers decide what the run card shows.

import type {
  InvitationRecipient,
  InvitationResendResponse,
  WorkflowRun,
} from "./types";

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

/**
 * The recipients of a waiting DAR run that declined or cancelled. The run waits for every
 * peer, so it cannot finish, and only a new run can distribute the DARs.
 */
export const recipientsBlockingRun = (run: WorkflowRun): InvitationRecipient[] =>
  canResendInvitations(run)
    ? (run.invitation_recipients ?? []).filter((r) => r.acceptance === "declined" || r.acceptance === "cancelled")
    : [];

const peers = (n: number): string => (n === 1 ? "1 peer" : `${n} peers`);

/**
 * The message for a resend, from what the resend did for each recipient. Only
 * an acknowledged delivery counts as resent.
 */
export const resendSummary = (
  response: InvitationResendResponse,
): { message: string; severity: "info" | "error" } => {
  const count = (outcome: string) =>
    response.results.filter((r) => r.outcome === outcome).length;
  const delivered = count("delivered");
  const failed = count("failed");
  const notSent = count("not_sent");
  if (failed > 0) {
    return {
      message:
        delivered > 0
          ? `Resent the invitation to ${peers(delivered)}. It did not reach ${peers(failed)}; the run card shows the error.`
          : `The invitation did not reach ${peers(failed)}; the run card shows the error.`,
      severity: "error",
    };
  }
  if (delivered > 0) {
    return {
      message: `Resent the invitation to ${peers(delivered)}.`,
      severity: "info",
    };
  }
  if (notSent > 0) {
    return {
      message: "The run no longer waits for its peers, so nothing was resent.",
      severity: "error",
    };
  }
  return {
    message:
      "Nothing was resent. Every peer still holds the invitation, has answered it, or has joined the run.",
    severity: "info",
  };
};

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
