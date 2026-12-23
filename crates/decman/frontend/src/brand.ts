/**
 * BitSafe brand colours.
 *
 * The brand is light only: white, ink and shades of one green. Text is always
 * ink, never grey, so hierarchy comes from size and weight.
 */
export const brand = {
  paper: "#FFFFFF",
  band: "#F4F6F3",
  ink: "#171613",
  green: "#1B6A14",
  lime: "#99CE92",
  hairline: "#D9D8D6",
  /** Controls that cannot be used. The brand reserves it for quiet outlines. */
  quiet: "#9C9A96",
} as const;

/**
 * Fault colours. The brand defines none, and an operator has to tell a failed
 * node from a healthy one, so these exist for faults only and never decorate.
 */
export const fault = {
  error: "#A3231B",
  warning: "#9A5800",
} as const;
