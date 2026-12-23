import { useState, type ReactNode } from "react";
import { Box, Button } from "@mui/material";
import type { WorkflowProgress } from "../../types";
import { StatusLabel, type StatusKind } from "../StatusMark";

const RUN_STATUS: Record<
  WorkflowProgress,
  { label: string; kind: StatusKind; live?: boolean }
> = {
  inprogress: { label: "Running", kind: "solid", live: true },
  idle: { label: "Queued", kind: "pending" },
  completed: { label: "Completed", kind: "ok" },
  failed: { label: "Failed", kind: "failed" },
  cancelled: { label: "Cancelled", kind: "stopped" },
};

/** Workflow status as a status square with its label. */
export const StatusPill = ({ status }: { status: WorkflowProgress }) => {
  return <StatusLabel {...(RUN_STATUS[status] ?? { label: status, kind: "pending" })} />;
};

/**
 * Shared card chrome for every approvals item: a status and
 * relative time, a human title, key facts, a footer (progress on the
 * left, actions on the right) and an optional inline "Review" expander.
 */
export const ApprovalCard = ({
  accent = false,
  pill,
  time,
  title,
  facts,
  footerLeft,
  actions,
  detail,
  dataAttrs,
}: {
  accent?: boolean;
  pill?: ReactNode;
  time?: ReactNode;
  title?: ReactNode;
  facts?: ReactNode;
  footerLeft?: ReactNode;
  actions?: ReactNode;
  detail?: ReactNode;
  /** `data-*` hooks set on the card root, for the e2e suite to select by. */
  dataAttrs?: Record<string, string>;
}) => {
  const [open, setOpen] = useState(false);
  return (
    <Box
      {...dataAttrs}
      sx={{
        position: "relative",
        p: { xs: "16px", sm: "16px 24px" },
        border: "1px solid",
        borderColor: "divider",
        bgcolor: "background.paper",
        transition: "border-color 0.15s ease-out",
        "&:hover": { borderColor: "text.primary" },
        ...(accent && {
          "&::before": {
            content: '""',
            position: "absolute",
            inset: "-1px auto -1px -1px",
            width: 4,
            bgcolor: "primary.main",
          },
        }),
      }}
    >
      <Box
        sx={{
          display: "flex",
          alignItems: "flex-start",
          justifyContent: "space-between",
          gap: 1.5,
        }}
      >
        {title != null && (
          <Box
            sx={{
              minWidth: 0,
              fontFamily: "var(--font-sans)",
              fontSize: 17,
              fontWeight: 700,
              lineHeight: 1.35,
            }}
          >
            {title}
          </Box>
        )}
        <Box sx={{ display: "flex", alignItems: "center", gap: 1.25, flexShrink: 0 }}>
          {pill}
          {time != null && (
            <Box
              component="span"
              sx={{
                fontFamily: "var(--font-mono)",
                fontSize: 12,
                color: "text.secondary",
                whiteSpace: "nowrap",
              }}
            >
              {time}
            </Box>
          )}
        </Box>
      </Box>

      {facts != null && <Box sx={{ mt: 1.25 }}>{facts}</Box>}

      {(footerLeft != null || actions != null || detail != null) && (
        <Box
          sx={{
            mt: 1.25,
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 1.5,
            flexWrap: "wrap",
          }}
        >
          <Box sx={{ minWidth: 0 }}>{footerLeft}</Box>
          <Box sx={{ display: "flex", flexWrap: "wrap", gap: 1, alignItems: "center" }}>
            {detail != null && (
              <Button
                size="small"
                onClick={() => setOpen((o) => !o)}
                sx={{ color: "text.primary", minWidth: 0 }}
              >
                Review {open ? "▴" : "▾"}
              </Button>
            )}
            {actions}
          </Box>
        </Box>
      )}

      {detail != null && open && (
        <Box sx={{ mt: 1.75, pt: 1.75, borderTop: "1px solid", borderColor: "divider" }}>
          {detail}
        </Box>
      )}
    </Box>
  );
};
