import { describe, expect, it } from "vitest";

import type {
  InvitationRecipient,
  InvitationResendOutcome,
  WorkflowRun,
} from "./types";
import {
  canResendInvitations,
  needsAttention,
  recipientStatusLabel,
  recipientsBlockingRun,
  recipientsNeedingAttention,
  resendSummary,
} from "./invitationRecipients";

const recipient = (
  over: Partial<InvitationRecipient> = {},
): InvitationRecipient => ({
  participant_id: `peer::1220${"b".repeat(64)}`,
  delivery: "delivered",
  acceptance: "pending",
  attempts: 1,
  ...over,
});

const darRun = (over: Partial<WorkflowRun> = {}): WorkflowRun => ({
  instance_name: "dars-distribute-1",
  kind: "Dars",
  role: "Coordinator",
  status: "inprogress",
  current_step: "WaitingForPeers",
  step_index: 0,
  step_total: 4,
  config_json: "{}",
  expected_peers: [],
  completed_peers: [],
  connected_peers: [],
  participants: [],
  package_names: [],
  invitation_recipients: [],
  dar_filenames: [],
  dismissed: false,
  created_at: 1,
  updated_at: 1,
  ...over,
});

describe("needsAttention", () => {
  it("is quiet for a delivered invitation that waits for an answer", () => {
    expect(needsAttention(recipient())).toBe(false);
  });

  it("flags every invitation without a confirmed delivery", () => {
    for (const delivery of ["not_sent", "failed", "unknown"] as const) {
      expect(needsAttention(recipient({ delivery })), delivery).toBe(true);
    }
  });

  it("flags a recipient that holds nothing or cannot report", () => {
    expect(needsAttention(recipient({ acceptance: "absent" }))).toBe(true);
    expect(needsAttention(recipient({ acceptance: "unknown" }))).toBe(true);
  });

  it("is quiet once the recipient answered for good", () => {
    for (const acceptance of ["accepted", "declined", "cancelled"] as const) {
      expect(
        needsAttention(recipient({ delivery: "failed", acceptance })),
        acceptance,
      ).toBe(false);
    }
  });
});

describe("recipientsNeedingAttention", () => {
  const failed = recipient({ delivery: "failed", last_error: "refused" });

  it("lists the flagged recipients of a waiting DAR run", () => {
    const run = darRun({ invitation_recipients: [recipient(), failed] });
    expect(recipientsNeedingAttention(run)).toEqual([failed]);
  });

  it("lists nothing once the run stops waiting", () => {
    expect(
      recipientsNeedingAttention(
        darRun({ current_step: "UploadDars", invitation_recipients: [failed] }),
      ),
    ).toEqual([]);
    expect(
      canResendInvitations(darRun({ status: "cancelled" })),
    ).toBe(false);
    expect(canResendInvitations(darRun({ role: "Peer" }))).toBe(false);
  });
});

describe("recipientStatusLabel", () => {
  it("names the answer first, then the delivery", () => {
    expect(recipientStatusLabel(recipient({ acceptance: "accepted" }))).toBe(
      "accepted",
    );
    expect(recipientStatusLabel(recipient({ delivery: "failed" }))).toBe(
      "delivery failed",
    );
    expect(recipientStatusLabel(recipient())).toBe(
      "delivered, waiting for an answer",
    );
    expect(
      recipientStatusLabel(recipient({ acceptance: "unknown" })),
    ).toBe("delivered, status unknown");
  });
});

describe("recipientsBlockingRun", () => {
  it("shows a cancelled recipient as a blocker", () => {
    const cancelled = recipient({ acceptance: "cancelled" });
    expect(recipientsBlockingRun(darRun({ invitation_recipients: [cancelled] }))).toEqual([cancelled]);
  });

  const declined = recipient({ acceptance: "declined" });

  it("lists a decliner of a waiting run, which needs a new run", () => {
    const run = darRun({ invitation_recipients: [recipient(), declined] });
    expect(recipientsBlockingRun(run)).toEqual([declined]);
    expect(recipientsNeedingAttention(run)).toEqual([]);
  });

  it("lists nothing once the run stops waiting", () => {
    expect(
      recipientsBlockingRun(
        darRun({ status: "failed", invitation_recipients: [declined] }),
      ),
    ).toEqual([]);
  });
});

describe("resendSummary", () => {
  const summary = (...outcomes: InvitationResendOutcome[]) =>
    resendSummary({
      recipients: [],
      results: outcomes.map((outcome, i) => ({
        participant_id: `peer${i}::1220${"b".repeat(64)}`,
        outcome,
      })),
    });

  it("counts only acknowledged deliveries as resent", () => {
    expect(summary("delivered", "still_pending", "answered")).toEqual({
      message: "Resent the invitation to 1 peer.",
      severity: "info",
    });
  });

  it("reports an error when no delivery reached its peer", () => {
    expect(summary("failed", "failed")).toEqual({
      message:
        "The invitation did not reach 2 peers; the run card shows the error.",
      severity: "error",
    });
  });

  it("reports an error for a partial resend", () => {
    expect(summary("delivered", "failed").severity).toBe("error");
    expect(summary("delivered", "failed").message).toContain(
      "Resent the invitation to 1 peer. It did not reach 1 peer",
    );
  });

  it("says that nothing was resent when no peer needed it", () => {
    const { message, severity } = summary("still_pending", "answered", "joined");
    expect(message).toMatch(/^Nothing was resent\./);
    expect(severity).toBe("info");
  });

  it("reports a run that stopped waiting during the resend", () => {
    expect(summary("not_sent").severity).toBe("error");
  });
});
