import type { ReactNode } from "react";
import { Box, IconButton, Tooltip, Typography } from "@mui/material";
import ScienceIcon from "@mui/icons-material/ScienceOutlined";
import StarIcon from "@mui/icons-material/Star";
import StarBorderIcon from "@mui/icons-material/StarBorder";
import VisibilityIcon from "@mui/icons-material/VisibilityOutlined";
import VisibilityOffIcon from "@mui/icons-material/VisibilityOffOutlined";
import { StatusLabel, StatusMark, type StatusKind } from "./StatusMark";
import { PartyIdText } from "./PartyIdText";
import { RowCard } from "./RowCard";
import { PaginationControls } from "./Pagination";
import { usePagination } from "../usePagination";
import {
  AUTH_SLOT,
  STAR_SLOT,
  TRAILING_SLOTS,
  VISIBILITY_SLOT,
  columnSx,
  fabGutterSx,
  legendSx,
  slotLegendSx,
} from "../styles";
import type {
  DecentralizedParty,
  FormerParty,
  PartyAuthStatus,
  PurgeStatus,
} from "../types";

interface PartyListProps {
  parties: DecentralizedParty[];
  authStatuses: PartyAuthStatus[];
  onSelectParty: (partyId: string) => void;
  isHidden: (partyId: string) => boolean;
  onToggleHidden: (partyId: string) => void;
  /** Starred parties; the caller sorts them to the top. */
  isFavorite: (partyId: string) => boolean;
  onToggleFavorite: (partyId: string) => void;
  /** Parties this node no longer hosts. Listed after the hosted ones, unpaged;
   * selecting one calls `onSelectParty` too. */
  formerParties?: FormerParty[];
}

const PURGE_LABEL: Record<PurgeStatus, { label: string; kind: StatusKind; live?: boolean }> = {
  none: { label: "Removed", kind: "warning" },
  running: { label: "Purging…", kind: "solid", live: true },
  failed: { label: "Purge failed", kind: "failed" },
  succeeded: { label: "Purged", kind: "ok" },
};

const AUTH_STATUS: Partial<
  Record<PartyAuthStatus["status"]["status"], { label: string; title: string; mark: ReactNode }>
> = {
  authenticated: { label: "Verified", title: "Authenticated", mark: <StatusMark kind="ok" /> },
  mock: {
    label: "Test",
    title: "Test mode (mock authentication)",
    mark: <ScienceIcon sx={{ fontSize: 20 }} />,
  },
  failed: { label: "Failed", title: "Authentication failed", mark: <StatusMark kind="failed" /> },
};

/** The label needs more room than a phone has, so only the mark shows there. */
const AuthStatusCell = ({ status }: { status?: PartyAuthStatus }) => {
  const shown = status && AUTH_STATUS[status.status.status];
  if (!shown) return null;
  return (
    <Tooltip title={shown.title}>
      <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
        {shown.mark}
        <Typography
          component="span"
          sx={{
            display: { xs: "none", sm: "inline" },
            fontFamily: "var(--font-mono)",
            fontSize: 13,
            fontWeight: 500,
          }}
        >
          {shown.label}
        </Typography>
      </Box>
    </Tooltip>
  );
};

export const PartyList = ({
  parties,
  authStatuses,
  onSelectParty,
  isHidden,
  onToggleHidden,
  isFavorite,
  onToggleFavorite,
  formerParties = [],
}: PartyListProps) => {
  const { page, setPage, pageCount, pageItems, total } = usePagination(parties);

  if (parties.length === 0 && formerParties.length === 0) {
    return (
      <Typography
        variant="body2"
        color="text.secondary"
        sx={{ textAlign: "center", py: 6 }}
      >
        No parties found
      </Typography>
    );
  }

  return (
    <Box sx={{ pt: 1, flex: 1, display: "flex", flexDirection: "column" }}>
      <Box sx={{ ...columnSx, flex: 1 }}>
        {/* Legend — padded to line up with the cards' own 16px inset. */}
        <Box
          sx={{
            display: "flex",
            alignItems: "center",
            gap: { xs: 1, sm: 2 },
            px: "16px",
            pb: 1,
          }}
        >
          <Typography
            component="span"
            sx={{ ...legendSx, flex: 1, minWidth: 0 }}
          >
            Party ID
          </Typography>
          <Typography
            component="span"
            sx={{ ...slotLegendSx, width: AUTH_SLOT, textAlign: "left" }}
          >
            Auth
          </Typography>
          <Typography
            component="span"
            sx={{ ...slotLegendSx, width: STAR_SLOT }}
          >
            Star
          </Typography>
          <Typography
            component="span"
            sx={{ ...slotLegendSx, width: VISIBILITY_SLOT }}
          >
            Visibility
          </Typography>
          <Box sx={fabGutterSx} aria-hidden />
        </Box>

        {parties.length === 0 && (
          <Typography
            variant="body2"
            color="text.secondary"
            sx={{ textAlign: "center", py: 3 }}
          >
            No parties found
          </Typography>
        )}

        <Box sx={{ display: "flex", flexDirection: "column" }}>
          {pageItems.map((party) => {
            const auth = authStatuses.find(
              (a) => a.dec_party_id === party.party_id,
            );
            const hidden = isHidden(party.party_id);
            const starred = isFavorite(party.party_id);
            return (
              <RowCard
                key={party.party_id}
                onActivate={() => onSelectParty(party.party_id)}
                dimmed={hidden}
                ariaLabel={`Open party ${party.party_id}`}
              >
                <PartyIdText partyId={party.party_id} />
                <Box
                  sx={{
                    width: AUTH_SLOT,
                    flexShrink: 0,
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "flex-start",
                  }}
                >
                  <AuthStatusCell status={auth} />
                </Box>
                <Box
                  sx={{
                    width: STAR_SLOT,
                    flexShrink: 0,
                    display: "flex",
                    justifyContent: "flex-end",
                  }}
                >
                  <Tooltip title={starred ? "Unstar party" : "Star party"}>
                    <IconButton
                      size="small"
                      aria-label="Star party"
                      aria-pressed={starred}
                      onClick={(e) => {
                        // Starring must not open the party.
                        e.stopPropagation();
                        onToggleFavorite(party.party_id);
                      }}
                    >
                      {starred ? (
                        <StarIcon sx={{ fontSize: 18, color: "primary.main" }} />
                      ) : (
                        <StarBorderIcon sx={{ fontSize: 18 }} />
                      )}
                    </IconButton>
                  </Tooltip>
                </Box>
                <Box
                  sx={{
                    width: VISIBILITY_SLOT,
                    flexShrink: 0,
                    display: "flex",
                    justifyContent: "flex-end",
                  }}
                >
                  <Tooltip title={hidden ? "Unhide party" : "Hide party"}>
                    <IconButton
                      size="small"
                      aria-label={hidden ? "Unhide party" : "Hide party"}
                      onClick={(e) => {
                        e.stopPropagation();
                        onToggleHidden(party.party_id);
                      }}
                    >
                      {hidden ? (
                        <VisibilityOffIcon sx={{ fontSize: 18 }} />
                      ) : (
                        <VisibilityIcon sx={{ fontSize: 18 }} />
                      )}
                    </IconButton>
                  </Tooltip>
                </Box>
                <Box sx={fabGutterSx} aria-hidden />
              </RowCard>
            );
          })}
        </Box>

        {formerParties.length > 0 && (
          <Box sx={{ mt: 3, mb: 2 }}>
            <Typography
              component="p"
              sx={{ ...legendSx, px: "16px", pb: 1 }}
            >
              No longer hosted by this node
            </Typography>
            <Box sx={{ display: "flex", flexDirection: "column" }}>
              {formerParties.map((party) => {
                return (
                  <RowCard
                    key={party.party_id}
                    onActivate={() => onSelectParty(party.party_id)}
                    tone="warning"
                    dimmed={party.purge_status === "succeeded"}
                    ariaLabel={`Open former party ${party.party_id}`}
                    dataAttrs={{ "data-testid": "former-party-row" }}
                  >
                    <PartyIdText partyId={party.party_id} />
                    <Box sx={{ width: AUTH_SLOT, flexShrink: 0 }} />
                    <Box
                      sx={{
                        width: TRAILING_SLOTS,
                        flexShrink: 0,
                        display: "flex",
                        justifyContent: "flex-end",
                      }}
                    >
                      <StatusLabel {...PURGE_LABEL[party.purge_status]} />
                    </Box>
                    <Box sx={fabGutterSx} aria-hidden />
                  </RowCard>
                );
              })}
            </Box>
          </Box>
        )}
      </Box>

      {/* Outside the column: the rule runs the full width of the view, and the
       * contents are centered, so nothing lands under the FAB. */}
      <PaginationControls
        page={page}
        pageCount={pageCount}
        total={total}
        onChange={setPage}
      />
    </Box>
  );
};
