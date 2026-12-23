/**
 * BitSafe brand colours.
 *
 * Green is for the logo and page titles, and lime is for success only. Red
 * marks a failure and yellow a warning. Ink does everything else.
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
  /** Failure and warning squares only. Neither is a brand colour. */
  red: "#F2A29B",
  yellow: "#F5D76E",
  /** Controls that cannot be used. The brand reserves it for quiet outlines. */
  quiet: "#9C9A96",
} as const;
