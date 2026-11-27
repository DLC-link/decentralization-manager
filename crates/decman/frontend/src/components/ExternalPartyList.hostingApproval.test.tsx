import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { SnackbarProvider } from "../contexts";
import { ExternalPartyList } from "./ExternalPartyList";
import type { ExternalPartyInfo } from "../types";

const party = (partyId: string, hostingApproval: boolean): ExternalPartyInfo => ({
  party_id: partyId,
  fingerprint: partyId.split("::")[1],
  threshold: 1,
  host_count: 2,
  created_at: undefined,
  onboarding: false,
  hosts: [],
  hosting_approval: hostingApproval,
});

describe("External parties hosted through hosting approval", () => {
  it("marks only the parties this node approved", () => {
    render(
      <ExternalPartyList
        parties={[party("wallet::1220aa", false), party("dapp::1220dd", true)]}
        fetchedAt="2026-10-05T10:00:00Z"
      />,
      { wrapper: SnackbarProvider },
    );

    expect(screen.getAllByText("Hosting approval")).toHaveLength(1);
    expect(screen.getAllByTestId("external-party-row")).toHaveLength(2);
  });
});
