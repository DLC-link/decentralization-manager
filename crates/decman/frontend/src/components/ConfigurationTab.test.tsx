import { fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { KmsSignCheckResponse, NodeConfig } from "../types";
import { ConfigurationTab } from "./ConfigurationTab";

const ns = `1220${"a".repeat(64)}`;

// The health card reads only these fields of the config.
const nodeConfig = {
  node: { participant_id: `participant1::${ns}` },
  canton: {
    admin_api_host: "participant",
    admin_api_port: 5002,
    ledger_api_host: "participant",
    ledger_api_port: 5001,
    synchronizer: "global",
  },
  version: "1.0.0",
} as unknown as NodeConfig;

afterEach(() => vi.unstubAllGlobals());

/** Stub the backend and record the requests it receives. */
const stubBackend = (body: unknown) => {
  const calls: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push(`${init?.method ?? "GET"} ${String(input)}`);
      return new Response(JSON.stringify(body));
    }),
  );
  return calls;
};

describe("ConfigurationTab", () => {
  it("shows the KMS sign check once the node config is loaded", async () => {
    const body: KmsSignCheckResponse = {
      checks: [{ party_id: `ok::${ns}`, key_fingerprint: "1220bb", outcome: "signed" }],
    };
    const calls = stubBackend(body);
    render(
      <ConfigurationTab
        isLargeScreen
        nodeConfig={nodeConfig}
        nodeHealth={null}
        selfLatency={{ seq: 0 }}
        networkConfig={null}
        keyStatus={null}
        participantStatuses={[]}
        selfWireVersion={undefined}
        savePeers={() => Promise.resolve()}
        configPeerId={null}
        showSharedParties={() => {}}
      />,
      { wrapper: SnackbarProvider },
    );

    fireEvent.click(screen.getByRole("button", { name: "Check KMS signing" }));

    const [row] = await screen.findAllByTestId("kms-check-row");
    expect(calls).toEqual(["POST /keys/kms-check"]);
    expect(within(row).getByText("Signed")).toBeTruthy();
  });
});
