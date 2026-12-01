import { useEffect, useState } from "react";
import {
  Alert,
  Box,
  Button,
  MenuItem,
  Stack,
  TextField,
  Typography,
} from "@mui/material";
import SaveIcon from "@mui/icons-material/Save";
import { authenticatedFetch } from "../api";
import { ADMIN_ACCESS, API_BASE } from "../constants";
import { useSnackbar } from "../contexts";
import { type HostingApprovalDraft as Draft, fromDraft, toDraft } from "../hostingApproval";
import type { HostingApprovalConfigResponse, HostingApprovalMode } from "../types";

const MODE_HELP: Record<HostingApprovalMode, string> = {
  off: "This node reads no hosting proposals.",
  manual: "Every valid proposal waits for an operator in the Approvals tab.",
  automatic: "This node signs every valid proposal that passes the policy below.",
};

/** Who saved the settings last, and when. */
const savedLine = (stored: HostingApprovalConfigResponse | null) => {
  if (!stored?.updated_at) return "Never saved: the mode is off.";
  const at = new Date(stored.updated_at * 1000).toISOString().replace("T", " ").slice(0, 16);
  return `Saved by ${stored.updated_by ?? "unknown"} at ${at} UTC`;
};

/**
 * The hosting-approval mode and policy, in the Configuration tab. A proposal
 * passes the policy when it passes every rule that is set.
 */
export const HostingApprovalSettings = () => {
  const [stored, setStored] = useState<HostingApprovalConfigResponse | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const { showSnackbar } = useSnackbar();

  useEffect(() => {
    let cancelled = false;
    const load = async () => {
      try {
        const response = await authenticatedFetch(`${API_BASE}/hosting-approval/config`);
        if (!response.ok) {
          const body = await response.json().catch(() => null);
          throw new Error(body?.error || `HTTP ${response.status}`);
        }
        const data: HostingApprovalConfigResponse = await response.json();
        if (!cancelled) {
          setStored(data);
          setDraft(toDraft(data.config));
          setError(null);
        }
      } catch (e) {
        if (!cancelled) setError(e instanceof Error ? e.message : String(e));
      }
    };
    void load();
    return () => {
      cancelled = true;
    };
  }, []);

  const save = async () => {
    if (!draft) return;
    const config = fromDraft(draft);
    if (typeof config === "string") {
      showSnackbar(`${config} must be a whole number, or blank`, "error");
      return;
    }
    setSaving(true);
    try {
      const response = await authenticatedFetch(`${API_BASE}/hosting-approval/config`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(config),
      });
      if (!response.ok) {
        const body = await response.json().catch(() => null);
        throw new Error(body?.error || `HTTP ${response.status}`);
      }
      const data: HostingApprovalConfigResponse = await response.json();
      setStored(data);
      setDraft(toDraft(data.config));
      showSnackbar("Hosting approval settings saved");
    } catch (e) {
      const reason = e instanceof Error ? e.message : String(e);
      showSnackbar(`Could not save the hosting approval settings: ${reason}`, "error");
    } finally {
      setSaving(false);
    }
  };

  const field = (key: keyof Draft) => ({
    value: draft?.[key] ?? "",
    disabled: !ADMIN_ACCESS || saving,
    onChange: (e: React.ChangeEvent<HTMLInputElement>) =>
      setDraft((current) => (current ? { ...current, [key]: e.target.value } : current)),
  });

  return (
    <Box sx={{ px: "var(--content-pad)", py: 2 }} data-testid="hosting-approval-settings">
      <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
        Hosting approval
      </Typography>
      <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
        How this node answers a proposal from the owners of a party to host it.
      </Typography>
      {error && (
        <Alert severity="error" sx={{ mb: 2 }}>
          {error}
        </Alert>
      )}
      {draft && (
        <Stack spacing={2} sx={{ maxWidth: 720 }}>
          <Stack direction={{ xs: "column", sm: "row" }} spacing={2}>
            <TextField
              select
              label="Mode"
              size="small"
              fullWidth
              helperText={MODE_HELP[draft.mode]}
              {...field("mode")}
            >
              <MenuItem value="off">Off</MenuItem>
              <MenuItem value="manual">Manual</MenuItem>
              <MenuItem value="automatic">Automatic</MenuItem>
            </TextField>
            <TextField
              select
              label="When the policy fails"
              size="small"
              fullWidth
              helperText="What automatic mode does with a valid proposal that fails a rule."
              {...field("on_policy_fail")}
            >
              <MenuItem value="manual">Wait for an operator</MenuItem>
              <MenuItem value="ignore">Ignore it</MenuItem>
            </TextField>
          </Stack>
          <TextField
            label="Allowed owners"
            size="small"
            multiline
            minRows={2}
            helperText="Namespace fingerprints, one per line. Every owner of the party must be listed. Leave empty to allow any owner."
            {...field("allowed_owners")}
          />
          <TextField
            label="Allowed co-hosts"
            size="small"
            multiline
            minRows={2}
            helperText="Participant ids, one per line. Every other host of the party must be listed. Leave empty to allow any host."
            {...field("allowed_cohosts")}
          />
          <Stack direction={{ xs: "column", sm: "row" }} spacing={2}>
            <TextField
              label="Minimum hosts"
              size="small"
              fullWidth
              helperText="The party has this many hosts or more."
              {...field("min_hosts")}
            />
            <TextField
              label="Largest number of parties"
              size="small"
              fullWidth
              helperText="This node hosts fewer approved parties than this."
              {...field("max_parties")}
            />
            <TextField
              label="Approvals per day"
              size="small"
              fullWidth
              helperText="The most automatic approvals in 24 hours."
              {...field("max_approvals_per_day")}
            />
          </Stack>
          <Box sx={{ display: "flex", alignItems: "center", gap: 2 }}>
            <Typography variant="caption" color="text.secondary" sx={{ flex: 1 }}>
              {savedLine(stored)}
            </Typography>
            {ADMIN_ACCESS && (
              <Button
                variant="contained"
                size="small"
                startIcon={<SaveIcon />}
                disabled={saving}
                onClick={() => void save()}
              >
                Save
              </Button>
            )}
          </Box>
        </Stack>
      )}
    </Box>
  );
};
