import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { authenticatedFetch } from "../api";
import { SnackbarProvider } from "../contexts";
import { PackagesPanel } from "./PackagesPanel";
import type { PackageInfo, PeerPackageComparison, VettedPackageInfo } from "../types";

// A getter, so each test sets the access it runs under. Without the mock the
// value would come from the frontend's .env file.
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

/** A 64-character package id, long enough that the table shortens it. */
const longId = (head: string, tail: string) => `${head.repeat(16)}${"0".repeat(32)}${tail.repeat(16)}`;

/** The text of every cell, row by row, header row first. */
const cellTexts = (table: HTMLElement) =>
  within(table)
    .getAllByRole("row")
    .map((row) => [...row.querySelectorAll("th, td")].map((cell) => cell.textContent));

beforeEach(() => {
  fetchMock.mockReset();
  access.admin = true;
});

describe("PackagesPanel local packages table", () => {
  it("lists the vetted packages by name then version, with a dash for a blank field", async () => {
    // Served out of order: the table sorts them, and an unnamed package sorts first.
    const vetted: VettedPackageInfo[] = [
      { package_id: longId("e", "f"), package_name: "zeta", package_version: "1.0.0" },
      { package_id: longId("c", "d"), package_name: "alpha", package_version: "2.0.0" },
      { package_id: longId("a", "b"), package_name: "alpha", package_version: "1.0.0" },
      { package_id: "short-id", package_name: "", package_version: "" },
    ];
    fetchMock.mockImplementation((input) => {
      const url = String(input);
      if (url === "/packages/vetted") return json(vetted);
      if (url === "/network-config") return json({ peers: [] });
      return json([]);
    });

    render(<PackagesPanel />, { wrapper: SnackbarProvider });

    await screen.findByText("zeta");
    expect(cellTexts(screen.getByRole("table"))).toEqual([
      ["Package Name", "Version", "Package ID"],
      ["-", "-", "short-id"],
      ["alpha", "1.0.0", `${"a".repeat(16)}...${"b".repeat(16)}`],
      ["alpha", "2.0.0", `${"c".repeat(16)}...${"d".repeat(16)}`],
      ["zeta", "1.0.0", `${"e".repeat(16)}...${"f".repeat(16)}`],
    ]);
    // Each id keeps its copy button.
    expect(screen.getAllByTestId("ContentCopyIcon")).toHaveLength(4);
  });

  it("shows placeholder rows until the package list answers", async () => {
    let answer: (body: VettedPackageInfo[]) => void = () => {};
    fetchMock.mockImplementation((input) => {
      const url = String(input);
      if (url === "/packages/vetted") {
        return new Promise((resolve) => {
          answer = (body) => resolve(new Response(JSON.stringify(body), { status: 200 }));
        });
      }
      if (url === "/network-config") return json({ peers: [] });
      return json([]);
    });

    render(<PackagesPanel />, { wrapper: SnackbarProvider });

    const placeholder = screen.getByRole("table");
    expect(screen.queryByText("Package Name")).toBeNull();
    // One header row and twenty placeholder rows.
    expect(within(placeholder).getAllByRole("row")).toHaveLength(21);

    answer([{ package_id: "pkg-1", package_name: "cbtc", package_version: "1.0.0" }]);

    expect(await screen.findByText("Package Name")).toBeTruthy();
    expect(cellTexts(screen.getByRole("table"))).toEqual([
      ["Package Name", "Version", "Package ID"],
      ["cbtc", "1.0.0", "pkg-1"],
    ]);
  });
});

describe("PackagesPanel comparison table", () => {
  const ns = "a".repeat(68);
  const hostB = `host-b::${ns}`;
  const hostC = `host-c::${ns}`;
  const hostD = `host-d::${ns}`;

  const registry: PackageInfo = { package_id: "reg-4", name: "utility-registry-v0", version: "0.4.0" };
  // This node has no name for it, so only its id can match.
  const unnamed: PackageInfo = { package_id: "anon-1", name: "", version: "1.0.0" };

  const comparison: PeerPackageComparison = {
    local_packages: [registry, unnamed],
    peers: [
      { participant_id: hostB, name: "Operator B", reachable: true, packages: [registry] },
      { participant_id: hostC, name: "", reachable: true, packages: [] },
      {
        participant_id: hostD,
        name: "Operator D",
        reachable: false,
        error_kind: "topology_read_failed",
        packages: [],
      },
    ],
  };

  beforeEach(() => {
    fetchMock.mockImplementation((input) => {
      const url = String(input);
      if (url.startsWith("/packages/compare-peers")) return json(comparison);
      if (url === "/network-config") return json({ peers: [] });
      return json([]);
    });
  });

  const compare = async () => {
    render(<PackagesPanel />, { wrapper: SnackbarProvider });
    fireEvent.click(screen.getByRole("button", { name: "Check Peer DARs" }));
    await screen.findByTestId("comparison-summary");
    return waitFor(() => {
      const statuses = screen.getAllByTestId("peer-dar-status");
      expect(statuses).toHaveLength(6);
      return statuses;
    });
  };

  it("heads each peer column with its name, else its id, and marks a peer with no list", async () => {
    await compare();

    const [header] = within(screen.getByRole("table")).getAllByRole("row");
    const headings = [...header.querySelectorAll("th")];
    expect(headings.map((cell) => cell.textContent)).toEqual([
      "Package",
      "Version",
      "Expected",
      "Operator B",
      hostC,
      "Operator D",
    ]);
    expect(within(headings[5]).getByTestId("SignalWifiOffIcon")).toBeTruthy();
    expect(within(headings[3]).queryByTestId("SignalWifiOffIcon")).toBeNull();
  });

  it("gives every row one cell per peer, in the peer order, with the right status", async () => {
    const statuses = await compare();

    // Sorted by name, so the unnamed package comes first.
    expect(
      statuses.map((cell) => `${cell.getAttribute("data-pkg")}:${cell.getAttribute("data-status")}`),
    ).toEqual([
      ":unknown",
      ":unknown",
      ":unreachable",
      "utility-registry-v0:match",
      "utility-registry-v0:missing",
      "utility-registry-v0:unreachable",
    ]);

    // Each mark carries its reason as the tooltip's label.
    const [unknownCell, , unreachableCell, matchCell] = statuses;
    expect(
      within(unknownCell).getByLabelText(
        "This node has no name for this package, so only its id can be compared, and the id does not match",
      ),
    ).toBeTruthy();
    expect(unreachableCell.textContent).toBe("unavailable");
    expect(
      within(unreachableCell).getByLabelText(/could not read the synchronizer's topology store/),
    ).toBeTruthy();
    expect(within(matchCell).getByLabelText("Matches local package")).toBeTruthy();
  });

  it("shows a dash for a package with no name and its version beside it", async () => {
    await compare();

    const [, unnamedRow, registryRow] = within(screen.getByRole("table")).getAllByRole("row");
    const firstCells = (row: HTMLElement) =>
      [...row.querySelectorAll("td")].slice(0, 2).map((cell) => cell.textContent);
    expect(firstCells(unnamedRow)).toEqual(["-", "1.0.0"]);
    expect(firstCells(registryRow)).toEqual(["utility-registry-v0", "0.4.0"]);
  });

  it("offers a distribute button on the missing cell with admin access", async () => {
    const statuses = await compare();

    const buttons = screen.getAllByTestId("distribute-dar");
    expect(buttons).toHaveLength(1);
    expect(statuses[4].contains(buttons[0])).toBe(true);
  });

  it("offers no distribute button without admin access", async () => {
    access.admin = false;

    const statuses = await compare();

    expect(statuses[4].getAttribute("data-status")).toBe("missing");
    expect(screen.queryAllByTestId("distribute-dar")).toEqual([]);
  });
});
