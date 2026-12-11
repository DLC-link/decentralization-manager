import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// The section reads the lookups a proposal form needs when its type is
// picked, and the prefill lookups of the default type when it mounts. These
// tests pin which requests go out, and in which order, so a lookup that moves
// to another component or another effect shows up here.
const ns = "a".repeat(68);
const self = `gov::${ns}`;
const dso = `DSO::${ns}`;

const { authenticatedFetch } = vi.hoisted(() => ({ authenticatedFetch: vi.fn() }));
vi.mock("../api", () => ({ authenticatedFetch }));

const ok = (body: unknown) => Promise.resolve({ ok: true, json: async () => body });

beforeEach(() => {
  authenticatedFetch.mockReset();
  authenticatedFetch.mockImplementation((url: string) => {
    if (url.includes("/governance/confirmations")) {
      return ok({ rules_contract_id: "rules-1", threshold: 2, actions: [], domain_actions: [] });
    }
    if (url.includes("/network-info")) {
      return ok({ dso_party_id: dso, amulet_rules_cid: "amulet-rules-1" });
    }
    // Every other lookup stays pending: only the requests are under test.
    return new Promise(() => {});
  });
});

const renderSection = (view: "actions" | "proposals") =>
  render(
    <SnackbarProvider>
      <GovernanceSection partyId={self} rulesContractId="rules-1" view={view} />
    </SnackbarProvider>,
  );

// The endpoint of each request, without the query string. API_BASE is empty,
// so the endpoint is the whole path.
const requestedPaths = () =>
  authenticatedFetch.mock.calls.map(([url]) => String(url).split("?")[0]);

// Settle the mount: the confirmations answer shows the form, and the
// network-info answer fills the DSO and AmuletRules, so a later type does not
// read network-info again.
const mountAndSettle = async (view: "actions" | "proposals") => {
  renderSection(view);
  await screen.findAllByRole("combobox", {}, { timeout: 5000 });
  await act(async () => {});
};

const chooseType = async (option: string) => {
  fireEvent.mouseDown(screen.getAllByRole("combobox")[0]);
  fireEvent.click(within(screen.getByRole("listbox")).getByRole("option", { name: option }));
};

// The requests a type change sends, in order.
const requestsAfterChoosing = async (option: string) => {
  await mountAndSettle("proposals");
  const before = authenticatedFetch.mock.calls.length;
  await chooseType(option);
  await act(async () => {});
  return requestedPaths().slice(before);
};

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("proposal lookups", { timeout: 20_000 }, () => {
  // This records today's behaviour: the section runs the proposal lookups
  // in both views. A change that stops the actions view from reading them
  // may drop the last two paths here.
  it("reads the default type's prefills on mount, in the actions view too", async () => {
    renderSection("actions");
    await waitFor(() => expect(requestedPaths()).toHaveLength(4));

    expect(requestedPaths()).toEqual([
      "/governance/confirmations",
      "/governance/state",
      "/network-info",
      "/transfer-preapprovals",
    ]);
  });

  it("reads the same requests on mount in the proposals view", async () => {
    renderSection("proposals");
    await waitFor(() => expect(requestedPaths()).toHaveLength(4));

    expect(requestedPaths()).toEqual([
      "/governance/confirmations",
      "/governance/state",
      "/network-info",
      "/transfer-preapprovals",
    ]);
  });

  it("reads the Accept Paid Credential lookups in order", async () => {
    expect(await requestsAfterChoosing("Accept Paid Credential")).toEqual([
      "/services/provider",
      "/services/user",
      "/credential-offers",
      "/contracts/query",
      "/open-mining-round",
    ]);
  });

  it("reads the Accept Mint Request lookups in order", async () => {
    expect(await requestsAfterChoosing("Accept Mint Request")).toEqual([
      "/instruments",
      "/governance/mint-requests",
      "/credentials",
      "/block-list-shards",
    ]);
  });

  it("reads the Onboard Registrar lookups in order", async () => {
    expect(await requestsAfterChoosing("5. Onboard Registrar (as Provider)")).toEqual([
      "/services/provider",
      "/services/user",
      "/registrar-service-requests",
      "/provider-configurations",
    ]);
  });

  it("reads the Update Instrument Configuration lookups in order", async () => {
    expect(
      await requestsAfterChoosing("Update Instrument Configuration (as Registrar)"),
    ).toEqual(["/instruments", "/services/registrar"]);
  });

  it("reads the delegations, not network-info again, for a coupon delegation", async () => {
    expect(await requestsAfterChoosing("Setup Coupon Reassignment Delegation")).toEqual([
      "/coupon-reassignment-delegation",
    ]);
  });

  it("reads holdings and factories for a transfer", async () => {
    expect(await requestsAfterChoosing("Transfer")).toEqual([
      "/holdings",
      "/transfer-factories",
    ]);
  });
});
