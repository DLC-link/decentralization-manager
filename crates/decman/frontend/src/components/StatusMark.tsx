import { Box, type SxProps, type Theme } from "@mui/material";
import type { SVGProps } from "react";
import { brand } from "../brand";
import { pulse, REDUCED } from "./viz/motion";

/**
 * What a status square says. Lime with a check means success, red with a cross
 * means failure and yellow with an exclamation mark means a warning. Every
 * other state is ink. The shapes differ too, so colour is never the only sign.
 */
export type StatusKind =
  | "ok"
  | "failed"
  | "warning"
  | "stopped"
  /** A member who agreed, or a step that is running. */
  | "solid"
  | "pending";

const FILL: Partial<Record<StatusKind, string>> = {
  ok: brand.lime,
  failed: brand.red,
  warning: brand.yellow,
  solid: brand.ink,
};

const GLYPH: Partial<Record<StatusKind, string>> = {
  ok: "M5.5 10.5 8.5 13.5 14.5 7",
  failed: "M7 7 13 13 M13 7 7 13",
  warning: "M10 5.5 V11 M10 13 V15",
  stopped: "M6.5 10 H13.5",
};

interface StatusMarkProps extends Omit<SVGProps<SVGSVGElement>, "ref"> {
  kind: StatusKind;
  /** Side length in px. */
  size?: number;
  live?: boolean;
  sx?: SxProps<Theme>;
}

export const StatusMark = ({ kind, size = 18, live = false, sx, ...rest }: StatusMarkProps) => (
  <Box
    component="svg"
    viewBox="0 0 20 20"
    data-status-mark={kind}
    aria-hidden={rest["aria-label"] ? undefined : true}
    role={rest["aria-label"] ? "img" : undefined}
    {...rest}
    sx={[
      {
        width: size,
        height: size,
        flexShrink: 0,
        verticalAlign: "middle",
        ...(live && {
          animation: `${pulse} 1.4s ease-in-out infinite`,
          [REDUCED]: { animation: "none" },
        }),
      },
      ...(Array.isArray(sx) ? sx : [sx]),
    ]}
  >
    <rect
      x={1}
      y={1}
      width={18}
      height={18}
      fill={FILL[kind] ?? brand.paper}
      stroke={brand.ink}
      strokeWidth={2}
    />
    {GLYPH[kind] && <path d={GLYPH[kind]} fill="none" stroke={brand.ink} strokeWidth={2.25} />}
  </Box>
);

/** A status square with its label. */
export const StatusLabel = ({
  kind,
  label,
  live,
}: {
  kind: StatusKind;
  label: string;
  live?: boolean;
}) => (
  <Box
    component="span"
    sx={{
      display: "inline-flex",
      verticalAlign: "middle",
      alignItems: "center",
      gap: 1,
      fontFamily: "var(--font-mono)",
      fontSize: 13,
      fontWeight: 500,
      whiteSpace: "nowrap",
    }}
  >
    <StatusMark kind={kind} live={live} />
    <span>{label}</span>
  </Box>
);
