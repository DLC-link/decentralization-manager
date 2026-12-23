import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { SnackbarProvider } from "../contexts";
import { NodeHealthCard } from "./NodeHealthCard";
import type { NodeConfig, NodeHealthResponse } from "../types";

// The card reads only these fields of the config.
const config = {
  node: { participant_id: `participant1::1220${"a".repeat(64)}` },
  canton: {
    admin_api_host: "participant",
    admin_api_port: 5002,
    ledger_api_host: "participant",
    ledger_api_port: 5001,
    synchronizer: "global",
  },
  version: "1.0.0",
} as unknown as NodeConfig;

const renderCard = (
  health: NodeHealthResponse | null,
  selfLatency: { ms?: number; seq: number },
) =>
  render(
    <SnackbarProvider>
      <NodeHealthCard config={config} health={health} selfLatency={selfLatency} />
    </SnackbarProvider>,
  );

const mark = (label: string) =>
  screen.getByLabelText(label).getAttribute("data-status-mark");

describe("NodeHealthCard browser link", () => {
  it("shows a connected dot when the browser ping answers", () => {
    renderCard(null, { ms: 89, seq: 1 });

    expect(mark("GET /healthz — round-trip from this browser to your node")).toBe(
      "ok",
    );
    expect(screen.getByText("89 ms")).toBeTruthy();
  });

  it("shows an unreachable dot when the browser ping gets no reply", () => {
    renderCard(null, { seq: 1 });

    expect(mark("GET /healthz — no reply from your node")).toBe(
      "failed",
    );
    expect(screen.getByText("no reply")).toBeTruthy();
  });
});

describe("NodeHealthCard participant links", () => {
  it("marks each link by whether its probe reached the participant", () => {
    const health: NodeHealthResponse = {
      status: "Degraded",
      checked_at: new Date().toISOString(),
      admin_api: { reachable: true, latency_ms: 10 },
      ledger_api: { reachable: false, error: "connection refused" },
      synchronizers: [],
    };
    renderCard(health, { ms: 89, seq: 1 });

    expect(mark("participant:5002 · ParticipantStatus — round-trip of the last probe")).toBe(
      "ok",
    );
    expect(mark("participant:5001 · GetLedgerApiVersion — connection refused")).toBe(
      "failed",
    );
  });
});
