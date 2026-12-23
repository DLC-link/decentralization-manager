import type { Dispatch, ReactNode, SetStateAction } from "react";
import {
  Alert,
  Box,
  Button,
  Container,
  IconButton,
  InputAdornment,
  Tab,
  Tabs,
  TextField,
  Tooltip,
} from "@mui/material";
import FilterListIcon from "@mui/icons-material/FilterList";
import AddIcon from "@mui/icons-material/Add";
import SearchIcon from "@mui/icons-material/Search";
import VisibilityIcon from "@mui/icons-material/VisibilityOutlined";
import VisibilityOffIcon from "@mui/icons-material/VisibilityOffOutlined";
import { Header } from "./Header";
import { LoadingSkeleton } from "./LoadingSkeleton";
import { PageHeader } from "./PageHeader";
import type { PartyFilterControls } from "./partyFilterControls";
import { Sidebar, SIDEBAR_WIDTH, SIDEBAR_WIDTH_COLLAPSED } from "./Sidebar";
import { BANNER_OFFSET, VersionBanner } from "./VersionBanner";
import { useUpgradeNotice } from "../useUpgradeNotice";
import type { DecentralizedParty, NodeConfig } from "../types";

interface AppFrameProps {
  isLargeScreen: boolean;
  activeTab: number;
  navigate: (tab: number) => void;
  parties: DecentralizedParty[];
  packageCount: number;
  notificationCount: number;
  nodeConfig: NodeConfig | null;
  sidebarCollapsed: boolean;
  setSidebarCollapsed: Dispatch<SetStateAction<boolean>>;
  loading: boolean;
  error: string | null;
  setError: (error: string | null) => void;
  showingDetail: boolean;
  /** Opens the create-party dialog. Absent without admin access. */
  onCreateParty?: () => void;
  filter: PartyFilterControls;
  children: ReactNode;
}

const VIEW_TITLES = ["Parties", "Packages", "Configuration", "Approvals"];

/**
 * The frame around the tabs: the sidebar or header, the view's title bar with
 * the parties search, the upgrade banner, the loading and error states, and the
 * mobile tab bar.
 */
export const AppFrame = ({
  isLargeScreen,
  activeTab,
  navigate,
  parties,
  packageCount,
  notificationCount,
  nodeConfig,
  sidebarCollapsed,
  setSidebarCollapsed,
  loading,
  error,
  setError,
  showingDetail,
  onCreateParty,
  filter,
  children,
}: AppFrameProps) => {
  const upgrade = useUpgradeNotice();
  // Small screens: the content starts below the fixed header, which itself
  // starts below the upgrade banner.
  const mobileTop = `calc(104px + ${BANNER_OFFSET})`;
  const tabCounts = [parties.length, packageCount, 0, notificationCount];
  const sidebarWidth = sidebarCollapsed ? SIDEBAR_WIDTH_COLLAPSED : SIDEBAR_WIDTH;
  const {
    partyFilter,
    setPartyFilter,
    refreshParties,
    refreshingParties,
    showHidden,
    setShowHidden,
    hiddenCount,
  } = filter;

  const buildInfo = nodeConfig
    ? {
        version: nodeConfig.version,
        buildVersion: nodeConfig.build_version,
        buildTime: nodeConfig.build_time,
      }
    : undefined;

  return (
    <Box
      sx={{
        minHeight: "100vh",
        backgroundColor: (theme) => theme.palette.background.default,
      }}
    >
      {isLargeScreen ? (
        <Sidebar
          activeTab={activeTab}
          onTabChange={(tab) => navigate(tab)}
          partyCount={parties.length}
          packageCount={packageCount}
          notificationCount={notificationCount}
          buildInfo={buildInfo}
          collapsed={sidebarCollapsed}
          onToggleCollapsed={() => setSidebarCollapsed((c) => !c)}
          network={nodeConfig?.canton.network}
        />
      ) : (
        <Header buildInfo={buildInfo} />
      )}

      <Box
        sx={{
          ...(isLargeScreen && { ml: `${sidebarWidth}px`, transition: "margin-left 0.15s ease-out" }),
          ...(activeTab === 1 && {
            height: "100vh",
            overflow: "hidden",
            display: "flex",
            flexDirection: "column",
          }),
          // The parties list and the approvals feed both end in a footer bar
          // that should sit at the bottom of the view even when a short page
          // doesn't fill it — so the region is at least a screen tall and the
          // list flexes into the leftover.
          ...((activeTab === 0 || activeTab === 3) && {
            minHeight: "100vh",
            display: "flex",
            flexDirection: "column",
          }),
        }}
      >
      {upgrade.notice && (
        // Large screens pin the banner above the content. Small screens pin it
        // above the fixed header, which moves down to make room.
        <Box
          sx={
            isLargeScreen
              ? { position: "sticky", top: 0, zIndex: 1060, flexShrink: 0 }
              : { position: "fixed", top: 0, left: 0, right: 0, zIndex: 1101 }
          }
        >
          <VersionBanner notice={upgrade.notice} onDismiss={upgrade.dismiss} />
        </Box>
      )}

      {isLargeScreen && !showingDetail && (
        <PageHeader title={VIEW_TITLES[activeTab]} sticky={activeTab === 0}>
          {activeTab === 0 && !error && (
            <Box sx={{ display: "flex", alignItems: "center", gap: 1 }}>
              <TextField
                size="small"
                placeholder="Filter by full prefix (e.g. cbtc-network)"
                value={partyFilter}
                onChange={(e) => setPartyFilter(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    refreshParties(true);
                  }
                }}
                disabled={refreshingParties}
                slotProps={{
                  input: {
                    startAdornment: (
                      <InputAdornment position="start">
                        <FilterListIcon fontSize="small" color="action" />
                      </InputAdornment>
                    ),
                    endAdornment: (
                      <InputAdornment position="end">
                        <IconButton
                          size="small"
                          edge="end"
                          aria-label="Search parties"
                          onClick={() => refreshParties(true)}
                          disabled={refreshingParties}
                        >
                          <SearchIcon fontSize="small" />
                        </IconButton>
                      </InputAdornment>
                    ),
                  },
                }}
                sx={{ width: 400 }}
              />
              <Tooltip
                title={
                  showHidden
                    ? `Hide ${hiddenCount} hidden ${hiddenCount === 1 ? "party" : "parties"}`
                    : hiddenCount > 0
                      ? `Show ${hiddenCount} hidden ${hiddenCount === 1 ? "party" : "parties"}`
                      : "No hidden parties"
                }
              >
                <span>
                  <IconButton
                    onClick={() => setShowHidden((v) => !v)}
                    disabled={hiddenCount === 0 && !showHidden}
                    color={showHidden ? "primary" : "default"}
                  >
                    {showHidden ? <VisibilityIcon /> : <VisibilityOffIcon />}
                  </IconButton>
                </span>
              </Tooltip>
              {onCreateParty && (
                <Button
                  variant="contained"
                  startIcon={<AddIcon />}
                  onClick={onCreateParty}
                  sx={{ whiteSpace: "nowrap" }}
                >
                  Create Party
                </Button>
              )}
            </Box>
          )}
        </PageHeader>
      )}

      {loading && (
        <Box sx={{ pt: isLargeScreen ? 3 : mobileTop }}>
          <LoadingSkeleton />
        </Box>
      )}

      {!loading && error && (
        <Container maxWidth="md" sx={{ pt: isLargeScreen ? 4 : mobileTop }}>
          <Alert severity="error" onClose={() => setError(null)}>
            {error}
          </Alert>
        </Container>
      )}

      {!isLargeScreen && !loading && !error && (
        <Box sx={{ pt: mobileTop, px: 2 }}>
          <Tabs
            value={activeTab}
            onChange={(_e, v) => navigate(v)}
            variant="scrollable"
            scrollButtons={false}
            sx={{ mb: 1, borderBottom: 1, borderColor: "divider" }}
          >
            {VIEW_TITLES.map((title, index) => (
              <Tab
                key={title}
                label={tabCounts[index] ? `${title} ${tabCounts[index]}` : title}
                sx={{ px: 1.5, minWidth: 0 }}
              />
            ))}
          </Tabs>
        </Box>
      )}
      {children}
      </Box>
    </Box>
  );
};
