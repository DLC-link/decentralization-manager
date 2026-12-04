import {
  Fragment,
  useCallback,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  Alert,
  Box,
  Button,
  Checkbox,
  Chip,
  CircularProgress,
  Dialog,
  DialogActions,
  DialogContent,
  DialogTitle,
  IconButton,
  List,
  ListItemButton,
  ListItemText,
  Skeleton,
  TextField,
  Tooltip,
  Typography,
} from "@mui/material";
import ContentCopyIcon from "@mui/icons-material/ContentCopy";
import DownloadIcon from "@mui/icons-material/Download";
import { API_BASE } from "../constants";
import { authenticatedFetch } from "../api";
import { copyToClipboard } from "../clipboard";
import { useSnackbar } from "../contexts";
import { formatActionDetails, formatActionType } from "../governanceFormat";
import { ExecuteDialog } from "./ExecuteDialog";
import { RowCard } from "./RowCard";
import { columnSx } from "../styles";
import { PaginationControls } from "./Pagination";
import { usePagination } from "../usePagination";
import { BANNER_OFFSET } from "./VersionBanner";
import {
  completedProposals,
  type CompletedProposal,
  type ProposalOutcome,
} from "../completedProposals";
import {
  AcsTransferMeter,
  ApprovalCard,
  ConfirmAvatars,
  ConfirmRing,
  FullPayload,
  Pill,
  StatusPill,
  WorkflowPipeline,
} from "./viz/ApprovalViz";
import {
  currentStepLabel,
  stepsForRun,
  workflowKindLabel,
} from "../workflowSteps";
import type {
  AuditLogEntry,
  CancelConfirmationRequest,
  ConfirmActionRequest,
  DisclosedContractInput,
  DomainGovernanceAction,
  ExecuteActionRequest,
  GovernanceAction,
  GovernanceType,
  HandledInvitation,
  PendingInvitation,
  WorkflowRun,
} from "../types";

export interface PartyActions {
  partyId: string;
  /** Contract that holds the GovernanceRules — needed for confirm/execute. */
  rulesContractId?: string;
  /** Caller's member party id for this dec party — used to detect own confirmations. */
  memberPartyId?: string;
  /** Used when sending mutating requests (core_self vs core_domain). */
  governanceType: GovernanceType;
  threshold: number;
  actions: GovernanceAction[];
  /** Resume token for this party's next batch; null when exhausted. */
  nextCursor?: string | null;
  /** On-chain DSO governance proposals (governance_type = "core_domain"). Surfaced
   *  as cards in the notification feed alongside off-chain actions. */
  domainActions: DomainGovernanceAction[];
}

interface NotificationsViewProps {
  pendingInvitations: PendingInvitation[];
  partyActions: PartyActions[];
  /** Live + recently-terminal workflow runs (coordinator-side for now). */
  workflowRuns: WorkflowRun[];
  /** This node's newest governance audit rows across every party. The
   *  Completed section reads finished proposals from them. */
  governanceAudit?: AuditLogEntry[];
  /** Invitations this node accepted or declined, newest first. */
  handledInvitations?: HandledInvitation[];
  /** False while `partyActions` is not being refreshed, as after a load-more.
   *  Completed then shows only executed and cancelled proposals. */
  pendingLive?: boolean;
  /** When the page first saw each audit row, by row id (`performance.now()`). */
  auditFirstSeen?: ReadonlyMap<number, number>;
  /** When the committed `partyActions` was requested (`performance.now()`).
   *  With `auditFirstSeen`, Completed calls a proposal "no longer pending"
   *  only from a pending feed requested after its audit row was seen. */
  pendingRequestedAt?: number;
  /** True while any feed source is still loading its initial response. */
  loading: boolean;
  /** True while a refetch is in flight, initial or not. Keeps an empty list
   *  from reading as "nothing to approve" when the answer is not in yet. */
  fetching?: boolean;
  /** Pull the next batch from the ledger. Called when the foot of the list
   *  scrolls into view. */
  onLoadMore?: () => void;
  /** Whether any party still has a batch left. */
  hasMore?: boolean;
  /** True while a later batch is in flight. */
  loadingMore?: boolean;
  onInvitationsChanged: () => void;
  onActionsChanged: () => void;
  onWorkflowsChanged: () => void;
  onSelectParty: (partyId: string) => void;
}

const NotificationSkeleton = () => (
  <Box
    sx={{
      p: 2,
      border: 1,
      borderColor: "divider",
      borderRadius: 2,
      display: "flex",
      flexDirection: "column",
      gap: 1.25,
    }}
  >
    <Box
      sx={{
        display: "flex",
        justifyContent: "space-between",
        alignItems: "flex-start",
        gap: 1,
      }}
    >
      <Box sx={{ display: "flex", flexDirection: "column", gap: 0.5 }}>
        <Skeleton variant="text" width={180} height={22} />
        <Skeleton variant="text" width={240} height={16} />
      </Box>
      <Skeleton variant="rounded" width={96} height={22} />
    </Box>
    <Skeleton variant="rounded" height={56} />
    <Box sx={{ display: "flex", gap: 1, justifyContent: "flex-end" }}>
      <Skeleton variant="rounded" width={64} height={30} />
      <Skeleton variant="rounded" width={80} height={30} />
    </Box>
  </Box>
);

const formatRelativeTime = (epochSeconds: number): string => {
  const seconds = Math.max(0, Math.floor(Date.now() / 1000) - epochSeconds);
  if (seconds < 60) return "just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  const days = Math.floor(hours / 24);
  return `${days}d ago`;
};

const formatTimeUntil = (epochSeconds: number): string => {
  const seconds = Math.max(0, epochSeconds - Math.floor(Date.now() / 1000));
  if (seconds < 60) return "in under a minute";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `in ${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `in ${hours}h`;
  const days = Math.floor(hours / 24);
  return `in ${days}d`;
};

const truncatePartyId = (id: string): string => {
  const parts = id.split("::");
  if (parts.length !== 2) return id;
  const [prefix, namespace] = parts;
  return `${prefix}::${namespace.slice(0, 6)}…${namespace.slice(-6)}`;
};

const truncateKey = (key: string): string =>
  key.length > 20 ? `${key.slice(0, 10)}…${key.slice(-8)}` : key;

/**
 * The namespace owner key a kick removes. A member that owns the namespace
 * without hosting the party may have no participant, so the key is the one
 * name every kick card can show.
 */
/** A labelled key fingerprint, shortened, with a button that copies it whole. */
const KeyRow = ({
  label,
  fingerprint,
  testId,
}: {
  label: string;
  fingerprint: string;
  testId: string;
}) => {
  const { showSnackbar } = useSnackbar();
  return (
    <Box
      sx={{ display: "flex", alignItems: "center", gap: 1 }}
      data-testid={testId}
    >
      <Typography variant="caption" color="text.secondary" sx={{ minWidth: 96 }}>
        {label}
      </Typography>
      <Typography variant="body2" sx={{ fontFamily: "var(--font-mono)" }}>
        {truncateKey(fingerprint)}
      </Typography>
      <Tooltip title={`Copy ${label.toLowerCase()}`}>
        <IconButton
          size="small"
          onClick={async () => {
            const ok = await copyToClipboard(fingerprint);
            showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
          }}
          sx={{ p: 0.25 }}
        >
          <ContentCopyIcon sx={{ fontSize: 14 }} />
        </IconButton>
      </Tooltip>
    </Box>
  );
};

const KickedOwnerKeyRow = ({ ownerKey }: { ownerKey: string }) => (
  <KeyRow label="Owner key" fingerprint={ownerKey} testId="kicked-owner-key" />
);

const InvitationCard = ({
  invitation,
  onAfter,
  onSelectParty,
}: {
  invitation: PendingInvitation;
  onAfter: () => void;
  onSelectParty: (partyId: string) => void;
}) => {
  const [busy, setBusy] = useState(false);
  const [readingDar, setReadingDar] = useState<number | null>(null);
  const { showSnackbar } = useSnackbar();

  // Pulled from the coordinator on demand, not carried by the invite: the
  // operator can read the DAR before deciding, and an invite that nobody
  // opens costs nothing.
  const readDar = async (index: number, filename: string) => {
    setReadingDar(index);
    try {
      const res = await authenticatedFetch(
        `${API_BASE}/invitations/${encodeURIComponent(invitation.id)}/dars/${index}`,
      );
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || `Could not read ${filename}`);
      }
      const url = URL.createObjectURL(await res.blob());
      const link = document.createElement("a");
      link.href = url;
      link.download = filename;
      link.click();
      URL.revokeObjectURL(url);
      if (res.headers.get("X-Decman-Dar-Unpinned") === "true") {
        showSnackbar(
          `Downloaded ${filename}, but the invitation pins no hash, so its content was not checked`,
          "error",
        );
      }
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : `Could not read ${filename}`,
        "error",
      );
    } finally {
      setReadingDar(null);
    }
  };

  const respond = async (path: "accept" | "decline") => {
    setBusy(true);
    try {
      const res = await authenticatedFetch(
        `${API_BASE}/invitations/${path}`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ id: invitation.id }),
        },
      );
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || `Failed to ${path}`);
      }
      showSnackbar(
        path === "accept"
          ? "Invitation accepted — workflow started"
          : "Invitation declined",
      );
      onAfter();
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : `Failed to ${path}`,
        "error",
      );
    } finally {
      setBusy(false);
    }
  };

  const fromLabel =
    invitation.coordinator_name ||
    `${invitation.coordinator_pubkey.slice(0, 12)}…${invitation.coordinator_pubkey.slice(-6)}`;
  // Render every detail the invite payload carried, regardless of workflow
  // type — mirrors WorkflowRunCard so the peer's invitation card is as rich
  // as the coordinator's run card.
  const showMeta =
    !!invitation.prefix ||
    !!invitation.dec_party_id ||
    !!invitation.kicked_participant ||
    !!invitation.kicked_owner_key ||
    !!invitation.rotated_key ||
    !!invitation.new_participant ||
    invitation.new_threshold != null ||
    (invitation.participants?.length ?? 0) > 0 ||
    (invitation.package_names?.length ?? 0) > 0 ||
    (invitation.contract_intents?.length ?? 0) > 0 ||
    (invitation.dar_filenames?.length ?? 0) > 0;

  // The type is already in the eyebrow — make the title describe the target.
  const pkgCount = invitation.package_names?.length ?? 0;
  const darCount = invitation.dar_filenames?.length ?? 0;
  const inviteTitle = invitation.prefix
    ? `Join party ${invitation.prefix}`
    : invitation.kicked_participant
      ? `Remove ${truncatePartyId(invitation.kicked_participant)}`
      : invitation.kicked_owner_key
        ? `Remove owner key ${truncateKey(invitation.kicked_owner_key)}`
        : invitation.rotated_key
        ? `Replace Daml key ${truncateKey(invitation.rotated_key)}`
        : pkgCount > 0
        ? `Deploy ${pkgCount} package${pkgCount === 1 ? "" : "s"}`
        : darCount > 0
          ? `Distribute ${darCount} DAR${darCount === 1 ? "" : "s"}`
          : invitation.dec_party_id
            ? `On ${truncatePartyId(invitation.dec_party_id)}`
            : `${invitation.invitation_type} invitation`;

  return (
    <ApprovalCard
      accent
      dataAttrs={{
        "data-testid": "invitation-card",
        "data-kind": invitation.invitation_type,
      }}
      time={formatRelativeTime(invitation.received_at)}
      title={inviteTitle}
      facts={
        <Box
          sx={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            gap: "6px 16px",
            fontSize: 13,
            color: "text.secondary",
          }}
        >
          <Box sx={{ display: "flex", alignItems: "center", gap: 0.5 }}>
            from
            <Box
              component="span"
              sx={{
                fontFamily: "var(--font-mono)",
                fontSize: 12,
                color: "text.primary",
              }}
            >
              {fromLabel}
            </Box>
          </Box>
          {(invitation.participants?.length ?? 0) > 0 && (
            <Box component="span">
              {invitation.participants!.length} participant
              {invitation.participants!.length === 1 ? "" : "s"}
            </Box>
          )}
          {(invitation.package_names?.length ?? 0) > 0 && (
            <Box component="span">
              {invitation.package_names!.length} package
              {invitation.package_names!.length === 1 ? "" : "s"}
            </Box>
          )}
        </Box>
      }
      footerLeft={
        <Typography
          sx={{
            fontFamily: "var(--font-mono)",
            fontSize: 12,
            color: "text.disabled",
          }}
        >
          Coordinator is waiting on your acceptance
        </Typography>
      }
      actions={
        <>
          <Button
            variant="outlined"
            color="error"
            size="small"
            onClick={() => respond("decline")}
            disabled={busy}
          >
            Decline
          </Button>
          <Button
            variant="contained"
            color="success"
            size="small"
            onClick={() => respond("accept")}
            disabled={busy}
            startIcon={busy ? <CircularProgress size={14} /> : undefined}
          >
            Accept
          </Button>
        </>
      }
      detail={
        showMeta ? (
          <Box
            sx={{
              display: "flex",
              flexDirection: "column",
              gap: 0.75,
              px: 1.25,
              py: 1,
              bgcolor: "action.hover",
              borderRadius: 1,
            }}
          >
          {invitation.prefix && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Prefix
              </Typography>
              <Typography variant="body2" sx={{ fontWeight: 600 }}>
                {invitation.prefix}
              </Typography>
            </Box>
          )}
          {invitation.dec_party_id && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Dec party
              </Typography>
              <Typography
                component="span"
                variant="caption"
                onClick={() => onSelectParty(invitation.dec_party_id!)}
                sx={{
                  fontFamily: "var(--font-mono)",
                  color: "primary.main",
                  cursor: "pointer",
                  "&:hover": { textDecoration: "underline" },
                }}
              >
                {truncatePartyId(invitation.dec_party_id)}
              </Typography>
            </Box>
          )}
          {invitation.kicked_participant && (
            <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Kicking
              </Typography>
              <Typography
                variant="body2"
                sx={{ fontWeight: 600, fontFamily: "var(--font-mono)" }}
              >
                {truncatePartyId(invitation.kicked_participant)}
              </Typography>
              <Tooltip title="Copy kicked party id">
                <IconButton
                  size="small"
                  onClick={async () => {
                    const ok = await copyToClipboard(invitation.kicked_participant!);
                    showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                  }}
                  sx={{ p: 0.25 }}
                >
                  <ContentCopyIcon sx={{ fontSize: 14 }} />
                </IconButton>
              </Tooltip>
            </Box>
          )}
          {invitation.kicked_owner_key && (
            <KickedOwnerKeyRow ownerKey={invitation.kicked_owner_key} />
          )}
          {invitation.rotated_key && (
            <>
              <KeyRow
                label="Replaced key"
                fingerprint={invitation.rotated_key}
                testId="rotated-key"
              />
              <Typography
                variant="caption"
                color="text.secondary"
                data-testid="rotated-key-owner"
              >
                This is the coordinator's own Daml key. The other members keep their keys.
              </Typography>
            </>
          )}
          {invitation.new_participant && (
            <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Adding
              </Typography>
              <Typography
                variant="body2"
                sx={{ fontWeight: 600, fontFamily: "var(--font-mono)" }}
              >
                {truncatePartyId(invitation.new_participant)}
              </Typography>
              <Tooltip title="Copy added participant id">
                <IconButton
                  size="small"
                  onClick={async () => {
                    const ok = await copyToClipboard(invitation.new_participant!);
                    showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                  }}
                  sx={{ p: 0.25 }}
                >
                  <ContentCopyIcon sx={{ fontSize: 14 }} />
                </IconButton>
              </Tooltip>
            </Box>
          )}
          {invitation.new_threshold != null && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Threshold
              </Typography>
              <Typography variant="body2" data-testid="invitation-threshold">
                {invitation.rotated_key ? (
                  <>
                    <Box component="span" sx={{ fontWeight: 600 }}>
                      {invitation.new_threshold}
                    </Box>
                    , unchanged
                  </>
                ) : invitation.previous_threshold != null ? (
                  <>
                    <Box
                      component="span"
                      sx={{ color: "text.secondary" }}
                    >
                      {invitation.previous_threshold}
                    </Box>{" "}
                    →{" "}
                    <Box component="span" sx={{ fontWeight: 600 }}>
                      {invitation.new_threshold}
                    </Box>
                  </>
                ) : (
                  <Box component="span" sx={{ fontWeight: 600 }}>
                    {invitation.new_threshold}
                  </Box>
                )}
              </Typography>
            </Box>
          )}
          {invitation.confirmation_threshold != null && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Confirmation
              </Typography>
              <Typography variant="body2">
                <Box component="span" sx={{ fontWeight: 600 }}>
                  {invitation.confirmation_threshold}
                </Box>
              </Typography>
            </Box>
          )}
          {invitation.participants && invitation.participants.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Participants ({invitation.participants.length})
              </Typography>
              <Box sx={{ display: "flex", flexWrap: "wrap", gap: 0.5 }}>
                {invitation.participants.map((id) => (
                  <Chip
                    key={id}
                    size="small"
                    variant="outlined"
                    label={truncatePartyId(id)}
                  />
                ))}
              </Box>
            </Box>
          )}
          {invitation.package_names && invitation.package_names.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Packages ({invitation.package_names.length})
              </Typography>
              <Box sx={{ display: "flex", flexWrap: "wrap", gap: 0.5 }}>
                {invitation.package_names.map((name) => (
                  <Chip key={name} size="small" variant="outlined" label={name} />
                ))}
              </Box>
            </Box>
          )}
          {(invitation.contract_intents?.length ?? 0) > 0 && (
            <Box sx={{ display: "flex", flexDirection: "column", gap: 1 }}>
              <Typography variant="caption" color="text.secondary">
                Approved creates — compare these commitments with your deployment configuration before accepting.
              </Typography>
              {invitation.contract_intents?.map((intent, index) => (
                <Box key={index} sx={{ overflowWrap: "anywhere" }}>
                  <Typography variant="caption" sx={{ display: "block" }}>
                    {intent.module_name}:{intent.entity_name}
                  </Typography>
                  <Typography variant="caption" sx={{ display: "block" }} color="text.secondary">
                    Package: {intent.package_id}
                  </Typography>
                  <Typography variant="caption" sx={{ display: "block" }} color="text.secondary">
                    Arguments SHA-256: {intent.argument_hash}
                  </Typography>
                </Box>
              ))}
            </Box>
          )}
          {invitation.dar_filenames && invitation.dar_filenames.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                DARs ({invitation.dar_filenames.length})
              </Typography>
              {/* The peer refuses any DAR whose bytes do not hash to the
                  value pinned here, so this is the operator accepting the
                  content rather than just the name. Shown in full so it can be
                  compared against a published release hash before accepting. */}
              <Box sx={{ display: "flex", flexDirection: "column", gap: 0.5 }}>
                {invitation.dar_filenames.map((filename, index) => {
                  const hash = invitation.dar_hashes?.[index];
                  return (
                    <Box
                      key={filename}
                      sx={{ display: "flex", alignItems: "baseline", gap: 1 }}
                    >
                      <Chip size="small" variant="outlined" label={filename} />
                      <Tooltip title={`Download ${filename} to read it before accepting`}>
                        <span>
                          <IconButton
                            size="small"
                            disabled={readingDar !== null}
                            onClick={() => readDar(index, filename)}
                            aria-label={`Download ${filename}`}
                          >
                            {readingDar === index ? (
                              <CircularProgress size={14} />
                            ) : (
                              <DownloadIcon fontSize="inherit" />
                            )}
                          </IconButton>
                        </span>
                      </Tooltip>
                      <Typography
                        variant="caption"
                        color={hash ? "text.secondary" : "warning.main"}
                        sx={{ fontFamily: "monospace", wordBreak: "break-all" }}
                      >
                        {hash ? `sha256:${hash}` : "no hash pinned"}
                      </Typography>
                    </Box>
                  );
                })}
              </Box>
            </Box>
          )}
          </Box>
        ) : undefined
      }
    />
  );
};

const ActionCard = ({
  party,
  action,
  onAfter,
  onSelectParty,
}: {
  party: PartyActions;
  action: GovernanceAction;
  onAfter: () => void;
  onSelectParty: (partyId: string) => void;
}) => {
  const [busy, setBusy] = useState(false);
  const [executeDialogOpen, setExecuteDialogOpen] = useState(false);
  const [executeError, setExecuteError] = useState<string | null>(null);
  const [executeLoading, setExecuteLoading] = useState(false);
  const { showSnackbar } = useSnackbar();

  const ownConfirmation = action.confirmations.find(
    (c) => c.confirming_party === party.memberPartyId,
  );

  const post = async <T,>(
    endpoint: string,
    body: T,
    successMsg: string,
  ): Promise<boolean> => {
    setBusy(true);
    try {
      const res = await authenticatedFetch(`${API_BASE}/governance/${endpoint}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || `Failed: ${endpoint}`);
      }
      showSnackbar(successMsg);
      onAfter();
      return true;
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : `Failed: ${endpoint}`,
        "error",
      );
      return false;
    } finally {
      setBusy(false);
    }
  };

  const handleConfirm = async () => {
    if (!party.rulesContractId) {
      showSnackbar("Governance rules contract is not set", "error");
      return;
    }
    const body: ConfirmActionRequest = {
      party_id: party.partyId,
      rules_contract_id: party.rulesContractId,
      action: action.action,
      governance_type: party.governanceType,
    };
    await post("confirm", body, "Confirmation submitted");
  };

  const handleRevoke = async () => {
    if (!ownConfirmation) return;
    const body: CancelConfirmationRequest = {
      party_id: party.partyId,
      confirmation_cid: ownConfirmation.contract_id,
      governance_type: party.governanceType,
    };
    await post("cancel", body, "Confirmation revoked");
  };

  const handleExecute = async (
    disclosedContracts: DisclosedContractInput[],
  ) => {
    if (!party.rulesContractId) {
      setExecuteError("Governance rules contract is not set");
      return;
    }
    setExecuteLoading(true);
    setExecuteError(null);
    try {
      const body: ExecuteActionRequest = {
        party_id: party.partyId,
        rules_contract_id: party.rulesContractId,
        action: action.action,
        confirmation_cids: action.executable_confirmation_cids,
        disclosed_contracts: disclosedContracts,
        governance_type: party.governanceType,
      };
      const res = await authenticatedFetch(`${API_BASE}/governance/execute`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || "Failed to execute");
      }
      showSnackbar("Action executed");
      setExecuteDialogOpen(false);
      onAfter();
    } catch (err) {
      setExecuteError(err instanceof Error ? err.message : "Failed to execute");
    } finally {
      setExecuteLoading(false);
    }
  };

  const details = formatActionDetails(
    action.action,
    party.threshold,
    party.domainActions,
  );
  const cancelledCid =
    action.action.type === "governance_cancel_action"
      ? action.action.proposal_cid
      : undefined;
  const cancelledProposal = cancelledCid
    ? party.domainActions.find((d) => d.proposal_cid === cancelledCid)
    : undefined;
  const needsYou = action.can_execute || !ownConfirmation;

  return (
    <>
      <ApprovalCard
        accent={needsYou}
        // A pill only where the card offers no way forward. Execute already
        // says quorum is met, and Confirm already says a vote is wanted;
        // "Awaiting others" is the one state no button accounts for.
        pill={
          !action.can_execute && ownConfirmation ? (
            <Pill label="Awaiting others" tone="neutral" />
          ) : undefined
        }
        time={
          action.last_confirmation_at
            ? formatRelativeTime(action.last_confirmation_at)
            : undefined
        }
        title={
          <>
            {formatActionType(action.action).replace(/Governance /i, "")}
            {details[0] && (
              <Box
                component="span"
                sx={{
                  ml: 0.75,
                  fontFamily: "var(--font-mono)",
                  color: "text.primary",
                }}
              >
                {details[0].before !== undefined
                  ? `${details[0].before} → ${details[0].after}`
                  : details[0].after}
              </Box>
            )}
          </>
        }
        facts={
          <Box
            sx={{
              display: "flex",
              flexWrap: "wrap",
              alignItems: "center",
              gap: "6px 16px",
              fontSize: 13,
              color: "text.secondary",
            }}
          >
            <Box sx={{ display: "flex", alignItems: "center", gap: 0.5 }}>
              on
              <Box
                component="span"
                onClick={() => onSelectParty(party.partyId)}
                sx={{
                  display: "inline-flex",
                  alignItems: "center",
                  gap: 0.5,
                  fontFamily: "var(--font-mono)",
                  fontSize: 12,
                  color: "text.primary",
                  bgcolor: "action.hover",
                  borderRadius: "6px",
                  px: 0.75,
                  py: 0.25,
                  cursor: "pointer",
                  "&:hover": { color: "primary.main" },
                }}
              >
                {truncatePartyId(party.partyId)}
              </Box>
            </Box>
            {details.slice(1).map((d, i) => (
              <Box component="span" key={i}>
                {d.label}{" "}
                <Box
                  component="span"
                  sx={{ fontFamily: "var(--font-mono)", color: "text.primary" }}
                >
                  {d.before !== undefined ? `${d.before} → ${d.after}` : d.after}
                </Box>
              </Box>
            ))}
          </Box>
        }
        footerLeft={
          <Box sx={{ display: "flex", alignItems: "center", gap: 1.5 }}>
            <ConfirmRing
              count={action.confirmation_count}
              threshold={party.threshold}
              canExecute={action.can_execute}
            />
            <ConfirmAvatars
              confirmations={action.confirmations}
              memberPartyId={party.memberPartyId}
              threshold={party.threshold}
            />
          </Box>
        }
        actions={
          <>
            {ownConfirmation ? (
              <Button
                size="small"
                variant="outlined"
                color="error"
                onClick={handleRevoke}
                disabled={busy}
              >
                Revoke
              </Button>
            ) : (
              !action.can_execute && (
                <Button
                  size="small"
                  variant="contained"
                  color="success"
                  onClick={handleConfirm}
                  disabled={busy || !party.rulesContractId}
                >
                  Confirm
                </Button>
              )
            )}
            {action.can_execute && (
              <Button
                size="small"
                variant="contained"
                color="success"
                onClick={() => {
                  setExecuteError(null);
                  setExecuteDialogOpen(true);
                }}
                disabled={busy || !party.rulesContractId}
              >
                Execute
              </Button>
            )}
          </>
        }
        detail={
          <>
            <Typography
              sx={{
                fontFamily: "var(--font-mono)",
                fontSize: 10,
                letterSpacing: "0.12em",
                textTransform: "uppercase",
                color: "text.secondary",
                mb: 1,
              }}
            >
              Exactly what you're signing
            </Typography>
            <Box
              sx={{
                display: "flex",
                flexDirection: "column",
                gap: 0.75,
                px: 1.25,
                py: 1,
                bgcolor: "action.hover",
                borderRadius: 1,
              }}
            >
              {details.map((d, i) => (
                <Box
                  key={i}
                  sx={{ display: "flex", alignItems: "baseline", gap: 1 }}
                >
                  <Typography
                    variant="caption"
                    color="text.secondary"
                    sx={{ minWidth: 110 }}
                  >
                    {d.label}
                  </Typography>
                  <Typography variant="body2" sx={{ fontFamily: "var(--font-mono)" }}>
                    {d.before !== undefined ? (
                      <>
                        <Box
                          component="span"
                          sx={{ color: "text.disabled" }}
                        >
                          {d.before}
                        </Box>{" "}
                        → {d.after}
                      </>
                    ) : (
                      d.after
                    )}
                  </Typography>
                </Box>
              ))}
              <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
                <Typography
                  variant="caption"
                  color="text.secondary"
                  sx={{ minWidth: 110 }}
                >
                  Governance type
                </Typography>
                <Typography variant="body2" sx={{ fontFamily: "var(--font-mono)" }}>
                  {party.governanceType}
                </Typography>
              </Box>
              <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
                <Typography
                  variant="caption"
                  color="text.secondary"
                  sx={{ minWidth: 110 }}
                >
                  Action hash
                </Typography>
                <Typography variant="body2" sx={{ fontFamily: "var(--font-mono)" }}>
                  {action.action_hash.slice(0, 12)}…
                </Typography>
                <Tooltip title="Copy action hash">
                  <IconButton
                    size="small"
                    onClick={async () => {
                      const ok = await copyToClipboard(action.action_hash);
                      showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                    }}
                    sx={{ p: 0.25 }}
                  >
                    <ContentCopyIcon sx={{ fontSize: 14 }} />
                  </IconButton>
                </Tooltip>
              </Box>
            </Box>
            {cancelledProposal?.description && (
              <Box sx={{ mt: 1.5 }}>
                <Typography variant="caption" color="text.secondary">
                  Description of the proposal this vote cancels
                </Typography>
                <Typography
                  variant="body2"
                  sx={{ mt: 0.5, px: 1.25, py: 1, bgcolor: "action.hover", borderRadius: 1 }}
                >
                  {cancelledProposal.description}
                </Typography>
              </Box>
            )}
            <Box sx={{ mt: 1.5 }}>
              <FullPayload value={action.action} />
            </Box>
          </>
        }
      />
      <ExecuteDialog
        open={executeDialogOpen}
        onClose={() => setExecuteDialogOpen(false)}
        onExecute={handleExecute}
        action={action}
        loading={executeLoading}
        error={executeError}
        onErrorDismiss={() => setExecuteError(null)}
      />
    </>
  );
};

const DomainActionCard = ({
  party,
  domainAction,
  onAfter,
  onSelectParty,
}: {
  party: PartyActions;
  domainAction: DomainGovernanceAction;
  onAfter: () => void;
  onSelectParty: (partyId: string) => void;
}) => {
  const [busy, setBusy] = useState(false);
  const { showSnackbar } = useSnackbar();

  const ownConfirmation = domainAction.confirmations.find(
    (c) => c.confirming_party === party.memberPartyId,
  );
  const otherConfirmations = domainAction.confirmations.filter(
    (c) => c.confirming_party !== party.memberPartyId,
  );
  const nowSeconds = Math.floor(Date.now() / 1000);
  // GovernanceConfirmation_Expire refuses to run before a confirmation's
  // expiry time, and only its own confirmer can archive it any earlier. So
  // another member's live confirmation is nobody else's to clear yet.
  const expiredOthers = otherConfirmations.filter(
    (c) => (c.expires_at ?? 0) > 0 && (c.expires_at ?? 0) <= nowSeconds,
  );
  const nextOtherExpiry = otherConfirmations
    .map((c) => c.expires_at ?? 0)
    .filter((t) => t > nowSeconds)
    .sort((a, b) => a - b)[0];
  // Only the proposer controls GovernableAction_ProposerCancel, so anyone else
  // pressing the button would just collect a ledger rejection.
  const canCancelProposal =
    !!domainAction.proposer && domainAction.proposer === party.memberPartyId;
  // A cancellation vote is a self-action, so it shows up among the party's
  // self-action cards while members vote on it.
  const cancellationOpen = party.actions.some(
    (a) =>
      a.action.type === "governance_cancel_action" &&
      a.action.proposal_cid === domainAction.proposal_cid,
  );
  // The ledger rejects every confirmation of this proposal, so members vote
  // to archive it instead. Its proposer can retract it without a vote.
  const canProposeCancellation =
    domainAction.proposer_not_authorized &&
    !domainAction.orphaned &&
    !canCancelProposal &&
    !cancellationOpen &&
    !!party.memberPartyId;
  const [cancelDialogOpen, setCancelDialogOpen] = useState(false);

  // The on-chain proposal already encodes the action — server only needs the
  // proposal_cid and governance_type to confirm/execute. action is a
  // placeholder kept for payload symmetry with the off-chain path.
  const placeholderAction = {
    type: "governance_set_threshold" as const,
    new_threshold: 0,
  };

  const post = async <T,>(
    endpoint: string,
    body: T,
    successMsg: string,
  ): Promise<boolean> => {
    // Only the endpoints that exercise a choice on the rules contract need it.
    // Cancelling a confirmation or a proposal goes straight to the contract
    // being archived, so it stays available when the rules cid is unknown.
    const needsRulesContract =
      typeof body === "object" && body !== null && "rules_contract_id" in body;
    if (needsRulesContract && !party.rulesContractId) {
      showSnackbar("Governance rules contract is not set", "error");
      return false;
    }
    setBusy(true);
    try {
      const res = await authenticatedFetch(`${API_BASE}/governance/${endpoint}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || `Failed: ${endpoint}`);
      }
      showSnackbar(successMsg);
      onAfter();
      return true;
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : `Failed: ${endpoint}`,
        "error",
      );
      return false;
    } finally {
      setBusy(false);
    }
  };

  const handleConfirm = () =>
    post(
      "confirm",
      {
        party_id: party.partyId,
        rules_contract_id: party.rulesContractId,
        action: placeholderAction,
        governance_type: "core_domain" as const,
        proposal_cid: domainAction.proposal_cid,
      },
      "Confirmation submitted",
    );

  const handleRevoke = () => {
    if (!ownConfirmation) return;
    return post(
      "cancel",
      {
        party_id: party.partyId,
        confirmation_cid: ownConfirmation.contract_id,
        governance_type: "core_domain" as const,
      },
      "Confirmation revoked",
    );
  };

  const handleExpire = (confirmationCid: string) =>
    post(
      "expire",
      {
        party_id: party.partyId,
        rules_contract_id: party.rulesContractId,
        confirmation_cid: confirmationCid,
        governance_type: "core_domain" as const,
      },
      "Confirmation expired",
    );

  // Retract the proposal, and archive our own confirmation with it. The server
  // sends both as one transaction, because nobody else can clear that
  // confirmation once the proposal it points at is gone.
  const handleCancelProposal = () =>
    post(
      "cancel-proposal",
      {
        party_id: party.partyId,
        proposal_cid: domainAction.proposal_cid,
        confirmation_cid: ownConfirmation?.contract_id,
      },
      "Proposal cancelled",
    );

  // The first member confirmation of a self-action proposes it.
  const handleProposeCancellation = async () => {
    const proposed = await post(
      "confirm",
      {
        party_id: party.partyId,
        rules_contract_id: party.rulesContractId,
        action: {
          type: "governance_cancel_action" as const,
          proposal_cid: domainAction.proposal_cid,
        },
        governance_type: "core_self" as const,
      },
      "Cancellation proposed",
    );
    if (proposed) setCancelDialogOpen(false);
  };

  // For orphaned actions (underlying proposal is gone) the only valid
  // operation is to clear the stranded Confirmation contracts off the ledger.
  // Our own goes through Revoke instead, and another member's live one is not
  // ours to clear, so this covers the expired remainder. Loop sequentially so
  // the `busy` lock on each /governance/expire call serializes correctly.
  const handleDismissOrphan = async () => {
    for (const c of expiredOthers) {
      await handleExpire(c.contract_id);
    }
  };

  const handleExecute = () =>
    post(
      "execute",
      {
        party_id: party.partyId,
        rules_contract_id: party.rulesContractId,
        action: placeholderAction,
        confirmation_cids: domainAction.executable_confirmation_cids,
        disclosed_contracts: [],
        governance_type: "core_domain" as const,
        proposal_cid: domainAction.proposal_cid,
      },
      "Proposal executed",
    );

  const latestConfirm = domainAction.confirmations.reduce(
    (max, c) => Math.max(max, c.created_at ?? 0),
    0,
  );
  const needsYou =
    domainAction.can_execute || !!domainAction.orphaned || !ownConfirmation;

  return (
    <>
    <ApprovalCard
      accent={needsYou}
      // As on the action card: a pill only where no button says it already.
      // Orphaned and an unauthorized proposer keep one — each is a problem,
      // not a step.
      pill={
        domainAction.orphaned ? (
          <Pill label="Orphaned" tone="danger" />
        ) : domainAction.proposer_not_authorized ? (
          <Pill label="Proposer not authorized" tone="danger" />
        ) : !domainAction.can_execute && ownConfirmation ? (
          <Pill label="Awaiting others" tone="neutral" />
        ) : undefined
      }
      time={latestConfirm > 0 ? formatRelativeTime(latestConfirm) : undefined}
      title={domainAction.action_label}
      facts={
        <Box
          sx={{
            display: "flex",
            alignItems: "center",
            gap: 0.5,
            fontSize: 13,
            color: "text.secondary",
          }}
        >
          on
          <Box
            component="span"
            onClick={() => onSelectParty(party.partyId)}
            sx={{
              display: "inline-flex",
              alignItems: "center",
              gap: 0.5,
              fontFamily: "var(--font-mono)",
              fontSize: 12,
              color: "text.primary",
              bgcolor: "action.hover",
              borderRadius: "6px",
              px: 0.75,
              py: 0.25,
              cursor: "pointer",
              "&:hover": { color: "primary.main" },
            }}
          >
            {truncatePartyId(party.partyId)}
          </Box>
        </Box>
      }
      footerLeft={
        <Box sx={{ display: "flex", alignItems: "center", gap: 1.5 }}>
          <ConfirmRing
            count={domainAction.confirmation_count}
            threshold={party.threshold}
            canExecute={domainAction.can_execute}
          />
          <ConfirmAvatars
            confirmations={domainAction.confirmations}
            memberPartyId={party.memberPartyId}
            threshold={party.threshold}
          />
        </Box>
      }
      actions={
        domainAction.orphaned ? (
          <>
            {ownConfirmation && (
              <Button
                size="small"
                variant="outlined"
                color="error"
                onClick={handleRevoke}
                disabled={busy}
              >
                Revoke
              </Button>
            )}
            {otherConfirmations.length > 0 && (
              <Tooltip
                title={
                  expiredOthers.length > 0
                    ? "Clear the other members' expired confirmations"
                    : `Only each member clears their own confirmation until it expires${
                        nextOtherExpiry
                          ? `, and the next one expires ${formatTimeUntil(nextOtherExpiry)}`
                          : ""
                      }`
                }
              >
                <span>
                  <Button
                    size="small"
                    variant="outlined"
                    color="warning"
                    onClick={handleDismissOrphan}
                    disabled={
                      busy || !party.rulesContractId || expiredOthers.length === 0
                    }
                  >
                    Dismiss
                  </Button>
                </span>
              </Tooltip>
            )}
          </>
        ) : (
          <>
            {ownConfirmation ? (
              <Button
                size="small"
                variant="outlined"
                color="error"
                onClick={handleRevoke}
                disabled={busy}
              >
                Revoke
              </Button>
            ) : (
              !domainAction.can_execute &&
              !domainAction.proposer_not_authorized && (
                <Button
                  size="small"
                  variant="contained"
                  color="success"
                  onClick={handleConfirm}
                  disabled={busy || !party.rulesContractId}
                >
                  Confirm
                </Button>
              )
            )}
            {canCancelProposal && (
              <Button
                size="small"
                variant="outlined"
                color="error"
                onClick={handleCancelProposal}
                disabled={busy}
              >
                Cancel proposal
              </Button>
            )}
            {canProposeCancellation && (
              <Button
                size="small"
                variant="outlined"
                color="error"
                onClick={() => setCancelDialogOpen(true)}
                disabled={busy || !party.rulesContractId}
              >
                Propose cancellation
              </Button>
            )}
            {domainAction.can_execute && (
              <Button
                size="small"
                variant="contained"
                color="success"
                onClick={handleExecute}
                disabled={busy || !party.rulesContractId}
              >
                Execute
              </Button>
            )}
          </>
        )
      }
      detail={
        <Box sx={{ display: "flex", flexDirection: "column", gap: 1 }}>
          <Typography
            sx={{
              fontFamily: "var(--font-mono)",
              fontSize: 10,
              letterSpacing: "0.12em",
              textTransform: "uppercase",
              color: "text.secondary",
            }}
          >
            Exactly what you're signing
          </Typography>

      {domainAction.orphaned && (
        <Alert severity="warning" sx={{ py: 0.5 }}>
          The underlying proposal has been archived, so these confirmation
          contracts are stranded on the ledger. Each member revokes their own.
          Anyone can dismiss the rest once they expire.
        </Alert>
      )}

      {domainAction.proposer_not_authorized && (
        <Alert severity="warning" sx={{ py: 0.5 }}>
          The governance rules no longer list{" "}
          {domainAction.proposer
            ? truncatePartyId(domainAction.proposer)
            : "the proposer"}{" "}
          as a member or an additional proposer, so the ledger rejects every
          new confirmation of this proposal.{" "}
          {cancellationOpen
            ? "Members are voting to cancel it."
            : "The proposer can cancel it. Members can also vote to cancel it."}
        </Alert>
      )}

      {domainAction.description && (
        <Typography
          variant="body2"
          sx={{ px: 1.25, py: 1, bgcolor: "action.hover", borderRadius: 1 }}
        >
          {domainAction.description}
        </Typography>
      )}

      {domainAction.transfer_details?.instrument_id === "Amulet" && (
        <Alert severity="info" sx={{ py: 0.5 }}>
          A Canton Coin transfer can execute only while its mining round is
          open. A round stays open for minutes, not hours. Confirm and execute
          right away. If the round closes first, cancel this proposal and
          propose again.
        </Alert>
      )}

      {domainAction.transfer_details && (() => {
        const td = domainAction.transfer_details;
        // Canton Coin's token-standard `instrument_id` is the literal
        // "Amulet" — render as "CC" to match Holdings and the Transfer
        // Proposal dropdown.
        const token =
          td.instrument_id === "Amulet" ? "CC" : td.instrument_id;
        const rows: { label: string; value: string; copyValue?: string }[] = [
          { label: "Token", value: token },
          { label: "Amount", value: td.amount },
          {
            label: "Recipient",
            value: truncatePartyId(td.receiver),
            copyValue: td.receiver,
          },
        ];
        return (
          <Box
            sx={{
              display: "flex",
              flexDirection: "column",
              gap: 0.75,
              px: 1.25,
              py: 1,
              bgcolor: "action.hover",
              borderRadius: 1,
            }}
          >
            {rows.map((r) => (
              <Box
                key={r.label}
                sx={{ display: "flex", alignItems: "center", gap: 1 }}
              >
                <Typography
                  variant="caption"
                  color="text.secondary"
                  sx={{ minWidth: 96 }}
                >
                  {r.label}
                </Typography>
                <Typography variant="body2" sx={{ fontWeight: 600 }}>
                  {r.value}
                </Typography>
                {r.copyValue && (
                  <Tooltip title={`Copy ${r.label.toLowerCase()}`}>
                    <IconButton
                      size="small"
                      onClick={async () => {
                        const ok = await copyToClipboard(r.copyValue!);
                        showSnackbar(
                          ok ? "Copied to clipboard" : "Failed to copy",
                        );
                      }}
                      sx={{ p: 0.25 }}
                    >
                      <ContentCopyIcon sx={{ fontSize: 14 }} />
                    </IconButton>
                  </Tooltip>
                )}
              </Box>
            ))}
          </Box>
        );
      })()}

      {domainAction.accept_transfer_details && (() => {
        const atd = domainAction.accept_transfer_details;
        // Same Amulet → CC rename as the Transfer card for consistency.
        const token =
          atd.instrument_id === "Amulet" ? "CC" : atd.instrument_id;
        const rows: { label: string; value: string; copyValue?: string }[] = [
          { label: "Token", value: token },
          { label: "Amount", value: atd.amount },
          {
            label: "Sender",
            value: truncatePartyId(atd.sender),
            copyValue: atd.sender,
          },
          {
            label: "Recipient",
            value: truncatePartyId(atd.receiver),
            copyValue: atd.receiver,
          },
        ];
        return (
          <Box
            sx={{
              display: "flex",
              flexDirection: "column",
              gap: 0.75,
              px: 1.25,
              py: 1,
              bgcolor: "action.hover",
              borderRadius: 1,
            }}
          >
            {rows.map((r) => (
              <Box
                key={r.label}
                sx={{ display: "flex", alignItems: "center", gap: 1 }}
              >
                <Typography
                  variant="caption"
                  color="text.secondary"
                  sx={{ minWidth: 96 }}
                >
                  {r.label}
                </Typography>
                <Typography variant="body2" sx={{ fontWeight: 600 }}>
                  {r.value}
                </Typography>
                {r.copyValue && (
                  <Tooltip title={`Copy ${r.label.toLowerCase()}`}>
                    <IconButton
                      size="small"
                      onClick={async () => {
                        const ok = await copyToClipboard(r.copyValue!);
                        showSnackbar(
                          ok ? "Copied to clipboard" : "Failed to copy",
                        );
                      }}
                      sx={{ p: 0.25 }}
                    >
                      <ContentCopyIcon sx={{ fontSize: 14 }} />
                    </IconButton>
                  </Tooltip>
                )}
              </Box>
            ))}
          </Box>
        );
      })()}

      {domainAction.service_request_details && (() => {
        const srd = domainAction.service_request_details;
        // The proposal type itself is the action_label header above; here we
        // surface the operator and the user/provider being onboarded.
        const rows: { label: string; value: string; copyValue?: string }[] = [
          {
            label: "Operator",
            value: truncatePartyId(srd.operator),
            copyValue: srd.operator,
          },
        ];
        if (srd.user) {
          rows.push({
            label: "User",
            value: truncatePartyId(srd.user),
            copyValue: srd.user,
          });
        }
        if (srd.provider) {
          rows.push({
            label: "Provider",
            value: truncatePartyId(srd.provider),
            copyValue: srd.provider,
          });
        }
        return (
          <Box
            sx={{
              display: "flex",
              flexDirection: "column",
              gap: 0.75,
              px: 1.25,
              py: 1,
              bgcolor: "action.hover",
              borderRadius: 1,
            }}
          >
            {rows.map((r) => (
              <Box
                key={r.label}
                sx={{ display: "flex", alignItems: "center", gap: 1 }}
              >
                <Typography
                  variant="caption"
                  color="text.secondary"
                  sx={{ minWidth: 96 }}
                >
                  {r.label}
                </Typography>
                <Typography variant="body2" sx={{ fontWeight: 600 }}>
                  {r.value}
                </Typography>
                {r.copyValue && (
                  <Tooltip title={`Copy ${r.label.toLowerCase()}`}>
                    <IconButton
                      size="small"
                      onClick={async () => {
                        const ok = await copyToClipboard(r.copyValue!);
                        showSnackbar(
                          ok ? "Copied to clipboard" : "Failed to copy",
                        );
                      }}
                      sx={{ p: 0.25 }}
                    >
                      <ContentCopyIcon sx={{ fontSize: 14 }} />
                    </IconButton>
                  </Tooltip>
                )}
              </Box>
            ))}
          </Box>
        );
      })()}

      <Box sx={{ display: "flex", alignItems: "center", gap: 0.5 }}>
        <Typography
          variant="caption"
          color="text.secondary"
          sx={{ fontFamily: "var(--font-mono)" }}
        >
          {domainAction.proposal_cid.slice(0, 16)}…
        </Typography>
        <Tooltip title="Copy proposal contract id">
          <IconButton
            size="small"
            onClick={async () => {
              const ok = await copyToClipboard(domainAction.proposal_cid);
              showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
            }}
            sx={{ p: 0.25 }}
          >
            <ContentCopyIcon sx={{ fontSize: 14 }} />
          </IconButton>
        </Tooltip>
      </Box>

      {/* The contract id and template sit beside the arguments so the JSON
          names the exact contract the member acts on. */}
      {domainAction.proposal_payload != null && (
        <FullPayload
          value={{
            contract_id: domainAction.proposal_cid,
            template_id: domainAction.proposal_template_id,
            create_arguments: domainAction.proposal_payload,
          }}
        />
      )}
        </Box>
      }
    />
    <Dialog
      open={cancelDialogOpen}
      onClose={() => setCancelDialogOpen(false)}
      maxWidth="sm"
      fullWidth
    >
      <DialogTitle>Propose cancellation</DialogTitle>
      <DialogContent>
        <Typography variant="body2" sx={{ mb: 2 }}>
          Members vote on this cancellation like any other governance action.
          If the vote passes, the ledger archives this proposal.
        </Typography>
        <Box
          sx={{
            display: "flex",
            flexDirection: "column",
            gap: 0.75,
            px: 1.25,
            py: 1,
            bgcolor: "action.hover",
            borderRadius: 1,
          }}
        >
          {[
            { label: "Proposal", value: domainAction.action_label },
            { label: "Proposer", value: domainAction.proposer ?? "Unknown" },
            {
              label: "Description",
              value: domainAction.description || "No description",
            },
            { label: "Contract", value: domainAction.proposal_cid },
          ].map((row) => (
            <Box key={row.label} sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography variant="caption" color="text.secondary" sx={{ minWidth: 90 }}>
                {row.label}
              </Typography>
              <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
                {row.value}
              </Typography>
            </Box>
          ))}
        </Box>
      </DialogContent>
      <DialogActions>
        <Button onClick={() => setCancelDialogOpen(false)} disabled={busy}>
          Back
        </Button>
        <Button
          variant="contained"
          color="error"
          onClick={handleProposeCancellation}
          disabled={busy || !party.rulesContractId}
        >
          Propose cancellation
        </Button>
      </DialogActions>
    </Dialog>
    </>
  );
};

const WorkflowRunCard = ({
  run,
  onAfter,
  onSelectParty,
  compact = false,
}: {
  run: WorkflowRun;
  onAfter: () => void;
  onSelectParty: (partyId: string) => void;
  compact?: boolean;
}) => {
  const [busy, setBusy] = useState(false);
  const { showSnackbar } = useSnackbar();
  const isInProgress = run.status === "inprogress";
  const isTerminal =
    run.status === "completed" ||
    run.status === "failed" ||
    run.status === "cancelled";

  const cancel = async () => {
    setBusy(true);
    try {
      // Cancel THIS card's run by instance — the per-kind endpoints pick a
      // run deterministically and may target a different concurrent run.
      const res = await authenticatedFetch(
        `${API_BASE}/workflows/${encodeURIComponent(run.instance_name)}/cancel`,
        { method: "POST" },
      );
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || "Failed to cancel");
      }
      showSnackbar(`${workflowKindLabel(run.kind)} workflow cancelled`);
      onAfter();
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : "Failed to cancel",
        "error",
      );
    } finally {
      setBusy(false);
    }
  };

  const dismiss = async () => {
    setBusy(true);
    try {
      const res = await authenticatedFetch(
        `${API_BASE}/workflows/${encodeURIComponent(run.instance_name)}/dismiss`,
        { method: "POST" },
      );
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || "Failed to dismiss");
      }
      onAfter();
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : "Failed to dismiss",
        "error",
      );
    } finally {
      setBusy(false);
    }
  };

  const retry = async () => {
    setBusy(true);
    try {
      const res = await authenticatedFetch(
        `${API_BASE}/workflows/${encodeURIComponent(run.instance_name)}/retry`,
        { method: "POST" },
      );
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || "Failed to retry");
      }
      showSnackbar(`Retrying ${workflowKindLabel(run.kind)} workflow`);
      onAfter();
    } catch (err) {
      showSnackbar(
        err instanceof Error ? err.message : "Failed to retry",
        "error",
      );
    } finally {
      setBusy(false);
    }
  };

  // Only the coordinator knows what the other peers did: a peer-side row never
  // gets a count and would show a permanent 0. While the coordinator waits, the
  // peers that joined are the progress — nothing "completes" a step that
  // carries no command — and from the next step on it is the peers that
  // completed the current one.
  const showsPeerCount =
    isInProgress &&
    run.role === "Coordinator" &&
    (run.expected_peers?.length ?? 0) > 0;
  const waitingForPeers = run.current_step === "WaitingForPeers";
  const peerCountLine = showsPeerCount
    ? waitingForPeers
      ? `${run.connected_peers?.length ?? 0} of ${run.expected_peers.length} peers joined`
      : `${run.completed_peers?.length ?? 0} of ${run.expected_peers.length} peers responded`
    : null;

  const fromLine = run.role === "Coordinator"
    ? "started by you"
    : run.coordinator_name
      ? `from ${run.coordinator_name}`
      : run.coordinator_pubkey
        ? `from ${run.coordinator_pubkey.slice(0, 12)}…${run.coordinator_pubkey.slice(-6)}`
        : null;

  // Terminal runs collapse to a single dense row in the Completed section.
  if (compact) {
    return (
      <RowCard
        dataAttrs={{
          "data-testid": "workflow-run-card",
          "data-kind": run.kind,
          "data-prefix": run.prefix ?? "",
          "data-status": run.status,
        }}
      >
        <Typography
          sx={{
            fontSize: 14,
            fontWeight: 500,
            whiteSpace: "nowrap",
            flexShrink: 0,
            width: 168,
          }}
        >
          {workflowKindLabel(run.kind)} workflow
        </Typography>
        {run.status === "failed" && run.error ? (
          <Box
            sx={{
              flex: 1,
              minWidth: 0,
              display: "flex",
              alignItems: "center",
              gap: 0.5,
            }}
          >
            <Tooltip title={run.error}>
              <Typography
                sx={{
                  fontSize: 12,
                  color: "error.main",
                  minWidth: 0,
                  overflow: "hidden",
                  textOverflow: "ellipsis",
                  whiteSpace: "nowrap",
                }}
              >
                {run.error}
              </Typography>
            </Tooltip>
            <Tooltip title="Copy error">
              <IconButton
                size="small"
                onClick={async () => {
                  const ok = await copyToClipboard(run.error!);
                  showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                }}
                sx={{ p: 0.25, flexShrink: 0 }}
              >
                <ContentCopyIcon sx={{ fontSize: 14 }} />
              </IconButton>
            </Tooltip>
          </Box>
        ) : (
          <Typography
            sx={{
              fontFamily: "var(--font-mono)",
              fontSize: 12,
              color: "text.secondary",
              flex: 1,
              minWidth: 0,
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
            }}
          >
            {run.prefix ||
              (run.dec_party_id
                ? truncatePartyId(run.dec_party_id)
                : fromLine || "")}
          </Typography>
        )}
        <Box sx={{ width: 96, flexShrink: 0 }}>
          <StatusPill status={run.status} />
        </Box>
        <Typography
          sx={{
            fontFamily: "var(--font-mono)",
            fontSize: 12,
            color: "text.secondary",
            whiteSpace: "nowrap",
            width: 52,
            textAlign: "right",
            flexShrink: 0,
          }}
        >
          {formatRelativeTime(run.updated_at)}
        </Typography>
        <Box
          sx={{
            width: 128,
            flexShrink: 0,
            display: "flex",
            justifyContent: "flex-end",
            gap: 0.5,
          }}
        >
          {run.status === "failed" && run.role === "Coordinator" && (
            <Button
              variant="text"
              size="small"
              onClick={retry}
              disabled={busy}
              sx={{ minWidth: 0 }}
            >
              Retry
            </Button>
          )}
          <Button
            variant="text"
            size="small"
            onClick={dismiss}
            disabled={busy}
            sx={{ minWidth: 0, color: "text.secondary" }}
          >
            Dismiss
          </Button>
        </Box>
      </RowCard>
    );
  }

  return (
    <ApprovalCard
      dataAttrs={{
        "data-testid": "workflow-run-card",
        "data-kind": run.kind,
        "data-prefix": run.prefix ?? "",
        "data-status": run.status,
      }}
      // The pipeline, the peer count and the current step below already say a
      // run is going; a "Running" pill on top of them is noise. Queued and the
      // terminal states have no such body, so they keep theirs.
      pill={isInProgress ? undefined : <StatusPill status={run.status} />}
      time={formatRelativeTime(run.updated_at)}
      title={
        run.prefix
          ? `${workflowKindLabel(run.kind)} · ${run.prefix}`
          : workflowKindLabel(run.kind)
      }
      facts={
        <>
          {(fromLine || peerCountLine) && (
            <Typography sx={{ fontSize: 13, color: "text.secondary" }}>
              {[fromLine, peerCountLine].filter(Boolean).join(" · ")}
            </Typography>
          )}
          {isInProgress && run.step_total > 0 && (
            <Box sx={{ mt: fromLine ? 1.25 : 0 }}>
              <WorkflowPipeline
                current={run.step_index}
                total={run.step_total}
                steps={stepsForRun(run)}
              />
            </Box>
          )}
          {isInProgress && run.acs_progress && (
            <Box sx={{ mt: 1.25 }}>
              <AcsTransferMeter progress={run.acs_progress} />
            </Box>
          )}
        </>
      }
      footerLeft={
        isInProgress && run.current_step ? (
          <Typography sx={{ fontSize: 13, fontWeight: 600 }}>
            {currentStepLabel(run)}
          </Typography>
        ) : undefined
      }
      actions={
        <>
          {isInProgress && run.role === "Coordinator" && (
            <Button
              variant="outlined"
              color="error"
              size="small"
              onClick={cancel}
              disabled={busy}
              startIcon={busy ? <CircularProgress size={14} /> : undefined}
            >
              Cancel workflow
            </Button>
          )}
          {run.status === "failed" && run.role === "Coordinator" && (
            <Button
              variant="outlined"
              color="primary"
              size="small"
              onClick={retry}
              disabled={busy}
              startIcon={busy ? <CircularProgress size={14} /> : undefined}
            >
              Retry
            </Button>
          )}
          {isTerminal && (
            <Button
              variant="text"
              color="inherit"
              size="small"
              onClick={dismiss}
              disabled={busy}
            >
              Dismiss
            </Button>
          )}
        </>
      }
      detail={
        run.error ||
        run.dec_party_id ||
        run.new_threshold != null ||
        run.kicked_participant ||
        run.kicked_owner_key ||
        run.added_participant ||
        (run.participants && run.participants.length > 0) ||
        (run.package_names && run.package_names.length > 0) ||
        (run.dar_filenames && run.dar_filenames.length > 0) ? (
          <Box sx={{ display: "flex", flexDirection: "column", gap: 0.75 }}>
          {run.dec_party_id && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Dec party
              </Typography>
              <Typography
                component="span"
                variant="caption"
                onClick={() => onSelectParty(run.dec_party_id!)}
                sx={{
                  fontFamily: "var(--font-mono)",
                  color: "primary.main",
                  cursor: "pointer",
                  "&:hover": { textDecoration: "underline" },
                }}
              >
                {truncatePartyId(run.dec_party_id)}
              </Typography>
            </Box>
          )}
          {run.kicked_participant && (
            <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Kicking
              </Typography>
              <Typography
                variant="body2"
                sx={{ fontWeight: 600, fontFamily: "var(--font-mono)" }}
              >
                {truncatePartyId(run.kicked_participant)}
              </Typography>
              <Tooltip title="Copy kicked party id">
                <IconButton
                  size="small"
                  onClick={async () => {
                    const ok = await copyToClipboard(run.kicked_participant!);
                    showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                  }}
                  sx={{ p: 0.25 }}
                >
                  <ContentCopyIcon sx={{ fontSize: 14 }} />
                </IconButton>
              </Tooltip>
            </Box>
          )}
          {run.kicked_owner_key && (
            <KickedOwnerKeyRow ownerKey={run.kicked_owner_key} />
          )}
          {run.added_participant && (
            <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Adding
              </Typography>
              <Typography
                variant="body2"
                sx={{ fontWeight: 600, fontFamily: "var(--font-mono)" }}
              >
                {truncatePartyId(run.added_participant)}
              </Typography>
              <Tooltip title="Copy added participant id">
                <IconButton
                  size="small"
                  onClick={async () => {
                    const ok = await copyToClipboard(run.added_participant!);
                    showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
                  }}
                  sx={{ p: 0.25 }}
                >
                  <ContentCopyIcon sx={{ fontSize: 14 }} />
                </IconButton>
              </Tooltip>
            </Box>
          )}
          {run.participants && run.participants.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Participants ({run.participants.length})
              </Typography>
              <Box sx={{ display: "flex", flexWrap: "wrap", gap: 0.5 }}>
                {run.participants.map((id) => (
                  <Chip
                    key={id}
                    size="small"
                    variant="outlined"
                    label={truncatePartyId(id)}
                  />
                ))}
              </Box>
            </Box>
          )}
          {run.package_names && run.package_names.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Packages ({run.package_names.length})
              </Typography>
              <Box sx={{ display: "flex", flexWrap: "wrap", gap: 0.5 }}>
                {run.package_names.map((name) => (
                  <Chip
                    key={name}
                    size="small"
                    variant="outlined"
                    label={name}
                  />
                ))}
              </Box>
            </Box>
          )}
          {run.dar_filenames && run.dar_filenames.length > 0 && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                DAR files ({run.dar_filenames.length})
              </Typography>
              <Box sx={{ display: "flex", flexWrap: "wrap", gap: 0.5 }}>
                {run.dar_filenames.map((name) => (
                  <Chip
                    key={name}
                    size="small"
                    variant="outlined"
                    label={name}
                  />
                ))}
              </Box>
            </Box>
          )}
          {run.new_threshold != null && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Threshold
              </Typography>
              <Typography variant="body2">
                {run.previous_threshold != null ? (
                  <>
                    <Box
                      component="span"
                      sx={{ color: "text.secondary" }}
                    >
                      {run.previous_threshold}
                    </Box>{" "}
                    →{" "}
                    <Box component="span" sx={{ fontWeight: 600 }}>
                      {run.new_threshold}
                    </Box>
                  </>
                ) : (
                  <Box component="span" sx={{ fontWeight: 600 }}>
                    {run.new_threshold}
                  </Box>
                )}
              </Typography>
            </Box>
          )}
          {run.error && (
            <Box sx={{ display: "flex", alignItems: "baseline", gap: 1 }}>
              <Typography
                variant="caption"
                color="text.secondary"
                sx={{ minWidth: 96 }}
              >
                Error
              </Typography>
              <Typography variant="body2" color="error">
                {run.error}
              </Typography>
            </Box>
          )}
          </Box>
        ) : undefined
      }
    />
  );
};

const OUTCOME_PILLS: Record<
  ProposalOutcome,
  { label: string; tone: "success" | "neutral" }
> = {
  executed: { label: "Executed", tone: "success" },
  cancelled: { label: "Cancelled", tone: "neutral" },
  proposed: { label: "You proposed", tone: "neutral" },
  confirmed: { label: "You confirmed", tone: "neutral" },
};

/**
 * A finished proposal in the Completed section, in the same row shape as a
 * finished workflow run. "You proposed" and "You confirmed" are this node's
 * last recorded action: the node logs only what it did itself, so an execute
 * by another member, or an expiry, does not appear.
 */
const CompletedProposalRow = ({ proposal }: { proposal: CompletedProposal }) => {
  const pill = OUTCOME_PILLS[proposal.outcome];
  const endedElsewhere =
    proposal.outcome === "proposed" || proposal.outcome === "confirmed";
  return (
    <RowCard
      dataAttrs={{
        "data-testid": "completed-proposal",
        "data-outcome": proposal.outcome,
      }}
    >
      <Typography
        title={proposal.label}
        sx={{
          fontSize: 14,
          fontWeight: 500,
          whiteSpace: "nowrap",
          overflow: "hidden",
          textOverflow: "ellipsis",
          flexShrink: 0,
          width: 168,
        }}
      >
        {proposal.label}
      </Typography>
      <Typography
        sx={{
          fontFamily: "var(--font-mono)",
          fontSize: 12,
          color: "text.secondary",
          flex: 1,
          minWidth: 0,
          overflow: "hidden",
          textOverflow: "ellipsis",
          whiteSpace: "nowrap",
        }}
      >
        {truncatePartyId(proposal.partyId)}
        {endedElsewhere && " · no longer pending"}
      </Typography>
      <Box sx={{ width: 96, flexShrink: 0 }}>
        <Pill label={pill.label} tone={pill.tone} />
      </Box>
      <Typography
        sx={{
          fontFamily: "var(--font-mono)",
          fontSize: 12,
          color: "text.secondary",
          whiteSpace: "nowrap",
          width: 52,
          textAlign: "right",
          flexShrink: 0,
        }}
      >
        {formatRelativeTime(proposal.ts)}
      </Typography>
      {/* Empty actions column, so the row lines up with workflow rows. */}
      <Box sx={{ width: 128, flexShrink: 0 }} />
    </RowCard>
  );
};

/**
 * An accepted or declined invitation in the Completed section, in the same row
 * shape as a finished workflow run.
 */
const HandledInvitationRow = ({ handled }: { handled: HandledInvitation }) => {
  const { invitation, outcome } = handled;
  const from = `from ${
    invitation.coordinator_name ||
    `${invitation.coordinator_pubkey.slice(0, 12)}…${invitation.coordinator_pubkey.slice(-6)}`
  }`;
  return (
    <RowCard
      dataAttrs={{
        "data-testid": "handled-invitation",
        "data-kind": invitation.invitation_type,
        "data-outcome": outcome,
      }}
    >
      <Typography
        sx={{
          fontSize: 14,
          fontWeight: 500,
          whiteSpace: "nowrap",
          overflow: "hidden",
          textOverflow: "ellipsis",
          flexShrink: 0,
          width: 168,
        }}
      >
        {workflowKindLabel(invitation.invitation_type)} invitation
      </Typography>
      <Typography
        sx={{
          fontFamily: "var(--font-mono)",
          fontSize: 12,
          color: "text.secondary",
          flex: 1,
          minWidth: 0,
          overflow: "hidden",
          textOverflow: "ellipsis",
          whiteSpace: "nowrap",
        }}
      >
        {invitation.prefix ||
          (invitation.dec_party_id ? truncatePartyId(invitation.dec_party_id) : from)}
      </Typography>
      <Box sx={{ width: 96, flexShrink: 0 }}>
        {outcome === "accepted" ? (
          <Pill label="Accepted" tone="success" />
        ) : (
          <Pill label="Declined" tone="neutral" />
        )}
      </Box>
      <Typography
        sx={{
          fontFamily: "var(--font-mono)",
          fontSize: 12,
          color: "text.secondary",
          whiteSpace: "nowrap",
          width: 52,
          textAlign: "right",
          flexShrink: 0,
        }}
      >
        {formatRelativeTime(handled.handled_at)}
      </Typography>
      {/* Empty actions column, so the row lines up with workflow rows. */}
      <Box sx={{ width: 128, flexShrink: 0 }} />
    </RowCard>
  );
};

export const NotificationsView = ({
  pendingInvitations,
  partyActions,
  workflowRuns,
  governanceAudit = [],
  handledInvitations = [],
  pendingLive = true,
  auditFirstSeen,
  pendingRequestedAt,
  loading,
  fetching = false,
  onLoadMore,
  hasMore = false,
  loadingMore = false,
  onInvitationsChanged,
  onActionsChanged,
  onWorkflowsChanged,
  onSelectParty,
}: NotificationsViewProps) => {
  const sentinelObserver = useRef<IntersectionObserver | null>(null);
  const loadMoreRef = useRef<(() => void) | undefined>(onLoadMore);
  useEffect(() => {
    loadMoreRef.current = onLoadMore;
  }, [onLoadMore]);

  // A callback ref, not an effect: the sentinel renders below several early
  // returns, and a hook placed after those changes the hook count between
  // renders (React #310). This attaches when the node mounts instead.
  const attachSentinel = useCallback((node: HTMLDivElement | null) => {
    sentinelObserver.current?.disconnect();
    sentinelObserver.current = null;
    if (!node) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) loadMoreRef.current?.();
      },
      { rootMargin: "300px" },
    );
    observer.observe(node);
    sentinelObserver.current = observer;
  }, []);

  const [statusFilter, setStatusFilter] = useState<
    "all" | "you" | "prog" | "done"
  >("all");
  const [typeFilter, setTypeFilter] = useState<"all" | "gov" | "wf" | "inv">(
    "all",
  );

  // Empty means every party. Declared with the other filters so the hook
  // count never varies between renders.
  const [partyFilter, setPartyFilter] = useState<string[]>([]);
  const [partyPickerOpen, setPartyPickerOpen] = useState(false);
  const [partySearch, setPartySearch] = useState("");
  const [doneCollapsed, setDoneCollapsed] = useState(true);

  // Built above the loading / empty early-returns so the pagination hook below
  // runs on every render, loading or not.
  // ── Categorize every feed item by what it needs from the operator ──
  type Group = "you" | "prog" | "done";
  type Kind = "gov" | "wf" | "inv";
  interface Entry {
    key: string;
    group: Group;
    kind: Kind;
    ts: number;
    node: ReactNode;
    /** Dec party this entry belongs to. Absent for invitations and workflow
     *  runs, which carry no party, so the party filter leaves those alone. */
    partyId?: string;
  }

  const entries: Entry[] = [];

  for (const invitation of pendingInvitations) {
    entries.push({
      key: `inv-${invitation.id}`,
      group: "you",
      kind: "inv",
      ts: invitation.received_at,
      node: (
        <InvitationCard
          invitation={invitation}
          onAfter={onInvitationsChanged}
          onSelectParty={onSelectParty}
        />
      ),
    });
  }

  for (const party of partyActions) {
    for (const action of party.actions) {
      const ownConfirmed = action.confirmations.some(
        (c) => c.confirming_party === party.memberPartyId,
      );
      entries.push({
        partyId: party.partyId,
        key: `act-${party.partyId}-${action.action_hash}`,
        // Needs you: you can execute it, or you haven't confirmed yet.
        // In progress: you confirmed and it's waiting on the others.
        group: action.can_execute || !ownConfirmed ? "you" : "prog",
        kind: "gov",
        ts: action.last_confirmation_at ?? 0,
        node: (
          <ActionCard
            party={party}
            action={action}
            onAfter={onActionsChanged}
            onSelectParty={onSelectParty}
          />
        ),
      });
    }
    for (const domainAction of party.domainActions) {
      const ownConfirmed = domainAction.confirmations.some(
        (c) => c.confirming_party === party.memberPartyId,
      );
      entries.push({
        partyId: party.partyId,
        key: `dom-${party.partyId}-${domainAction.proposal_cid}`,
        // Orphaned proposals can only be expired — still your cleanup to do.
        group:
          domainAction.can_execute || domainAction.orphaned || !ownConfirmed
            ? "you"
            : "prog",
        kind: "gov",
        // The proposal's own create time, so a card holds its place between
        // refreshes whether or not anyone has confirmed it. An orphaned card
        // has no readable proposal, so fall back to its newest confirmation.
        ts:
          domainAction.created_at ??
          domainAction.confirmations.reduce(
            (max, c) => Math.max(max, c.created_at ?? 0),
            0,
          ),
        node: (
          <DomainActionCard
            party={party}
            domainAction={domainAction}
            onAfter={onActionsChanged}
            onSelectParty={onSelectParty}
          />
        ),
      });
    }
  }

  for (const run of workflowRuns) {
    const terminal =
      run.status === "completed" ||
      run.status === "failed" ||
      run.status === "cancelled";
    entries.push({
      key: `wf-${run.instance_name}`,
      group: terminal ? "done" : "prog",
      kind: "wf",
      ts: run.updated_at,
      node: (
        <WorkflowRunCard
          run={run}
          onAfter={onWorkflowsChanged}
          onSelectParty={onSelectParty}
          compact={terminal}
        />
      ),
    });
  }

  // A proposal leaves the pending feed once it is finished, so the Completed
  // section reads it from this node's audit log instead.
  const timing =
    auditFirstSeen && pendingRequestedAt !== undefined
      ? { firstSeen: auditFirstSeen, pendingRequestedAt }
      : undefined;
  for (const proposal of completedProposals(
    governanceAudit,
    partyActions,
    pendingLive,
    timing,
  )) {
    entries.push({
      partyId: proposal.partyId,
      key: `done-${proposal.key}`,
      group: "done",
      kind: "gov",
      ts: proposal.ts,
      node: <CompletedProposalRow proposal={proposal} />,
    });
  }

  // An accepted invitation keeps its own entry beside the workflow run it
  // started: one records the operator's answer, the other the run's outcome.
  // Like a pending invitation it carries no partyId, so the party filter
  // leaves it alone.
  const pendingInvitationIds = new Set(pendingInvitations.map((i) => i.id));
  for (const handled of handledInvitations) {
    // Sent again since it was answered; the pending card stands for it now.
    if (pendingInvitationIds.has(handled.invitation.id)) continue;
    entries.push({
      key: `inv-done-${handled.invitation.id}`,
      group: "done",
      kind: "inv",
      ts: handled.handled_at,
      node: <HandledInvitationRow handled={handled} />,
    });
  }

  entries.sort((a, b) => b.ts - a.ts);

  // Party filter first: the other dimensions' counts should reflect it.
  const byParty = entries.filter(
    (e) =>
      partyFilter.length === 0 ||
      e.partyId === undefined ||
      partyFilter.includes(e.partyId),
  );

  // Each chip's count reflects the *other* active filter dimension.
  const byKind = byParty.filter(
    (e) => typeFilter === "all" || e.kind === typeFilter,
  );
  const groupCount: Record<"all" | Group, number> = {
    all: byKind.length,
    you: byKind.filter((e) => e.group === "you").length,
    prog: byKind.filter((e) => e.group === "prog").length,
    done: byKind.filter((e) => e.group === "done").length,
  };

  const grouped: Record<Group, Entry[]> = { you: [], prog: [], done: [] };
  for (const e of byParty) {
    if (statusFilter !== "all" && statusFilter !== e.group) continue;
    if (typeFilter !== "all" && typeFilter !== e.kind) continue;
    grouped[e.group].push(e);
  }
  const anyVisible =
    grouped.you.length + grouped.prog.length + grouped.done.length > 0;

  // "Needs your action" and "In progress" are bounded by how much work is live;
  // only "Completed" grows without limit, so that's the section that pages.
  const {
    page: donePage,
    setPage: setDonePage,
    pageCount: donePageCount,
    pageItems: donePageItems,
    total: doneTotal,
  } = usePagination(grouped.done);

  // Parties with something in the feed, newest activity first. Counted from the
  // unfiltered set so a chip's number does not change as you select.
  const partyCounts = new Map<string, number>();
  for (const e of entries) {
    if (e.partyId) {
      partyCounts.set(e.partyId, (partyCounts.get(e.partyId) ?? 0) + 1);
    }
  }
  const partyOptions = [...partyCounts.entries()].sort((a, b) => b[1] - a[1]);

  // At most this many rows are mounted at once. A deployment can hold tens of
  // thousands of parties, and mounting a row each would stall the dialog.
  const PARTY_ROWS_SHOWN = 200;
  const searchLower = partySearch.trim().toLowerCase();
  const matchingParties = partyOptions.filter(
    ([partyId]) => !searchLower || partyId.toLowerCase().includes(searchLower),
  );
  const shownParties = matchingParties.slice(0, PARTY_ROWS_SHOWN);

  const partyPicker = (
    <>
      <Button
        size="small"
        variant="outlined"
        onClick={() => setPartyPickerOpen(true)}
        sx={{
          fontFamily: "var(--font-mono)",
          fontSize: 12,
          textTransform: "none",
          whiteSpace: "nowrap",
        }}
      >
        {partyFilter.length === 0
          ? "All parties"
          : `${partyFilter.length} ${partyFilter.length === 1 ? "party" : "parties"}`}
      </Button>

      <Dialog
        open={partyPickerOpen}
        onClose={() => setPartyPickerOpen(false)}
        fullWidth
        maxWidth="sm"
      >
        <DialogTitle sx={{ pb: 1 }}>Filter by dec party</DialogTitle>
        <DialogContent dividers sx={{ pt: 1 }}>
          <TextField
            size="small"
            fullWidth
            autoFocus
            placeholder="Search parties…"
            value={partySearch}
            onChange={(e) => setPartySearch(e.target.value)}
            sx={{ mb: 1 }}
          />
          <Box
            sx={{
              display: "flex",
              gap: 1,
              alignItems: "center",
              mb: 1,
              flexWrap: "wrap",
            }}
          >
            <Button
              size="small"
              onClick={() =>
                setPartyFilter(matchingParties.map(([partyId]) => partyId))
              }
              disabled={matchingParties.length === 0}
            >
              Select all{searchLower ? " matching" : ""}
            </Button>
            <Button
              size="small"
              onClick={() => setPartyFilter([])}
              disabled={partyFilter.length === 0}
            >
              Deselect all
            </Button>
            <Box sx={{ flex: 1 }} />
            <Typography variant="caption" color="text.secondary">
              {partyFilter.length === 0
                ? "No filter: every party shown"
                : `${partyFilter.length} selected`}
            </Typography>
          </Box>

          <List dense disablePadding sx={{ maxHeight: 360, overflowY: "auto" }}>
            {shownParties.map(([partyId, count]) => {
              const checked = partyFilter.includes(partyId);
              return (
                <ListItemButton
                  key={partyId}
                  onClick={() =>
                    setPartyFilter((current) =>
                      current.includes(partyId)
                        ? current.filter((p) => p !== partyId)
                        : [...current, partyId],
                    )
                  }
                  sx={{ borderRadius: 1 }}
                >
                  <Checkbox
                    edge="start"
                    size="small"
                    checked={checked}
                    tabIndex={-1}
                    disableRipple
                  />
                  <ListItemText
                    primary={
                      <Box
                        component="span"
                        sx={{
                          display: "block",
                          fontFamily: "var(--font-mono)",
                          fontSize: 13,
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          whiteSpace: "nowrap",
                        }}
                      >
                        {partyId.split("::")[0]}
                      </Box>
                    }
                    secondary={`${count} ${count === 1 ? "entry" : "entries"}`}
                  />
                </ListItemButton>
              );
            })}
          </List>

          {matchingParties.length > shownParties.length && (
            <Typography
              variant="caption"
              color="text.secondary"
              sx={{ display: "block", mt: 1 }}
            >
              Showing {shownParties.length} of {matchingParties.length}. Narrow
              the search to reach the rest.
            </Typography>
          )}
          {matchingParties.length === 0 && (
            <Typography
              variant="body2"
              color="text.secondary"
              sx={{ py: 2, textAlign: "center" }}
            >
              No party matches that search.
            </Typography>
          )}
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setPartyPickerOpen(false)}>Done</Button>
        </DialogActions>
      </Dialog>
    </>
  );

  if (loading) {
    return (
      <Box sx={{ display: "flex", flexDirection: "column", gap: 1, p: 3 }}>
        <NotificationSkeleton />
        <NotificationSkeleton />
        <NotificationSkeleton />
      </Box>
    );
  }

  if (entries.length === 0) {
    if (fetching) {
      return (
        <Box sx={{ display: "flex", flexDirection: "column", gap: 1, p: 3 }}>
          <Typography variant="body2" color="text.secondary" sx={{ px: 1 }}>
            Querying proposals…
          </Typography>
          <NotificationSkeleton />
          <NotificationSkeleton />
        </Box>
      );
    }
    return (
      <Box sx={{ p: 4, textAlign: "center" }}>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
          {partyFilter.length > 0
            ? "No notifications for the selected parties."
            : "No pending notifications."}
        </Typography>
        {/* Kept reachable here: a filter that matches nothing would otherwise
          * be impossible to clear from this screen. */}
        <Box sx={{ display: "inline-flex" }}>{partyPicker}</Box>
      </Box>
    );
  }

  const statusChips: { key: "all" | Group; label: string }[] = [
    { key: "all", label: "All" },
    { key: "you", label: "Needs you" },
    { key: "prog", label: "In progress" },
    { key: "done", label: "Completed" },
  ];
  const typeChips: { key: "all" | Kind; label: string }[] = [
    { key: "all", label: "All" },
    { key: "gov", label: "Governance" },
    { key: "wf", label: "Workflows" },
    { key: "inv", label: "Invitations" },
  ];
  const sections: { group: Group; label: string }[] = [
    { group: "you", label: "Needs your action" },
    { group: "prog", label: "In progress" },
    { group: "done", label: "Completed" },
  ];

  // Whether the Completed footer bar shows. Decided here rather than inside the
  // section loop because the bar renders *outside* the capped column, so its
  // rule runs the full width of the view — the same shape the parties lists use.
  const doneShown =
    (statusFilter === "all" || statusFilter === "done") &&
    grouped.done.length > 0 &&
    !(doneCollapsed && statusFilter !== "done");
  const showDoneFooter = doneShown && donePageCount > 1;

  const loadedCount = sections
    .filter(({ group }) => group !== "done")
    .reduce((sum, { group }) => sum + grouped[group].length, 0);


  return (
    <Box sx={{ flex: 1, display: "flex", flexDirection: "column" }}>
      {/* No top padding — the sticky filter bar belongs at the top of the view
        * — but the last card still needs to clear the bottom of the page. With
        * the Completed footer showing, this is the gutter above it; the bar
        * itself is a sibling, so it stays flush. */}
      <Box sx={{ flex: 1, pb: 3, ...columnSx }}>
      {/* The sticky element is this outer box, and its fill runs on past the
        * rule: cards scroll *under* the bar, so without that strip the next one
        * arrives flush against the rule. A margin cannot do the job — it
        * scrolls away with the content. */}
      <Box
        sx={{
          position: "sticky",
          top: BANNER_OFFSET,
          zIndex: 5,
          pb: 1.5,
          bgcolor: "background.default",
        }}
      >
      <Box
        sx={{
          display: "flex",
          flexWrap: "wrap",
          alignItems: "center",
          gap: 1,
          py: 1.5,
          borderBottom: "1px solid",
          borderColor: "divider",
        }}
      >
        <Box sx={{ display: "flex", flexWrap: "wrap", gap: 1 }}>
          {statusChips.map((c) => {
            const active = statusFilter === c.key;
            return (
              <Box
                component="button"
                key={c.key}
                onClick={() => setStatusFilter(c.key)}
                sx={{
                  display: "inline-flex",
                  alignItems: "center",
                  gap: 0.75,
                  fontFamily: "inherit",
                  fontSize: 13,
                  fontWeight: 500,
                  color: active ? "text.primary" : "text.secondary",
                  bgcolor: active
                    ? "rgba(214, 58, 15, 0.08)"
                    : "background.paper",
                  border: "1px solid",
                  borderColor: active ? "var(--accent)" : "divider",
                  borderRadius: "8px",
                  px: 1.5,
                  py: 0.75,
                  cursor: "pointer",
                  transition: "color .15s, border-color .15s, background .15s",
                  "&:hover": { color: "text.primary" },
                }}
              >
                {c.label}
                <Box
                  component="span"
                  sx={{
                    fontFamily: "var(--font-mono)",
                    fontSize: 12,
                    fontWeight: 600,
                    color:
                      c.key === "you"
                        ? "var(--accent)"
                        : active
                          ? "text.primary"
                          : "text.disabled",
                  }}
                >
                  {groupCount[c.key]}
                </Box>
              </Box>
            );
          })}
        </Box>
        <Box sx={{ flex: 1, minWidth: 8 }} />
        {partyPicker}
        <Box sx={{ flex: 1, minWidth: 8 }} />
        <Box sx={{ display: "flex", gap: 0.75 }}>
          {typeChips.map((c) => {
            const active = typeFilter === c.key;
            return (
              <Box
                component="button"
                key={c.key}
                onClick={() => setTypeFilter(c.key)}
                sx={{
                  fontFamily: "var(--font-mono)",
                  fontSize: 12,
                  letterSpacing: "0.04em",
                  textTransform: "uppercase",
                  color: active ? "text.primary" : "text.disabled",
                  bgcolor: active ? "background.paper" : "transparent",
                  border: "1px solid",
                  borderColor: active ? "text.disabled" : "divider",
                  borderRadius: "6px",
                  px: 1.1,
                  py: 0.65,
                  cursor: "pointer",
                  transition: "color .15s, border-color .15s",
                }}
              >
                {c.label}
              </Box>
            );
          })}
        </Box>
      </Box>
      </Box>

      {!anyVisible && (
        <Typography
          variant="body2"
          color="text.secondary"
          sx={{ textAlign: "center", py: 6 }}
        >
          Nothing matches these filters.
        </Typography>
      )}

      {sections.map(({ group, label }) => {
        if (statusFilter !== "all" && statusFilter !== group) return null;
        if (grouped[group].length === 0) return null;
        const collapsible = group === "done";
        const collapsed =
          collapsible && doneCollapsed && statusFilter !== "done";
        return (
          <Box key={group} sx={{ mt: 3 }}>
            <Box
              onClick={
                collapsible ? () => setDoneCollapsed((v) => !v) : undefined
              }
              sx={{
                display: "flex",
                alignItems: "center",
                gap: 1.25,
                mb: 1.5,
                cursor: collapsible ? "pointer" : "default",
              }}
            >
              {collapsible && (
                <Box
                  component="span"
                  sx={{
                    display: "flex",
                    alignItems: "center",
                    fontFamily: "var(--font-mono)",
                    fontSize: 11,
                    lineHeight: 1,
                    color: "text.disabled",
                  }}
                >
                  {collapsed ? "▸" : "▾"}
                </Box>
              )}
              <Typography
                component="h2"
                sx={{
                  fontFamily: "var(--font-mono)",
                  fontSize: 11,
                  fontWeight: 500,
                  letterSpacing: "0.12em",
                  textTransform: "uppercase",
                  m: 0,
                  lineHeight: 1,
                  color: group === "you" ? "var(--accent)" : "text.secondary",
                }}
              >
                {label}
              </Typography>
              <Box
                component="span"
                sx={{
                  fontFamily: "var(--font-mono)",
                  fontSize: 11,
                  fontWeight: 600,
                  color: "text.secondary",
                  bgcolor: "action.hover",
                  borderRadius: "20px",
                  px: 1,
                  py: 0.25,
                }}
              >
                {groupCount[group]}
              </Box>
              <Box sx={{ flex: 1, height: "1px", bgcolor: "divider" }} />
            </Box>
            {!collapsed && (
              <Box sx={{ display: "flex", flexDirection: "column", gap: 1 }}>
                {(group === "done" ? donePageItems : grouped[group]).map((e) => (
                  <Fragment key={e.key}>{e.node}</Fragment>
                ))}
              </Box>
            )}
          </Box>
        );
      })}
      </Box>

      {/* Grows the mounted count as it scrolls into view, so a long queue
        * arrives a batch at a time instead of all at once. */}
      {hasMore && (
        <Box
          ref={attachSentinel}
          sx={{
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
            gap: 1,
            py: 2,
          }}
        >
          {loadingMore && <CircularProgress size={14} />}
          <Typography variant="caption" color="text.secondary">
            {loadingMore
              ? `Loading more… (${loadedCount} so far)`
              : `Scroll for more (${loadedCount} loaded)`}
          </Typography>
        </Box>
      )}

      {/* Outside the column, so the rule runs the full width of the view and
        * the bar sits flush at the bottom — the parties lists' footer shape. */}
      {showDoneFooter && (
        <PaginationControls
          page={donePage}
          pageCount={donePageCount}
          total={doneTotal}
          onChange={setDonePage}
        />
      )}
    </Box>
  );
};
