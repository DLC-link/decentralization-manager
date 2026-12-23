import { useState, type ReactNode } from "react";
import { Box, Button } from "@mui/material";
import type { WorkflowProgress } from "../../types";
import { pulse, REDUCED } from "./motion";

type PillTone = "accent" | "neutral" | "success" | "danger";

const PILL_TONE: Record<PillTone, object> = {
  accent: { borderColor: "primary.main", bgcolor: "primary.main", color: "primary.contrastText" },
  success: { borderColor: "success.main", color: "success.main" },
  danger: { borderColor: "error.main", color: "error.main" },
  neutral: { borderColor: "text.primary" },
};

/** Status label. `live` adds a pulsing square for items that are running. */
export const Pill = ({
  label,
  tone = "neutral",
  live = false,
}: {
  label: string;
  tone?: PillTone;
  live?: boolean;
}) => (
  <Box
    sx={{
      display: "inline-flex",
      alignItems: "center",
      gap: 0.75,
      px: 1,
      py: 0.4,
      border: "1px solid",
      fontFamily: "var(--font-mono)",
      fontSize: 11,
      fontWeight: 500,
      letterSpacing: "0.08em",
      textTransform: "uppercase",
      whiteSpace: "nowrap",
      ...PILL_TONE[tone],
    }}
  >
    {live && (
      <Box
        sx={{
          width: 6,
          height: 6,
          bgcolor: "currentColor",
          animation: `${pulse} 1.4s ease-in-out infinite`,
          [REDUCED]: { animation: "none" },
        }}
      />
    )}
    {label}
  </Box>
);

/** Workflow status → pill. */
export const StatusPill = ({ status }: { status: WorkflowProgress }) => {
  const map: Record<
    WorkflowProgress,
    { label: string; tone: PillTone; live: boolean }
  > = {
    inprogress: { label: "Running", tone: "accent", live: true },
    idle: { label: "Queued", tone: "neutral", live: false },
    completed: { label: "Completed", tone: "success", live: false },
    failed: { label: "Failed", tone: "danger", live: false },
    cancelled: { label: "Cancelled", tone: "neutral", live: false },
  };
  const cfg = map[status] ?? { label: status, tone: "neutral", live: false };
  return <Pill label={cfg.label} tone={cfg.tone} live={cfg.live} />;
};

/**
 * Shared card chrome for every approvals item: glyph + type eyebrow, a status
 * pill and relative time, a human title, key facts, a footer (ring/info on the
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
