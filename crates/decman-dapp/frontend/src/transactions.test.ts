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
import { addRegistry, getRegistries } from './settings'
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
  sendFromParty,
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

function holding(n: number, owner: string, instrumentId: object, amount: string, locked = false): TokenContract {
  return {
    contractId: cid(n),
    interfaceId: `${'71'.repeat(32)}:Splice.Api.Token.HoldingV1:Holding`,
    view: { owner, instrumentId, amount, lock: locked ? { holders: [DSO] } : null, meta: { values: {} } },
    stakeholders: [owner],
  }
}

function offer(n: number, sender: string, receiver: string, amount: string): TokenContract {
  const transfer = { sender, receiver, amount, instrumentId: AMULET, executeBefore: '2030-01-01T00:00:00Z' }
  return {
    contractId: cid(n),
    interfaceId: `${'55'.repeat(32)}:Splice.Api.Token.TransferInstructionV1:TransferInstruction`,
    view: { transfer, status: { tag: 'TransferPendingReceiverAcceptance', value: {} }, meta: { values: {} } },
    stakeholders: [sender, receiver],
  }
}

/** The registry's HTTP API, which serves one admin's choice contexts. */
class FakeRegistry {
  readonly calls: { path: string; body?: unknown; authorization: string | null }[] = []
  readonly fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input)
    if (!url.startsWith(REGISTRY.url)) return fakeFetch({})(input, init)
    const path = url.slice(REGISTRY.url.length)
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined
    this.calls.push({ path, body, authorization: new Headers(init?.headers).get('Authorization') })
    const answer = (value: unknown) => new Response(JSON.stringify(value), { status: 200 })
    const contract = { ...RULES, createdEventBlob: 'cnVsZXM=', synchronizerId: '' }
    if (path === '/registry/metadata/v1/info') return answer({ adminId: DSO, supportedApis: {} })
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
      holding(5, alice.partyId, AMULET, '1000.0000000000'),
      offer(6, alice.partyId, partyId, '100.0000000000'),
      offer(7, partyId, bob.partyId, '10.0000000000'),
    )

    const assets = await assetsOf(alice, partyId)

    const read = nodeCalls(nodes.alice, '/v2/state/active-contracts').at(-1)?.body as {
      eventFormat: { filtersByParty: Record<string, { cumulative: { identifierFilter: unknown }[] }> }
    }
    expect(Object.keys(read.eventFormat.filtersByParty)).toEqual([partyId])
    expect(read.eventFormat.filtersByParty[partyId].cumulative.map((f) => f.identifierFilter)).toEqual(
      [HOLDING_INTERFACE_ID, TRANSFER_INSTRUCTION_INTERFACE_ID].map((interfaceId) => ({
        InterfaceFilter: { value: { interfaceId, includeInterfaceView: true, includeCreatedEventBlob: false } },
      })),
    )
    expect(assets.balances).toEqual([
      { instrumentId: AMULET, unlocked: '0.3', locked: '5.0', holdings: 3 },
      { instrumentId: GOLD, unlocked: '3.0', locked: '0.0', holdings: 1 },
    ])
    expect(assets.incoming.map((o) => [o.contractId, o.sender, o.amount])).toEqual([
      [cid(6), alice.partyId, '100.0000000000'],
    ])
    expect(assets.outgoing.map((o) => [o.contractId, o.receiver])).toEqual([[cid(7), bob.partyId]])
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
    expect(current().description).toBe('Send 10.0 Amulet to bob')
    expect(current().application).toEqual({ name: 'DecMan dApp', url: null })

    select('bob')
    await signTransaction(current(), bob)
    await executeTransaction(current(), bob)
    expect(network.executions.map((e) => e.commands)).toEqual([[command]])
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
    for (const amount of ['0', '-1', '1.12345678901', '1e3', '']) {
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

    expect((await assetsOf(alice, partyId)).possiblyTruncated).toBe(true)
    await expect(send()).rejects.toThrow(
      "Your wallet returned the most contracts that one read allows, so some of the party's contracts may be missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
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

  test('a view that the node cannot compute leaves the read incomplete', async () => {
    const { alice, bob } = await sharedParty()
    await addRegistry(REGISTRY.url, '')
    network.ledger.tokens.push(
      holding(1, partyId, AMULET, '5.0'),
      { ...holding(2, partyId, AMULET, '50.0'), viewError: 'The view failed.' },
      { ...offer(3, alice.partyId, partyId, '100.0'), viewError: 'The view failed.' },
    )

    const assets = await assetsOf(alice, partyId)

    expect(assets.possiblyTruncated).toBe(false)
    expect(assets.failedViews).toBe(2)
    expect(assets.balances).toEqual([{ instrumentId: AMULET, unlocked: '5.0', locked: '0.0', holdings: 1 }])
    expect(assets.incoming).toEqual([])
    await expect(
      sendFromParty(alice, partyId, { instrumentId: AMULET, receiver: bob.partyId, amount: '10' }),
    ).rejects.toThrow(
      "Your node could not read 2 of the party's contracts, so they are missing. The dApp cannot tell whether the party holds 10.0 unlocked Amulet.",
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
    expect(current().description).toBe('Accept 100.0 Amulet from alice')
  })
})
