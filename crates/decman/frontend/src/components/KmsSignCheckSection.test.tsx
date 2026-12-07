import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { KmsSignCheckResponse } from "../types";
import { KmsSignCheckSection } from "./KmsSignCheckSection";

const ns = `1220${"a".repeat(64)}`;

afterEach(() => vi.unstubAllGlobals());

/** Stub the backend and count the check requests it receives. */
const stubBackend = (response: Response) => {
  const calls: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push(`${init?.method ?? "GET"} ${String(input)}`);
      return response.clone();
    }),
  );
  return calls;
};

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status });

const renderSection = () =>
  render(
    <SnackbarProvider>
      <KmsSignCheckSection />
    </SnackbarProvider>,
  );

const runCheck = () => fireEvent.click(screen.getByRole("button", { name: "Check KMS signing" }));

describe("KmsSignCheckSection", () => {
  it("posts the check only when asked, then shows each party's outcome", async () => {
    const body: KmsSignCheckResponse = {
      checks: [
        {
          party_id: `ok::${ns}`,
          key_fingerprint: "1220bb",
          kms_key_id: "1234abcd-12ab-34cd-56ef-1234567890ab",
          outcome: "signed",
        },
        {
          party_id: `denied::${ns}`,
          key_fingerprint: "1220cc",
          kms_key_id: "1234abcd-12ab-34cd-56ef-1234567890cd",
          outcome: "refused",
          detail: "KMS refused the test signature with AccessDeniedException",
        },
        { party_id: `soft::${ns}`, key_fingerprint: "1220dd", outcome: "not_in_kms" },
      ],
    };
    const calls = stubBackend(json(body));
    renderSection();
    expect(calls).toEqual([]);

    runCheck();

    const rows = await screen.findAllByTestId("kms-check-row");
    expect(calls).toEqual(["POST /keys/kms-check"]);
    expect(rows).toHaveLength(3);
    expect(within(rows[0]).getByText("Signed")).toBeTruthy();
    expect(within(rows[1]).getByText("Refused")).toBeTruthy();
    expect(within(rows[2]).getByText("Not in KMS")).toBeTruthy();
    expect(
      within(rows[1]).getByText("KMS refused the test signature with AccessDeniedException"),
    ).toBeTruthy();
    expect(within(rows[1]).getByText("KMS key 1234abcd-12ab-34cd-56ef-1234567890cd")).toBeTruthy();
  });

  it("says so when the node hosts no party", async () => {
    stubBackend(json({ checks: [] }));
    renderSection();

    runCheck();

    expect(
      await screen.findByText("DecMan's party list shows no party that this node hosts."),
    ).toBeTruthy();
  });

  it("shows the server's error", async () => {
    stubBackend(json({ error: "The KMS signing check could not list the hosted parties" }, 500));
    renderSection();

    runCheck();

    await waitFor(() =>
      expect(
        screen.getByText("The KMS signing check could not list the hosted parties"),
      ).toBeTruthy(),
    );
    expect(screen.queryAllByTestId("kms-check-row")).toEqual([]);
  });
});
