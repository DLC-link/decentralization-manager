import { useState } from "react";
import {
  Alert,
  Box,
  Button,
  Chip,
  FormControlLabel,
  Stack,
  Switch,
  Typography,
} from "@mui/material";
import { authenticatedFetch } from "../api";
import { ADMIN_ACCESS, API_BASE } from "../constants";
import { useSnackbar } from "../contexts";
import { seenAgo } from "../hostingApproval";
import { columnSx, legendSx, sectionCardSx } from "../styles";
import { CopyableText } from "./CopyableText";
import { PartyIdText } from "./PartyIdText";
import type { HostingRequest, HostingRequestState } from "../types";

/** The states that still need an operator, or are still being followed. */
const OPEN: HostingRequestState[] = ["queued", "waiting", "approved"];

const STATE_COLOR: Record<HostingRequestState, "default" | "warning" | "success" | "error" | "info"> = {
  waiting: "info",
  queued: "warning",
  approved: "success",
  active: "success",
  declined: "default",
  ignored: "default",
  invalid: "error",
  superseded: "default",
};

interface HostingRequestsProps {
  requests: HostingRequest[];
  error?: string | null;
  /** This node's participant id, left out of the other hosts. */
  selfParticipantId?: string;
  /** Called after an approve or a decline, to read the list again. */
  onChanged: () => void;
}

const Fact = ({ label, children }: { label: string; children: React.ReactNode }) => (
  <Box sx={{ minWidth: 0 }}>
    <Typography component="div" sx={{ ...legendSx, fontSize: "0.65rem" }}>
      {label}
    </Typography>
    <Box sx={{ fontSize: 13 }}>{children}</Box>
  </Box>
);

const IdList = ({ ids, empty }: { ids: string[]; empty: string }) =>
  ids.length === 0 ? (
    <Typography variant="body2" color="text.secondary">
      {empty}
    </Typography>
  ) : (
    <Stack spacing={0.25}>
      {ids.map((id) => (
        <CopyableText key={id} text={id} truncate={{ start: 24, end: 12 }} variant="body2" />
      ))}
    </Stack>
  );

const RequestCard = ({
  request,
  selfParticipantId,
  busy,
  onAct,
}: {
  request: HostingRequest;
  selfParticipantId?: string;
  busy: boolean;
  onAct: (action: "approve" | "decline") => void;
}) => {
  const details = request.details;
  const otherHosts = details.hosts
    .map((host) => host.participant_uid)
    .filter((uid) => uid !== selfParticipantId);
  const canApprove = request.state === "queued";
  const canDecline = ["waiting", "queued", "ignored"].includes(request.state);
  return (
    <Box
      sx={{ ...sectionCardSx, p: 2, display: "flex", flexDirection: "column", gap: 1.5 }}
      data-testid="hosting-request"
    >
      <Box sx={{ display: "flex", alignItems: "center", gap: 1.5, minWidth: 0 }}>
        <PartyIdText partyId={request.party_id} />
        <Chip
          label={request.state}
          size="small"
          color={STATE_COLOR[request.state]}
          variant="outlined"
          sx={{ flexShrink: 0 }}
        />
        <Typography
          component="span"
          title={new Date(request.first_seen_at * 1000).toISOString()}
          sx={{ fontFamily: "var(--font-mono)", fontSize: 12, color: "text.disabled", flexShrink: 0 }}
        >
          {seenAgo(request.first_seen_at)}
        </Typography>
      </Box>
      <Box
        sx={{
          display: "grid",
          gridTemplateColumns: { xs: "1fr", md: "1fr 1fr 1fr" },
          gap: 2,
        }}
      >
        <Fact label={`Owners · ${details.owner_signatures.length} of ${details.owner_threshold} signed`}>
          <IdList ids={details.owners} empty="No owners known" />
        </Fact>
        <Fact label="Other hosts">
          <IdList ids={otherHosts} empty="This node alone" />
        </Fact>
        <Fact label="Thresholds">
          <Typography variant="body2">
            {details.confirmation_threshold} of {details.hosts.length} hosts confirm
          </Typography>
          <Typography variant="body2">
            {details.signing_threshold} of {details.signing_keys.length} keys sign
          </Typography>
        </Fact>
      </Box>
      {details.warning && (
        <Alert severity="warning" sx={{ py: 0 }}>
          {details.warning}
        </Alert>
      )}
      <Typography variant="body2" color="text.secondary">
        {request.check_result}
      </Typography>
      {ADMIN_ACCESS && (canApprove || canDecline) && (
        <Box sx={{ display: "flex", gap: 1, justifyContent: "flex-end" }}>
          {canDecline && (
            <Button size="small" color="inherit" disabled={busy} onClick={() => onAct("decline")}>
              Decline
            </Button>
          )}
          {canApprove && (
            <Button size="small" variant="contained" disabled={busy} onClick={() => onAct("approve")}>
              Approve
            </Button>
          )}
        </Box>
      )}
    </Box>
  );
};

/**
 * The hosting proposals that name this node: the decoded content of each, the
 * result of the checks, and the approve and decline actions. The list shows
 * only open requests unless the operator asks for the decided ones too.
 */
export const HostingRequests = ({
  requests,
  error,
  selfParticipantId,
  onChanged,
}: HostingRequestsProps) => {
  const [showDecided, setShowDecided] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const { showSnackbar } = useSnackbar();

  if (requests.length === 0 && !error) return null;

  const open = requests.filter((request) => OPEN.includes(request.state));
  const shown = showDecided ? requests : open;
  const decided = requests.length - open.length;

  const act = async (request: HostingRequest, action: "approve" | "decline") => {
    setBusy(request.transaction_hash);
    try {
      const response = await authenticatedFetch(
        `${API_BASE}/hosting-requests/${encodeURIComponent(request.transaction_hash)}/${action}`,
        { method: "POST" },
      );
      if (!response.ok) {
        const body = await response.json().catch(() => null);
        throw new Error(body?.error || `HTTP ${response.status}`);
      }
      showSnackbar(action === "approve" ? "Hosting approved and signed" : "Hosting declined");
    } catch (e) {
      const reason = e instanceof Error ? e.message : String(e);
      showSnackbar(`Could not ${action} the hosting request: ${reason}`, "error");
    } finally {
      setBusy(null);
      onChanged();
    }
  };

  return (
    <Box sx={{ ...columnSx, pt: 2, pb: 1 }}>
      <Box sx={{ display: "flex", alignItems: "center", gap: 1, pb: 1 }}>
        <Typography variant="subtitle1" sx={{ flex: 1, fontWeight: 600 }}>
          Hosting requests
        </Typography>
        {decided > 0 && (
          <FormControlLabel
            control={
              <Switch
                size="small"
                checked={showDecided}
                onChange={(_, checked) => setShowDecided(checked)}
              />
            }
            label={`Show decided (${decided})`}
          />
        )}
      </Box>
      {error && (
        <Alert severity="error" sx={{ mb: 1 }}>
          {error}
        </Alert>
      )}
      {shown.length === 0 ? (
        <Typography variant="body2" color="text.secondary" sx={{ py: 1 }}>
          No open hosting requests
        </Typography>
      ) : (
        <Stack spacing={1}>
          {shown.map((request) => (
            <RequestCard
              key={request.transaction_hash}
              request={request}
              selfParticipantId={selfParticipantId}
              busy={busy === request.transaction_hash}
              onAct={(action) => void act(request, action)}
            />
          ))}
        </Stack>
      )}
    </Box>
  );
};
