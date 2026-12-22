// One browser tab in jsdom for the component tests, with the dApp's own
// modules. Only the wallet extension, the participants' HTTP and the
// window's message delivery are fakes. Alice and Bob own a 2-of-2 shared
// party. The keys are real Ed25519 keys, and the Rust checks run in
// WebAssembly.
import { act, cleanup } from '@testing-library/react'
import { afterEach, beforeAll, beforeEach, expect, vi } from 'vitest'

import { planParty, type PartyProposal } from '../checks'
import { createProposal, pollLedger, signProposal } from '../onboarding'
import { getSnapshot } from '../proposalStore'
import { logIn, type Owner } from '../session'
import { parseSigningInfo, signingInfoText } from '../signingInfo'
import { findWalletExtension } from '../walletExtension'
import init from '../wasm/decman_dapp'
import wasm from '../wasm/decman_dapp_bg.wasm?url&inline'
import { FakeNetwork, FakeParticipant, fakeFetch } from './fakeParticipants'
import {
  FakeWalletExtension,
  deliverMessagesLikeABrowser,
  memoryStorage,
  newAccount,
  type FakeAccount,
} from './fakeWalletExtension'

export type Who = 'alice' | 'bob'

export type Tab = {
  network: FakeNetwork
  nodes: Record<Who, FakeParticipant>
  accounts: Record<Who, FakeAccount>
  wallet: FakeWalletExtension
  /** The shared party, once `sharedParty` created it. */
  partyId: string
}

/** The current test's tab. `setUpJsdomTab` fills it before each test. */
export const tab = {} as Tab

/** Gives each test of the file a new tab, and cleans it up after the test. */
export function setUpJsdomTab(): void {
  beforeAll(async () => {
    await init({ module_or_path: wasm })
    deliverMessagesLikeABrowser(window)
  })

  beforeEach(async () => {
    vi.stubGlobal('localStorage', memoryStorage())
    vi.stubGlobal('fetch', fakeFetch({}))
    const network = new FakeNetwork()
    const accounts = { alice: await newAccount('alice'), bob: await newAccount('bob') }
    Object.assign(tab, {
      network,
      nodes: {
        alice: new FakeParticipant(network, `alice-node::1220${'a1'.repeat(32)}`),
        bob: new FakeParticipant(network, `bob-node::1220${'b2'.repeat(32)}`),
      },
      accounts,
      wallet: new FakeWalletExtension(window, 'test-wallet', 'Test Wallet', accounts.alice),
      partyId: '',
    })
  })

  afterEach(() => {
    cleanup()
    tab.wallet.remove()
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
  })
}

/** Selects the owner's account in the wallet, with the owner's node behind it. */
export function select(who: Who): void {
  tab.wallet.account = tab.accounts[who]
  tab.wallet.node = tab.nodes[who]
}

async function logInTab(who: Who): Promise<Owner> {
  vi.stubGlobal('sessionStorage', memoryStorage())
  select(who)
  const extension = await findWalletExtension('test-wallet')
  if (!extension) throw new Error('The fake wallet extension did not announce itself.')
  return logIn(extension)
}

/** Alice and Bob create a 2-of-2 party. Alice's account stays selected. */
export async function sharedParty(): Promise<{ alice: Owner; bob: Owner }> {
  const alice = await logInTab('alice')
  const bob = await logInTab('bob')
  const proposal: PartyProposal = {
    partyHint: 'treasury',
    owners: [alice, parseSigningInfo(signingInfoText(bob))].map((o) => ({
      partyId: o.partyId,
      publicKey: o.publicKey,
      participant: o.participantId,
    })),
    signingThreshold: 2,
    namespaceThreshold: 2,
    confirmationThreshold: 1,
    covalidators: [],
  }
  const plan = planParty(proposal)
  tab.network.expect(plan.partyId, plan.hosts)
  select('alice')
  await createProposal(alice, proposal)
  select('bob')
  await signProposal(getSnapshot().proposals[0], bob)
  tab.partyId = plan.partyId
  const { accounts } = tab
  tab.network.signing.set(plan.partyId, { keys: [accounts.alice.publicKey, accounts.bob.publicKey], threshold: 2 })
  tab.network.hosting.set(plan.partyId, plan.hosts)
  select('alice')
  return { alice, bob }
}

/** Selects the owner's account and reads the ledger as that owner, as the tab's poll does. */
export async function readAs(who: Who, owner: Owner): Promise<void> {
  select(who)
  await act(async () => {
    expect(await pollLedger(owner)).toBeNull()
  })
}

/** Both owners' nodes receive the party, and Bob's tab sees his node host it. */
export async function hostOnBothNodes(alice: Owner, bob: Owner): Promise<void> {
  await readAs('alice', alice)
  await readAs('bob', bob)
  await readAs('bob', bob)
}
