import { createTheme } from "@mui/material/styles";
import { brand, fault } from "./brand";

// Both read the tokens in index.css, so the font stacks live in one place.
const FONT_DISPLAY = "var(--font-display)";
const FONT_TEXT = "var(--font-sans)";
const FONT_MONO = "var(--font-mono)";

const hairline = `1px solid ${brand.hairline}`;
const outline = `1px solid ${brand.ink}`;

/** Titles: Vend Sans, capitals. */
const title = {
  fontFamily: FONT_DISPLAY,
  fontWeight: 600,
  textTransform: "uppercase",
} as const;

/** Labels, eyebrows and buttons: Google Sans Code, tracked capitals. */
const label = {
  fontFamily: FONT_MONO,
  fontWeight: 500,
  textTransform: "uppercase",
  letterSpacing: "0.08em",
} as const;

const focusRing = {
  outline: `2px solid ${brand.ink}`,
  outlineOffset: 2,
} as const;

const fill = (background: string) => ({
  backgroundColor: background,
  color: brand.paper,
  "&:hover": {
    backgroundColor: brand.paper,
    color: background,
    boxShadow: `inset 0 0 0 1px ${background}`,
  },
});

/**
 * Ink carries the interface, and green only ever reports something: a check
 * passed, a node is healthy, enough members have agreed. Outside the logo and
 * the login page, green is reached through the `success` colour alone.
 */
export const theme = createTheme({
  palette: {
    mode: "light",
    primary: { main: brand.ink, contrastText: brand.paper },
    secondary: { main: brand.ink, contrastText: brand.paper },
    success: { main: brand.green, contrastText: brand.paper },
    error: { main: fault.error, contrastText: brand.paper },
    warning: { main: fault.warning, contrastText: brand.paper },
    info: { main: brand.ink, contrastText: brand.paper },
    background: { default: brand.paper, paper: brand.paper },
    text: { primary: brand.ink, secondary: brand.ink, disabled: brand.ink },
    divider: brand.hairline,
    action: {
      active: brand.ink,
      hover: brand.band,
      selected: brand.band,
      disabled: brand.quiet,
      disabledBackground: brand.hairline,
    },
  },
  typography: {
    fontFamily: FONT_TEXT,
    fontWeightMedium: 500,
    h4: { ...title, fontSize: 28, lineHeight: "34px" },
    h5: { ...title, fontSize: 22, lineHeight: "28px" },
    h6: { ...title, fontSize: 18, lineHeight: "24px" },
    subtitle1: { fontWeight: 700 },
    subtitle2: { ...label, fontSize: "0.75rem" },
    overline: label,
    button: { ...label, fontSize: "0.8125rem", lineHeight: 1.25 },
  },
  shape: { borderRadius: 0 },
  components: {
    MuiCssBaseline: {
      styleOverrides: {
        "::selection": { background: brand.lime, color: brand.ink },
      },
    },
    MuiPaper: {
      defaultProps: { elevation: 0 },
    },
    MuiBackdrop: {
      styleOverrides: {
        root: { "&:not(.MuiBackdrop-invisible)": { backgroundColor: "rgba(23, 22, 19, 0.4)" } },
      },
    },
    MuiDialog: {
      defaultProps: { disableScrollLock: true },
      styleOverrides: { paper: { border: outline, boxShadow: "none" } },
    },
    MuiDialogTitle: {
      styleOverrides: { root: { fontSize: 22, lineHeight: "28px" } },
    },
    MuiDialogActions: {
      styleOverrides: { root: { padding: "16px 24px" } },
    },
    MuiMenu: {
      styleOverrides: { paper: { border: outline, boxShadow: "none" } },
    },
    MuiPopover: {
      styleOverrides: { paper: { border: outline, boxShadow: "none" } },
    },
    MuiAutocomplete: {
      styleOverrides: { paper: { border: outline, boxShadow: "none" } },
    },
    MuiCard: {
      styleOverrides: { root: { border: hairline } },
    },
    MuiAccordion: {
      styleOverrides: {
        root: {
          border: hairline,
          "&:before": { display: "none" },
          "&.Mui-expanded": { marginTop: 0, marginBottom: 16 },
        },
      },
    },
    MuiAccordionSummary: {
      styleOverrides: {
        root: {
          backgroundColor: brand.band,
          flexDirection: "row-reverse",
          gap: 8,
          "&.Mui-expanded": { minHeight: 48 },
        },
        content: { "&.Mui-expanded": { margin: "12px 0" } },
        expandIconWrapper: { marginRight: 0, marginLeft: 0 },
      },
    },
    MuiButtonBase: {
      defaultProps: { disableRipple: true },
      styleOverrides: { root: { "&:focus-visible": focusRing } },
    },
    MuiButton: {
      defaultProps: { disableElevation: true },
      styleOverrides: {
        root: { minHeight: 40, padding: "8px 16px" },
        sizeSmall: { minHeight: 32, padding: "4px 12px", fontSize: "0.75rem", letterSpacing: "0.05em" },
        sizeLarge: { minHeight: 48, padding: "12px 24px" },
      },
      variants: [
        { props: { variant: "contained", color: "primary" }, style: fill(brand.ink) },
        { props: { variant: "contained", color: "success" }, style: fill(brand.green) },
        { props: { variant: "contained", color: "error" }, style: fill(fault.error) },
        { props: { variant: "contained", color: "warning" }, style: fill(fault.warning) },
        { props: { variant: "contained", color: "secondary" }, style: fill(brand.ink) },
        {
          props: { variant: "outlined" },
          style: {
            borderColor: brand.ink,
            color: brand.ink,
            "&:hover": { borderColor: brand.ink, backgroundColor: brand.ink, color: brand.paper },
          },
        },
        // Declining or cancelling stays quiet until the pointer is on it.
        {
          props: { variant: "outlined", color: "error" },
          style: { "&:hover": { borderColor: fault.error, backgroundColor: fault.error } },
        },
      ],
    },
    MuiIconButton: {
      styleOverrides: {
        root: { borderRadius: 0, "&:hover": { backgroundColor: brand.hairline } },
      },
    },
    MuiFab: {
      styleOverrides: {
        root: { borderRadius: 0, boxShadow: "none", "&:active": { boxShadow: "none" } },
        primary: { "&:hover": { backgroundColor: brand.ink } },
      },
    },
    MuiChip: {
      styleOverrides: {
        root: {
          fontFamily: FONT_MONO,
          fontWeight: 500,
          borderRadius: 0,
          border: outline,
          backgroundColor: brand.paper,
          color: brand.ink,
        },
        clickable: { "&:hover": { backgroundColor: brand.hairline } },
        deleteIcon: { color: brand.ink, "&:hover": { color: brand.ink } },
      },
      variants: [
        { props: { color: "default" }, style: { borderColor: brand.hairline, backgroundColor: brand.band } },
        {
          props: { color: "primary", variant: "filled" },
          style: { borderColor: brand.ink, backgroundColor: brand.ink, color: brand.paper },
        },
        {
          props: { color: "success", variant: "filled" },
          style: { borderColor: brand.green, backgroundColor: brand.green, color: brand.paper },
        },
        { props: { color: "warning" }, style: { borderColor: fault.warning, color: fault.warning } },
        { props: { color: "error" }, style: { borderColor: fault.error, color: fault.error } },
      ],
    },
    MuiBadge: {
      styleOverrides: {
        badge: { borderRadius: 0, fontFamily: FONT_MONO, fontWeight: 500 },
      },
    },
    MuiAlert: {
      styleOverrides: {
        root: { alignItems: "center", color: brand.ink, backgroundColor: brand.paper, border: outline },
      },
      variants: [
        { props: { severity: "success" }, style: { borderColor: brand.green } },
        { props: { severity: "info" }, style: { backgroundColor: brand.band } },
        { props: { severity: "warning" }, style: { borderColor: fault.warning } },
        { props: { severity: "error" }, style: { borderColor: fault.error } },
        {
          props: { severity: "error", variant: "filled" },
          style: { backgroundColor: fault.error, color: brand.paper },
        },
      ],
    },
    MuiTableHead: {
      styleOverrides: {
        root: {
          "& .MuiTableCell-head": {
            ...label,
            fontSize: "0.75rem",
            backgroundColor: brand.band,
            borderBottom: outline,
          },
        },
      },
    },
    MuiTableCell: {
      styleOverrides: {
        root: {
          borderBottom: hairline,
          padding: "8px 16px",
          // Fixed row height so every list lines up regardless of whether a
          // row carries a copy button / chip or just text. Cells that must
          // opt out (e.g. collapsible detail rows) set `height: "auto"`.
          height: 48,
          // Leading/trailing cell content lines up with the rest of the UI
          // via the shared --content-pad token; row rules still run full-bleed.
          "&:first-of-type": { paddingLeft: "var(--content-pad)" },
          "&:last-of-type": { paddingRight: "var(--content-pad)" },
        },
        sizeSmall: { padding: "8px 16px", height: 48 },
      },
    },
    MuiTableRow: {
      styleOverrides: {
        root: {
          "&:hover": { backgroundColor: brand.band },
          "&:last-child td": { borderBottom: 0 },
        },
      },
    },
    MuiTabs: {
      styleOverrides: { indicator: { height: 4 } },
    },
    MuiLink: {
      defaultProps: { underline: "always" },
      styleOverrides: { root: { textDecorationColor: "currentColor" } },
    },
    MuiOutlinedInput: {
      styleOverrides: {
        root: {
          "& .MuiOutlinedInput-notchedOutline": { borderColor: brand.ink },
          "&.Mui-focused .MuiOutlinedInput-notchedOutline": {
            borderColor: brand.ink,
            borderWidth: 2,
          },
          "&.Mui-disabled .MuiOutlinedInput-notchedOutline": { borderColor: brand.hairline },
        },
        // Lighter than a typed value, and still over 4.5:1 on white.
        input: { "&::placeholder": { opacity: 0.65 } },
      },
    },
    MuiSwitch: {
      styleOverrides: {
        thumb: { borderRadius: 0, boxShadow: "none", border: outline },
        track: { borderRadius: 0 },
      },
    },
    MuiToggleButton: {
      styleOverrides: {
        root: {
          borderColor: brand.ink,
          color: brand.ink,
          "&.Mui-selected, &.Mui-selected:hover": {
            backgroundColor: brand.ink,
            color: brand.paper,
          },
        },
      },
    },
    MuiSkeleton: {
      styleOverrides: {
        root: { backgroundColor: brand.hairline },
        circular: { borderRadius: 0 },
      },
    },
    MuiLinearProgress: {
      styleOverrides: { root: { backgroundColor: brand.hairline } },
    },
    MuiTooltip: {
      styleOverrides: {
        tooltip: { backgroundColor: brand.ink, color: brand.paper, fontSize: "0.75rem" },
        arrow: { color: brand.ink },
      },
    },
  },
});
