import { SvgIcon, type SvgIconProps } from "@mui/material";
import type { ReactNode } from "react";

/**
 * BitSafe line icons, drawn on a 20px grid with square corners. They take the
 * same props as the MUI icons.
 */
const lineIcon = (name: string, shape: ReactNode, strokeWidth = 1.5) => {
  const Icon = (props: SvgIconProps) => (
    <SvgIcon viewBox="0 0 20 20" data-testid={name} {...props}>
      <g fill="none" stroke="currentColor" strokeWidth={strokeWidth}>
        {shape}
      </g>
    </SvgIcon>
  );
  Icon.displayName = name;
  return Icon;
};

const STAR = "M10 2.5 12.2 7.6 17.7 8.1 13.5 11.8 14.8 17.2 10 14.3 5.2 17.2 6.5 11.8 2.3 8.1 7.8 7.6Z";
const EYE = (
  <>
    <path d="M1.5 10C5 2.6 15 2.6 18.5 10 15 17.4 5 17.4 1.5 10Z" />
    <circle cx={10} cy={10} r={2.75} />
  </>
);

export const PartiesIcon = lineIcon(
  "PartiesIcon",
  <path d="M4 4H9V9H4Z M13 6H17V10H13Z M2 16V13H11V16 M14 13H18V16" />,
);

export const PackagesIcon = lineIcon(
  "PackagesIcon",
  <path d="M2 3H18V7H2Z M3.5 7V17H16.5V7 M8 11H12" />,
);

export const ConfigurationIcon = lineIcon(
  "ConfigurationIcon",
  <path d="M2 6H11 M15 6H18 M11 4H15V8H11Z M2 14H5 M9 14H18 M5 12H9V16H5Z" />,
);

export const ApprovalsIcon = lineIcon(
  "ApprovalsIcon",
  <path d="M5 15V4H15V15 M3 15H17 M8.5 18H11.5" />,
);

export const TestModeIcon = lineIcon(
  "TestModeIcon",
  <path d="M8 2H12V8L16.5 17H3.5L8 8Z M5.5 13H14.5" />,
  1.75,
);

export const StarOutlineIcon = lineIcon("StarOutlineIcon", <path d={STAR} />);

export const StarFilledIcon = lineIcon("StarFilledIcon", <path d={STAR} fill="currentColor" />);

export const VisibleIcon = lineIcon("VisibleIcon", EYE);

export const HiddenIcon = lineIcon(
  "HiddenIcon",
  <>
    {EYE}
    <path d="M3 3 17 17" />
  </>,
);
