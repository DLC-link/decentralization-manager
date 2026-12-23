import { Box, Collapse } from "@mui/material";
import ExpandMoreIcon from "@mui/icons-material/ExpandMore";
import { useState, type ReactNode } from "react";
import { EXPANDER_SLOT } from "../styles";

/**
 * One row of a card list: a bordered, paper-filled strip that reads as a single
 * line. Shared by the parties lists and the approvals feed's Completed section
 * so the three stay the same shape.
 *
 * A row is either a control (`onActivate` — the parties list opens a party) or
 * an expander (`detail` — the external-parties list reveals its hosts), never
 * both: one click can't mean two things.
 */
export const RowCard = ({
  children,
  onActivate,
  detail,
  detailLabel,
  dimmed = false,
  tone,
  ariaLabel,
  dataAttrs,
}: {
  children: ReactNode;
  /** Makes the whole row a control (pointer, hover, Enter/Space). */
  onActivate?: () => void;
  /** Revealed below the row when it is expanded. Makes the row an expander. */
  detail?: ReactNode;
  /** Accessible name for the expander, when `detail` is set. */
  detailLabel?: string;
  /** Hidden parties and purged former ones stay readable but recede. */
  dimmed?: boolean;
  /** `warning` marks a row that needs attention: a warning border and left accent. */
  tone?: "warning";
  ariaLabel?: string;
  /** `data-*` hooks for the e2e suite to select by. */
  dataAttrs?: Record<string, string>;
}) => {
  const [open, setOpen] = useState(false);
  const expandable = detail != null;
  const activate = expandable ? () => setOpen((o) => !o) : onActivate;
  const warning = tone === "warning";
  return (
    <Box
      {...dataAttrs}
      sx={{
        position: "relative",
        border: "1px solid",
        borderColor: warning ? "warning.main" : "divider",
        // Rows stack like courses of one block: each shares its edge with the
        // row above, and the row under the pointer draws its own on top.
        "& + &": { mt: "-1px" },
        ...(warning && {
          zIndex: 1,
          "&::before": {
            content: '""',
            position: "absolute",
            inset: "-1px auto -1px -1px",
            width: 4,
            bgcolor: "warning.main",
          },
        }),
        bgcolor: "background.paper",
        "& > *": { opacity: dimmed ? 0.45 : 1 },
        "&:hover, &:focus-within": {
          zIndex: 2,
          borderColor: warning ? "warning.main" : "text.primary",
          bgcolor: "action.hover",
        },
      }}
    >
      <Box
        role={activate ? "button" : undefined}
        tabIndex={activate ? 0 : undefined}
        aria-label={expandable ? detailLabel : ariaLabel}
        aria-expanded={expandable ? open : undefined}
        onClick={activate}
        onKeyDown={
          activate
            ? (e) => {
                // Only keys pressed on the row itself: a button inside it
                // (star, hide, copy) keeps Enter and Space for its own click,
                // and Escape still reaches the tooltips.
                if (e.target !== e.currentTarget) return;
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  activate();
                }
              }
            : undefined
        }
        sx={{
          display: "flex",
          alignItems: "center",
          gap: { xs: 1, sm: 2 },
          p: "9px 16px",
          // One height for every card list, whatever a row happens to carry: the
          // parties rows hold 30px icon buttons while the external-parties rows are
          // text only, and left alone the two lists would sit at different heights.
          minHeight: 52,
          ...(activate && { cursor: "pointer" }),
          "&:focus-visible": {
            outline: "2px solid var(--accent)",
            outlineOffset: "-2px",
          },
        }}
      >
        {expandable && (
          <ExpandMoreIcon
            sx={{
              fontSize: EXPANDER_SLOT,
              width: EXPANDER_SLOT,
              flexShrink: 0,
              color: "text.disabled",
              transform: open ? "rotate(180deg)" : "rotate(0deg)",
              transition: "transform 0.2s ease",
            }}
          />
        )}
        {children}
      </Box>
      {expandable && (
        <Collapse in={open} timeout="auto" unmountOnExit>
          {detail}
        </Collapse>
      )}
    </Box>
  );
};
