import {
  Box,
  IconButton,
  List,
  ListItemButton,
  ListItemIcon,
  ListItemText,
  Tooltip,
  Typography,
} from "@mui/material";
import PeopleIcon from "@mui/icons-material/PeopleAltOutlined";
import Inventory2Icon from "@mui/icons-material/Inventory2Outlined";
import NotificationsIcon from "@mui/icons-material/NotificationsNoneOutlined";
import TuneIcon from "@mui/icons-material/TuneOutlined";
import LogoutIcon from "@mui/icons-material/Logout";
import ChevronLeftIcon from "@mui/icons-material/ChevronLeft";
import ChevronRightIcon from "@mui/icons-material/ChevronRight";

import BitSafeLockup from "../assets/bitsafe-lockup-primary.svg";
import BitSafeMark from "../assets/bitsafe-mark-green.svg";

import { useAuth } from "../contexts";
import { BITSAFE_BRANDING } from "../constants";
import type { Network } from "../types";
import { Logo, type BuildInfo } from "./Logo";
import { HEADER_HEIGHT } from "./PageHeader";

export const SIDEBAR_WIDTH = 260;
export const SIDEBAR_WIDTH_COLLAPSED = 56;

interface SidebarProps {
  activeTab: number;
  onTabChange: (tab: number) => void;
  partyCount: number;
  packageCount: number;
  notificationCount: number;
  /** Build identity for the logo's hidden build-info reveal. */
  buildInfo?: BuildInfo;
  collapsed: boolean;
  onToggleCollapsed: () => void;
  /** Canton network the node is connected to (devnet / testnet / mainnet). */
  network?: Network;
}

const navItems = [
  { label: "Parties", icon: <PeopleIcon />, index: 0 },
  { label: "Packages", icon: <Inventory2Icon />, index: 1 },
  { label: "Configuration", icon: <TuneIcon />, index: 2 },
  { label: "Approvals", icon: <NotificationsIcon />, index: 3 },
];

// Build stamp shown at the bottom of the expanded sidebar. Prefers the identity
// the backend reports for the image actually running (CI image tag / short SHA,
// and the time CI stamped it); falls back to the values vite injected at compile
// time, which is all that exists before login, under `npm run dev` and in mock
// mode. See vite.config.ts / build.rs.
const buildStamp = (info?: BuildInfo) => {
  const version =
    info?.buildVersion ??
    (__APP_VERSION__ === "dev" ? "dev build" : `v${__APP_VERSION__}`);
  const iso = info?.buildTime ?? __BUILD_DATE__;
  const d = new Date(iso);
  // A bad stamp has to be tested for rather than caught: `new Date` yields an
  // Invalid Date instead of throwing, and every getter on one returns NaN — so
  // the guard that looks like it handles this would have formatted a malformed
  // `buildTime`, which arrives from the backend, as `NaN-NaN-NaN NaN:NaN`.
  if (Number.isNaN(d.getTime())) return `${version} · ${iso}`;
  const p = (n: number) => String(n).padStart(2, "0");
  const when = `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
  return `${version} · ${when}`;
};

export const Sidebar = ({
  activeTab,
  onTabChange,
  partyCount,
  packageCount,
  notificationCount,
  buildInfo,
  collapsed,
  onToggleCollapsed,
  network,
}: SidebarProps) => {
  const { token, logout } = useAuth();

  const countFor = (index: number) =>
    index === 0 ? partyCount : index === 1 ? packageCount : index === 3 ? notificationCount : 0;
  return (
    <Box
      sx={{
        position: "fixed",
        top: 0,
        left: 0,
        bottom: 0,
        width: collapsed ? SIDEBAR_WIDTH_COLLAPSED : SIDEBAR_WIDTH,
        transition: "width 0.15s ease-out",
        display: "flex",
        flexDirection: "column",
        borderRight: "1px solid",
        borderColor: "divider",
        bgcolor: "background.paper",
        zIndex: 1100,
        overflowX: "hidden",
      }}
    >
      {/* Logo + collapse toggle */}
      <Box
        sx={{
          display: "flex",
          flexDirection: collapsed ? "column" : "row",
          alignItems: "center",
          justifyContent: collapsed ? "center" : "space-between",
          gap: collapsed ? 0.5 : 1,
          pl: collapsed ? 0 : 3,
          pr: collapsed ? 0 : 1,
          height: HEADER_HEIGHT,
          flexShrink: 0,
          borderBottom: "1px solid",
          borderColor: "divider",
        }}
      >
        {collapsed ? (
          // A button rather than a click-handling <img>: it reloads the app, so
          // it has to be reachable by keyboard and announce itself as a control.
          <IconButton
            aria-label="Reload"
            onClick={() => window.location.reload()}
            sx={{ p: 0.5 }}
          >
            <Box
              component="img"
              src={BitSafeMark}
              alt=""
              sx={{ height: 24, display: "block" }}
            />
          </IconButton>
        ) : (
          <Logo buildInfo={buildInfo} />
        )}
        <Tooltip
          title={collapsed ? "Expand sidebar" : "Collapse sidebar"}
          placement="right"
          arrow
        >
          <IconButton size="small" onClick={onToggleCollapsed}>
            {collapsed ? <ChevronRightIcon fontSize="small" /> : <ChevronLeftIcon fontSize="small" />}
          </IconButton>
        </Tooltip>
      </Box>

      {/* Navigation */}
      <List sx={{ flex: 1, p: 0 }}>
        {navItems.map((item) => {
          const count = countFor(item.index);
          const selected = activeTab === item.index;
          // Approvals are work waiting for the operator, so that count alone is
          // a filled square. The others only say how long a list is.
          const waiting = item.index === 3;
          const button = (
            <ListItemButton
              key={item.index}
              selected={selected}
              onClick={() => onTabChange(item.index)}
              sx={{
                position: "relative",
                height: 56,
                px: collapsed ? 0 : 3,
                justifyContent: collapsed ? "center" : "flex-start",
                borderBottom: "1px solid",
                borderColor: "divider",
                "&:focus-visible": { outlineOffset: -2 },
                "&.Mui-selected, &.Mui-selected:hover": {
                  bgcolor: "primary.main",
                  borderColor: "primary.main",
                  color: "primary.contrastText",
                  "& .MuiListItemIcon-root": { color: "inherit" },
                },
              }}
            >
              <ListItemIcon
                sx={{ minWidth: collapsed ? 0 : 36, "& svg": { fontSize: 20 } }}
              >
                {item.icon}
              </ListItemIcon>
              {!collapsed && (
                <ListItemText
                  primary={item.label}
                  slotProps={{ primary: { variant: "button" } }}
                />
              )}
              {!collapsed && count > 0 && (
                <Box
                  component="span"
                  sx={{
                    fontFamily: "var(--font-mono)",
                    fontSize: 13,
                    fontWeight: 500,
                    lineHeight: "22px",
                    ...(waiting && {
                      px: 0.75,
                      bgcolor: selected ? "background.paper" : "primary.main",
                      color: selected ? "text.primary" : "primary.contrastText",
                    }),
                  }}
                >
                  {count > 999 ? "999+" : count}
                </Box>
              )}
              {/* A count would clip on the narrow rail, so a square stands in. */}
              {collapsed && waiting && count > 0 && (
                <Box
                  sx={{
                    position: "absolute",
                    top: 12,
                    right: 10,
                    width: 8,
                    height: 8,
                    bgcolor: selected ? "background.paper" : "primary.main",
                  }}
                />
              )}
            </ListItemButton>
          );
          return collapsed ? (
            <Tooltip key={item.index} title={item.label} placement="right" arrow>
              {button}
            </Tooltip>
          ) : (
            button
          );
        })}
      </List>

      {/* Powered-by footer (co-brand only, expanded only) */}
      {!BITSAFE_BRANDING && !collapsed && (
        <Box
          sx={{
            px: 3,
            py: 2,
            borderTop: "1px solid",
            borderColor: "divider",
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
          }}
        >
          <Typography variant="subtitle2" component="span" sx={{ fontSize: 11 }}>
            Powered by
          </Typography>
          <img src={BitSafeLockup} alt="BitSafe" style={{ height: 16 }} />
        </Box>
      )}

      {/* Network, build version and logout */}
      <Box
        sx={{
          display: "flex",
          alignItems: "center",
          justifyContent: collapsed ? "center" : "space-between",
          gap: 1,
          pl: collapsed ? 0 : 3,
          pr: collapsed ? 0 : 1,
          py: 2,
          minHeight: 72,
          borderTop: "1px solid",
          borderColor: "divider",
        }}
      >
        {!collapsed && (
          <Box sx={{ minWidth: 0 }}>
            {network && (
              <Typography
                variant="subtitle2"
                component="span"
                sx={{
                  display: "inline-block",
                  mb: 0.75,
                  px: 0.75,
                  fontSize: 11,
                  lineHeight: "18px",
                  border: "1px solid",
                  // Production is the only filled one, so it cannot be taken
                  // for a test network.
                  ...(network === "mainnet" && {
                    bgcolor: "primary.main",
                    borderColor: "primary.main",
                    color: "primary.contrastText",
                  }),
                }}
              >
                {network}
              </Typography>
            )}
            <Typography
              sx={{ fontFamily: "var(--font-mono)", fontSize: 11, lineHeight: 1.4 }}
            >
              {buildStamp(buildInfo)}
            </Typography>
          </Box>
        )}
        {token && (
          <Tooltip title="Log out" placement="right" arrow>
            <IconButton size="small" onClick={logout} color="inherit">
              <LogoutIcon fontSize="small" />
            </IconButton>
          </Tooltip>
        )}
      </Box>
    </Box>
  );
};
