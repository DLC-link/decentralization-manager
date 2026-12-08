import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { SnackbarProvider } from "../contexts";
import type { DomainGovernanceAction } from "../types";
import { NotificationsView } from "./NotificationsView";

// A Canton Coin transfer names the open mining round that was current when it
// was proposed, so it must execute before that round closes (#711). Members
// who vote see the same notice as the proposer.
const partyId = `shared::1220${"a".repeat(64)}`;
const memberId = `member::1220${"b".repeat(64)}`;
const dso = `DSO::1220${"c".repeat(64)}`;
const cbtcAdmin = `cbtc-network::1220${"d".repeat(64)}`;
const receiverId = `bob::1220${"e".repeat(64)}`;

const transferAction = (
  instrumentAdmin: string,
  instrumentId: string,
): DomainGovernanceAction => ({
  proposal_cid: `00${"f".repeat(66)}`,
  action_label: "Transfer",
  confirmations: [],
  confirmation_count: 0,
  executable_confirmation_cids: [],
  can_execute: false,
  orphaned: false,
  cannot_be_archived: false,
  hidden: false,
  proposer: memberId,
  proposer_not_authorized: false,
  created_at: 1_700_000_000,
  transfer_details: {
    receiver: receiverId,
    amount: "12.5",
    instrument_admin: instrumentAdmin,
    instrument_id: instrumentId,
  },
});

const renderFeed = (action: DomainGovernanceAction) =>
  render(
    <SnackbarProvider>
      <NotificationsView
        pendingInvitations={[]}
        partyActions={[
          {
            partyId,
            rulesContractId: "00rules",
            memberPartyId: memberId,
            governanceType: "core_domain",
            threshold: 2,
            actions: [],
            domainActions: [action],
          },
        ]}
        workflowRuns={[]}
        loading={false}
        onInvitationsChanged={() => {}}
        onActionsChanged={() => {}}
        onWorkflowsChanged={() => {}}
        onSelectParty={() => {}}
      />
    </SnackbarProvider>,
  );

const openReview = () =>
  fireEvent.click(screen.getByRole("button", { name: /Review/ }));

const roundNotice = () =>
  screen.queryByText(/can execute only while its mining round is/);

describe("a pending Canton Coin transfer", () => {
  it("tells voters to confirm and execute before the round closes", () => {
    renderFeed(transferAction(dso, "Amulet"));
    openReview();

    expect(screen.getByText("CC")).toBeTruthy();
    expect(roundNotice()).toBeTruthy();
  });

  it("shows no round notice for another token", () => {
    renderFeed(transferAction(cbtcAdmin, "CBTC"));
    openReview();

    expect(screen.getByText("CBTC")).toBeTruthy();
    expect(roundNotice()).toBeNull();
  });
});
