// A shared party's transaction through the dApp's own modules: one owner
// prepares and proposes it, the other signs, and an owner's node runs it.
// Then the party's Token Standard holdings, sends and accepts. Only the
// browser, the wallet extension, the participants' HTTP and the registry's
// HTTP are fakes. The keys are real Ed25519 keys, and the Rust checks run in
// WebAssembly.
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import { planParty, publicKeyNamespace, type PartyProposal } from './checks'
import { toHex } from './format'
import { ACTIVE_CONTRACTS_LIMIT } from './ledger'
import { createProposal, pollLedger, signProposal } from './onboarding'
import { clearProposals, getSnapshot, subscribeSnapshot, type TransactionRequest } from './proposalStore'
import { logIn, type Owner } from './session'
import { addRegistry, clearBrowserData, getRegistries } from './settings'
import { parseSigningInfo, signingInfoText } from './signingInfo'
import {
  FakeNetwork,
  FakeParticipant,
  fakeFetch,
  preparedTransactionBytes,
  type RequestArguments,
  type TokenContract,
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
  requestText,
  signTransaction,
  transactionOutcome,
  withdrawTransaction,
} from './transactions'
import {
  HOLDING_INTERFACE_ID,
  TRANSFER_FACTORY_INTERFACE_ID,
  TRANSFER_INSTRUCTION_INTERFACE_ID,
  acceptOffer,
  assetsOf,
  incompleteRead,
  sendFromParty,
  type TransferOffer,
} from './tokenStandard'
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
  network.hosting.set(partyId, plan.hosts)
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

const DSO = `DSO::1220${'d5'.repeat(32)}`
const AMULET = { admin: DSO, id: 'Amulet' }
const GOLD = { admin: `issuer::1220${'e6'.repeat(32)}`, id: 'Gold' }
const REGISTRY = { url: 'http://localhost/registries/test', token: 'registry-token' }
const FACTORY_ID = `00${'fa'.repeat(33)}`
const RULES = { templateId: 'rules-package:Splice.AmuletRules:AmuletRules', contractId: `00${'a0'.repeat(33)}` }
const FACTORY_CONTEXT = { values: { 'amulet-rules': { tag: 'AV_ContractId', value: RULES.contractId } } }
const ACCEPT_CONTEXT = { values: { 'expire-lock': { tag: 'AV_Bool', value: true } } }

const cid = (n: number) => `00${n.toString(16).padStart(66, '0')}`

/** A party id with the start and the end of its namespace. */
function shortened(partyId: string): string {
  const [name, namespace] = partyId.split('::')
  return `${name}::${namespace.slice(0, 12)}…${namespace.slice(-8)}`
}

/** A holding. `locked` true gives it a lock with no expiry, and an object sets the lock's expiry. */
function holding(
  n: number,
  owner: string,
  instrumentId: object,
  amount: string,
  locked: boolean | { expiresAt: string | null } = false,
): TokenContract {
  const expiry = locked === true ? {} : locked
  const lock = expiry && { holders: [DSO], expiresAt: null, expiresAfter: null, context: null, ...expiry }
  return {
    contractId: cid(n),
    interfaceId: `${'71'.repeat(32)}:Splice.Api.Token.HoldingV1:Holding`,
    view: { owner, instrumentId, amount, lock: lock || null, meta: { values: {} } },
    stakeholders: [owner],
  }
}

function offer(
  n: number,
  sender: string,
  receiver: string,
  amount: string,
  {
    instrumentId = AMULET as object,
    status = 'TransferPendingReceiverAcceptance',
    executeBefore = '2030-01-01T00:00:00Z',
  } = {},
): TokenContract {
  const transfer = { sender, receiver, amount, instrumentId, executeBefore }
  return {
    contractId: cid(n),
    interfaceId: `${'55'.repeat(32)}:Splice.Api.Token.TransferInstructionV1:TransferInstruction`,
    view: { transfer, status: { tag: status, value: {} }, meta: { values: {} } },
    stakeholders: [sender, receiver],
  }
}

/** The registry's HTTP API, which serves one admin's choice contexts. */
class FakeRegistry {
  readonly calls: { path: string; body?: unknown; authorization: string | null }[] = []
  /** The instrument admin that the registry reports. */
  adminId = DSO
  /** The bearer token that the registry requires, or null if it serves anyone. */
  requiredToken: string | null = null
  /** Answers that replace the usual answer to a path. */
  readonly answers = new Map<string, () => Response>()
  readonly fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input)
    if (!url.startsWith(REGISTRY.url)) return fakeFetch({})(input, init)
    const path = url.slice(REGISTRY.url.length)
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined
    const authorization = new Headers(init?.headers).get('Authorization')
    this.calls.push({ path, body, authorization })
    if (this.requiredToken !== null && authorization !== `Bearer ${this.requiredToken}`) {
      return new Response('{"error":"unauthorized"}', { status: 401 })
    }
    const replaced = this.answers.get(path)
    if (replaced) return replaced()
    const answer = (value: unknown) => new Response(JSON.stringify(value), { status: 200 })
    const contract = { ...RULES, createdEventBlob: 'cnVsZXM=', synchronizerId: '' }
    if (path === '/registry/metadata/v1/info') return answer({ adminId: this.adminId, supportedApis: {} })
    if (path === '/registry/transfer-instruction/v1/transfer-factory') {
      const choiceContext = { choiceContextData: FACTORY_CONTEXT, disclosedContracts: [contract] }
      return answer({ factoryId: FACTORY_ID, transferKind: 'offer', choiceContext })
    }
    if (/^\/registry\/transfer-instruction\/v1\/00[0-9a-f]+\/choice-contexts\/accept$/u.test(path)) {
      return answer({ choiceContextData: ACCEPT_CONTEXT, disclosedContracts: [contract] })
    }
    return new Response('{"error":"not found"}', { status: 404 })
  }) as typeof fetch
}

describe("a shared party's tokens", { timeout: 20_000 }, () => {
  let registry: FakeRegistry

  beforeEach(() => {
    registry = new FakeRegistry()
    vi.stubGlobal('fetch', registry.fetch)
  })

  const prepares = () => nodeCalls(nodes.alice, '/v2/interactive-submission/prepare')

  test("the owner's wallet reads the party's holdings and offers, and totals stay exact", async () => {
    const { alice, bob } = await sharedParty()
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '0.1000000000'),
      holding(2, partyId, AMULET, '0.2000000000'),
      holding(3, partyId, AMULET, '5.0000000000', true),
      holding(4, partyId, GOLD, '3.0000000000'),
      // The party sees this holding, as a lock holder could, but Alice owns it.
      { ...holding(5, alice.partyId, AMULET, '1000.0000000000'), stakeholders: [alice.partyId, partyId] },
      offer(6, alice.partyId, partyId, '100.0000000000'),
      offer(7, partyId, bob.partyId, '10.0000000000'),
      // An offer that waits for the registry, not for the receiver, is not one to accept.
      offer(8, alice.partyId, partyId, '7.0000000000', { status: 'TransferPendingInternalWorkflow' }),
    )

    const assets = await assetsOf(alice, partyId)

    type Read = {
      activeAtOffset: number
      eventFormat: { filtersByParty: Record<string, { cumulative: { identifierFilter: unknown }[] }> }
    }
    const reads = nodeCalls(nodes.alice, '/v2/state/active-contracts')
      .slice(-2)
      .map((r) => r.body as Read)
    // One read for each interface, both at the ledger end.
    expect(reads.map((r) => r.activeAtOffset)).toEqual([network.ledger.offset, network.ledger.offset])
    expect(reads.map((r) => Object.keys(r.eventFormat.filtersByParty))).toEqual([[partyId], [partyId]])
    expect(reads.map((r) => r.eventFormat.filtersByParty[partyId].cumulative.map((f) => f.identifierFilter))).toEqual(
      [HOLDING_INTERFACE_ID, TRANSFER_INSTRUCTION_INTERFACE_ID].map((interfaceId) => [
        { InterfaceFilter: { value: { interfaceId, includeInterfaceView: true, includeCreatedEventBlob: false } } },
      ]),
    )
    expect(assets.holdings.map((h) => h.contractId)).toEqual([cid(1), cid(2), cid(3), cid(4)])
    expect(assets.balances).toEqual([
      { instrumentId: AMULET, unlocked: '0.3', locked: '5.0', holdings: 3 },
      { instrumentId: GOLD, unlocked: '3.0', locked: '0.0', holdings: 1 },
    ])
    expect(assets.incoming.map((o) => [o.contractId, o.sender, o.amount])).toEqual([
      [cid(6), alice.partyId, '100.0000000000'],
    ])
    expect(assets.outgoing.map((o) => [o.contractId, o.receiver])).toEqual([[cid(7), bob.partyId]])
    const complete = { possiblyTruncated: false, failedViews: 0, moving: 0 }
    expect(assets.holdingsRead).toEqual(complete)
    expect(assets.offersRead).toEqual(complete)
    expect(incompleteRead(assets)).toBeNull()
  })

  test('a send spends the unlocked holdings of its instrument, and runs once both owners sign', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, REGISTRY.token)
    expect(getRegistries().map((r) => r.adminId)).toEqual([DSO])
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '60.0000000000'),
      holding(2, partyId, AMULET, '40.0000000000'),
      holding(3, partyId, AMULET, '5.0000000000', true),
      holding(4, partyId, GOLD, '3.0000000000'),
    )
    const now = new Date()

    await sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' }, now)

    const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    expect(factoryCall.authorization).toBe('Bearer registry-token')
    const transfer = {
      sender: partyId,
      receiver: bob.partyId,
      amount: '10.0',
      instrumentId: AMULET,
      requestedAt: new Date(now.getTime() - 60_000).toISOString(),
      executeBefore: new Date(now.getTime() + TRANSACTION_LIFETIME_MS + 24 * 60 * 60 * 1000).toISOString(),
      inputHoldingCids: [cid(1), cid(2)],
      meta: { values: {} },
    }
    const extraArgs = (values: object) => ({ context: { values }, meta: { values: {} } })
    expect(factoryCall.body).toEqual({
      choiceArguments: { expectedAdmin: DSO, transfer, extraArgs: extraArgs({}) },
      excludeDebugFields: true,
    })
    const command = {
      ExerciseCommand: {
        templateId: TRANSFER_FACTORY_INTERFACE_ID,
        contractId: FACTORY_ID,
        choice: 'TransferFactory_Transfer',
        choiceArgument: { expectedAdmin: DSO, transfer, extraArgs: extraArgs(FACTORY_CONTEXT.values) },
      },
    }
    const [prepared] = network.prepared.values()
    expect(prepared.commands).toEqual([command])
    expect(prepared.disclosedContracts).toEqual([
      { ...RULES, createdEventBlob: 'cnVsZXM=', synchronizerId: network.synchronizerId },
    ])
    expect(current().description).toBe(`Send 10.0 "Amulet" of DSO::1220d5d5d5d5…d5d5d5d5 to ${shortened(bob.partyId)}`)
    expect(current().application).toEqual({ name: 'DecMan dApp', url: null })

    select('bob')
    await signTransaction(current(), bob)
    await executeTransaction(current(), bob)
    expect(network.executions.map((e) => e.commands)).toEqual([[command]])
  })

  test("the proposer's note follows the dApp's summary, and never takes its place", async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(holding(1, partyId, AMULET, '50.0'))
    const summary = `Send 10.0 "Amulet" of DSO::1220d5d5d5d5…d5d5d5d5 to ${shortened(bob.partyId)}`

    await sendFromParty(alice, partyId, {
      instrumentId: AMULET,
      receiver: bob.partyId,
      amount: '10',
      description: '  Pay the March invoice\nto the vendor  ',
    })

    expect(current().description).toBe(`${summary}\nPay the March invoice\nto the vendor`)
    expect(requestText(current().description)).toEqual({ summary, note: 'Pay the March invoice\nto the vendor' })
    // A summary keeps to one line, so that no part of it reads as a note.
    const prepared = await prepareAsParty(alice, partyId, [TRANSFER])
    await proposeTransaction(alice, partyId, prepared, { description: 'Pay\n10 CC', note: 'For March' })
    const proposed = getSnapshot().transactions.find((t) => t.description?.startsWith('Pay'))
    expect(requestText(proposed?.description ?? null)).toEqual({ summary: 'Pay 10 CC', note: 'For March' })
    await expect(proposeTransaction(alice, partyId, prepared, { note: 'For March' })).rejects.toThrow(
      'A note needs a summary of the transaction to follow.',
    )
  })

  test('a send spends at most 100 holdings, the largest first', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    for (let n = 1; n <= 101; n += 1) network.ledger.tokens.push(holding(n, partyId, AMULET, `${n}.0`))

    await sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '1' })

    const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    const { transfer } = (factoryCall.body as { choiceArguments: { transfer: { inputHoldingCids: string[] } } })
      .choiceArguments
    expect(transfer.inputHoldingCids).toEqual(Array.from({ length: 100 }, (_, i) => cid(101 - i)))
  })

  test('a send needs a registry, an amount, a party id and an unlocked holding', async () => {
    const { alice, bob } = await sharedParty()
    network.ledger.tokens.push(holding(3, partyId, AMULET, '5.0000000000', true))
    const send = (change: object) =>
      sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '1', ...change })

    await expect(send({})).rejects.toThrow(`The dApp knows no registry for Amulet of ${DSO}. Add one in Settings.`)
    await addRegistry(REGISTRY.url, REGISTRY.token)
    await expect(addRegistry(REGISTRY.url, '')).rejects.toThrow(`A registry for ${DSO} is already saved.`)
    const badAmounts = ['0', '0.0000000000', '-1', '+1', '.5', '1.', '1 000', '1.12345678901', '1e3', '']
    // Daml's Decimal has at most 28 digits before the point.
    badAmounts.push('1'.repeat(29))
    for (const amount of badAmounts) {
      await expect(send({ amount })).rejects.toThrow('Enter an amount above zero, with at most 10 decimals.')
    }
    await expect(send({ receiver: 'bob' })).rejects.toThrow("Enter the receiver's full party id")
    await expect(send({ receiver: partyId })).rejects.toThrow('The party cannot send to itself.')
    await expect(send({})).rejects.toThrow('The party holds no unlocked Amulet.')
    network.ledger.tokens.push(holding(1, partyId, AMULET, '0.3'))
    await expect(send({ amount: '10' })).rejects.toThrow(
      'The unlocked Amulet that one transfer can spend adds up to 0.3, less than 10.0.',
    )
    expect(prepares()).toEqual([])
    expect(registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))).toEqual([])
  })

  test('a send of exactly the unlocked total goes ahead, and one unit more is refused', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '60.0000000000'),
      holding(2, partyId, AMULET, '40.0000000000'),
    )
    const send = (amount: string) =>
      sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount })

    await expect(send('100.0000000001')).rejects.toThrow(
      'The unlocked Amulet that one transfer can spend adds up to 100.0, less than 100.0000000001.',
    )
    expect(prepares()).toEqual([])

    await send(' 100 ')

    type Transfer = { amount: string; inputHoldingCids: string[] }
    const [prepared] = network.prepared.values()
    const [command] = prepared.commands as { ExerciseCommand: { choiceArgument: { transfer: Transfer } } }[]
    expect(command.ExerciseCommand.choiceArgument.transfer.amount).toBe('100.0')
    expect(command.ExerciseCommand.choiceArgument.transfer.inputHoldingCids).toEqual([cid(1), cid(2)])
  })

  test('a holding whose lock has expired counts as unlocked, and a send spends it', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    const now = new Date()
    const at = (ms: number) => new Date(now.getTime() + ms).toISOString()
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '30.0', { expiresAt: at(-2 * 60_000) }),
      // The ledger's clock may lag the browser's, so a lock that expired a moment ago still holds.
      holding(2, partyId, AMULET, '20.0', { expiresAt: at(-1_000) }),
      holding(3, partyId, AMULET, '40.0', { expiresAt: at(60 * 60_000) }),
      holding(4, partyId, AMULET, '50.0', { expiresAt: null }),
    )
    const send = (amount: string) =>
      sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount }, now)

    const assets = await assetsOf(alice, partyId, now)

    expect(assets.holdings.map((h) => [h.contractId, h.locked])).toEqual([
      [cid(1), false],
      [cid(2), true],
      [cid(3), true],
      [cid(4), true],
    ])
    expect(assets.balances).toEqual([{ instrumentId: AMULET, unlocked: '30.0', locked: '110.0', holdings: 4 }])
    await expect(send('31')).rejects.toThrow(
      'The unlocked Amulet that one transfer can spend adds up to 30.0, less than 31.0.',
    )
    await send('30')
    const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    const { transfer } = (factoryCall.body as { choiceArguments: { transfer: { inputHoldingCids: string[] } } })
      .choiceArguments
    expect(transfer.inputHoldingCids).toEqual([cid(1)])
  })

  test('a send spends holdings without a lock before holdings whose lock expired', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    const now = new Date()
    const expired = new Date(now.getTime() - 2 * 60_000).toISOString()
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '50.0'),
      holding(2, partyId, AMULET, '60.0', { expiresAt: expired }),
    )
    const inputsOf = async (amount: string) => {
      registry.calls.length = 0
      await sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount }, now)
      const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
      return (factoryCall.body as { choiceArguments: { transfer: { inputHoldingCids: string[] } } }).choiceArguments
        .transfer.inputHoldingCids
    }

    const { holdings } = await assetsOf(alice, partyId, now)

    expect(holdings.map((h) => [h.contractId, h.locked, h.expiredLock])).toEqual([
      [cid(1), false, false],
      [cid(2), false, true],
    ])
    // Another registry may refuse an expired lock, so the holding without a lock covers the send alone.
    expect(await inputsOf('50')).toEqual([cid(1)])
    expect(await inputsOf('51')).toEqual([cid(2), cid(1)])
  })

  test('a capped read is not proof that the party lacks the amount', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    wallet.activeContractsLimit = ACTIVE_CONTRACTS_LIMIT
    for (let n = 1; n <= ACTIVE_CONTRACTS_LIMIT; n += 1) {
      network.ledger.tokens.push(holding(n, partyId, AMULET, '1.0', true))
    }
    // The only unlocked holding comes after the gateway's limit.
    network.ledger.tokens.push(holding(ACTIVE_CONTRACTS_LIMIT + 1, partyId, AMULET, '50.0'))
    const send = () => sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' })

    expect((await assetsOf(alice, partyId)).holdingsRead.possiblyTruncated).toBe(true)
    await expect(send()).rejects.toThrow(
      "Your wallet returned the most contracts that one read allows, so some of the party's holdings may be missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
    )
    expect(prepares()).toEqual([])

    // Holdings within the limit that cover the amount are enough.
    network.ledger.tokens.unshift(holding(200, partyId, AMULET, '20.0'))
    await send()
    const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    const { transfer } = (factoryCall.body as { choiceArguments: { transfer: { inputHoldingCids: string[] } } })
      .choiceArguments
    expect(transfer.inputHoldingCids).toEqual([cid(200)])
  })

  test("offers to the party cannot push its holdings out of the gateway's limit", async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    wallet.activeContractsLimit = ACTIVE_CONTRACTS_LIMIT
    // Anyone can offer tokens to the party. Here the offers come before its only holding.
    for (let n = 1; n <= ACTIVE_CONTRACTS_LIMIT; n += 1) {
      network.ledger.tokens.push(offer(n, alice.partyId, partyId, '0.1'))
    }
    network.ledger.tokens.push(holding(ACTIVE_CONTRACTS_LIMIT + 1, partyId, AMULET, '50.0'))

    const assets = await assetsOf(alice, partyId)

    expect(assets.holdingsRead.possiblyTruncated).toBe(false)
    expect(assets.offersRead.possiblyTruncated).toBe(true)
    expect(assets.balances).toEqual([{ instrumentId: AMULET, unlocked: '50.0', locked: '0.0', holdings: 1 }])
    expect(incompleteRead(assets)).toBe(
      "Your wallet returned the most contracts that one read allows, so some of the party's transfer offers may be missing.",
    )
    await sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' })
    const [factoryCall] = registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    const { transfer } = (factoryCall.body as { choiceArguments: { transfer: { inputHoldingCids: string[] } } })
      .choiceArguments
    expect(transfer.inputHoldingCids).toEqual([cid(ACTIVE_CONTRACTS_LIMIT + 1)])
  })

  test('a view that the node cannot compute leaves the read incomplete', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '5.0'),
      { ...holding(2, partyId, AMULET, '50.0'), viewError: 'The view failed.' },
      { ...offer(3, alice.partyId, partyId, '100.0'), viewError: 'The view failed.' },
    )

    const assets = await assetsOf(alice, partyId)

    expect(assets.holdingsRead).toEqual({ possiblyTruncated: false, failedViews: 1, moving: 0 })
    expect(assets.offersRead).toEqual({ possiblyTruncated: false, failedViews: 1, moving: 0 })
    expect(assets.balances).toEqual([{ instrumentId: AMULET, unlocked: '5.0', locked: '0.0', holdings: 1 }])
    expect(assets.incoming).toEqual([])
    expect(incompleteRead(assets)).toBe(
      "Your node could not read one of the party's holdings, so it is missing. Your node could not read one of the party's transfer offers, so it is missing.",
    )
    const send = () => sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' })
    await expect(send()).rejects.toThrow(
      "Your node could not read one of the party's holdings, so it is missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
    )

    // With two lost holdings and no other holding, the dApp still cannot tell.
    network.ledger.tokens.splice(
      0,
      network.ledger.tokens.length,
      { ...holding(2, partyId, AMULET, '50.0'), viewError: 'The view failed.' },
      { ...holding(4, partyId, AMULET, '50.0'), viewError: 'The view failed.' },
    )
    expect(incompleteRead(await assetsOf(alice, partyId))).toBe(
      "Your node could not read 2 of the party's holdings, so they are missing.",
    )
    await expect(send()).rejects.toThrow(
      "Your node could not read 2 of the party's holdings, so they are missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
    )
    expect(prepares()).toEqual([])
  })

  test('a holding that moves between synchronizers leaves the read incomplete', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '5.0'),
      { ...holding(2, partyId, AMULET, '50.0'), moving: 'unassigned' },
      { ...offer(3, alice.partyId, partyId, '100.0'), moving: 'assigned' },
    )

    const assets = await assetsOf(alice, partyId)

    expect(assets.holdingsRead).toEqual({ possiblyTruncated: false, failedViews: 0, moving: 1 })
    expect(assets.offersRead).toEqual({ possiblyTruncated: false, failedViews: 0, moving: 1 })
    expect(assets.balances).toEqual([{ instrumentId: AMULET, unlocked: '5.0', locked: '0.0', holdings: 1 }])
    expect(assets.incoming).toEqual([])
    expect(incompleteRead(assets)).toBe(
      "One of the party's holdings is moving between synchronizers, so it is missing. One of the party's transfer offers is moving between synchronizers, so it is missing.",
    )
    const send = () => sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' })
    await expect(send()).rejects.toThrow(
      "One of the party's holdings is moving between synchronizers, so it is missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
    )

    // With both holdings in a move, the dApp still cannot tell, and never says that the party holds none.
    network.ledger.tokens.splice(0, 1, { ...holding(1, partyId, AMULET, '5.0'), moving: 'assigned' })
    await expect(send()).rejects.toThrow(
      "2 of the party's holdings are moving between synchronizers, so they are missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
    )
    expect(prepares()).toEqual([])
  })

  test("accepting an offer proposes the accept with the registry's context for that offer", async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      offer(6, alice.partyId, partyId, '100.0000000000'),
      offer(7, partyId, bob.partyId, '10.0000000000'),
    )
    const { incoming, outgoing } = await assetsOf(alice, partyId)

    await expect(acceptOffer(alice, partyId, outgoing[0])).rejects.toThrow('This offer is not to the party.')
    await expect(acceptOffer(alice, partyId, { ...incoming[0], contractId: '00/../x' })).rejects.toThrow(
      'The transfer offer has no valid contract id.',
    )
    await acceptOffer(alice, partyId, incoming[0])

    const accepts = registry.calls.filter((c) => c.path.endsWith('/accept'))
    expect(accepts).toEqual([
      {
        path: `/registry/transfer-instruction/v1/${cid(6)}/choice-contexts/accept`,
        body: { excludeDebugFields: true },
        authorization: null,
      },
    ])
    const [prepared] = network.prepared.values()
    expect(prepared.commands).toEqual([
      {
        ExerciseCommand: {
          templateId: TRANSFER_INSTRUCTION_INTERFACE_ID,
          contractId: cid(6),
          choice: 'TransferInstruction_Accept',
          choiceArgument: { extraArgs: { context: ACCEPT_CONTEXT, meta: { values: {} } } },
        },
      },
    ])
    expect(current().description).toBe(
      `Accept 100.0 "Amulet" of DSO::1220d5d5d5d5…d5d5d5d5 from ${shortened(alice.partyId)}`,
    )
  })

  test('an expired offer is not offered, and an accept of it is refused', async () => {
    const { alice } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    const now = new Date()
    const expired = new Date(now.getTime() - 1_000).toISOString()
    network.ledger.tokens.push(
      offer(6, alice.partyId, partyId, '100.0', { executeBefore: expired }),
      offer(7, alice.partyId, partyId, '5.0'),
      offer(8, alice.partyId, partyId, '7.0', { executeBefore: now.toISOString() }),
    )
    const stale: TransferOffer = {
      contractId: cid(6),
      sender: alice.partyId,
      receiver: partyId,
      amount: '100.0',
      instrumentId: AMULET,
      executeBefore: expired,
    }

    const assets = await assetsOf(alice, partyId, now)

    expect(assets.incoming.map((o) => o.contractId)).toEqual([cid(7)])
    for (const executeBefore of [expired, now.toISOString()]) {
      await expect(acceptOffer(alice, partyId, { ...stale, executeBefore }, now)).rejects.toThrow(
        'This offer is past its deadline, so the ledger would refuse the accept.',
      )
    }
    expect(registry.calls.filter((c) => c.path.endsWith('/accept'))).toEqual([])
    expect(prepares()).toEqual([])
  })

  test('an accept request closes when its offer expires, not an hour later', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    const now = new Date()
    const executeBefore = new Date(now.getTime() + 5 * 60_000).toISOString()
    network.ledger.tokens.push(
      offer(6, alice.partyId, partyId, '100.0', { executeBefore }),
      offer(7, alice.partyId, partyId, '5.0'),
    )
    const { incoming } = await assetsOf(alice, partyId, now)

    // An offer that outlives the request leaves the request its usual hour.
    const later = await acceptOffer(alice, partyId, incoming[1], now)
    const byId = (requestId: string) => getSnapshot().transactions.find((t) => t.requestId === requestId)
    expect(Date.parse(byId(later)?.deadline ?? '')).toBe(now.getTime() + TRANSACTION_LIFETIME_MS)
    const soon = await acceptOffer(alice, partyId, incoming[0], now)

    expect(Date.parse(byId(soon)?.deadline ?? '')).toBe(Date.parse(executeBefore))
    expect(transactionOutcome(soon)).toEqual({ state: 'signing', signed: 1, threshold: 2 })
    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(Date.parse(executeBefore))
    expect(transactionOutcome(soon)).toEqual({ state: 'expired' })
    expect(transactionOutcome(later).state).toBe('signing')
    select('bob')
    const request = byId(soon)
    if (!request) throw new Error('The accept request is missing.')
    await expect(signTransaction(request, bob)).rejects.toThrow('The deadline has passed. Only Close is left.')
  })

  test('an expired offer from the party stays listed, and says that it expired', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    const now = new Date()
    network.ledger.tokens.push(
      offer(6, partyId, bob.partyId, '1.0', { executeBefore: new Date(now.getTime() - 1_000).toISOString() }),
      offer(7, partyId, bob.partyId, '2.0'),
      offer(8, partyId, bob.partyId, '3.0', { executeBefore: now.toISOString() }),
    )

    const { outgoing } = await assetsOf(alice, partyId, now)

    expect(outgoing.map((o) => [o.contractId, o.expired])).toEqual([
      [cid(6), true],
      [cid(7), false],
      [cid(8), true],
    ])
  })

  test("an instrument id cannot pass for another admin's instrument in a summary", async () => {
    const { alice, bob } = await sharedParty()
    const mimicAdmin = `mimic::1220${'c3'.repeat(32)}`
    const lookalike = { admin: mimicAdmin, id: 'Amulet of DSO::1220d5d5d5d5…d5d5d5d5' }
    registry.adminId = mimicAdmin
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      holding(1, partyId, lookalike, '50.0'),
      offer(2, alice.partyId, partyId, '9.0', { instrumentId: lookalike }),
    )
    const { incoming } = await assetsOf(alice, partyId)

    const sent = await sendFromParty(alice, partyId, { instrumentId: lookalike, receiver: bob.partyId, amount: '1' })
    const accepted = await acceptOffer(alice, partyId, incoming[0])

    const descriptions = [sent, accepted].map(
      (requestId) => getSnapshot().transactions.find((t) => t.requestId === requestId)?.description,
    )
    expect(descriptions).toEqual([
      `Send 1.0 "Amulet of DSO::1220d5d5d5d5…d5d5d5d5" of mimic::1220c3c3c3c3…c3c3c3c3 to ${shortened(bob.partyId)}`,
      `Accept 9.0 "Amulet of DSO::1220d5d5d5d5…d5d5d5d5" of mimic::1220c3c3c3c3…c3c3c3c3 from ${shortened(alice.partyId)}`,
    ])
  })

  // Written by the Gate A test audit from the PR's requirements, not from the code.
  describe('Gate A: requirement checks', () => {
    const factoryCalls = () => registry.calls.filter((c) => c.path.endsWith('/transfer-factory'))
    const registryWork = () => registry.calls.filter((c) => c.path !== '/registry/metadata/v1/info')

    test('a send never mixes instruments that share an id or an admin', async () => {
      const { alice, bob } = await sharedParty()
      const mimicAdmin = `mimic::1220${'c3'.repeat(32)}`
      const mimicAmulet = { admin: mimicAdmin, id: 'Amulet' }
      const voucher = { admin: DSO, id: 'AmuletVoucher' }
      // Only the DSO's registry is saved.
      await addRegistry(REGISTRY.url, '')
      network.ledger.tokens.push(
        holding(1, partyId, AMULET, '6.0'),
        holding(2, partyId, mimicAmulet, '500.0'),
        holding(3, partyId, voucher, '700.0'),
        offer(4, alice.partyId, partyId, '9.0', { instrumentId: mimicAmulet }),
      )
      const send = (instrumentId: { admin: string; id: string }, amount: string) =>
        sendFromParty(alice, partyId, { instrumentId, receiver: bob.partyId, amount })

      const assets = await assetsOf(alice, partyId)

      expect(assets.balances).toEqual([
        { instrumentId: AMULET, unlocked: '6.0', locked: '0.0', holdings: 1 },
        { instrumentId: mimicAmulet, unlocked: '500.0', locked: '0.0', holdings: 1 },
        { instrumentId: voucher, unlocked: '700.0', locked: '0.0', holdings: 1 },
      ])
      await expect(send(AMULET, '10')).rejects.toThrow(
        'The unlocked Amulet that one transfer can spend adds up to 6.0, less than 10.0.',
      )
      const noRegistry = `The dApp knows no registry for Amulet of ${mimicAdmin}. Add one in Settings.`
      await expect(send(mimicAmulet, '1')).rejects.toThrow(noRegistry)
      await expect(acceptOffer(alice, partyId, assets.incoming[0])).rejects.toThrow(noRegistry)
      expect(registryWork()).toEqual([])
      expect(prepares()).toEqual([])

      await send(AMULET, '5')

      const { expectedAdmin, transfer } = (
        factoryCalls()[0].body as {
          choiceArguments: { expectedAdmin: string; transfer: { instrumentId: unknown; inputHoldingCids: string[] } }
        }
      ).choiceArguments
      expect(expectedAdmin).toBe(DSO)
      expect(transfer.instrumentId).toEqual(AMULET)
      expect(transfer.inputHoldingCids).toEqual([cid(1)])
    })

    test('a registry that refuses, lacks its credential or answers badly leads to no proposal', async () => {
      const { alice, bob } = await sharedParty()
      network.ledger.tokens.push(holding(1, partyId, AMULET, '50.0'), offer(2, alice.partyId, partyId, '3.0'))
      const info = `${REGISTRY.url}/registry/metadata/v1/info`
      const factoryPath = '/registry/transfer-instruction/v1/transfer-factory'
      const json = (value: unknown, status = 200) => () => new Response(JSON.stringify(value), { status })
      registry.requiredToken = REGISTRY.token

      await expect(addRegistry(REGISTRY.url, '')).rejects.toThrow(`The registry at ${info} answered 401`)
      registry.adminId = 'not-a-party-id'
      await expect(addRegistry(REGISTRY.url, REGISTRY.token)).rejects.toThrow(
        'The registry did not report the party id of its instrument admin.',
      )
      expect(getRegistries()).toEqual([])
      registry.adminId = DSO
      await addRegistry(REGISTRY.url, REGISTRY.token)

      const send = () => sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' })
      registry.answers.set(factoryPath, () => {
        throw new TypeError('Failed to fetch')
      })
      await expect(send()).rejects.toThrow(
        `Cannot reach the registry at ${REGISTRY.url}${factoryPath}: Failed to fetch`,
      )
      registry.answers.set(factoryPath, json({ error: 'internal' }, 500))
      await expect(send()).rejects.toThrow(`The registry at ${REGISTRY.url}${factoryPath} answered 500`)
      registry.answers.set(factoryPath, () => new Response('<html>Bad gateway</html>', { status: 200 }))
      await expect(send()).rejects.toThrow('did not answer with a JSON object')
      registry.answers.set(factoryPath, json({ transferKind: 'offer', choiceContext: { disclosedContracts: [] } }))
      await expect(send()).rejects.toThrow('The registry did not name a transfer factory.')
      const noBlob = { ...RULES, synchronizerId: '' }
      registry.answers.set(
        factoryPath,
        json({ factoryId: FACTORY_ID, transferKind: 'offer', choiceContext: { disclosedContracts: [noBlob] } }),
      )
      await expect(send()).rejects.toThrow('The registry sent a contract without its id or its blob.')
      registry.answers.delete(factoryPath)
      // The registry now wants another token, so the saved one no longer works.
      registry.requiredToken = 'rotated-token'
      await expect(send()).rejects.toThrow(`The registry at ${REGISTRY.url}${factoryPath} answered 401`)

      // The sender withdrew the offer, so the registry has no accept context for it.
      registry.requiredToken = REGISTRY.token
      const [stale] = (await assetsOf(alice, partyId)).incoming
      registry.answers.set(`/registry/transfer-instruction/v1/${cid(2)}/choice-contexts/accept`, json({}, 404))
      await expect(acceptOffer(alice, partyId, stale)).rejects.toThrow('answered 404')

      expect(prepares()).toEqual([])
      expect(getSnapshot().transactions).toEqual([])
    })

    test('deleting the browser data removes every saved registry and its token', async () => {
      const items = new Map<string, string>()
      vi.stubGlobal('localStorage', {
        getItem: (key: string) => items.get(key) ?? null,
        setItem: (key: string, value: string) => void items.set(key, String(value)),
        removeItem: (key: string) => void items.delete(key),
      })
      const stored = () => [...items.values()].join('\n')
      const { alice, bob } = await sharedParty()
      network.ledger.tokens.push(holding(1, partyId, AMULET, '50.0'))
      await addRegistry(REGISTRY.url, REGISTRY.token)
      expect(stored()).toContain(REGISTRY.token)

      clearBrowserData()

      expect(getRegistries()).toEqual([])
      expect(stored()).not.toContain(REGISTRY.token)
      expect(stored()).not.toContain(REGISTRY.url)
      await expect(
        sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '1' }),
      ).rejects.toThrow(`The dApp knows no registry for Amulet of ${DSO}.`)
      expect(factoryCalls()).toEqual([])
    })

    test('an owner cannot read, send or accept for a party that they do not own', async () => {
      const { alice, bob } = await sharedParty()
      await addRegistry(REGISTRY.url, '')
      const stranger = `stranger::1220${'9f'.repeat(32)}`
      network.ledger.tokens.push(holding(1, stranger, AMULET, '50.0'), offer(2, alice.partyId, stranger, '5.0'))
      const toStranger: TransferOffer = {
        contractId: cid(2),
        sender: alice.partyId,
        receiver: stranger,
        amount: '5.0',
        instrumentId: AMULET,
        executeBefore: '2030-01-01T00:00:00Z',
      }
      const reads = () => nodeCalls(nodes.alice, '/v2/state/active-contracts').length
      const readsBefore = reads()

      for (const other of [stranger, bob.partyId]) {
        const refusal = `You own no party ${other} that the dApp knows.`
        await expect(assetsOf(alice, other)).rejects.toThrow(refusal)
        await expect(
          sendFromParty(alice, other, { instrumentId: AMULET, receiver: alice.partyId, amount: '1' }),
        ).rejects.toThrow(refusal)
        await expect(acceptOffer(alice, other, { ...toStranger, receiver: other })).rejects.toThrow(refusal)
      }
      await expect(acceptOffer(alice, partyId, toStranger)).rejects.toThrow('This offer is not to the party.')

      expect(reads()).toBe(readsBefore)
      expect(registryWork()).toEqual([])
      expect(prepares()).toEqual([])
    })
  })
})
