import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { authenticatedFetch } from "../api";
import { SnackbarProvider } from "../contexts";
import { KickDialog } from "./KickDialog";

vi.mock("../api", () => ({
  authenticatedFetch: vi.fn(),
}));

const partyId = `alpha::1220${"a".repeat(64)}`;
const claimant = `p3::1220${"c".repeat(64)}`;
const ownerKey = `1220${"d".repeat(64)}`;

const mockedFetch = vi.mocked(authenticatedFetch);

const renderDialog = (props: {
  participantUid?: string;
  hosting: boolean;
  unresolved?: boolean;
  ownerKeys?: string[];
}) =>
  render(
    <SnackbarProvider>
      <KickDialog
        open
        onClose={() => {}}
        onKickComplete={() => {}}
        partyId={partyId}
        participantUid={props.participantUid}
        participantOwnerKey={props.unresolved ? undefined : ownerKey}
        hosting={props.hosting}
        currentThreshold={2}
        currentOwnerKeys={props.ownerKeys ?? [ownerKey]}
        currentOwnerCount={3}
        currentHostCount={2}
      />
    </SnackbarProvider>,
  );

/** The JSON body of the one POST /kick the dialog sent. */
const postedKick = async () => {
  await waitFor(() =>
    expect(mockedFetch).toHaveBeenCalledWith(
      expect.stringMatching(/\/kick$/),
      expect.anything(),
    ),
  );
  const call = mockedFetch.mock.calls.find(([url]) =>
    String(url).endsWith("/kick"),
  );
  return JSON.parse(String(call?.[1]?.body));
};

afterEach(() => {
  mockedFetch.mockReset();
});

describe("KickDialog for an owner that does not host the party", () => {
  it("names the owner key and the participant that claimed it", async () => {
    mockedFetch.mockResolvedValue(new Response("{}", { status: 202 }));
    renderDialog({ participantUid: claimant, hosting: false });

    expect(screen.getByTestId("kick-owner-only-note")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Kick Owner" }));

    expect(await postedKick()).toEqual({
      decentralized_party_id: partyId,
      participant_id: claimant,
      owner_key: ownerKey,
      new_threshold: 2,
      previous_threshold: 2,
    });
  });

  it("names only the owner key when no peer claimed it", async () => {
    mockedFetch.mockResolvedValue(new Response("{}", { status: 202 }));
    renderDialog({ hosting: false });

    expect(
      (screen.getByLabelText("Participant ID to Kick") as HTMLInputElement)
        .value,
    ).toBe("Not claimed by any peer");
    fireEvent.click(screen.getByRole("button", { name: "Kick Owner" }));

    const body = await postedKick();
    expect(body.owner_key).toBe(ownerKey);
    expect(body).not.toHaveProperty("participant_id");
  });

  // Two hosts stay after an owner-only kick, so the threshold may stay at 2.
  // A host's kick on the same party leaves one host key, so it may not.
  it("allows every host to sign after an owner-only kick", () => {
    renderDialog({ hosting: false });
    expect(screen.getByText(/max: 2\)/)).toBeTruthy();
  });
});

describe("KickDialog for a host", () => {
  it("names the participant and leaves the owner key to the server", async () => {
    mockedFetch.mockResolvedValue(new Response("{}", { status: 202 }));
    renderDialog({ participantUid: claimant, hosting: true });

    expect(screen.queryByTestId("kick-owner-only-note")).toBeNull();
    expect(screen.getByText(/max: 1\)/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));

    const body = await postedKick();
    expect(body.participant_id).toBe(claimant);
    expect(body).not.toHaveProperty("owner_key");
    expect(body.new_threshold).toBe(1);
  });
});


describe("KickDialog for an unresolved host", () => {
  it("lets the server resolve the key and displays candidate errors", async () => {
    mockedFetch.mockImplementation(async (url) => new Response(
      String(url).endsWith("/kick") ? JSON.stringify({ error: "Candidates: [key-a, key-b]" }) : JSON.stringify({ parties: [] }),
      { status: String(url).endsWith("/kick") ? 409 : 200 },
    ));
    renderDialog({ participantUid: claimant, hosting: true, unresolved: true });
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect(await postedKick()).not.toHaveProperty("owner_key");
    expect(await screen.findByText("Candidates: [key-a, key-b]")).toBeTruthy();
  });

  it("stops submitting a pasted key when polling resolves the host", async () => {
    let resolvePoll!: (response: Response) => void;
    mockedFetch.mockImplementation((url) => String(url).endsWith("/kick")
      ? Promise.resolve(new Response("{}", { status: 202 }))
      : new Promise<Response>((resolve) => { resolvePoll = resolve; }));
    renderDialog({ participantUid: claimant, hosting: true, unresolved: true });
    fireEvent.change(screen.getByLabelText("Namespace Fingerprint (Owner Key)"), { target: { value: "manual-key" } });
    resolvePoll(new Response(JSON.stringify({ parties: [{ party_id: partyId, owners: [ownerKey], participants: [{ participant_uid: claimant, owner_key: ownerKey }] }] }), { status: 200 }));
    await waitFor(() => expect((screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement).value).toBe(ownerKey));
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect(await postedKick()).not.toHaveProperty("owner_key");
  });

  it("submits the pasted owner key", async () => {
    mockedFetch.mockImplementation(async (url) => new Response(
      String(url).endsWith("/kick") ? "{}" : JSON.stringify({ parties: [] }), { status: 200 },
    ));
    renderDialog({ participantUid: claimant, hosting: true, unresolved: true });
    fireEvent.change(screen.getByLabelText("Namespace Fingerprint (Owner Key)"), { target: { value: ` ${ownerKey} ` } });
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect((await postedKick()).owner_key).toBe(ownerKey);
  });
});


describe("KickDialog owner key display", () => {
  it("does not display a cached key that is no longer an owner", () => {
    mockedFetch.mockResolvedValue(new Response(JSON.stringify({ parties: [] }), { status: 200 }));
    renderDialog({ participantUid: claimant, hosting: true, ownerKeys: ["current-key"] });
    const field = screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement;
    expect(field.value).toBe("");
    expect(field.disabled).toBe(true);
    expect(screen.getByText("Owner key is stale — waiting for cache resolution")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Kick Participant" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect(mockedFetch.mock.calls.some(([url]) => String(url).endsWith("/kick"))).toBe(false);
  });

  it("ignores a stale owner key returned by polling", async () => {
    let resolvePoll!: (response: Response) => void;
    mockedFetch.mockImplementation(() => new Promise<Response>((resolve) => { resolvePoll = resolve; }));
    renderDialog({ participantUid: claimant, hosting: true, unresolved: true });
    fireEvent.change(screen.getByLabelText("Namespace Fingerprint (Owner Key)"), { target: { value: "manual-key" } });
    await act(async () => {
      resolvePoll(new Response(JSON.stringify({ parties: [{ party_id: partyId, owners: ["different-key"], participants: [{ participant_uid: claimant, owner_key: ownerKey }] }] }), { status: 200 }));
    });
    const field = screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement;
    expect(field.value).toBe("");
    expect(field.disabled).toBe(true);
    expect((screen.getByRole("button", { name: "Kick Participant" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText("Owner key is stale — waiting for cache resolution")).toBeTruthy();
  });

  it("does not offer manual entry for an owner-only target without a key", () => {
    mockedFetch.mockResolvedValue(new Response(JSON.stringify({ parties: [] }), { status: 200 }));
    renderDialog({ participantUid: claimant, hosting: false, unresolved: true });
    expect((screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByText(/Leave blank to resolve/)).toBeNull();
  });
});


describe("KickDialog without an owner cache", () => {
  it("displays and uses the cached host key when owners are empty", async () => {
    mockedFetch.mockResolvedValue(new Response("{}", { status: 202 }));
    renderDialog({ participantUid: claimant, hosting: true, ownerKeys: [] });
    expect((screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement).value).toBe(ownerKey);
    expect(screen.getByText("The DNS owner key that will be removed")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect((await postedKick()).participant_id).toBe(claimant);
  });

  it("accepts a polled host key when owners are empty", async () => {
    mockedFetch.mockImplementation(async (url) => new Response(
      String(url).endsWith("/kick") ? "{}" : JSON.stringify({ parties: [{ party_id: partyId, owners: [], participants: [{ participant_uid: claimant, owner_key: ownerKey }] }] }),
      { status: 200 },
    ));
    renderDialog({ participantUid: claimant, hosting: true, unresolved: true, ownerKeys: [] });
    await waitFor(() => expect((screen.getByLabelText("Namespace Fingerprint (Owner Key)") as HTMLInputElement).value).toBe(ownerKey));
    fireEvent.click(screen.getByRole("button", { name: "Kick Participant" }));
    expect((await postedKick()).participant_id).toBe(claimant);
  });
});
