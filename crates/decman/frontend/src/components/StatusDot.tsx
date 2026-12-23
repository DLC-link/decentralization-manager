import { Box, Tooltip } from "@mui/material";
import type { ConnectionStatus } from "../types";

interface StatusDotProps {
  status?: ConnectionStatus;
  /** Tooltip text; when set the square shows a help cursor. */
  title?: string;
  /** Side length in px. */
  size?: number;
}

// Peer connection indicator. Solid means the peer is in place and an outline
// means it is not, so the state reads without colour too.
const STATUS: Record<ConnectionStatus, { color: string; solid: boolean }> = {
  Connected: { color: "success.main", solid: true },
  CurrentNode: { color: "text.primary", solid: true },
  Unreachable: { color: "error.main", solid: false },
  HandshakeFailed: { color: "warning.main", solid: false },
};

export const StatusDot = ({ status, title, size = 10 }: StatusDotProps) => {
  const cfg = (status && STATUS[status]) || { color: "action.disabled", solid: false };

  const square = (
    <Box
      sx={{
        display: "inline-block",
        flexShrink: 0,
        width: size,
        height: size,
        border: "2px solid",
        borderColor: cfg.color,
        bgcolor: cfg.solid ? cfg.color : "transparent",
        cursor: title ? "help" : "default",
        verticalAlign: "middle",
      }}
    />
  );

  return title ? (
    <Tooltip title={title} arrow>
      {square}
    </Tooltip>
  ) : (
    square
  );
};
