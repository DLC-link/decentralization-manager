import { brand } from "./brand";

/** The column a view's cards and rows sit in, inset like every other section. */
export const columnSx = {
  // Explicit, because these boxes also sit inside flex columns, where a box
  // without a width can shrink to its content.
  width: "100%",
  px: "var(--content-pad)",
};

/**
 * A table that lives inside a card. The theme pads a table's leading and
 * trailing cell out to `--content-pad` so a *full-bleed* table lines its content
 * up with the rest of the UI; inside a card the card's own edge is the boundary,
 * so the cells fall back to the ordinary gutter and the row rules stop where the
 * card does.
 */
export const cardTableSx = {
  "& .MuiTableCell-root:first-of-type": { paddingLeft: "16px" },
  "& .MuiTableCell-root:last-of-type": { paddingRight: "16px" },
};

/** Card chrome shared by the party detail's sections. */
export const sectionCardSx = {
  border: "1px solid",
  borderColor: "divider",
  bgcolor: "background.paper",
  overflow: "hidden",
};

/** Column label above a card list, in the same treatment as a table head. */
export const legendSx = {
  fontFamily: "var(--font-mono)",
  fontSize: "0.75rem",
  fontWeight: 500,
  letterSpacing: "0.08em",
  textTransform: "uppercase" as const,
  color: "text.secondary",
};

/** The fill a table row takes on hover. */
export const ROW_HOVER = brand.hairline;

/** The stripe colour for row `index`: paper on even rows, band on odd ones. */
export const zebraStripe = (index: number) =>
  index % 2 === 0 ? brand.paper : brand.band;

/** Alternating row fill with a hover fill, for table rows. */
export const zebraRow = (index: number) => ({
  bgcolor: zebraStripe(index),
  "&:hover td": { backgroundColor: ROW_HOVER },
});

// Leading slot an expandable card row gives its chevron. Shared with the
// legend above the rows so the two cannot drift apart.
export const EXPANDER_SLOT = 18;

// Card lists have no header row, so the two icon columns are labelled by a
// legend above them. These widths are shared by the legend, the cards and the
// loading skeleton to keep all three aligned. A phone has room for the icons but
// not for their labels.
export const AUTH_SLOT = { xs: 28, sm: 104 };
export const STAR_SLOT = { xs: 30, sm: 56 };
export const VISIBILITY_SLOT = { xs: 30, sm: 84 };
/** The star and visibility columns and the gap between them. */
export const TRAILING_SLOTS = { xs: 68, sm: 156 };

/** The label above an icon column, centred like the icons under it. */
export const slotLegendSx = {
  ...legendSx,
  textAlign: "center" as const,
  flexShrink: 0,
  visibility: { xs: "hidden", sm: "visible" },
  overflow: "hidden",
};

// Trailing space that keeps the visibility toggle out from under the
// Create Party button, which floats in the corner on small screens only.
export const fabGutterSx = {
  width: { xs: 40, lg: 0 },
  flexShrink: 0,
};
