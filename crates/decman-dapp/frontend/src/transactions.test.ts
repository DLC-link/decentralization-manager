// A shared party's transaction through the dApp's own modules: one owner
// prepares and proposes it, the other signs, and an owner's node runs it.
// Only the browser, the wallet extension and the participants' HTTP are
// fakes. The keys are real Ed25519 keys, and the Rust checks run in
// WebAssembly.
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import { planParty, publicKeyNamespace, type PartyProposal } from './checks'
import { toHex } from './format'
import { createProposal, pollLedger, signProposal } from './onboarding'
import { clearProposals, getSnapshot, subscribeSnapshot, type TransactionRequest } from './proposalStore'
import { logIn, type Owner } from './session'
import { parseSigningInfo, signingInfoText } from './signingInfo'
import {
  FakeNetwork,
  FakeParticipant,
  fakeFetch,
  preparedTransactionBytes,
  type RequestArguments,
} from './test/fakeParticipants'
import {
  FakeWalletExtension,
  FakeWindow,
  memoryStorage,
  newAccount,
  type FakeAccount,
} from './test/fakeWalletExtension'
import {
  TRANSACTION_LIFETIME_MS,
  closeTransaction,
  executeTransaction,
  prepareAsParty,
  proposeTransaction,
  rejectTransaction,
  signTransaction,
  transactionOutcome,
  withdrawTransaction,
} from './transactions'
import { findWalletExtension } from './walletExtension'
import init from './wasm/decman_dapp'
import wasm from './wasm/decman_dapp_bg.wasm?url&inline'

type Who = 'alice' | 'bob'

const REQUEST_TEMPLATE = '#canton-signature-request:Signing.Request:SigningRequest'

const TRANSFER = {
  ExerciseCommand: {
    templateId: '#splice-api-token-transfer-instruction-v1:Splice.Api.Token.TransferInstructionV1:TransferFactory',
    contractId: '00factory',
    choice: 'TransferFactory_Transfer',
    choiceArgument: { expectedAdmin: 'dso::1220ab' },
  },
}

let win: FakeWindow
let network: FakeNetwork
let nodes: Record<Who, FakeParticipant>
let accounts: Record<Who, FakeAccount>
let wallet: FakeWalletExtension
let partyId: string

beforeAll(async () => {
  await init({ module_or_path: wasm })
})

beforeEach(async () => {
  win = new FakeWindow()
  vi.stubGlobal('window', win)
  vi.stubGlobal('localStorage', memoryStorage())
  network = new FakeNetwork()
  nodes = {
    alice: new FakeParticipant(network, `alice-node::1220${'a1'.repeat(32)}`),
    bob: new FakeParticipant(network, `bob-node::1220${'b2'.repeat(32)}`),
  }
  vi.stubGlobal('fetch', fakeFetch({}))
  accounts = { alice: await newAccount('alice'), bob: await newAccount('bob') }
  wallet = new FakeWalletExtension(win, 'test-wallet', 'Test Wallet', accounts.alice)
})

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

function select(who: Who): void {
  wallet.account = accounts[who]
  wallet.node = nodes[who]
}

/** Opens a new tab, with its own sessionStorage, and logs in there. */
async function logInTab(who: Who): Promise<Owner> {
  vi.stubGlobal('sessionStorage', memoryStorage())
  select(who)
  const extension = await findWalletExtension('test-wallet')
  if (!extension) throw new Error('The fake wallet extension did not announce itself.')
  return logIn(extension)
}

/**
 * Alice and Bob create a 2-of-2 party, and the network registers its two
 * keys. Alice's account stays selected.
 */
async function sharedParty(): Promise<{ alice: Owner; bob: Owner }> {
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
  return { alice, bob }
}

/** Alice prepares the transfer as the party and proposes it. */
async function proposed(alice: Owner): Promise<string> {
  select('alice')
  const prepared = await prepareAsParty(alice, partyId, [TRANSFER])
  return proposeTransaction(alice, partyId, prepared, { description: 'Pay 10 CC to the vendor' })
}

function current(): TransactionRequest {
  const { transactions } = getSnapshot()
  expect(transactions).toHaveLength(1)
  return transactions[0]
}

const fingerprint = (who: Who) => publicKeyNamespace(toHex(accounts[who].publicKey))
const nodeCalls = (node: FakeParticipant, path: string) => node.requests.filter((r) => r.path === path)

describe('a shared party transaction', { timeout: 20_000 }, () => {
  test('one owner proposes, the other signs, and the transaction runs with both signatures', async () => {
    const { alice, bob } = await sharedParty()
    const before = Date.now()

    const requestId = await proposed(alice)

    const [prepare] = nodeCalls(nodes.alice, '/v2/interactive-submission/prepare')
    const body = prepare.body as Record<string, unknown>
    expect(body.actAs).toEqual([partyId])
    expect(body.commands).toEqual([TRANSFER])
    expect(body.hashingSchemeVersion).toBe('HASHING_SCHEME_VERSION_V3')
    const maxRecordTime = Date.parse(String(body.maxRecordTime))
    expect(maxRecordTime - before).toBeGreaterThanOrEqual(TRANSACTION_LIFETIME_MS)
    expect(maxRecordTime - Date.now()).toBeLessThanOrEqual(TRANSACTION_LIFETIME_MS)
    const signing = wallet.requests.filter((r) => r.method === 'signMessage').at(-1)
    expect(signing?.params).toEqual({
      message: [...network.prepared.keys()][0],
      messageType: 'canton-prepared-transaction',
      hashingSchemeVersion: 'HASHING_SCHEME_VERSION_V3',
    })

    const request = current()
    expect(request.requestId).toBe(requestId)
    expect(request.requester).toBe(alice.partyId)
    expect(request.description).toBe('Pay 10 CC to the vendor')
    expect(Date.parse(request.deadline)).toBe(maxRecordTime)
    expect(request.signatures.map((s) => s.signer)).toEqual([alice.partyId])
    expect(transactionOutcome(requestId)).toEqual({ state: 'signing', signed: 1, threshold: 2 })

    select('bob')
    await signTransaction(current(), bob)
    expect(current().completedBy).toBe(bob.partyId)
    expect(transactionOutcome(requestId)).toEqual({ state: 'ready' })

    const updateId = await executeTransaction(current(), bob)

    expect(nodeCalls(nodes.bob, '/v2/interactive-submission/executeAndWait')).toHaveLength(1)
    expect(network.executions).toEqual([expect.objectContaining({ party: partyId, commands: [TRANSFER], updateId })])
    expect([...network.executions[0].signedBy].sort()).toEqual([fingerprint('alice'), fingerprint('bob')].sort())
    expect(getSnapshot().transactions).toEqual([])
    expect(network.ledger.contracts.filter((c) => c.argument.payload.tag === 'SubmitTransaction')).toEqual([])
    expect(transactionOutcome(requestId)).toEqual({ state: 'executed', updateId, marked: true })
  })

  test('after the deadline nobody runs the transaction, even with every signature, and an owner closes it', async () => {
    const { alice, bob } = await sharedParty()
    const requestId = await proposed(alice)
    select('bob')
    await signTransaction(current(), bob)
    expect(transactionOutcome(requestId)).toEqual({ state: 'ready' })

    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(Date.parse(current().deadline) + 1)

    expect(transactionOutcome(requestId)).toEqual({ state: 'expired' })
    await expect(executeTransaction(current(), bob)).rejects.toThrow('The deadline has passed')
    expect(nodeCalls(nodes.bob, '/v2/interactive-submission/executeAndWait')).toEqual([])
    select('alice')
    await closeTransaction(current(), alice)

    expect(getSnapshot().transactions).toEqual([])
    expect(transactionOutcome(requestId)).toEqual({ state: 'gone' })
  })

  test.each(['answer lost', 'no update id'] as const)(
    'when the node runs the transaction but the answer fails (%s), the dApp never says that it did not run',
    async (fault) => {
      const { alice, bob } = await sharedParty()
      const requestId = await proposed(alice)
      select('bob')
      await signTransaction(current(), bob)
      nodes.bob.executeFaults.push(fault)

      const failure = await executeTransaction(current(), bob).catch((error: unknown) => error)

      expect(failure).toBeInstanceOf(Error)
      const text = (failure as Error).message
      expect(text).toContain('Your node did not confirm the transaction, so it may have run.')
      expect(text).toContain('before you run or propose it again')
      expect(text).not.toContain('did not run')
      expect(network.executions).toHaveLength(1)
      // Without an update id the tab records no run, and the request stays for the owners.
      expect(getSnapshot().executions[requestId]).toBeUndefined()
      expect(transactionOutcome(requestId)).toEqual({ state: 'ready' })
    },
  )

  test('a refusal by the node says so, and the owner can run the request again', async () => {
    const { alice, bob } = await sharedParty()
    const requestId = await proposed(alice)
    select('bob')
    await signTransaction(current(), bob)
    // The topology now needs a key that nobody signed with.
    network.signing.set(partyId, { keys: [accounts.alice.publicKey, accounts.bob.publicKey], threshold: 3 })

    await expect(executeTransaction(current(), bob)).rejects.toThrow('Your node refused to run the transaction.')
    expect(network.executions).toEqual([])

    network.signing.set(partyId, { keys: [accounts.alice.publicKey, accounts.bob.publicKey], threshold: 2 })
    const updateId = await executeTransaction(current(), bob)
    expect(transactionOutcome(requestId)).toEqual({ state: 'executed', updateId, marked: true })
  })

  test("the requests render again when a request's deadline passes, with no ledger update", async () => {
    // The clock moves with real time, so the wallet answers, and the test can jump it.
    vi.useFakeTimers({ shouldAdvanceTime: true })
    const { alice, bob } = await sharedParty()
    const requestId = await proposed(alice)
    select('bob')
    await signTransaction(current(), bob)
    const { deadline } = current()
    const rendered = vi.fn()
    const unsubscribe = subscribeSnapshot(rendered)

    vi.advanceTimersByTime(Date.parse(deadline) - Date.now() - 1_000)
    rendered.mockClear()
    expect(transactionOutcome(requestId)).toEqual({ state: 'ready' })
    vi.advanceTimersByTime(2_000)

    expect(rendered).toHaveBeenCalledTimes(1)
    expect(transactionOutcome(requestId)).toEqual({ state: 'expired' })
    unsubscribe()
  })

  test('a run that ends after the owner logs out leaves no record for the next login', async () => {
    const { alice, bob } = await sharedParty()
    await proposed(alice)
    select('bob')
    await signTransaction(current(), bob)
    // The node runs the transaction, and its answer comes late.
    let release = () => {}
    wallet.beforeAnswer = (method, params) =>
      method === 'ledgerApi' &&
      (params as { resource?: unknown }).resource === '/v2/interactive-submission/executeAndWait'
        ? new Promise<void>((resolve) => (release = resolve))
        : undefined
    const late = executeTransaction(current(), bob)
    await vi.waitFor(() => expect(network.executions).toHaveLength(1))
    wallet.beforeAnswer = null

    // Bob logs out, and the app clears the tab's snapshot.
    clearProposals()
    release()
    const updateId = await late

    expect(network.executions[0].updateId).toBe(updateId)
    expect(getSnapshot().executions).toEqual({})
  })

  test('an owner cannot run the transaction before the threshold is met', async () => {
    const { alice } = await sharedParty()
    await proposed(alice)

    await expect(executeTransaction(current(), alice)).rejects.toThrow('Not enough owners have signed yet.')
    expect(nodeCalls(nodes.alice, '/v2/interactive-submission/executeAndWait')).toEqual([])
  })

  test("the execute body counts against the party's threshold, not the request's", async () => {
    const { alice } = await sharedParty()
    await proposed(alice)
    const lowered = { ...current(), signingThreshold: 1, completedBy: alice.partyId }

    await expect(executeTransaction(lowered, alice)).rejects.toThrow(
      'The transaction has 1 valid owner signatures. The party needs 2.',
    )
    expect(nodeCalls(nodes.alice, '/v2/interactive-submission/executeAndWait')).toEqual([])
  })

  test('the dApp refuses a hash from the node that the wallet does not compute', async () => {
    const { alice } = await sharedParty()
    network.wrongHash = true
    const prepared = await prepareAsParty(alice, partyId, [TRANSFER])

    await expect(proposeTransaction(alice, partyId, prepared)).rejects.toThrow(
      "does not match the node's hash of this transaction",
    )
    expect(getSnapshot().transactions).toEqual([])
  })

  test('a wallet without prepared transaction signing gets a clear error', async () => {
    const { alice } = await sharedParty()
    const prepared = await prepareAsParty(alice, partyId, [TRANSFER])
    wallet.supportedMessageTypes = ['canton-topology-transactions']

    await expect(proposeTransaction(alice, partyId, prepared)).rejects.toThrow(
      "Test Wallet cannot sign a shared party's transaction.",
    )
  })

  test('refusing to sign in the wallet creates nothing', async () => {
    const { alice } = await sharedParty()
    const prepared = await prepareAsParty(alice, partyId, [TRANSFER])
    wallet.refuse.add('signMessage')

    await expect(proposeTransaction(alice, partyId, prepared)).rejects.toThrow('You refused to sign in Test Wallet.')
    expect(getSnapshot().transactions).toEqual([])
  })

  test('the dApp prepares only for a party that the owner owns', async () => {
    const { alice } = await sharedParty()

    await expect(prepareAsParty(alice, alice.partyId, [TRANSFER])).rejects.toThrow(`You own no party ${alice.partyId}`)
    expect(nodeCalls(nodes.alice, '/v2/interactive-submission/prepare')).toEqual([])
  })

  test('a request whose transaction acts as another party is refused', async () => {
    const { alice } = await sharedParty()
    await proposed(alice)
    // An owner creates a request outside the dApp, for a transaction of their own party.
    const tampered = structuredClone(current().createArgument) as RequestArguments
    const other = preparedTransactionBytes({
      actAs: [alice.partyId],
      commandId: 'x',
      synchronizerId: network.synchronizerId,
      preparationTime: new Date(),
      maxRecordTime: new Date(Date.now() + TRANSACTION_LIFETIME_MS),
    })
    if (tampered.payload.tag !== 'SubmitTransaction') throw new Error('The request is not a transaction.')
    tampered.payload.value.preparedTransaction = btoa(String.fromCharCode(...other))
    network.ledger.submit(alice.partyId, { CreateCommand: { templateId: REQUEST_TEMPLATE, createArguments: tampered } })

    expect(await pollLedger(alice)).toBeNull()

    const { transactions, invalid } = getSnapshot()
    expect(transactions).toHaveLength(1)
    expect(invalid).toEqual([
      expect.objectContaining({
        reason: `The prepared transaction acts as ${alice.partyId}, not as party ${partyId} alone.`,
      }),
    ])
  })

  test('a signature lands on the recreated contract once, without a second prompt', async () => {
    const { alice, bob } = await sharedParty()
    await proposed(alice)
    select('bob')
    const stale = current()
    network.ledger.recreate(stale.contractId)

    await signTransaction(stale, bob)

    expect(current().completedBy).toBe(bob.partyId)
    const prompts = wallet.requests.filter(
      (r) => (r.params as { messageType?: string } | undefined)?.messageType === 'canton-prepared-transaction',
    )
    expect(prompts).toHaveLength(2)
  })

  test('a rejection ends the request once the threshold is out of reach', async () => {
    const { alice, bob } = await sharedParty()
    const requestId = await proposed(alice)
    select('bob')

    await rejectTransaction(current(), bob)

    expect(getSnapshot().transactions).toEqual([])
    expect(transactionOutcome(requestId)).toEqual({ state: 'gone' })
  })

  test('only the requester can withdraw', async () => {
    const { alice, bob } = await sharedParty()
    await proposed(alice)
    select('bob')

    await expect(withdrawTransaction(current(), bob)).rejects.toThrow('Only the owner who proposed it')
    select('alice')
    await withdrawTransaction(current(), alice)
    expect(getSnapshot().transactions).toEqual([])
  })
})
