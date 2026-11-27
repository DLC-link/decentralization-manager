import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { authenticatedFetch } from "../api";
import { SnackbarProvider } from "../contexts";
import { HostingApprovalSettings } from "./HostingApprovalSettings";
import type { HostingApprovalConfigResponse } from "../types";

vi.mock("../api", () => ({ authenticatedFetch: vi.fn() }));
vi.mock("../constants", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../constants")>()),
  ADMIN_ACCESS: true,
}));

const fetchMock = vi.mocked(authenticatedFetch);

const stored = (extra: Partial<HostingApprovalConfigResponse> = {}): HostingApprovalConfigResponse => ({
  config: { mode: "off", on_policy_fail: "manual", allowed_owners: [], allowed_cohosts: [] },
  updated_at: undefined,
  updated_by: undefined,
  ...extra,
});

const puts = () => fetchMock.mock.calls.filter(([, init]) => init?.method === "PUT");

const open = async (initial = stored()) => {
  fetchMock.mockImplementation((_input, init) =>
    Promise.resolve(
      init?.method === "PUT"
        ? Response.json(
            stored({
              config: JSON.parse(String(init.body)),
              updated_at: 1_800_000_000,
              updated_by: "admin@example.com",
            }),
          )
        : Response.json(initial),
    ),
  );
  render(<HostingApprovalSettings />, { wrapper: SnackbarProvider });
  await screen.findByText("Never saved: the mode is off.");
};

beforeEach(() => fetchMock.mockReset());

describe("Hosting approval settings", () => {
  it("starts with the mode off", async () => {
    await open();
    expect(screen.getByText("This node reads no hosting proposals.")).toBeTruthy();
  });

  it("saves the lists one entry per line and leaves blank limits unset", async () => {
    await open();

    fireEvent.change(screen.getByLabelText("Allowed owners"), {
      target: { value: "1220aa\n 1220bb \n" },
    });
    fireEvent.change(screen.getByLabelText("Minimum hosts"), { target: { value: "3" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(puts()).toHaveLength(1));
    const [input, init] = puts()[0];
    expect(String(input)).toBe("/hosting-approval/config");
    expect(JSON.parse(String(init?.body))).toEqual({
      mode: "off",
      on_policy_fail: "manual",
      allowed_owners: ["1220aa", "1220bb"],
      allowed_cohosts: [],
      min_hosts: 3,
    });
    expect(await screen.findByText(/Saved by admin@example.com/)).toBeTruthy();
  });

  it("refuses a limit that is not a whole number and sends nothing", async () => {
    await open();

    fireEvent.change(screen.getByLabelText("Approvals per day"), { target: { value: "lots" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    expect(await screen.findByText(/max_approvals_per_day must be a whole number/)).toBeTruthy();
    expect(puts()).toHaveLength(0);
  });
});
