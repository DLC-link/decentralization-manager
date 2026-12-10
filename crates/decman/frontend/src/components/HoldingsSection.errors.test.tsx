import { render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { Holding } from "../types";
import { HoldingsSection } from "./HoldingsSection";

// The backend is the only stub: the section's own fetch, status check and
// error read all run for real.
const partyId = `gov::1220${"a".repeat(64)}`;

afterEach(() => vi.unstubAllGlobals());

const stubHoldings = (answer: Response) => {
  const fetchMock = vi.fn<(input: RequestInfo | URL) => Promise<Response>>(
    async () => answer,
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
};

const renderSection = () =>
  render(
    <SnackbarProvider>
      <HoldingsSection partyId={partyId} />
    </SnackbarProvider>,
  );

const holding: Holding = {
  instrument_admin: `DSO::1220${"b".repeat(64)}`,
  instrument_id: "Amulet",
  amount: "12.5",
  locked_amount: "0",
  preapproval_set_up: false,
};

describe("HoldingsSection request and errors", () => {
  it("asks for the party's holdings and lists them", async () => {
    const fetchMock = stubHoldings(
      new Response(JSON.stringify({ holdings: [holding] }), { status: 200 }),
    );

    renderSection();

    expect(await screen.findByText("CC")).toBeTruthy();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0][0]).toBe(
      `/holdings?party_id=gov%3A%3A1220${"a".repeat(64)}`,
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("shows the server's error text when the request fails", async () => {
    stubHoldings(
      new Response(JSON.stringify({ error: "Party is not hosted here" }), {
        status: 404,
      }),
    );

    renderSection();

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Party is not hosted here");
    expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("shows its own text when a failed answer has no JSON body", async () => {
    stubHoldings(new Response("<html>Bad Gateway</html>", { status: 502 }));

    renderSection();

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Failed to fetch holdings");
  });

  it("shows its own text when a failed JSON body names no error", async () => {
    stubHoldings(new Response(JSON.stringify({}), { status: 500 }));

    renderSection();

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Failed to fetch holdings");
  });
});
