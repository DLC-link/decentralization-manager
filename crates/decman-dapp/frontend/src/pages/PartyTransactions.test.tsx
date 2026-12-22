// @vitest-environment jsdom
// The transaction request cards, rendered in jsdom with the dApp's own
// modules. Only the wallet extension, the participants' HTTP and the
// window's message delivery are fakes. The keys are real Ed25519 keys, and
// the Rust checks run in WebAssembly.
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import { planParty, type PartyProposal } from '../checks'
import { createProposal, pollLedger, signProposal } from '../onboarding'
import { getSnapshot, type TransactionRequest } from '../proposalStore'
import { logIn, type Owner } from '../session'
import { parseSigningInfo, signingInfoText } from '../signingInfo'
import { FakeNetwork, FakeParticipant, fakeFetch } from '../test/fakeParticipants'
import {
  FakeWalletExtension,
  deliverMessagesLikeABrowser,
  memoryStorage,
  newAccount,
  type FakeAccount,
} from '../test/fakeWalletExtension'
import { prepareAsParty, proposeTransaction } from '../transactions'
import { findWalletExtension } from '../walletExtension'
import init from '../wasm/decman_dapp'
import wasm from '../wasm/decman_dapp_bg.wasm?url&inline'
import { PartyTransactions } from './PartyTransactions'

type Who = 'alice' | 'bob'

const TRANSFER = {
  ExerciseCommand: {
    templateId: '#splice-api-token-transfer-instruction-v1:Splice.Api.Token.TransferInstructionV1:TransferFactory',
    contractId: '00factory',
    choice: 'TransferFactory_Transfer',
    choiceArgument: { expectedAdmin: 'dso::1220ab' },
  },
}

const NOT_HOSTED = 'Your node does not host the party yet, so it cannot run the transaction.'
const NO_REQUESTS = 'No open transaction requests for this party.'

let network: FakeNetwork
let nodes: Record<Who, FakeParticipant>
let accounts: Record<Who, FakeAccount>
let wallet: FakeWalletExtension
let partyId: string

beforeAll(async () => {
  await init({ module_or_path: wasm })
  deliverMessagesLikeABrowser(window)
})

beforeEach(async () => {
  vi.stubGlobal('localStorage', memoryStorage())
  network = new FakeNetwork()
  nodes = {
    alice: new FakeParticipant(network, `alice-node::1220${'a1'.repeat(32)}`),
    bob: new FakeParticipant(network, `bob-node::1220${'b2'.repeat(32)}`),
  }
  vi.stubGlobal('fetch', fakeFetch({}))
  accounts = { alice: await newAccount('alice'), bob: await newAccount('bob') }
  wallet = new FakeWalletExtension(window, 'test-wallet', 'Test Wallet', accounts.alice)
})

afterEach(() => {
  cleanup()
  wallet.remove()
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

function select(who: Who): void {
  wallet.account = accounts[who]
  wallet.node = nodes[who]
}

async function logInTab(who: Who): Promise<Owner> {
  vi.stubGlobal('sessionStorage', memoryStorage())
  select(who)
  const extension = await findWalletExtension('test-wallet')
  if (!extension) throw new Error('The fake wallet extension did not announce itself.')
  return logIn(extension)
}

/**
 * Alice and Bob create a 2-of-2 party, and Alice proposes a transfer as the
 * party. Bob's account is selected and the tab shows what Bob sees.
 */
async function proposedTransfer(note?: string, runBefore?: Date): Promise<{ alice: Owner; bob: Owner }> {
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
  network.expect(plan.partyId, plan.hosts)
  select('alice')
  await createProposal(alice, proposal)
  select('bob')
  await signProposal(getSnapshot().proposals[0], bob)
  partyId = plan.partyId
  network.signing.set(partyId, { keys: [accounts.alice.publicKey, accounts.bob.publicKey], threshold: 2 })
  select('alice')
  const prepared = await prepareAsParty(alice, partyId, [TRANSFER], [], new Date(), runBefore)
  await proposeTransaction(alice, partyId, prepared, { description: 'Pay 10 CC to the vendor', note })
  await readAs('bob', bob)
  return { alice, bob }
}

/** Selects the owner's account and reads the ledger as that owner, as the tab's poll does. */
async function readAs(who: Who, owner: Owner): Promise<void> {
  select(who)
  await act(async () => {
    expect(await pollLedger(owner)).toBeNull()
  })
}

/** Both owners' nodes receive the party, and Bob's tab sees his node host it. */
async function hostOnBothNodes(alice: Owner, bob: Owner): Promise<void> {
  await readAs('alice', alice)
  await readAs('bob', bob)
  await readAs('bob', bob)
}

function current(): TransactionRequest {
  const { transactions } = getSnapshot()
  expect(transactions).toHaveLength(1)
  return transactions[0]
}

const button = (name: string | RegExp) => screen.getByRole('button', { name })
const buttonNames = () => screen.queryAllByRole('button').map((b) => b.textContent)

async function signAsBob(): Promise<void> {
  fireEvent.click(button('Sign in your wallet'))
  await screen.findByText('Ready to run')
}

describe('the transaction request cards', { timeout: 20_000 }, () => {
  test('an owner who has not signed can sign or reject, but not withdraw or run', async () => {
    const { bob } = await proposedTransfer()

    render(<PartyTransactions owner={bob} partyId={partyId} />)

    expect(screen.getByText('Signed 1 of 2')).toBeTruthy()
    expect(buttonNames()).toEqual(['Sign in your wallet', 'Reject'])
  })

  test("the card's title is the summary, and the proposer's note follows with its label", async () => {
    const { bob } = await proposedTransfer('Pay the March invoice')

    render(<PartyTransactions owner={bob} partyId={partyId} />)

    const title = screen.getByRole('heading', { level: 3 })
    expect(title.textContent).toBe('Pay 10 CC to the vendor')
    // Neither the summary nor the note is checked, and the card says so under the title.
    const paragraphs = Array.from(title.closest('article')?.querySelectorAll('p') ?? []).map((p) => p.textContent)
    expect(paragraphs.slice(0, 2)).toEqual([
      'The dApp does not check this summary or the note against the transaction. Your wallet shows what you sign.',
      'Note from the proposer: Pay the March invoice',
    ])
  })

  test('a request without a note shows no note, and still says that the summary is unchecked', async () => {
    const { bob } = await proposedTransfer()

    render(<PartyTransactions owner={bob} partyId={partyId} />)

    const title = screen.getByRole('heading', { level: 3 })
    expect(title.textContent).toBe('Pay 10 CC to the vendor')
    expect(title.closest('article')?.querySelector('p')?.textContent).toBe(
      'The dApp does not check this summary against the transaction. Your wallet shows what you sign.',
    )
    expect(screen.queryByText(/^Note from the proposer/)).toBeNull()
  })

  test('the proposer, who signed, can only withdraw', async () => {
    const { alice } = await proposedTransfer()
    await readAs('alice', alice)

    render(<PartyTransactions owner={alice} partyId={partyId} />)

    expect(buttonNames()).toEqual(['Withdraw'])
    fireEvent.click(button('Withdraw'))
    expect(await screen.findByText(NO_REQUESTS)).toBeTruthy()
  })

  test('a node that does not host the party cannot run a ready request', async () => {
    const { alice, bob } = await proposedTransfer()
    render(<PartyTransactions owner={bob} partyId={partyId} />)
    await signAsBob()

    const run = button('Run on your node') as HTMLButtonElement
    expect(run.disabled).toBe(true)
    expect(run.title).toBe(NOT_HOSTED)
    expect(buttonNames()).toEqual(['Run on your node'])

    await hostOnBothNodes(alice, bob)
    expect((button('Run on your node') as HTMLButtonElement).disabled).toBe(false)
  })

  test('past the deadline a fully signed request only closes', async () => {
    const { bob } = await proposedTransfer()
    const { rerender } = render(<PartyTransactions owner={bob} partyId={partyId} />)
    await signAsBob()

    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(Date.parse(current().deadline) + 1)
    rerender(<PartyTransactions owner={bob} partyId={partyId} />)

    expect(screen.getByText('Expired')).toBeTruthy()
    expect(buttonNames()).toEqual(['Close'])
    fireEvent.click(button('Close'))
    expect(await screen.findByText(NO_REQUESTS)).toBeTruthy()
    expect(nodes.bob.requests.filter((r) => r.path === '/v2/interactive-submission/executeAndWait')).toEqual([])
  })

  test('a run whose recording fails offers to record it later, and keeps the time that it ran', async () => {
    const { alice, bob } = await proposedTransfer()
    await hostOnBothNodes(alice, bob)
    render(<PartyTransactions owner={bob} partyId={partyId} />)
    await signAsBob()
    const { requestId } = current()
    wallet.refuse.add('prepareExecuteAndWait')

    fireEvent.click(button('Run on your node'))

    expect(await screen.findByText(/^The transaction ran, with update id update-\d+\. Recording it/)).toBeTruthy()
    expect(screen.getByText('Ran, not recorded on the request')).toBeTruthy()
    expect(buttonNames()).toEqual(['Record the run on the request'])
    const ranAt = getSnapshot().executions[requestId].at

    // The owner records the run half an hour later.
    wallet.refuse.delete('prepareExecuteAndWait')
    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(Date.parse(ranAt) + 30 * 60 * 1000)
    fireEvent.click(button('Record the run on the request'))

    expect(await screen.findByText(NO_REQUESTS)).toBeTruthy()
    expect(getSnapshot().executions[requestId]).toEqual(expect.objectContaining({ marked: true, at: ranAt }))
    const row = screen.getByText('Pay 10 CC to the vendor').closest('tr')
    expect(row?.lastElementChild?.textContent).toBe(new Date(ranAt).toLocaleString())
  })

  test("a pending wallet approval survives another owner's signature", async () => {
    const { bob } = await proposedTransfer()
    render(<PartyTransactions owner={bob} partyId={partyId} />)
    wallet.delayMs.signMessage = 500

    fireEvent.click(button('Sign in your wallet'))
    await waitFor(() => expect(wallet.requests.map((r) => r.method)).toContain('signMessage'))
    // Another owner's signature recreates the contract, and Bob's tab reads it.
    const before = current().contractId
    network.ledger.recreate(before)
    await readAs('bob', bob)
    expect(current().contractId).not.toBe(before)

    const waiting = button('Waiting for your wallet…') as HTMLButtonElement
    expect(waiting.disabled).toBe(true)
    expect(screen.queryByRole('button', { name: 'Sign in your wallet' })).toBeNull()

    expect(await screen.findByText('Ready to run')).toBeTruthy()
    // Alice's prompt and Bob's one prompt, whose signature went to the new contract.
    const prompts = wallet.requests.filter(
      (r) => (r.params as { messageType?: string } | undefined)?.messageType === 'canton-prepared-transaction',
    )
    expect(prompts).toHaveLength(2)
  })

  test('a transaction that must run sooner closes its card at that time', async () => {
    const runBefore = new Date(Date.now() + 5 * 60_000)
    const { bob } = await proposedTransfer(undefined, runBefore)
    const { rerender } = render(<PartyTransactions owner={bob} partyId={partyId} />)

    expect(screen.getByText(`Open until ${runBefore.toLocaleString()}`)).toBeTruthy()
    expect(buttonNames()).toEqual(['Sign in your wallet', 'Reject'])

    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(runBefore)
    rerender(<PartyTransactions owner={bob} partyId={partyId} />)

    expect(screen.getByText('Expired')).toBeTruthy()
    expect(buttonNames()).toEqual(['Close'])
  })

  test('two copies of one request show as two cards', async () => {
    const { alice, bob } = await proposedTransfer()
    const errors = vi.spyOn(console, 'error')
    // An owner creates a second request for the same transaction.
    network.ledger.submit(alice.partyId, {
      CreateCommand: {
        templateId: '#canton-signature-request:Signing.Request:SigningRequest',
        createArguments: current().createArgument,
      },
    })
    await readAs('bob', bob)

    render(<PartyTransactions owner={bob} partyId={partyId} />)

    expect(screen.getAllByText('Pay 10 CC to the vendor')).toHaveLength(2)
    expect(errors).not.toHaveBeenCalled()
  })
})
