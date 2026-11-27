import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { authenticatedFetch } from "../api";
import { SnackbarProvider } from "../contexts";
import { HostingRequests } from "./HostingRequests";
import type { HostingRequest } from "../types";

vi.mock("../api", () => ({ authenticatedFetch: vi.fn() }));
vi.mock("../constants", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../constants")>()),
  ADMIN_ACCESS: true,
}));

const fetchMock = vi.mocked(authenticatedFetch);

const SELF = "this-node::1220aa";
const OWNER = (tag: string) => `1220${tag.repeat(32)}`;

const request = (extra: Partial<HostingRequest> = {}): HostingRequest => ({
  transaction_hash: "1220abcd",
  party_id: "dapp-party::1220dd",
  state: "queued",
  check_result: "Passed the structure checks. Waiting for an operator.",
  first_seen_at: Math.floor(Date.now() / 1000) - 120,
  updated_at: Math.floor(Date.now() / 1000),
  details: {
    party_id: "dapp-party::1220dd",
    serial: 1,
    owners: [OWNER("e1"), OWNER("e2"), OWNER("e3")],
    owner_threshold: 2,
    owner_signatures: [OWNER("e1"), OWNER("e2")],
    hosts: [
      { participant_uid: SELF, permission: "confirmation" },
      { participant_uid: "other-host::1220bb", permission: "confirmation" },
    ],
    confirmation_threshold: 2,
    signing_keys: ["1220k1", "1220k2", "1220k3"],
    signing_threshold: 2,
    warning: undefined,
  },
  ...extra,
});

const show = (requests: HostingRequest[], onChanged = vi.fn()) => {
  render(
    <HostingRequests requests={requests} selfParticipantId={SELF} onChanged={onChanged} />,
    { wrapper: SnackbarProvider },
  );
  return onChanged;
};

beforeEach(() => fetchMock.mockReset());

describe("Hosting requests", () => {
  it("shows nothing while no proposal names this node", () => {
    const { container } = render(<HostingRequests requests={[]} onChanged={vi.fn()} />, {
      wrapper: SnackbarProvider,
    });
    expect(container.textContent).toBe("");
  });

  it("shows the decoded proposal and the result of the checks", () => {
    show([request()]);

    expect(screen.getByText("Owners · 2 of 2 signed")).toBeTruthy();
    expect(screen.getByText("2 of 2 hosts confirm")).toBeTruthy();
    expect(screen.getByText("2 of 3 keys sign")).toBeTruthy();
    expect(screen.getByText("seen 2m ago")).toBeTruthy();
    expect(screen.getByText(/Waiting for an operator/)).toBeTruthy();
    expect(screen.getByText(/other-host/)).toBeTruthy();
    expect(screen.queryByText(/this-node/)).toBeNull();
  });

  it("warns when every host must confirm", () => {
    const warned = request();
    warned.details.warning = "The confirmation threshold equals the number of hosts";
    show([warned]);
    expect(screen.getByText(/equals the number of hosts/)).toBeTruthy();
  });

  it("approves a queued request and reads the list again", async () => {
    fetchMock.mockResolvedValue(Response.json(request({ state: "approved" })));
    const onChanged = show([request()]);

    fireEvent.click(screen.getByRole("button", { name: "Approve" }));

    await waitFor(() => expect(onChanged).toHaveBeenCalled());
    const [input, init] = fetchMock.mock.calls[0];
    expect(String(input)).toBe("/hosting-requests/1220abcd/approve");
    expect(init?.method).toBe("POST");
  });

  it("shows the node's refusal when an approval fails", async () => {
    fetchMock.mockResolvedValue(
      Response.json({ error: "the proposal gives this-node permission Submission" }, { status: 422 }),
    );
    show([request()]);

    fireEvent.click(screen.getByRole("button", { name: "Approve" }));

    expect(await screen.findByText(/permission Submission/)).toBeTruthy();
  });

  it("offers only decline while the owners have not all signed", async () => {
    fetchMock.mockResolvedValue(Response.json(request({ state: "declined" })));
    show([request({ state: "waiting" })]);

    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));

    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    expect(String(fetchMock.mock.calls[0][0])).toBe("/hosting-requests/1220abcd/decline");
  });

  it("keeps decided requests out of the list until asked", () => {
    show([request({ transaction_hash: "1220a1", state: "invalid", party_id: "spam::1220ee" })]);

    expect(screen.getByText("No open hosting requests")).toBeTruthy();
    fireEvent.click(screen.getByLabelText("Show decided (1)"));
    expect(screen.getAllByTestId("hosting-request")).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Decline" })).toBeNull();
  });
});
