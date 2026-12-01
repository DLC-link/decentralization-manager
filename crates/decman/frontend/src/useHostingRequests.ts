import { useCallback, useEffect, useState } from "react";
import { authenticatedFetch } from "./api";
import { API_BASE } from "./constants";
import type { HostingRequest, HostingRequestsResponse } from "./types";

/** How often the list is read. The server answers from its own database. */
export const HOSTING_REQUESTS_POLL_MS = 10_000;

/**
 * The hosting proposals that name this participant, read from the node's
 * database. `refresh` reads them at once, after an approve or a decline.
 */
export function useHostingRequests() {
  const [requests, setRequests] = useState<HostingRequest[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    let cancelled = false;
    const read = async () => {
      try {
        const response = await authenticatedFetch(`${API_BASE}/hosting-requests`);
        if (!response.ok) {
          const body = await response.json().catch(() => null);
          throw new Error(
            body?.error || `Failed to load hosting requests (HTTP ${response.status})`,
          );
        }
        const data: HostingRequestsResponse = await response.json();
        if (!cancelled) {
          setRequests(data.requests ?? []);
          setError(null);
        }
      } catch (e) {
        if (!cancelled) {
          setError(e instanceof Error ? e.message : "Failed to load hosting requests");
        }
      }
    };
    void read();
    const timer = setInterval(() => void read(), HOSTING_REQUESTS_POLL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [nonce]);

  const refresh = useCallback(() => setNonce((n) => n + 1), []);

  return { requests, error, refresh };
}

/** The requests that wait for an operator, which the Approvals badge counts. */
export const queuedCount = (requests: HostingRequest[]) =>
  requests.filter((request) => request.state === "queued").length;
