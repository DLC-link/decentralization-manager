import { fireEvent, render, screen, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// A Canton Coin transfer names the open mining round that was current when it
// was proposed, so it must execute before that round closes (#711). The form
// says so when the user picks Canton Coin.
const ns = "a".repeat(68);
const self = `gov::${ns}`;
const dso = `DSO::${ns}`;
const cbtcAdmin = `cbtc-network::${ns}`;

const { authenticatedFetch } = vi.hoisted(() => ({ authenticatedFetch: vi.fn() }));
vi.mock("../api", () => ({ authenticatedFetch }));

const ok = (body: unknown) => Promise.resolve({ ok: true, json: async () => body });

const holding = (admin: string, id: string, amount: string) => ({
  instrument_admin: admin,
  instrument_id: id,
  amount,
  locked_amount: "0",
  has_preapproval: false,
});

beforeEach(() => {
  authenticatedFetch.mockReset();
  authenticatedFetch.mockImplementation((url: string) => {
    if (url.includes("/governance/confirmations")) {
      return ok({ rules_contract_id: "rules-1", threshold: 2, domain_actions: [] });
    }
    if (url.includes("/holdings")) {
      return ok({ holdings: [holding(dso, "Amulet", "120.5"), holding(cbtcAdmin, "CBTC", "0.5")] });
    }
    if (url.includes("/transfer-factories")) {
      return ok({
        transfer_factories: [
          { contract_id: "00amuletrules", expected_admin: dso },
          { contract_id: "", expected_admin: cbtcAdmin },
        ],
      });
    }
    // Every other fetch stays pending, so only the form is under test.
    return new Promise(() => {});
  });
});

const renderForm = () =>
  render(
    <SnackbarProvider>
      <GovernanceSection partyId={self} rulesContractId="rules-1" view="proposals" />
    </SnackbarProvider>,
  );

// The Proposal Type select has no accessible name (its label is not linked),
// and it sits above every form's own fields, so it is the first combobox.
const chooseType = async (option: string) => {
  fireEvent.mouseDown((await screen.findAllByRole("combobox", {}, { timeout: 5000 }))[0]);
  fireEvent.click(within(screen.getByRole("listbox")).getByRole("option", { name: option }));
};

const chooseInstrument = async (name: RegExp) => {
  fireEvent.mouseDown(await screen.findByRole("combobox", { name: /^Instrument/ }));
  fireEvent.click(await within(screen.getByRole("listbox")).findByRole("option", { name }));
};

const roundNotice = () => screen.queryByText(/can execute only while its mining round is open/);

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("canton coin transfer form", { timeout: 20_000 }, () => {
  it("warns that a Canton Coin transfer must execute before its round closes", async () => {
    renderForm();
    await chooseType("Transfer");
    await chooseInstrument(/^CC — available/);

    expect(roundNotice()).toBeTruthy();
  });

  it("shows no round notice for another token", async () => {
    renderForm();
    await chooseType("Transfer");
    await chooseInstrument(/^CBTC — available/);

    expect(roundNotice()).toBeNull();
  });
});
