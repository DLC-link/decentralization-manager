import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// The new-action form seeds its threshold and timeout from the rules
// contract's current values. These tests drive each self-action to a submit
// and read the confirmation the form posts.
const ns = "a".repeat(68);
const self = `gov::${ns}`;
const alice = `alice::${ns}`;
const bob = `bob::${ns}`;

const { authenticatedFetch } = vi.hoisted(() => ({ authenticatedFetch: vi.fn() }));
vi.mock("../api", () => ({ authenticatedFetch }));

const ok = (body: unknown) => Promise.resolve({ ok: true, json: async () => body });

const governanceState = {
  contract_id: "rules-1",
  governance_party: self,
  members: [alice, bob],
  threshold: 3,
  action_confirmation_timeout_microseconds: 7_200_000_000,
  additional_proposers: [],
  disclosure_observers: [],
  out_of_date: false,
};

beforeEach(() => {
  authenticatedFetch.mockReset();
  authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
    if (url.includes("/governance/confirmations")) {
      // The topology threshold differs from the rules threshold on purpose:
      // the form must seed from the rules contract.
      return ok({ rules_contract_id: "rules-1", threshold: 2, actions: [], domain_actions: [] });
    }
    if (url.includes("/governance/state")) {
      return ok({ state: governanceState });
    }
    if (url.includes("/governance/confirm") && init?.method === "POST") {
      return ok({});
    }
    // Every other fetch stays pending, so only the form is under test.
    return new Promise(() => {});
  });
});

const renderForm = () =>
  render(
    <SnackbarProvider>
      <GovernanceSection partyId={self} rulesContractId="rules-1" view="actions" />
    </SnackbarProvider>,
  );

// The Action Type select is the first combobox of the actions view.
const chooseAction = async (option: string) => {
  fireEvent.mouseDown((await screen.findAllByRole("combobox", {}, { timeout: 5000 }))[0]);
  fireEvent.click(within(screen.getByRole("listbox")).getByRole("option", { name: option }));
};

const numberField = (label: string) =>
  screen.getByRole("spinbutton", { name: new RegExp(`^${label}`) });

const submit = () => fireEvent.click(screen.getByRole("button", { name: /Submit Confirmation/ }));

// `/governance/confirmations` is a GET, so a POST picks out the confirm.
const confirmPosts = () =>
  authenticatedFetch.mock.calls.filter(
    ([url, init]) => String(url).includes("/governance/confirm") && init?.method === "POST",
  );

const postedConfirm = async () => {
  await waitFor(() => expect(confirmPosts()).toHaveLength(1));
  return JSON.parse(String(confirmPosts()[0][1]?.body));
};

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("self-action payloads", { timeout: 20_000 }, () => {
  it("posts the rules contract's threshold for Set Governance Threshold", async () => {
    renderForm();
    await chooseAction("Set Governance Threshold");
    await waitFor(() => expect(numberField("New Threshold")).toHaveProperty("value", "3"));
    submit();

    expect(await postedConfirm()).toEqual({
      party_id: self,
      rules_contract_id: "rules-1",
      action: { type: "governance_set_threshold", new_threshold: 3 },
      governance_type: "core_self",
    });
  });

  it("posts the typed member with the seeded threshold for Add Governance Member", async () => {
    renderForm();
    await waitFor(() => expect(numberField("New Threshold")).toHaveProperty("value", "3"));
    fireEvent.change(screen.getByRole("textbox", { name: /^Member Party ID/ }), {
      target: { value: bob },
    });
    submit();

    expect((await postedConfirm()).action).toEqual({
      type: "governance_add_member",
      member: bob,
      new_threshold: 3,
    });
  });

  it("posts an edited threshold, not the seeded one", async () => {
    renderForm();
    await chooseAction("Set Governance Threshold");
    await waitFor(() => expect(numberField("New Threshold")).toHaveProperty("value", "3"));
    fireEvent.change(numberField("New Threshold"), { target: { value: "1" } });
    submit();

    expect((await postedConfirm()).action).toEqual({
      type: "governance_set_threshold",
      new_threshold: 1,
    });
  });

  it("posts the rules contract's timeout for Set Governance Timeout", async () => {
    renderForm();
    await chooseAction("Set Governance Timeout");
    await waitFor(() =>
      expect(numberField("Timeout")).toHaveProperty("value", "7200000000"),
    );
    submit();

    expect((await postedConfirm()).action).toEqual({
      type: "governance_set_timeout",
      new_timeout_microseconds: 7_200_000_000,
    });
  });

  it("offers the current members to remove and posts the picked one", async () => {
    renderForm();
    await chooseAction("Remove Governance Member");
    const memberSelect = await screen.findByRole("combobox", { name: /^Member to remove/ });
    fireEvent.mouseDown(memberSelect);
    const options = within(screen.getByRole("listbox")).getAllByRole("option");
    expect(options.map((option) => option.textContent)).toEqual([alice, bob]);
    fireEvent.click(options[1]);
    submit();

    expect((await postedConfirm()).action).toEqual({
      type: "governance_remove_member",
      member: bob,
      new_threshold: 3,
    });
  });

  it("shows the node's error text when the confirm request fails", async () => {
    authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
      if (url.includes("/governance/confirmations")) {
        return ok({ rules_contract_id: "rules-1", threshold: 2, actions: [], domain_actions: [] });
      }
      if (url.includes("/governance/state")) {
        return ok({ state: governanceState });
      }
      if (url.includes("/governance/confirm") && init?.method === "POST") {
        return Promise.resolve({ ok: false, json: async () => ({ error: "threshold too high" }) });
      }
      return new Promise(() => {});
    });
    renderForm();
    await chooseAction("Set Governance Threshold");
    submit();

    expect(await screen.findByText("threshold too high")).toBeTruthy();
  });
});
