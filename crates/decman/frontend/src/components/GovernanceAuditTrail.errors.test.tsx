import { render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PAGE_SIZE } from "../constants";
import { SnackbarProvider } from "../contexts";
import { GovernanceAuditTrail } from "./GovernanceAuditTrail";

// The backend is the only stub: the trail's own fetch, status check and error
// read all run for real.
const partyId = `gov::1220${"a".repeat(64)}`;
const encodedParty = `gov%3A%3A1220${"a".repeat(64)}`;

afterEach(() => vi.unstubAllGlobals());

const stubAudit = (answer: () => Response) => {
  const fetchMock = vi.fn<(input: RequestInfo | URL) => Promise<Response>>(
    async () => answer(),
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
};

const renderTrail = (localOnly: boolean) =>
  render(
    <SnackbarProvider>
      <GovernanceAuditTrail partyId={partyId} localOnly={localOnly} />
    </SnackbarProvider>,
  );

describe("GovernanceAuditTrail request and errors", () => {
  it("reads the first page of this node's log", async () => {
    const fetchMock = stubAudit(
      () => new Response(JSON.stringify({ entries: [], total_returned: 0 }), { status: 200 }),
    );

    renderTrail(true);

    expect(
      await screen.findByText("This node has not run a governance action for this party."),
    ).toBeTruthy();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0][0]).toBe(
      `/governance/audit?party_id=${encodedParty}&limit=${PAGE_SIZE}&offset=0`,
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("shows the server's error text when the local log fails", async () => {
    stubAudit(
      () => new Response(JSON.stringify({ error: "audit store unavailable" }), { status: 503 }),
    );

    renderTrail(true);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("audit store unavailable");
    expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("shows its own text when the local log fails without a JSON body", async () => {
    stubAudit(() => new Response("<html>Bad Gateway</html>", { status: 502 }));

    renderTrail(true);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Failed to fetch audit trail");
  });

  it("reads the governance scope of the on-ledger trail by default", async () => {
    const fetchMock = stubAudit(
      () => new Response(JSON.stringify({ entries: [], total_returned: 0 }), { status: 200 }),
    );

    renderTrail(false);

    expect(
      await screen.findByText(/^No on-chain governance events found for this party\./),
    ).toBeTruthy();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0][0]).toBe(
      `/governance/chain-audit?party_id=${encodedParty}&limit=${PAGE_SIZE}&scope=governance`,
    );
  });

  it("shows the server's error text when the on-ledger trail fails", async () => {
    stubAudit(
      () => new Response(JSON.stringify({ error: "ledger API unreachable" }), { status: 500 }),
    );

    renderTrail(false);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("ledger API unreachable");
  });

  it("shows its own text when the on-ledger error body names no error", async () => {
    stubAudit(() => new Response(JSON.stringify({}), { status: 500 }));

    renderTrail(false);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Failed to fetch audit trail");
  });
});
