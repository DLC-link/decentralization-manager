import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import { GovernanceSection } from "./GovernanceSection";

// Each proposal type loads the contract lists its pickers need when it is
// chosen. These tests stub only the backend and read which lists a type asks
// for, in which order, and what its pickers then offer.
const ns = "a".repeat(68);
const self = `gov::${ns}`;
const registrar = `registrar::${ns}`;
const otherProvider = `provider::${ns}`;
const operator = `operator::${ns}`;
const partyQuery = `?party_id=gov%3A%3A${ns}`;

// The list endpoints a proposal type loads on demand.
const LIST_PATHS = [
  "/credential-offers",
  "/credentials",
  "/block-list-shards",
  "/registrar-service-requests",
  "/provider-configurations",
  "/services/registrar",
  "/instruments",
  "/governance/transfer-instructions",
  "/governance/mint-requests",
  "/governance/burn-requests",
];

type ListAnswer = (path: string) => Promise<Response> | undefined;

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/**
 * Stub the backend. The confirmations answer lets the form render, and
 * `lists` answers the list endpoints; any other request stays pending.
 * Returns the list requests in the order they were made.
 */
const stubBackend = (lists: ListAnswer = () => undefined) => {
  const listRequests: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      const path = url.split("?")[0];
      if (path === "/governance/confirmations") {
        return Promise.resolve(
          new Response(
            JSON.stringify({ rules_contract_id: "rules-1", threshold: 2, domain_actions: [] }),
          ),
        );
      }
      if (LIST_PATHS.includes(path)) {
        listRequests.push(url);
        const answer = lists(path);
        if (answer) return answer;
      }
      return new Promise<Response>(() => {});
    }),
  );
  return listRequests;
};

const json = (body: unknown) => Promise.resolve(new Response(JSON.stringify(body)));

const renderForm = () =>
  render(
    <SnackbarProvider>
      <GovernanceSection
        partyId={self}
        rulesContractId="rules-1"
        defaultOperatorParty={operator}
        view="proposals"
      />
    </SnackbarProvider>,
  );

// The Proposal Type select has no accessible name (its label is not linked),
// and it sits above every form's own fields, so it is the first combobox.
const chooseType = async (option: string) => {
  fireEvent.mouseDown((await screen.findAllByRole("combobox", {}, { timeout: 5000 }))[0]);
  fireEvent.click(within(screen.getByRole("listbox")).getByRole("option", { name: option }));
};

// A picker's label is not linked to its select either, so find the select
// through the FormControl that holds the label.
const pickerRows = (label: string) => {
  const labelEl = screen.getAllByText(label).find((el) => el.closest("label"));
  const control = labelEl!.closest(".MuiFormControl-root") as HTMLElement;
  fireEvent.mouseDown(within(control).getByRole("combobox"));
  const rows = within(screen.getByRole("listbox"))
    .getAllByRole("option")
    .map((row) => [row.textContent, row.getAttribute("aria-disabled") === "true"]);
  fireEvent.keyDown(screen.getByRole("listbox"), { key: "Escape" });
  return rows;
};

// Let every answered request land, so a late or doubled request shows up.
const settle = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 50));
  });

// [menu entry, the list endpoints it loads, in order]
const LOADS: [string, string[]][] = [
  ["Transfer", []],
  ["Accept Transfer", ["/governance/transfer-instructions"]],
  [
    "Accept Mint Request",
    ["/instruments", "/governance/mint-requests", "/credentials", "/block-list-shards"],
  ],
  [
    "Accept Burn Request",
    ["/instruments", "/governance/burn-requests", "/credentials", "/block-list-shards"],
  ],
  ["Set Provider App Reward Beneficiaries", ["/instruments"]],
  ["Update Instrument Configuration", ["/instruments", "/services/registrar"]],
  ["Create Transfer Rule", ["/services/registrar"]],
  ["5. Onboard Registrar (as Provider)", ["/registrar-service-requests", "/provider-configurations"]],
  ["6. Provision Instrument (as Registrar)", ["/services/registrar"]],
  ["Onboard Instrument Issuers (as Registrar)", ["/instruments"]],
  ["Offboard Instrument Issuers (as Registrar)", ["/credentials"]],
  ["Accept Free Credential", ["/credential-offers"]],
  ["Accept Paid Credential", ["/credential-offers"]],
];

// GovernanceSection is large, so give each render room on a loaded CI runner.
describe("proposal type list loads", { timeout: 20_000 }, () => {
  it.each(LOADS)("%s loads exactly its lists for this party", async (entry, paths) => {
    const requests = stubBackend((path) =>
      json({ [path.split("/").pop()!.replace(/-/g, "_")]: [], services: [] }),
    );
    renderForm();
    await screen.findAllByRole("combobox", {}, { timeout: 5000 });
    await settle();
    // The opening type loads none of these lists.
    expect(requests).toEqual([]);

    await chooseType(entry);
    await settle();

    expect(requests).toEqual(paths.map((path) => `${path}${partyQuery}`));
  });

  it("only logs a failed list request, and logs nothing for a refused one", async () => {
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    const offline = new TypeError("Failed to fetch");
    stubBackend((path) =>
      path === "/registrar-service-requests"
        ? Promise.reject(offline)
        : Promise.resolve(new Response(JSON.stringify({ error: "nope" }), { status: 500 })),
    );
    renderForm();

    await chooseType("5. Onboard Registrar (as Provider)");
    await settle();

    await waitFor(() =>
      expect(logged).toHaveBeenCalledWith("Failed to fetch registrar service requests:", offline),
    );
    expect(logged.mock.calls.filter(([text]) => String(text).startsWith("Failed to fetch"))).toEqual([
      ["Failed to fetch registrar service requests:", offline],
    ]);
    expect(screen.queryByText(/nope|Failed to fetch/)).toBeNull();
    // Both pickers fall back to their empty rows.
    expect(pickerRows("RegistrarServiceRequest")[0][0]).toMatch(/^No pending requests/);
    expect(pickerRows("ProviderConfiguration")[0][0]).toMatch(/^No ProviderConfiguration found/);
  });
});

describe("Onboard Registrar pickers", { timeout: 20_000 }, () => {
  const ONBOARD = "5. Onboard Registrar (as Provider)";

  it("offer only the requests naming this party, and every configuration", async () => {
    stubBackend((path) => {
      if (path === "/registrar-service-requests") {
        return json({
          registrar_service_requests: [
            {
              contract_id: "00request-mine-0000aaaa11112222",
              operator,
              provider: self,
              registrar,
              create_transfer_rule: true,
              create_allocation_factory: false,
            },
            {
              contract_id: "00request-other-000bbbb33334444",
              operator,
              provider: otherProvider,
              registrar,
              create_transfer_rule: false,
              create_allocation_factory: false,
            },
          ],
        });
      }
      if (path === "/provider-configurations") {
        return json({
          provider_configurations: [
            { contract_id: "00config-1", operator, provider: self },
            { contract_id: "00config-2", operator, provider: self },
          ],
        });
      }
      return undefined;
    });
    renderForm();

    await chooseType(ONBOARD);
    await settle();

    expect(pickerRows("RegistrarServiceRequest")).toEqual([["registrar (…11112222)", false]]);
    expect(pickerRows("ProviderConfiguration")).toEqual([
      ["00config-1", false],
      ["00config-2", false],
    ]);
  });

  it("say so while the lists load", async () => {
    stubBackend();
    renderForm();

    await chooseType(ONBOARD);
    await settle();

    expect(pickerRows("RegistrarServiceRequest")).toEqual([["Loading requests…", true]]);
    expect(pickerRows("ProviderConfiguration")).toEqual([["Loading configurations…", true]]);
  });

  it("name the step to run when the lists are empty", async () => {
    stubBackend((path) =>
      json(
        path === "/registrar-service-requests"
          ? { registrar_service_requests: [] }
          : { provider_configurations: [] },
      ),
    );
    renderForm();

    await chooseType(ONBOARD);
    await settle();

    expect(pickerRows("RegistrarServiceRequest")).toEqual([
      [
        'No pending requests for this provider — the registrar runs "Create Registrar Service Request" first',
        true,
      ],
    ]);
    expect(pickerRows("ProviderConfiguration")).toEqual([
      ['No ProviderConfiguration found — run "Create Provider Configuration" first', true],
    ]);
  });
});
