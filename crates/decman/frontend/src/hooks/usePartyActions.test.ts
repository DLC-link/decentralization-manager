import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { AuditLogEntry, DecentralizedParty, PartyAuthStatus } from "../types";
import { useNotificationFeeds } from "./useNotificationFeeds";
import { usePartyActions } from "./usePartyActions";

afterEach(() => vi.unstubAllGlobals());

const partyId = `shared::1220${"a".repeat(64)}`;

const row = (id: number, event_type: string): AuditLogEntry => ({
  id,
  timestamp: 1_700_000_000 + id,
  event_type,
  party_id: partyId,
  member_party_id: `member::1220${"b".repeat(64)}`,
  governance_type: "core_domain",
  action_summary: "governance_set_threshold",
  details: { proposal_cid: "00proposal" },
  status: "success",
  created_at: 1_700_000_000 + id,
});

const json = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });

/**
 * Stub the backend. Each audit read waits until the test answers it; the
 * other feeds answer empty at once. Returns the waiting audit reads in the
 * order they were made.
 */
const stubBackend = () => {
  const auditReads: ((response: Response) => void)[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const path = new URL(String(input), "http://x").pathname;
      if (path === "/governance/audit") {
        return new Promise<Response>((resolve) => auditReads.push(resolve));
      }
      if (path === "/workflows") return Promise.resolve(json({ runs: [] }));
      return Promise.resolve(json({ invitations: [] }));
    }),
  );
  return auditReads;
};

// Stable across renders, as App's state is.
const noParties: DecentralizedParty[] = [];
const noAuthStatuses: PartyAuthStatus[] = [];

/** The two hooks, wired together the way App wires them. */
const renderFeedsAndActions = () =>
  renderHook(
    () => {
      const feeds = useNotificationFeeds();
      const actions = usePartyActions({
        parties: noParties,
        authStatuses: noAuthStatuses,
        // Keeps the actions poll off: the test runs the refresh by hand.
        loading: true,
        beginGovernanceAudit: feeds.beginGovernanceAudit,
        commitGovernanceAudit: feeds.commitGovernanceAudit,
      });
      return { feeds, actions };
    },
    { wrapper: SnackbarProvider },
  );

describe("usePartyActions with useNotificationFeeds", () => {
  it("keeps the audit an execute refresh read when an older poll answers later", async () => {
    const auditReads = stubBackend();
    const { result } = renderFeedsAndActions();
    // The audit poll starts on mount and is still waiting for its answer.
    await vi.waitFor(() => expect(auditReads).toHaveLength(1));

    const beforeExecute = [row(1, "propose")];
    const afterExecute = [row(2, "execute"), row(1, "propose")];

    // An execute on this page refreshes the actions and the audit together.
    let refresh: Promise<void> = Promise.resolve();
    act(() => {
      refresh = result.current.actions.refreshActionsAndAudit();
    });
    await vi.waitFor(() => expect(auditReads).toHaveLength(2));
    await act(async () => {
      auditReads[1](json({ entries: afterExecute }));
      await refresh;
    });
    expect(result.current.feeds.governanceAudit.entries).toEqual(afterExecute);

    // The poll that started before the execute answers last. Its rows predate
    // the execute, and committing them would drop the execute row.
    await act(async () => {
      auditReads[0](json({ entries: beforeExecute }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(result.current.feeds.governanceAuditLoaded).toBe(true);
    expect(result.current.feeds.governanceAudit.entries).toEqual(afterExecute);
    expect(result.current.feeds.governanceAudit.firstSeen.has(2)).toBe(true);
  });
});
