import { Box, Tooltip, Typography } from "@mui/material";

/** Squares drawn before the rest collapse into a "+N". */
const MAX_SQUARES = 10;

const initials = (partyId: string) =>
  (partyId.split("::")[0] || partyId)
    .replace(/[^a-zA-Z0-9]/g, "")
    .slice(0, 2)
    .toUpperCase();

const squareSx = {
  width: 26,
  height: 26,
  flexShrink: 0,
  display: "grid",
  placeItems: "center",
  border: "1.5px solid",
  fontFamily: "var(--font-mono)",
  fontSize: 10,
  fontWeight: 500,
} as const;

/**
 * M-of-N confirmation progress, one square per member. An outline is a place
 * still open, ink is a member who confirmed, and every square turns green once
 * enough of them have.
 */
export const Confirmations = ({
  count,
  threshold,
  canExecute,
  confirmations,
  memberPartyId,
}: {
  count: number;
  threshold: number;
  canExecute: boolean;
  confirmations: { confirming_party: string }[];
  memberPartyId?: string;
}) => {
  const met = canExecute || count >= threshold;
  const confirmed = confirmations.slice(0, MAX_SQUARES);
  const open = met
    ? 0
    : Math.max(0, Math.min(MAX_SQUARES, threshold) - confirmed.length);
  const overflow = Math.max(confirmations.length, met ? 0 : threshold) - confirmed.length - open;
  const filled = met ? "success.main" : "text.primary";
  return (
    <Box sx={{ display: "flex", alignItems: "center", flexWrap: "wrap", gap: 1.5 }}>
      <Box sx={{ display: "flex", alignItems: "center", gap: "3px" }}>
        {confirmed.map((c, i) => {
          const own = c.confirming_party === memberPartyId;
          return (
            <Tooltip
              key={c.confirming_party + i}
              title={own ? `${c.confirming_party} (you)` : c.confirming_party}
            >
              <Box
                sx={{
                  ...squareSx,
                  bgcolor: filled,
                  borderColor: filled,
                  color: "background.paper",
                }}
              >
                {own ? "ME" : initials(c.confirming_party)}
              </Box>
            </Tooltip>
          );
        })}
        {Array.from({ length: open }).map((_, i) => (
          <Tooltip key={`open-${i}`} title="Awaiting confirmation">
            <Box sx={{ ...squareSx, borderColor: "text.primary" }} />
          </Tooltip>
        ))}
        {overflow > 0 && (
          <Typography component="span" sx={{ ml: 0.5, fontFamily: "var(--font-mono)", fontSize: 12 }}>
            +{overflow}
          </Typography>
        )}
      </Box>
      <Typography sx={{ fontFamily: "var(--font-mono)", fontSize: 13, whiteSpace: "nowrap" }}>
        {met
          ? `${threshold} of ${threshold} confirmed · enough have agreed`
          : `${count} of ${threshold} confirmed`}
      </Typography>
    </Box>
  );
};
