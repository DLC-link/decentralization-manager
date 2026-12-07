import { useState } from "react";
import { Alert, Box, Button, CircularProgress, Typography } from "@mui/material";
import { API_BASE } from "../constants";
import { authenticatedFetch } from "../api";
import { PartyIdText } from "./PartyIdText";
import type { KmsSignCheck, KmsSignCheckResponse, KmsSignOutcome } from "../types";

const OUTCOME: Record<KmsSignOutcome, { label: string; color: string }> = {
  signed: { label: "Signed", color: "success.main" },
  refused: { label: "Refused", color: "error.main" },
  not_in_kms: { label: "Not in KMS", color: "text.secondary" },
  failed: { label: "Failed", color: "warning.main" },
};

/**
 * Checks that DecMan's AWS role may sign with this node's KMS key of each
 * party it hosts. A deploy is otherwise the first step that finds out.
 */
export function KmsSignCheckSection() {
  const [checks, setChecks] = useState<KmsSignCheck[] | null>(null);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const runCheck = async () => {
    setRunning(true);
    setError(null);
    try {
      const res = await authenticatedFetch(`${API_BASE}/keys/kms-check`, { method: "POST" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        throw new Error(data.error || "The KMS signing check failed");
      }
      setChecks((data as KmsSignCheckResponse).checks);
    } catch (err) {
      setChecks(null);
      setError(err instanceof Error ? err.message : "Unknown error");
    } finally {
      setRunning(false);
    }
  };

  return (
    <Box sx={{ display: "flex", flexDirection: "column", gap: 1.5 }}>
      <Box
        sx={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          flexWrap: "wrap",
          gap: 1.5,
        }}
      >
        <Box sx={{ minWidth: 0 }}>
          <Typography variant="subtitle2" color="text.secondary">
            KMS signing
          </Typography>
          <Typography variant="body2" color="text.secondary">
            DecMan signs a test message with this node's Daml key of each party. The signature
            authorizes nothing.
          </Typography>
        </Box>
        <Button
          variant="outlined"
          size="small"
          onClick={runCheck}
          disabled={running}
          startIcon={running ? <CircularProgress size={14} /> : undefined}
        >
          Check KMS signing
        </Button>
      </Box>

      {error && (
        <Alert severity="error" onClose={() => setError(null)}>
          {error}
        </Alert>
      )}

      {checks && checks.length === 0 && (
        <Typography variant="body2" color="text.secondary">
          DecMan's party list shows no party that this node hosts.
        </Typography>
      )}

      {checks?.map((check) => (
        <Box
          key={check.party_id}
          data-testid="kms-check-row"
          sx={{
            display: "grid",
            gridTemplateColumns: { xs: "minmax(0, 1fr)", md: "minmax(0, 1fr) 7rem minmax(0, 1.5fr)" },
            alignItems: "center",
            gap: 1,
            py: 0.75,
            borderTop: "1px solid",
            borderColor: "divider",
          }}
        >
          <PartyIdText partyId={check.party_id} />
          <Typography variant="body2" sx={{ color: OUTCOME[check.outcome].color, fontWeight: 500 }}>
            {OUTCOME[check.outcome].label}
          </Typography>
          <Box sx={{ minWidth: 0, overflowWrap: "anywhere" }}>
            {check.detail && (
              <Typography variant="body2" color="text.secondary">
                {check.detail}
              </Typography>
            )}
            {check.kms_key_id && (
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ fontFamily: "var(--font-mono)" }}
              >
                KMS key {check.kms_key_id}
              </Typography>
            )}
          </Box>
        </Box>
      ))}
    </Box>
  );
}
