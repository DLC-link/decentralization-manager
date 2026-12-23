import { Box, Container, IconButton, Tooltip } from "@mui/material";
import LogoutIcon from "@mui/icons-material/Logout";

import { useAuth } from "../contexts";
import { Logo, type BuildInfo } from "./Logo";
import { BANNER_OFFSET } from "./VersionBanner";

interface HeaderProps {
  /** Build identity for the header's hidden build-info reveal. */
  buildInfo?: BuildInfo;
}

export const Header = ({ buildInfo }: HeaderProps) => {
  const { token, logout } = useAuth();

  return (
    <Box
      sx={{
        position: "fixed",
        top: BANNER_OFFSET,
        left: 0,
        right: 0,
        zIndex: 1100,
        bgcolor: "background.paper",
        borderBottom: "1px solid",
        borderColor: "divider",
        py: 2.5,
      }}
    >
      <Container
        maxWidth="lg"
        sx={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
        }}
      >
        <Logo buildInfo={buildInfo} />
        {token && (
          <Tooltip title="Log out" arrow>
            <IconButton size="small" onClick={logout} color="inherit">
              <LogoutIcon fontSize="small" />
            </IconButton>
          </Tooltip>
        )}
      </Container>
    </Box>
  );
};
