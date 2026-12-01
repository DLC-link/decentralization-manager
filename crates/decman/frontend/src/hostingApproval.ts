import type { HostingApprovalConfig, HostingApprovalMode, OnPolicyFail } from "./types";

/** The settings form's text for each field. A blank limit means not set. */
export interface HostingApprovalDraft {
  mode: HostingApprovalMode;
  on_policy_fail: OnPolicyFail;
  allowed_owners: string;
  allowed_cohosts: string;
  min_hosts: string;
  max_parties: string;
  max_approvals_per_day: string;
}

export const toDraft = (config: HostingApprovalConfig): HostingApprovalDraft => ({
  mode: config.mode,
  on_policy_fail: config.on_policy_fail,
  allowed_owners: (config.allowed_owners ?? []).join("\n"),
  allowed_cohosts: (config.allowed_cohosts ?? []).join("\n"),
  min_hosts: config.min_hosts?.toString() ?? "",
  max_parties: config.max_parties?.toString() ?? "",
  max_approvals_per_day: config.max_approvals_per_day?.toString() ?? "",
});

/** One entry per line or comma. Blank entries are dropped. */
export const parseList = (text: string) =>
  text
    .split(/[\n,]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);

/** A whole number, `undefined` for a blank field, or `null` for anything else. */
export const parseLimit = (text: string): number | undefined | null => {
  const trimmed = text.trim();
  if (trimmed === "") return undefined;
  return /^\d+$/.test(trimmed) ? Number(trimmed) : null;
};

/** The config the form describes, or the name of the field that is wrong. */
export const fromDraft = (draft: HostingApprovalDraft): HostingApprovalConfig | string => {
  const limits = {
    min_hosts: parseLimit(draft.min_hosts),
    max_parties: parseLimit(draft.max_parties),
    max_approvals_per_day: parseLimit(draft.max_approvals_per_day),
  };
  const wrong = Object.entries(limits).find(([, value]) => value === null);
  if (wrong) return wrong[0];
  return {
    mode: draft.mode,
    on_policy_fail: draft.on_policy_fail,
    allowed_owners: parseList(draft.allowed_owners),
    allowed_cohosts: parseList(draft.allowed_cohosts),
    min_hosts: limits.min_hosts ?? undefined,
    max_parties: limits.max_parties ?? undefined,
    max_approvals_per_day: limits.max_approvals_per_day ?? undefined,
  };
};

/** Say how long ago a Unix-seconds timestamp was. */
export const seenAgo = (unixSeconds: number, now = Date.now()) => {
  const seconds = Math.max(0, Math.round(now / 1000 - unixSeconds));
  if (seconds < 60) return `seen ${seconds}s ago`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `seen ${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `seen ${hours}h ago`;
  return `seen ${Math.floor(hours / 24)}d ago`;
};
