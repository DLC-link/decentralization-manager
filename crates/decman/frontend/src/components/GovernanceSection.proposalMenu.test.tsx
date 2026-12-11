import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// The Proposal Type menu groups the types under bold section headers and
// italic step headers, with a divider between sections. A type can sit in two
// sections. This test reads every row of the menu, headers included, so a
// header or divider in another place shows up, not only a moved type.
const ns = "a".repeat(68);
const self = `gov::${ns}`;

vi.mock("../api", () => ({
  authenticatedFetch: vi.fn((url: string) => {
    // The form shows once the confirmations answer.
    if (url.includes("/governance/confirmations")) {
      return Promise.resolve({
        ok: true,
        json: async () => ({ rules_contract_id: "rules-1", threshold: 2, domain_actions: [] }),
      });
    }
    // Every other fetch stays pending, so only the menu is under test.
    return new Promise(() => {});
  }),
}));

// Each menu row: "## <section>", "# <step>", "---" for a divider, or the
// label of a choosable type.
const EXPECTED_ROWS = [
  "## Governance Core",
  "Generic Vote",
  "---",
  "## Token Custody",
  "Setup CC Preapproval",
  "Setup Token Preapproval",
  "Transfer",
  "Accept Transfer",
  "---",
  "## Utility Onboarding",
  "# Onboarding (in order)",
  "1. Create User Service Request",
  "2. Create Provider Service Request",
  "3. Setup Utility",
  "# Settings / Configuration",
  "Set Provider App Reward Beneficiaries",
  "Set Enable Result Contracts",
  "Update Instrument Configuration",
  "Create Transfer Rule",
  "Create Delegated Batched Markers Proxy",
  "# Actions",
  "Accept Mint Request",
  "Accept Burn Request",
  "# DevNet",
  "Request DevNet Featured App Right",
  "---",
  "## Dual Governance Utility Onboarding",
  "# Onboarding (in order)",
  "1. Create User Service Request (as Provider)",
  "2. Create Provider Service Request (as Provider)",
  "3. Create Provider Configuration (as Provider)",
  "4. Create Registrar Service Request (as Registrar)",
  "5. Onboard Registrar (as Provider)",
  "6. Provision Instrument (as Registrar)",
  "# Instrument Management",
  "Onboard Instrument Issuers (as Registrar)",
  "Update Instrument Configuration (as Registrar)",
  "Offboard Instrument Issuers (as Registrar)",
  "---",
  "## Rewards",
  "Setup Minting Delegation",
  "Accept External Party Setup",
  "Setup Coupon Reassignment Delegation",
  "Revoke Coupon Reassignment Delegation",
  "---",
  "## Utility Credential",
  "Offer Free Credential",
  "Accept Free Credential",
  "Offer Paid Credential",
  "Accept Paid Credential",
];

const describeRow = (row: Element) => {
  if (row.classList.contains("MuiDivider-root")) return "---";
  if (row.classList.contains("MuiListSubheader-root")) {
    // A step header is italic; a section header is not.
    const italic = getComputedStyle(row).fontStyle === "italic";
    return `${italic ? "#" : "##"} ${row.textContent}`;
  }
  return row.textContent;
};

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("proposal type menu", { timeout: 20_000 }, () => {
  it("lists the sections, steps, dividers and types in order", async () => {
    render(
      <SnackbarProvider>
        <GovernanceSection partyId={self} rulesContractId="rules-1" view="proposals" />
      </SnackbarProvider>,
    );
    const typeSelect = (await screen.findAllByRole("combobox", {}, { timeout: 5000 }))[0];
    // The form opens on Setup CC Preapproval.
    expect(typeSelect.textContent).toBe("Setup CC Preapproval");

    fireEvent.mouseDown(typeSelect);
    const rows = Array.from(screen.getByRole("listbox").children).map(describeRow);
    expect(rows).toEqual(EXPECTED_ROWS);
  });
});
