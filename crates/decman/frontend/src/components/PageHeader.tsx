import type { ReactNode } from "react";
import { Box, Typography } from "@mui/material";
import { brand } from "../brand";
import { BANNER_OFFSET } from "./VersionBanner";

/** The header height the brand sets for web pages. The sidebar's logo block matches it. */
export const HEADER_HEIGHT = 88;

/** The bar at the top of a view: its title, and the view's main controls. */
export const PageHeader = ({
  title,
  sticky = false,
  children,
}: {
  title: string;
  /** Keeps the controls in reach while a long list scrolls. */
  sticky?: boolean;
  children?: ReactNode;
}) => (
  <Box
    component="header"
    sx={{
      display: "flex",
      alignItems: "center",
      justifyContent: "space-between",
      gap: 3,
      height: HEADER_HEIGHT,
      flexShrink: 0,
      px: "var(--content-pad)",
      borderBottom: "1px solid",
      borderColor: "divider",
      bgcolor: "background.paper",
      ...(sticky && { position: "sticky", top: BANNER_OFFSET, zIndex: 1050 }),
    }}
  >
    <Typography variant="h4" component="h1" sx={{ color: brand.green }}>
      {title}
    </Typography>
    {children}
  </Box>
);
