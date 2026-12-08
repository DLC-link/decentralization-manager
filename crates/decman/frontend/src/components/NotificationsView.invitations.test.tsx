import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { InvitationRecipient, WorkflowRun } from "../types";
import { NotificationsView } from "./NotificationsView";

// A DAR run that waits on a peer without a confirmed invitation warns the
// operator and offers a resend of the same run's invitation.
const peerId = `peer::1220${"b".repeat(64)}`;

const { authenticatedFetch } = vi.hoisted(() => ({ authenticatedFetch: vi.fn() }));
vi.mock("../api", () => ({ authenticatedFetch }));

beforeEach(() => {
  authenticatedFetch.mockReset();
  authenticatedFetch.mockResolvedValue({
    ok: true,
    json: async () => ({ recipients: [], results: [] }),
  });
});

const recipient = (over: Partial<InvitationRecipient> = {}): InvitationRecipient => ({
  participant_id: peerId,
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
  expected_peers: [peerId],
  completed_peers: [],
  connected_peers: [],
  participants: [],
  package_names: [],
  invitation_recipients: [],
  dar_filenames: ["app.dar"],
  dismissed: false,
  created_at: 1_700_000_000,
  updated_at: 1_700_000_000,
  ...over,
});

const renderRun = (run: WorkflowRun) =>
  render(
    <SnackbarProvider>
      <NotificationsView
        pendingInvitations={[]}
        partyActions={[]}
        workflowRuns={[run]}
        loading={false}
        onInvitationsChanged={() => {}}
        onActionsChanged={() => {}}
        onWorkflowsChanged={() => {}}
        onSelectParty={() => {}}
      />
    </SnackbarProvider>,
  );

const openReview = () => fireEvent.click(screen.getByRole("button", { name: /^Review/ }));

describe("DAR invitation delivery on the run card", () => {
  it("warns about a failed delivery and shows its error", () => {
    renderRun(
      darRun({
        invitation_recipients: [
          recipient({ delivery: "failed", acceptance: "unknown", last_error: "connection refused" }),
        ],
      }),
    );

    expect(screen.getByTestId("invitation-warning").textContent).toContain(
      "1 peer has no confirmed invitation.",
    );
    openReview();
    const recipients = screen.getByTestId("invitation-recipients");
    expect(recipients.textContent).toContain(
      "delivery failed · last error: connection refused",
    );
    expect(recipients.querySelectorAll('[aria-label*="connection refused"]')).toHaveLength(0);
  });

  it("stays quiet while every invitation is delivered", () => {
    renderRun(darRun({ invitation_recipients: [recipient()] }));

    expect(screen.queryByTestId("invitation-warning")).toBeNull();
    openReview();
    expect(screen.getByTestId("invitation-recipients").textContent).toContain(
      "delivered, waiting for an answer",
    );
  });

  it("resends the invitation of this run", async () => {
    renderRun(darRun({ invitation_recipients: [recipient({ acceptance: "absent" })] }));

    fireEvent.click(screen.getByRole("button", { name: "Resend invitation" }));

    await waitFor(() =>
      expect(authenticatedFetch).toHaveBeenCalledWith(
        expect.stringMatching(/\/workflows\/dars-distribute-1\/invitations\/resend$/),
        { method: "POST" },
      ),
    );
  });

  it("shows progress on the resend button while the resend runs", async () => {
    let finish: (value: unknown) => void = () => {};
    authenticatedFetch.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    renderRun(darRun({ invitation_recipients: [recipient({ acceptance: "absent" })] }));

    fireEvent.click(screen.getByRole("button", { name: "Resend invitation" }));

    const button = await screen.findByRole("button", { name: "Resend invitation" });
    await waitFor(() => expect(button.hasAttribute("disabled")).toBe(true));
    expect(button.querySelector('[role="progressbar"]')).not.toBeNull();
    finish({ ok: true, json: async () => ({ recipients: [], results: [] }) });
    await waitFor(() => expect(button.querySelector('[role="progressbar"]')).toBeNull());
  });

  it("reports a resend that reached no peer as an error", async () => {
    authenticatedFetch.mockResolvedValue({
      ok: true,
      json: async () => ({
        recipients: [],
        results: [{ participant_id: peerId, outcome: "failed" }],
      }),
    });
    renderRun(darRun({ invitation_recipients: [recipient({ acceptance: "absent" })] }));

    fireEvent.click(screen.getByRole("button", { name: "Resend invitation" }));

    expect(
      await screen.findByText(
        "The invitation did not reach 1 peer; the run card shows the error.",
      ),
    ).toBeTruthy();
    expect(screen.queryByText(/^Resent/)).toBeNull();
  });

  it("says that nothing was resent when every peer answered", async () => {
    authenticatedFetch.mockResolvedValue({
      ok: true,
      json: async () => ({
        recipients: [],
        results: [{ participant_id: peerId, outcome: "answered" }],
      }),
    });
    renderRun(darRun({ invitation_recipients: [recipient({ acceptance: "unknown" })] }));

    fireEvent.click(screen.getByRole("button", { name: "Resend invitation" }));

    expect(await screen.findByText(/^Nothing was resent\./)).toBeTruthy();
  });

  it("shows a declined peer as a blocker that needs a new run", () => {
    renderRun(darRun({ invitation_recipients: [recipient({ acceptance: "declined" })] }));

    expect(screen.getByTestId("invitation-blocker").textContent).toContain(
      "1 peer declined or cancelled this run.",
    );
    expect(screen.queryByTestId("invitation-warning")).toBeNull();
  });

  it("offers no resend once the run stops waiting", () => {
    renderRun(darRun({ current_step: "UploadDars", step_index: 2 }));

    expect(screen.queryByRole("button", { name: "Resend invitation" })).toBeNull();
  });
});
