import { Box, IconButton, Tooltip, Typography } from "@mui/material";
import ContentCopyIcon from "@mui/icons-material/ContentCopy";
import { useSnackbar } from "../contexts";
import { copyToClipboard } from "../clipboard";

/**
 * A party id split at `::` so the readable prefix carries the weight and the
 * namespace fingerprint recedes behind it.
 *
 * The namespace ellipsizes rather than middle-truncating at fixed breakpoints:
 * every namespace opens with the same multicodec bytes and diverges after, so
 * cutting the tail still leaves the distinguishing part on screen, and the row
 * shows as much as the viewport allows without media queries.
 */
export const PartyIdText = ({
  partyId,
  copyable = true,
}: {
  partyId: string;
  copyable?: boolean;
}) => {
  const { showSnackbar } = useSnackbar();
  const separator = partyId.indexOf("::");
  const prefix = separator === -1 ? partyId : partyId.slice(0, separator);
  const namespace = separator === -1 ? null : partyId.slice(separator + 2);

  const copy = async (e: React.MouseEvent) => {
    e.stopPropagation();
    const ok = await copyToClipboard(partyId);
    showSnackbar(ok ? "Copied to clipboard" : "Failed to copy");
  };

  return (
    <Box
      sx={{
        display: "flex",
        alignItems: "center",
        gap: 0.5,
        flex: 1,
        minWidth: 0,
        // Keeps the copy button apart from the status in the next column.
        pr: { xs: 0, sm: 2 },
      }}
    >
      <Tooltip title={partyId}>
        <Box
          sx={{
            display: "flex",
            alignItems: "baseline",
            // Sized to the text, so the copy button follows the id directly.
            flex: "0 1 auto",
            minWidth: 0,
            fontFamily: "var(--font-mono)",
            fontSize: 14,
          }}
        >
          <Typography
            component="span"
            sx={{
              font: "inherit",
              fontWeight: 700,
              color: "primary.main",
              // Shrinks only once the namespace has given up all its room.
              flexShrink: 0,
              maxWidth: "100%",
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
            }}
          >
            {prefix}
          </Typography>
          {namespace !== null && (
            <Typography
              component="span"
              sx={{
                font: "inherit",
                minWidth: 0,
                overflow: "hidden",
                textOverflow: "ellipsis",
                whiteSpace: "nowrap",
              }}
            >
              ::{namespace}
            </Typography>
          )}
        </Box>
      </Tooltip>
      {copyable && (
        <Tooltip title="Copy party id">
          <IconButton
            size="small"
            aria-label="Copy party id"
            onClick={copy}
            sx={{ p: 0.25, flexShrink: 0 }}
          >
            <ContentCopyIcon sx={{ fontSize: 14 }} />
          </IconButton>
        </Tooltip>
      )}
    </Box>
  );
};
