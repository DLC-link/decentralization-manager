import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { authenticatedFetch } from "../api";
import { SnackbarProvider } from "../contexts";
import { PartyDetail } from "./PartyDetail";
import type { ContractInfo, DecentralizedParty } from "../types";

// A getter, so each test sets the access it runs under.
const access = vi.hoisted(() => ({ admin: true }));

vi.mock("../api", () => ({ authenticatedFetch: vi.fn() }));
vi.mock("../constants", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../constants")>()),
  get ADMIN_ACCESS() {
    return access.admin;
  },
}));

const fetchMock = vi.mocked(authenticatedFetch);

const json = (body: unknown) =>
  Promise.resolve(new Response(JSON.stringify(body), { status: 200 }));

/** A 34-byte namespace, the length CantonId parses. */
const ns = "a".repeat(68);
const self = `self::${ns}`;
const bravo = `bravo::${ns}`;
const charlie = `charlie::${ns}`;

const party: DecentralizedParty = {
  party_id: `alpha::${ns}`,
  threshold: 2,
  owners: [],
  participants: [
    { participant_uid: self, permission: "submission" },
    { participant_uid: bravo, permission: "confirmation" },
    { participant_uid: charlie, permission: "observation" },
  ],
  non_hosting_owners: [],
  contracts: [],
};

// Bravo is a configured peer and Charlie is not. This node shares two parties
// with Bravo, so the chip has a count to show.
const otherParty: DecentralizedParty = {
  ...party,
  party_id: `beta::${ns}`,
  participants: [{ participant_uid: bravo, permission: "submission" }],
};

beforeEach(() => {
  access.admin = true;
  fetchMock.mockReset();
  fetchMock.mockImplementation((input) => {
    const url = String(input);
    if (url === "/network-config") {
      return json({ peers: [{ participant_id: bravo, name: "Bravo" }] });
    }
    if (url === "/decentralized-parties") {
      return json({ parties: [party, otherParty], total: 2 });
    }
    // The other sections' reads never answer, so they stay out of the way.
    return new Promise(() => {});
  });
});

const renderDetail = (
  forParty: DecentralizedParty,
  links: {
    onOpenPeerConfig?: (id: string) => void;
    onShowSharedParties?: (id: string) => void;
  } = {},
) =>
  render(
    <SnackbarProvider>
      <PartyDetail
        party={forParty}
        onBack={() => {}}
        onRefresh={() => {}}
        onNavigateToNotifications={() => {}}
        selfParticipantId={self}
        {...links}
      />
    </SnackbarProvider>,
  );

const participantRow = (id: string) =>
  screen.getAllByTestId("participant-row").find((row) => row.dataset.participantUid === id)!;

describe("PartyDetail participants table", () => {
  it("shows each host's permission, and only this node cannot be kicked", () => {
    renderDetail(party);

    const rows = screen.getAllByTestId("participant-row");
    expect(rows.map((row) => row.dataset.participantUid)).toEqual([self, bravo, charlie]);
    expect(rows.map((row) => row.querySelectorAll("td")[1].textContent)).toEqual([
      "submission",
      "confirmation",
      "observation",
    ]);

    const selfKick = within(rows[0]).getByRole("button", { name: "Cannot kick yourself" });
    expect((selfKick as HTMLButtonElement).disabled).toBe(true);
    for (const row of rows.slice(1)) {
      const kick = within(row).getByRole("button", { name: "Kick participant" });
      expect((kick as HTMLButtonElement).disabled).toBe(false);
    }
  });

  it("opens the kick for the host whose row was clicked", () => {
    renderDetail(party);

    fireEvent.click(within(participantRow(charlie)).getByRole("button", { name: "Kick participant" }));

    expect(screen.getByRole("heading", { name: "Kick Participant" })).toBeTruthy();
    expect(
      (screen.getByLabelText("Participant ID to Kick") as HTMLInputElement).value,
    ).toBe(charlie);
  });

  it("names this node and configured peers, and links a peer to its config and shared parties", async () => {
    const onOpenPeerConfig = vi.fn();
    const onShowSharedParties = vi.fn();
    renderDetail(party, { onOpenPeerConfig, onShowSharedParties });

    const bravoRow = participantRow(bravo);
    // The chip waits on the party list, and the peer name and the
    // not-a-peer note wait on the peer list. Each read answers on its own.
    const chip = await within(bravoRow).findByRole("button", { name: "2 shared" });
    expect(within(participantRow(self)).getByText(/\(You\)$/)).toBeTruthy();
    expect(await within(participantRow(charlie)).findByText("Not a configured peer")).toBeTruthy();

    fireEvent.click(await within(bravoRow).findByRole("button", { name: "Bravo" }));
    expect(onOpenPeerConfig).toHaveBeenCalledWith(bravo);

    fireEvent.click(chip);
    expect(onShowSharedParties).toHaveBeenCalledWith(bravo);
  });

  it("keeps every kick button off without admin access", () => {
    access.admin = false;
    const ownerKey = `1220${"d".repeat(64)}`;
    renderDetail({ ...party, non_hosting_owners: [{ owner_key: ownerKey }] });

    const kicks = [
      within(participantRow(self)).getByRole("button", { name: "Cannot kick yourself" }),
      within(participantRow(bravo)).getByRole("button", { name: "Kick participant" }),
      within(participantRow(charlie)).getByRole("button", { name: "Kick participant" }),
      within(screen.getByTestId("owner-only-row")).getByRole("button", { name: "Kick owner" }),
    ];
    for (const kick of kicks) {
      expect((kick as HTMLButtonElement).disabled).toBe(true);
    }
  });
});

describe("PartyDetail contracts table", () => {
  const contract = (n: number, over: Partial<ContractInfo> = {}): ContractInfo => ({
    contract_id: `00${n.toString(16).padStart(2, "0").repeat(32)}`,
    template_id: `Registry.Service:Service${n}`,
    package_id: `pkg-${n}`,
    package_name: "utility-registry-app-v0",
    package_version: "0.4.0",
    created_at: "2026-03-04T05:06:00Z",
    ...over,
  });

  const openContracts = () => fireEvent.click(screen.getByText("Contracts"));

  /** The Contracts section card: the nearest element around its title that holds a table. */
  const contractsSection = () => {
    let el: HTMLElement | null = screen.getByText("Contracts");
    while (el && !el.querySelector("table")) el = el.parentElement;
    if (!el) throw new Error("no table in the Contracts section");
    return el;
  };

  const contractRows = () =>
    within(within(contractsSection()).getByRole("table"))
      .getAllByRole("row")
      .slice(1)
      .map((row) => [...row.querySelectorAll("td")].map((cell) => cell.textContent));

  it("lists each contract's package, version, template, creation time and id", async () => {
    const full = contract(1);
    const bare = contract(2, { package_name: "", package_version: "", created_at: "" });
    renderDetail({ ...party, contracts: [full, bare] });

    openContracts();

    // The format the table states, read in the runner's own locale and zone.
    const created = new Date(full.created_at).toLocaleString(undefined, {
      year: "numeric",
      month: "short",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    });
    const shortId = (id: string) => `${id.slice(0, 12)}...${id.slice(-12)}`;
    await waitFor(() =>
      expect(contractRows()).toEqual([
        ["utility-registry-app-v0", "0.4.0", full.template_id, created, shortId(full.contract_id)],
        ["—", "—", bare.template_id, "—", shortId(bare.contract_id)],
      ]),
    );
    expect(
      within(contractsSection())
        .getAllByRole("columnheader")
        .map((cell) => cell.textContent),
    ).toEqual(["Package", "Version", "Template", "Created", "Contract ID"]);
  });

  it("pages the contracts once there are more than fit on one page", async () => {
    const contracts = Array.from({ length: 26 }, (_, i) => contract(i + 1));
    renderDetail({ ...party, contracts });

    openContracts();

    await waitFor(() => expect(contractRows()).toHaveLength(25));
    expect(within(contractsSection()).getByText("1–25 of 26")).toBeTruthy();

    fireEvent.click(within(contractsSection()).getByRole("button", { name: "Go to page 2" }));

    await waitFor(() => expect(contractRows()).toHaveLength(1));
    expect(contractRows()[0][2]).toBe(contracts[25].template_id);
    expect(within(contractsSection()).getByText("26–26 of 26")).toBeTruthy();
  });

  it("leaves the section out when the party has no contracts", () => {
    renderDetail(party);

    expect(screen.queryByText("Contracts")).toBeNull();
    expect(screen.queryByText("Contract ID")).toBeNull();
  });
});
