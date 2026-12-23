import { Box, Button, Typography } from "@mui/material";

import BitSafeLockup from "../assets/bitsafe-lockup-primary.svg";
import BitSafeMark from "../assets/bitsafe-mark-green.svg";

import { brand } from "../brand";
import { BITSAFE_BRANDING } from "../constants";
import { ThresholdField } from "./ThresholdField";

interface LoginPageProps {
  onLogin: () => void;
}

export const LoginPage = ({ onLogin }: LoginPageProps) => (
  <Box
    sx={{
      display: "grid",
      gridTemplateColumns: { xs: "1fr", md: "1fr 1fr" },
      minHeight: "100vh",
    }}
  >
    <Box
      sx={{
        display: "flex",
        flexDirection: "column",
        justifyContent: "space-between",
        gap: 7,
        p: { xs: 3, md: 7 },
      }}
    >
      {BITSAFE_BRANDING ? (
        <Box component="img" src={BitSafeLockup} alt="BitSafe" sx={{ height: 40, alignSelf: "flex-start" }} />
      ) : (
        <Box component="img" src={BitSafeMark} alt="" sx={{ height: 48, alignSelf: "flex-start" }} />
      )}

      <Box>
        <Typography
          variant="h4"
          component="h1"
          sx={{
            color: brand.green,
            fontSize: { xs: 34, sm: 44 },
            lineHeight: { xs: "38px", sm: "48px" },
            overflowWrap: "anywhere",
          }}
        >
          Decentralization Manager
        </Typography>
        <Typography sx={{ mt: 3, fontSize: { xs: 18, md: 22 }, lineHeight: 1.45 }}>
          No member acts alone. Nothing executes.
        </Typography>
        <Button variant="contained" color="success" size="large" onClick={onLogin} sx={{ mt: 5, minWidth: 200 }}>
          Log in
        </Button>
      </Box>

      {BITSAFE_BRANDING ? (
        <Box />
      ) : (
        <Box sx={{ display: "flex", alignItems: "center", gap: 2 }}>
          <Typography variant="subtitle2" component="span">
            Powered by
          </Typography>
          <img src={BitSafeLockup} alt="BitSafe" style={{ height: 20 }} />
        </Box>
      )}
    </Box>

    <Box
      sx={{
        display: { xs: "none", md: "grid" },
        placeItems: "center",
        p: 7,
        bgcolor: brand.green,
      }}
    >
      <Box sx={{ width: "100%", maxWidth: 660 }}>
        <ThresholdField />
      </Box>
    </Box>
  </Box>
);
