import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// Each test drives one proposal form to a submit and reads the request the
// form posts. The values the form prefills come from the mocked node answers
// below, so a prefill that lands in the wrong field, or not at all, shows up
// in the posted payload.
const ns = "a".repeat(68);
const self = `gov::${ns}`;
const operator = `operator::${ns}`;
const dso = `DSO::${ns}`;
const issuer = `issuer::${ns}`;
const validator = `validator::${ns}`;

const { authenticatedFetch } = vi.hoisted(() => ({ authenticatedFetch: vi.fn() }));
vi.mock("../api", () => ({ authenticatedFetch }));

const ok = (body: unknown) => Promise.resolve({ ok: true, json: async () => body });

// The node's answers. Each test reads only the ones its form asks for.
const answers: [string, unknown][] = [
  ["/governance/confirmations", { rules_contract_id: "rules-1", threshold: 2, domain_actions: [] }],
  ["/network-info", { dso_party_id: dso, amulet_rules_cid: "amulet-rules-1" }],
  ["/transfer-preapprovals", { cc: 0, token: 0 }],
  ["/services/provider", { services: [] }],
  ["/services/user", { services: [{ contract_id: "user-service-1", operator, user: self }] }],
  [
    "/credential-offers",
    {
      credential_offers: [
        {
          contract_id: "offer-free-1",
          operator,
          issuer,
          holder: self,
          credential_id: "kyc/1",
          description: "KYC",
          is_free: true,
        },
      ],
    },
  ],
  [
    "/coupon-reassignment-delegation",
    { delegations: [{ cid: "delegation-1", dso, assigners: [validator], beneficiary_count: 1 }] },
  ],
];

beforeEach(() => {
  authenticatedFetch.mockReset();
  authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
    if (url.includes("/governance/propose") && init?.method === "POST") {
      return ok({});
    }
    const answer = answers.find(([path]) => url.includes(path));
    if (answer) return ok(answer[1]);
    // Every other fetch stays pending, so only the form is under test.
    return new Promise(() => {});
  });
});

const renderForm = (onProposalCreated?: () => void) =>
  render(
    <SnackbarProvider>
      <GovernanceSection
        partyId={self}
        rulesContractId="rules-1"
        defaultOperatorParty={operator}
        view="proposals"
        onProposalCreated={onProposalCreated}
      />
    </SnackbarProvider>,
  );

// The Proposal Type select has no accessible name (its label is not linked),
// and it sits above every form's own fields, so it is the first combobox.
const chooseType = async (option: string) => {
  fireEvent.mouseDown((await screen.findAllByRole("combobox", {}, { timeout: 5000 }))[0]);
  fireEvent.click(within(screen.getByRole("listbox")).getByRole("option", { name: option }));
};

const field = (label: string) => screen.getByRole("textbox", { name: new RegExp(`^${label}`) });

const type = (label: string, value: string) =>
  fireEvent.change(field(label), { target: { value } });

const submit = () =>
  fireEvent.click(screen.getAllByRole("button", { name: /Submit Proposal/ })[0]);

const proposePosts = () =>
  authenticatedFetch.mock.calls.filter(
    ([url, init]) => String(url).includes("/governance/propose") && init?.method === "POST",
  );

const postedRequest = async () => {
  await waitFor(() => expect(proposePosts()).toHaveLength(1));
  return JSON.parse(String(proposePosts()[0][1]?.body));
};

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("proposal form payloads", { timeout: 20_000 }, () => {
  it("posts a generic vote with the description as typed", async () => {
    renderForm();
    await chooseType("Generic Vote");
    type("Vote Description", " Raise the fee ");
    submit();

    expect(await postedRequest()).toEqual({
      party_id: self,
      rules_contract_id: "rules-1",
      proposal: { type: "generic_vote", description: " Raise the fee " },
    });
  });

  it("posts the network's DSO with a CC preapproval", async () => {
    renderForm();
    await chooseType("Setup CC Preapproval");
    await waitFor(() => expect(field("Expected DSO Party")).toHaveProperty("value", dso));
    type("Provider Party", validator);
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "setup_cc_preapproval",
      provider: validator,
      expected_dso: dso,
    });
  });

  it("posts this party as the user and the app's operator, untouched", async () => {
    renderForm();
    await chooseType("1. Create User Service Request");
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "create_user_service_request",
      operator,
      user: self,
    });
  });

  it("posts this party as the provider and the app's operator, untouched", async () => {
    renderForm();
    await chooseType("2. Create Provider Service Request");
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "create_provider_service_request",
      operator,
      provider: self,
    });
  });

  it("posts a registrar service request with both creation flags on", async () => {
    renderForm();
    await chooseType("4. Create Registrar Service Request (as Registrar)");
    type("Provider Party", issuer);
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "create_registrar_service_request",
      operator,
      provider: issuer,
      create_transfer_rule: true,
      create_allocation_factory: true,
    });
  });

  it("posts the app's operator for the markers proxy", async () => {
    renderForm();
    await chooseType("Create Delegated Batched Markers Proxy");
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "create_delegated_batched_markers_proxy",
      operator,
    });
  });

  it("posts the prefilled AmuletRules for a featured app right", async () => {
    renderForm();
    await chooseType("Request DevNet Featured App Right");
    await waitFor(() => expect(field("Amulet Rules CID")).toHaveProperty("value", "amulet-rules-1"));
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "request_dev_net_featured_app_right",
      amulet_rules_cid: "amulet-rules-1",
    });
  });

  it("posts a minting delegation with the default merge limit as a number", async () => {
    renderForm();
    await chooseType("Setup Minting Delegation");
    await waitFor(() => expect(field("DSO Party")).toHaveProperty("value", dso));
    type("Delegate Party", validator);
    fireEvent.change(screen.getByLabelText(/^Expires At/), {
      target: { value: "2027-06-30T12:00" },
    });
    type("Description", "Collect the rewards");
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "setup_minting_delegation",
      delegate: validator,
      dso,
      expires_at_micros: new Date("2027-06-30T12:00").getTime() * 1000,
      amulet_merge_limit: 10,
      description: "Collect the rewards",
    });
  });

  it("posts the trimmed external party setup cid", async () => {
    renderForm();
    await chooseType("Accept External Party Setup");
    type("External Party Setup Proposal Contract Id", "  eps-1  ");
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "accept_external_party_setup",
      proposal_cid: "eps-1",
    });
  });

  it("posts the party's active delegation to revoke it", async () => {
    renderForm();
    await chooseType("Revoke Coupon Reassignment Delegation");
    await waitFor(() =>
      expect(field("Delegation Contract ID")).toHaveProperty("value", "delegation-1"),
    );
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "revoke_coupon_reassignment_delegation",
      delegation: "delegation-1",
    });
  });

  it("posts the delegation the user picks to replace, and the derived shares", async () => {
    // Two active delegations: the form preselects the first, so a picker
    // that stops writing the choice would still post delegation-1.
    authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
      if (url.includes("/governance/propose") && init?.method === "POST") return ok({});
      if (url.includes("/coupon-reassignment-delegation")) {
        return ok({
          delegations: [
            { cid: "delegation-1", dso, assigners: [validator], beneficiary_count: 1 },
            { cid: "delegation-2", dso, assigners: [validator], beneficiary_count: 2 },
          ],
        });
      }
      const answer = answers.find(([path]) => url.includes(path));
      if (answer) return ok(answer[1]);
      return new Promise(() => {});
    });
    renderForm();
    await chooseType("Setup Coupon Reassignment Delegation");
    await waitFor(() => expect(field("DSO Party")).toHaveProperty("value", dso));

    fireEvent.mouseDown(await screen.findByRole("combobox", { name: /^Replaces Delegation/ }));
    fireEvent.click(
      within(screen.getByRole("listbox")).getByRole("option", { name: /^delegation-2…/ }),
    );

    fireEvent.click(screen.getByRole("button", { name: "Add Assigner" }));
    type("Assigner 1", validator);
    fireEvent.click(screen.getByRole("button", { name: "Add Beneficiary" }));
    fireEvent.click(screen.getByRole("button", { name: "Add Beneficiary" }));
    type("Beneficiary Party 1", issuer);
    type("Beneficiary Party 2", self);
    const weights = screen.getAllByRole("textbox", { name: /^Weight/ });
    fireEvent.change(weights[0], { target: { value: "2" } });
    fireEvent.change(weights[1], { target: { value: "1" } });
    submit();

    // The rounding remainder goes to the larger weight.
    expect((await postedRequest()).proposal).toEqual({
      type: "setup_coupon_reassignment_delegation",
      dso,
      assigners: [validator],
      new_beneficiaries: [
        { beneficiary: issuer, percentage: "0.6666666667" },
        { beneficiary: self, percentage: "0.3333333333" },
      ],
      prior_delegation: "delegation-2",
    });
  });

  it("posts a free credential offer on the party's user service", async () => {
    renderForm();
    await chooseType("Offer Free Credential");
    await waitFor(() => expect(screen.getByText("user-service-1")).toBeTruthy());
    type("Holder Party", issuer);
    type("Credential ID", "issuer/1");
    type("Description", "Issuer credential");
    type("Claims", `${issuer},role,issuer`);
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "offer_free_credential",
      user_service_cid: "user-service-1",
      holder: issuer,
      id: "issuer/1",
      description: "Issuer credential",
      claims: [{ subject: issuer, property: "role", value: "issuer" }],
    });
  });

  it("posts the single free offer addressed to this party when accepting", async () => {
    renderForm();
    await chooseType("Accept Free Credential");
    await waitFor(() => expect(screen.getByText("user-service-1")).toBeTruthy());
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: /CredentialOffer/ })).toHaveProperty(
        "value",
        "offer-free-1",
      ),
    );
    submit();

    expect((await postedRequest()).proposal).toEqual({
      type: "accept_free_credential",
      user_service_cid: "user-service-1",
      credential_offer_cid: "offer-free-1",
    });
  });

  it("shows the form's own error and posts nothing for an empty required cid", async () => {
    renderForm();
    await chooseType("Accept External Party Setup");
    submit();

    expect(
      await screen.findByText("External Party Setup Proposal Contract Id must not be empty"),
    ).toBeTruthy();
    expect(proposePosts()).toHaveLength(0);
  });

  it("shows the node's error text when the propose request fails", async () => {
    authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
      if (url.includes("/governance/propose") && init?.method === "POST") {
        return Promise.resolve({ ok: false, json: async () => ({ error: "rules contract is stale" }) });
      }
      const answer = answers.find(([path]) => url.includes(path));
      if (answer) return ok(answer[1]);
      return new Promise(() => {});
    });
    const onProposalCreated = vi.fn();
    renderForm(onProposalCreated);
    await chooseType("Generic Vote");
    type("Vote Description", "Raise the fee");
    submit();

    expect(await screen.findByText("rules contract is stale")).toBeTruthy();
    expect(onProposalCreated).not.toHaveBeenCalled();
    // The typed value stays, so the user can retry.
    expect(field("Vote Description")).toHaveProperty("value", "Raise the fee");
  });

  it("tells the host and clears the form after a created proposal", async () => {
    const onProposalCreated = vi.fn();
    renderForm(onProposalCreated);
    await chooseType("Generic Vote");
    type("Vote Description", "Raise the fee");
    submit();

    await waitFor(() => expect(onProposalCreated).toHaveBeenCalledTimes(1));
    expect(field("Vote Description")).toHaveProperty("value", "");
  });

  it("keeps the submit disabled while a proposal posts, across a view switch", async () => {
    authenticatedFetch.mockImplementation((url: string, init?: RequestInit) => {
      // The node never answers the propose request, so it stays pending.
      if (url.includes("/governance/propose") && init?.method === "POST") {
        return new Promise(() => {});
      }
      const answer = answers.find(([path]) => url.includes(path));
      if (answer) return ok(answer[1]);
      return new Promise(() => {});
    });
    const section = (view: "actions" | "proposals") => (
      <SnackbarProvider>
        <GovernanceSection
          partyId={self}
          rulesContractId="rules-1"
          defaultOperatorParty={operator}
          view={view}
        />
      </SnackbarProvider>
    );
    const { rerender } = render(section("proposals"));
    await chooseType("Generic Vote");
    type("Vote Description", "Raise the fee");
    submit();
    await waitFor(() => expect(proposePosts()).toHaveLength(1));

    rerender(section("actions"));
    rerender(section("proposals"));

    const button = (await screen.findAllByRole("button", { name: /Submit Proposal/ }))[0];
    expect(button).toHaveProperty("disabled", true);
    fireEvent.click(button);
    expect(proposePosts()).toHaveLength(1);
  });
});
