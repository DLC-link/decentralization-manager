import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PartyConfigResponse } from "../types";
import { PartyConfigDialog } from "./PartyConfigDialog";

// The backend is the only stub. The dialog loads a stored Keycloak config
// with no member party yet, so the Discover button shows.
const partyId = `shared::1220${"a".repeat(64)}`;
const memberParty = `member::1220${"b".repeat(64)}`;

const storedConfig: PartyConfigResponse = {
  dec_party_id: partyId,
  keycloak_url: "https://idp.example.com",
  keycloak_realm: "decman",
  keycloak_client_id: "decman-member",
  has_client_secret: true,
  has_username: false,
  has_password: false,
  has_auth0_client_secret: false,
  packages: {},
};

afterEach(() => vi.unstubAllGlobals());

/** Stub the backend; `discover` answers the discovery POST. */
const stubBackend = (discover: () => Response) => {
  const posts: { path: string; init: RequestInit }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input);
      if (path === "/auth-config") {
        return new Response(JSON.stringify({}), { status: 200 });
      }
      if (path === `/party-config/${encodeURIComponent(partyId)}`) {
        return new Response(JSON.stringify(storedConfig), { status: 200 });
      }
      if (path === "/party-config/discover-member-party") {
        posts.push({ path, init: init ?? {} });
        return discover();
      }
      return new Response("{}", { status: 404 });
    }),
  );
  return posts;
};

/** Open the dialog, type the client secret and press Discover. */
const discover = async () => {
  render(<PartyConfigDialog open onClose={() => {}} onSave={() => {}} partyId={partyId} />);
  const secret = await screen.findByLabelText(/^Client Secret/);
  fireEvent.change(secret, { target: { value: "s3cret" } });
  fireEvent.click(screen.getByRole("button", { name: "Discover Member Party" }));
};

describe("PartyConfigDialog member party discovery", () => {
  it("posts the Keycloak credentials and fills in the discovered party", async () => {
    const posts = stubBackend(
      () =>
        new Response(
          JSON.stringify({
            user_id: "user-1",
            primary_party: memberParty,
            description: "member (user-1)",
          }),
          { status: 200 },
        ),
    );

    await discover();

    expect(await screen.findByText("Found member (user-1)")).toBeTruthy();
    expect(posts).toHaveLength(1);
    expect(posts[0].init.method).toBe("POST");
    expect(new Headers(posts[0].init.headers).get("Content-Type")).toBe(
      "application/json",
    );
    expect(JSON.parse(posts[0].init.body as string)).toEqual({
      keycloak_url: "https://idp.example.com",
      keycloak_realm: "decman",
      keycloak_client_id: "decman-member",
      keycloak_client_secret: "s3cret",
    });
    expect((screen.getByLabelText(/^Member Party ID/) as HTMLInputElement).value).toBe(
      memberParty,
    );
    expect((screen.getByLabelText(/^User ID/) as HTMLInputElement).value).toBe("user-1");
  });

  it("shows the server's error text when discovery fails", async () => {
    stubBackend(
      () =>
        new Response(JSON.stringify({ error: "Keycloak rejected the client secret" }), {
          status: 400,
        }),
    );

    await discover();

    expect(await screen.findByText("Keycloak rejected the client secret")).toBeTruthy();
    // A failed discovery fills in nothing, so the button stays.
    expect(screen.getByRole("button", { name: "Discover Member Party" })).toBeTruthy();
    expect(screen.queryByLabelText(/^Member Party ID/)).toBeNull();
  });

  it("shows its own text when the failed answer has no JSON body", async () => {
    stubBackend(() => new Response("upstream timeout", { status: 504 }));

    await discover();

    expect(await screen.findByText("Discovery failed")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Discover Member Party" })).toBeTruthy();
  });
});
