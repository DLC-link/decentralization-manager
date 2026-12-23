import { Box, Tooltip, Typography } from "@mui/material";
import { StatusMark } from "../StatusMark";

/** Squares drawn before the rest collapse into a "+N". */
const MAX_SQUARES = 10;

/**
 * M-of-N confirmation progress, one square per member. An outline is a place
 * still open and a solid square is a member who agreed. A check follows once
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
              <StatusMark kind="solid" size={16} aria-label={c.confirming_party} />
            </Tooltip>
          );
        })}
        {Array.from({ length: open }).map((_, i) => (
          <Tooltip key={`open-${i}`} title="Awaiting confirmation">
            <StatusMark kind="pending" size={16} aria-label="Awaiting confirmation" />
          </Tooltip>
        ))}
        {overflow > 0 && (
          <Typography component="span" sx={{ ml: 0.5, fontFamily: "var(--font-mono)", fontSize: 12 }}>
            +{overflow}
          </Typography>
        )}
      </Box>
      <Typography
        sx={{
          display: "flex",
          alignItems: "center",
          gap: 1,
          fontFamily: "var(--font-mono)",
          fontSize: 13,
          fontWeight: 500,
          whiteSpace: "nowrap",
        }}
      >
        {met && <StatusMark kind="ok" />}
        {met ? `Enough agreed (${threshold} of ${threshold})` : `${count} of ${threshold} agreed`}
      </Typography>
    </Box>
  );
};
