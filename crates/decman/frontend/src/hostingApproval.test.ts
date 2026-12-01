import { describe, expect, it } from "vitest";

import { fromDraft, parseLimit, parseList, seenAgo, toDraft } from "./hostingApproval";
import { queuedCount } from "./useHostingRequests";
import type { HostingRequest } from "./types";

describe("hosting approval settings form", () => {
  it("reads one list entry per line or comma, and drops blanks", () => {
    expect(parseList(" 1220aa \n\n1220bb, 1220cc,")).toEqual(["1220aa", "1220bb", "1220cc"]);
    expect(parseList("   ")).toEqual([]);
  });

  it("reads a blank limit as not set and refuses anything but a whole number", () => {
    expect(parseLimit("")).toBeUndefined();
    expect(parseLimit(" 3 ")).toBe(3);
    expect(parseLimit("0")).toBe(0);
    expect(parseLimit("-1")).toBeNull();
    expect(parseLimit("2.5")).toBeNull();
    expect(parseLimit("many")).toBeNull();
  });

  it("round-trips a config through the form", () => {
    const config = {
      mode: "automatic" as const,
      on_policy_fail: "ignore" as const,
      allowed_owners: ["1220aa", "1220bb"],
      allowed_cohosts: ["participant::1220cc"],
      min_hosts: 2,
      max_parties: undefined,
      max_approvals_per_day: 5,
    };
    expect(fromDraft(toDraft(config))).toEqual(config);
  });

  it("names the field that is not a whole number", () => {
    const draft = toDraft({
      mode: "manual",
      on_policy_fail: "manual",
      allowed_owners: [],
      allowed_cohosts: [],
    });
    expect(fromDraft({ ...draft, max_parties: "ten" })).toBe("max_parties");
  });
});

describe("hosting requests", () => {
  it("says how long ago a request was first seen", () => {
    const now = 1_800_000_000_000;
    expect(seenAgo(now / 1000 - 5, now)).toBe("seen 5s ago");
    expect(seenAgo(now / 1000 - 120, now)).toBe("seen 2m ago");
    expect(seenAgo(now / 1000 - 3 * 3600, now)).toBe("seen 3h ago");
    expect(seenAgo(now / 1000 - 3 * 86400, now)).toBe("seen 3d ago");
  });

  it("counts only queued requests for the Approvals badge", () => {
    const request = (state: HostingRequest["state"]) => ({ state }) as HostingRequest;
    expect(
      queuedCount([request("queued"), request("waiting"), request("queued"), request("invalid")]),
    ).toBe(2);
  });
});
