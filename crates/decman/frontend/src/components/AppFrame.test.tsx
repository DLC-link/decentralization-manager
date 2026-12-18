import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { SnackbarProvider, ThemeProvider } from "../contexts";
import { AuthContext } from "../contexts/AuthContextValue";
import { VERSION_POLICY_URL } from "../versionPolicy";
import { AppFrame } from "./AppFrame";

// GitHub is the external boundary: stub the browser's fetch of the policy.
const servePolicy = (latest: string, minimum_supported: string) => {
  const fetchMock = vi.fn(() =>
    Promise.resolve(new Response(JSON.stringify({ latest, minimum_supported }))),
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
};

// Lets the fetch → json → setState chain settle before an absence check.
const settle = () => act(() => new Promise((resolve) => setTimeout(resolve, 0)));

const renderFrame = () =>
  render(
    <ThemeProvider>
      <SnackbarProvider>
        <AuthContext.Provider value={{ token: null, logout: () => {} }}>
          <AppFrame
            isLargeScreen
            activeTab={2}
            navigate={() => {}}
            parties={[]}
            packageCount={0}
            notificationCount={0}
            nodeConfig={null}
            sidebarCollapsed={false}
            setSidebarCollapsed={() => {}}
            loading={false}
            error={null}
            setError={() => {}}
            showingDetail={false}
            showSearchBar={false}
            filter={{
              partyFilter: "",
              setPartyFilter: () => {},
              refreshParties: () => Promise.resolve(),
              refreshingParties: false,
              showHidden: false,
              setShowHidden: () => {},
              hiddenCount: 0,
            }}
          >
            <div data-testid="tab-content" />
          </AppFrame>
        </AuthContext.Provider>
      </SnackbarProvider>
    </ThemeProvider>,
  );

beforeEach(() => {
  localStorage.clear();
  // jsdom has no matchMedia; ThemeProvider reads the system color scheme.
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
    addListener: () => {},
    removeListener: () => {},
  })) as unknown as typeof window.matchMedia;
});
afterEach(() => vi.unstubAllGlobals());

describe("AppFrame upgrade banner", () => {
  it("shows the banner above the tab content when a newer release is out", async () => {
    servePolicy("999.0.0", "0.0.0");
    renderFrame();

    const banner = await screen.findByTestId("version-banner-update");
    expect(banner.textContent).toContain("v999.0.0 is out");
    const content = screen.getByTestId("tab-content");
    expect(
      banner.compareDocumentPosition(content) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("shows no banner when this node runs the latest release", async () => {
    const fetchMock = servePolicy(__APP_VERSION__, __APP_VERSION__);
    renderFrame();
    await settle();

    expect(fetchMock).toHaveBeenCalledWith(VERSION_POLICY_URL);
    expect(screen.getByTestId("tab-content")).toBeTruthy();
    expect(screen.queryByTestId("version-banner-update")).toBeNull();
    expect(screen.queryByTestId("version-banner-critical")).toBeNull();
  });
});
