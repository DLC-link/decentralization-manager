import { Tooltip } from "@mui/material";
import type { ConnectionStatus } from "../types";
import { StatusMark, type StatusKind } from "./StatusMark";

const KIND: Record<ConnectionStatus, StatusKind> = {
  Connected: "ok",
  CurrentNode: "solid",
  Unreachable: "failed",
  HandshakeFailed: "warning",
};

/** Peer connection indicator. */
export const StatusDot = ({
  status,
  title,
  size = 16,
}: {
  status?: ConnectionStatus;
  /** Tooltip text; when set the square shows a help cursor. */
  title?: string;
  /** Side length in px. */
  size?: number;
}) => {
  const kind = status ? KIND[status] : "pending";
  return title ? (
    <Tooltip title={title} arrow>
      <StatusMark kind={kind} size={size} aria-label={title} sx={{ cursor: "help" }} />
    </Tooltip>
  ) : (
    <StatusMark kind={kind} size={size} />
  );
};
