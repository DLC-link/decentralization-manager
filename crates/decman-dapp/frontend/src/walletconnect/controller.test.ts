// The DecMan dApp as a party's wallet over WalletConnect. A fake WalletKit
// stands in for the relay and the dApp at its other end. Reads go through
// the fake wallet extension to a fake participant. A fake proposer stands in
// for the transaction path.
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { throughWallet } from '../ledger'
import { DAPP, SDK_NAMESPACES } from '../test/dappSdk'
import type { PeerMetadata } from './walletKit'
import { FakeNetwork, FakeParticipant, type RequestArguments } from '../test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, memoryStorage, newAccount } from '../test/fakeWalletExtension'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { findWalletExtension } from '../walletExtension'
import { MAX_READS_IN_FLIGHT, WalletConnectController } from './controller'
import { History } from './history'
import { accountOf } from './protocol'
import type { TransactionOutcome, TransactionProposer, TransactionRequest } from './transactions'
import { NOT_WIRED } from './transactions'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`
const OWNER = `alice::1220${'a1'.repeat(32)}`
const TRANSFER = {
  ExerciseCommand: {
    templateId: '#splice-amulet:Splice.AmuletRules:TransferFactory',
    contractId: '00abc',
    choice: 'TransferFactory_Transfer',
    choiceArgument: { amount: '10.0' },
  },
}

/** The transaction path, as far as the dApp sees it: a proposal per transaction and its outcome. */
class FakeProposer implements TransactionProposer {
  readonly proposed: TransactionRequest[] = []
  readonly outcomes = new Map<string, TransactionOutcome>()

  async propose(request: TransactionRequest): Promise<string> {
    this.proposed.push(request)
    return `request-${this.proposed.length}`
  }

  async outcome(requestId: string): Promise<TransactionOutcome | null> {
    return this.outcomes.get(requestId) ?? null
  }
}

let kit: FakeWalletKit
let proposer: FakeProposer
let node: FakeParticipant
let wallet: FakeWalletExtension
let history: History
let controller: WalletConnectController
/** The network that the owner's wallet is on now. */
let walletNetwork: string

function newController(deps: Partial<ConstructorParameters<typeof WalletConnectController>[0]> = {}) {
  return new WalletConnectController({
    startWalletKit: async () => kit,
    lockTab: async () => () => {},
    walletNetwork: async () => walletNetwork,
    proposer,
    ownerNode: async () => {
      const extension = await findWalletExtension('test-wallet')
      if (!extension) throw new Error('The fake wallet extension did not announce itself.')
      return throughWallet(extension)
    },
    history,
    origin: 'https://decman.example',
    ...deps,
  })
}

beforeEach(async () => {
  const win = new FakeWindow()
  vi.stubGlobal('window', win)
  vi.stubGlobal('localStorage', memoryStorage())
  node = new FakeParticipant(new FakeNetwork(), `alice-node::1220${'a1'.repeat(32)}`)
  wallet = new FakeWalletExtension(win, 'test-wallet', 'Test Wallet', await newAccount('alice'))
  wallet.node = node
  wallet.connected = true
  kit = new FakeWalletKit()
  proposer = new FakeProposer()
  history = new History(OWNER)
  walletNetwork = 'canton:devnet'
  controller = newController()
  await controller.start()
})

afterEach(async () => {
  await controller.stop()
  vi.unstubAllGlobals()
})

/** A contract that `party` sees, as the participant stores it. */
function contractOf(party: string, contractId: string) {
  const argument: RequestArguments = {
    requester: party,
    requestId: 'request-1',
    signers: [],
    supervisor: null,
    partyId: party,
    synchronizerId: node.network.synchronizerId,
    description: null,
    payload: {
      tag: 'SubmitTransaction',
      value: {
        preparedTransaction: '',
        preparedTransactionHash: '',
        hashingSchemeVersion: 'HASHING_SCHEME_VERSION_V3',
        preparationTime: '2026-01-01T00:00:00Z',
        maxRecordTime: null,
        application: null,
      },
    },
    completionRule: { threshold: '1', requiredKeys: [] },
    deadline: '2030-01-01T00:00:00Z',
    signatures: [],
    rejectedKeys: [],
    completedBy: null,
  }
  return { contractId, createdAt: '2026-01-01T00:00:00Z', argument }
}

/**
 * Makes the owner's wallet a co-owner of PARTY, as bitsafe-canton-wallet#49
 * needs: the party's signing keys list the wallet's key, and the wallet's
 * node hosts the party.
 */
function coOwnParty(): void {
  node.network.signing.set(PARTY, { keys: [wallet.account.publicKey], threshold: 1 })
  node.network.hosting.set(PARTY, [node.participantId])
}

/** A dApp connects with Digital Asset's dApp SDK, and the owner offers PARTY. Returns the session topic. */
async function connect(): Promise<string> {
  const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES })
  await controller.approveConnection(id, PARTY)
  return kit.sessions()[0].topic
}

describe('connections', () => {
  test("offers the chosen party as the one account on the wallet's network, and adds the txChanged event", async () => {
    // Current WalletConnect clients send the SDK's namespace as optional.
    const id = await kit.propose(
      {},
      {
        optionalNamespaces: SDK_NAMESPACES,
        verifyContext: { verified: { origin: DAPP.url, validation: 'VALID' } },
      },
    )
    const [proposal] = controller.getState().proposals
    expect(proposal).toMatchObject({ id, dapp: DAPP, verified: { validation: 'VALID' } })
    expect(proposal.ask).toMatchObject({ chain: 'canton:devnet', unsupportedMethods: ['canton_signMessage'] })

    await controller.approveConnection(id, PARTY)

    expect(kit.approved).toEqual([
      {
        id,
        namespaces: {
          canton: {
            chains: ['canton:devnet'],
            accounts: [accountOf('canton:devnet', PARTY)],
            methods: SDK_NAMESPACES.canton.methods,
            events: ['accountsChanged', 'statusChanged', 'txChanged'],
          },
        },
      },
    ])
    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().connections).toMatchObject([{ dapp: DAPP, party: PARTY, chain: 'canton:devnet' }])
    expect(history.list()[0]).toMatchObject({ status: 'connected', party: PARTY, dapp: { name: DAPP.name, url: DAPP.url } })
  })

  test('refuses a dApp that requires another namespace, and says why', async () => {
    const id = await kit.propose({ ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'] } })

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5104, message: 'Unsupported namespace key.' } }])
    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().notice).toContain('requires eip155 as well')
    expect(history.list()[0]).toMatchObject({ status: 'connection refused' })
  })

  test('approves only the Canton part of a dApp that lists another namespace as optional', async () => {
    const id = await kit.propose(
      {},
      { optionalNamespaces: { ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'] } } },
    )
    expect(controller.getState().proposals).toMatchObject([{ id, ask: { ignoredNamespaces: ['eip155'] } }])

    await controller.approveConnection(id, PARTY)

    expect(Object.keys(kit.approved[0].namespaces)).toEqual(['canton'])
    expect(kit.rejectedProposals).toEqual([])
  })

  test("keeps only checked, short metadata of a dApp, in the state and in the history", async () => {
    const metadata = {
      name: { toString: 'x' },
      description: 'd'.repeat(100_000),
      url: 'javascript:alert(1)',
      icons: 'https://a.example/i.png',
    } as unknown as PeerMetadata
    const refused = await kit.propose(
      { ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'] } },
      { metadata },
    )
    expect(kit.rejectedProposals.map((r) => r.id)).toEqual([refused])
    const unknown = { name: 'Unknown dApp', description: 'd'.repeat(300), url: '', icons: [] }
    expect(history.list()[0].dapp).toEqual({ name: 'Unknown dApp', url: '' })

    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES, metadata })
    expect(controller.getState().proposals).toMatchObject([{ id, dapp: unknown }])
    await controller.approveConnection(id, PARTY)
    expect(controller.getState().connections).toMatchObject([{ dapp: unknown }])
    expect(history.list()[0]).toMatchObject({ status: 'connected', dapp: { name: 'Unknown dApp', url: '' } })
  })

  test("refuses with 5100 a dApp that does not ask for the wallet's network, and says why", async () => {
    await controller.stop()
    controller = newController({ walletNetwork: async () => 'canton:mainnet' })
    await controller.start()

    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES })

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5100, message: 'Unsupported chains.' } }])
    expect(controller.getState().proposals).toEqual([])
    const reason = "The dApp asks for canton:devnet. The party is on canton:mainnet, the network of the owner's wallet."
    expect(controller.getState().notice).toBe(`The DecMan dApp refused ${DAPP.name}. ${reason}`)
    expect(history.list()[0]).toMatchObject({ status: 'connection refused', detail: reason })
  })

  test('refuses the request with 5100 when the wallet moves to another network before the approval', async () => {
    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES })
    walletNetwork = 'canton:mainnet'

    await expect(controller.approveConnection(id, PARTY)).rejects.toThrow(
      "The owner's wallet moved from canton:devnet to canton:mainnet after the request arrived.",
    )

    expect(kit.approved).toEqual([])
    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5100, message: 'Unsupported chains.' } }])
    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().notice).toContain('moved from canton:devnet to canton:mainnet')
    expect(history.list()[0]).toMatchObject({ status: 'connection refused' })
  })

  test("keeps the request when the wallet's network cannot be read at the approval", async () => {
    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES })
    await controller.stop()
    let reads = 0
    controller = newController({
      walletNetwork: async () => {
        reads += 1
        if (reads === 2) throw new Error('The wallet is locked.')
        return walletNetwork
      },
    })
    await controller.start()
    const [proposal] = controller.getState().proposals
    expect(proposal).toMatchObject({ id, answering: false })

    await expect(controller.approveConnection(id, PARTY)).rejects.toThrow('The wallet is locked.')
    expect(kit.approved).toEqual([])
    expect(kit.rejectedProposals).toEqual([])
    expect(controller.getState().proposals).toMatchObject([{ id, answering: false }])

    await controller.approveConnection(id, PARTY)
    expect(kit.approved).toHaveLength(1)
  })

  test("refuses a dApp with 5100 when the wallet's network cannot be read", async () => {
    await controller.stop()
    controller = newController({ walletNetwork: () => Promise.reject(new Error('The wallet is locked.')) })
    await controller.start()

    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES })

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5100, message: 'Unsupported chains.' } }])
    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().notice).toContain(
      "could not read the network of the owner's wallet. The wallet is locked.",
    )
  })

  test("sends the owner's rejection with WalletConnect's code", async () => {
    const id = await kit.propose(SDK_NAMESPACES)
    await controller.rejectConnection(id)

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5000, message: 'User rejected.' } }])
    expect(history.list()[0]).toMatchObject({ status: 'connection rejected' })
  })

  test('keeps a connection request after a failed approval or rejection, so the owner can try again', async () => {
    const id = await kit.propose(SDK_NAMESPACES)

    vi.spyOn(kit, 'rejectSession').mockRejectedValueOnce(new Error('The relay did not answer.'))
    await expect(controller.rejectConnection(id)).rejects.toThrow('The relay did not answer.')
    vi.spyOn(kit, 'approveSession').mockRejectedValueOnce(new Error('The relay did not answer.'))
    await expect(controller.approveConnection(id, PARTY)).rejects.toThrow('The relay did not answer.')
    expect(controller.getState().proposals).toMatchObject([{ id, answering: false }])

    await controller.approveConnection(id, PARTY)

    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().connections).toMatchObject([{ dapp: DAPP, party: PARTY }])
  })

  test('refuses a second answer while the first is on its way', async () => {
    const id = await kit.propose(SDK_NAMESPACES)
    let approve!: () => void
    const approveSession = kit.approveSession.bind(kit)
    vi.spyOn(kit, 'approveSession').mockImplementationOnce(async (...args) => {
      await new Promise<void>((resolve) => {
        approve = resolve
      })
      return approveSession(...args)
    })

    const approving = controller.approveConnection(id, PARTY)
    expect(controller.getState().proposals).toMatchObject([{ id, answering: true }])
    await expect(controller.rejectConnection(id)).rejects.toThrow('being answered')
    approve()
    await approving

    expect(kit.rejectedProposals).toEqual([])
    expect(controller.getState().connections).toHaveLength(1)
  })

  test('ends a connection on disconnect, and drops its transactions that wait for review', async () => {
    const topic = await connect()
    await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })

    await controller.disconnect(topic)

    expect(kit.disconnects).toEqual([{ topic, reason: { code: 6000, message: 'User disconnected.' } }])
    expect(controller.getState()).toMatchObject({ connections: [], transactions: [] })
    expect(history.list().map((e) => e.status)).toEqual(['disconnected', 'expired', 'connected'])
  })

  test('notices when the dApp ends the connection', async () => {
    const topic = await connect()
    await kit.dappDisconnects(topic)

    expect(controller.getState().connections).toEqual([])
    expect(history.list()[0]).toMatchObject({ status: 'disconnected', detail: 'The dApp ended the connection.' })
  })
})

describe('reads', () => {
  test("answers the status with the network not connected while the wallet is on another network", async () => {
    const topic = await connect()
    const status = () => kit.request(topic, 'canton_status', {})
    const before = await status()
    expect(kit.answerTo(before)).toMatchObject({ result: { connection: { isConnected: true, isNetworkConnected: true } } })

    walletNetwork = 'canton:mainnet'
    const after = await status()
    expect(kit.answerTo(after)).toMatchObject({
      result: { connection: { isConnected: true, isNetworkConnected: false }, network: { networkId: 'canton:devnet' } },
    })
    expect(kit.sessions()).toHaveLength(1)
  })

  test('answers the account methods with the party, without a single public key', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_getPrimaryAccount', {})

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      result: expect.objectContaining({ partyId: PARTY, primary: true, publicKey: '', networkId: 'canton:devnet' }),
    })
  })

  test("sends a read to the owner's node through the owner's wallet", async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toEqual({ id, jsonrpc: '2.0', result: { offset: 0 } })
    expect(node.requests).toEqual([{ method: 'GET', path: '/v2/state/ledger-end' }])
  })

  test("passes on the owner's wallet's refusal of a read as the party", async () => {
    // A wallet without shared party reads refuses this read. So does a
    // wallet whose key does not sign for the party, as here.
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body: { eventFormat: { filtersByParty: { [PARTY]: {} } }, activeAtOffset: 0 },
    })

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      error: { code: 4100, message: "The owner's wallet refused the read." },
    })
    expect(node.requests).toEqual([])
    expect(controller.getState().notice).toContain('does not allow this ledger read')
  })

  test("reads the party's contracts through the owner's wallet when the wallet co-owns the party", async () => {
    coOwnParty()
    const contract = contractOf(PARTY, '00feed')
    node.network.ledger.contracts.push(contract)
    const topic = await connect()
    const body = { eventFormat: { filtersByParty: { [PARTY]: {} } }, activeAtOffset: 0 }
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body,
    })

    const createdEvent = { contractId: '00feed', createdAt: contract.createdAt, createArgument: contract.argument }
    expect(kit.answerTo(id)).toMatchObject({ id, result: [{ contractEntry: { JsActiveContract: { createdEvent } } }] })
    expect(node.requests).toEqual([{ method: 'POST', path: '/v2/state/active-contracts', body }])
  })

  test("gives the dApp at most the SDK's limit of contracts, and sends the wallet no query", async () => {
    coOwnParty()
    for (const id of ['00a1', '00a2', '00a3']) node.network.ledger.contracts.push(contractOf(PARTY, id))
    const topic = await connect()
    const body = { eventFormat: { filtersByParty: { [PARTY]: {} }, verbose: false }, activeAtOffset: 0 }
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body,
      query: { limit: 2 },
    })

    const answer = kit.answerTo(id) as { result: unknown[] }
    expect(answer.result).toHaveLength(2)
    expect(node.requests).toEqual([{ method: 'POST', path: '/v2/state/active-contracts', body }])
    const sent = wallet.requests.filter((r) => r.method === 'ledgerApi').at(-1)
    expect(sent?.params).not.toHaveProperty('query')
  })

  test('answers -32603 to a read that the wallet does not answer in time, and frees its place', async () => {
    let calls = 0
    const route = vi.fn(async () => {
      calls += 1
      if (calls === 1) await new Promise(() => {})
      return { offset: 7 }
    })
    await controller.stop()
    controller = newController({ ownerNode: async () => route, readTimeoutMs: 50 })
    await controller.start()
    const topic = await connect()
    const read = () => kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    const stuck = await read()
    expect(kit.answerTo(stuck)).toEqual({
      id: stuck,
      jsonrpc: '2.0',
      error: { code: -32603, message: "The owner's wallet did not answer in time. Try again later." },
    })
    expect(controller.getState().notice).toContain('no answer from your wallet in time')
    const next = await read()
    expect(kit.answerTo(next)).toMatchObject({ result: { offset: 7 } })
  })

  test("reads the party's updates through the owner's wallet when the wallet co-owns the party", async () => {
    coOwnParty()
    const topic = await connect()
    const body = {
      beginExclusive: 0,
      updateFormat: { includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } } },
    }
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'post', resource: '/v2/updates', body })

    expect(kit.answerTo(id)).toEqual({ id, jsonrpc: '2.0', result: [] })
    expect(node.requests).toEqual([{ method: 'POST', path: '/v2/updates', body }])
  })

  test("passes on the wallet's refusal when the wallet's node does not host the party", async () => {
    coOwnParty()
    node.network.hosting.set(PARTY, ['other-node::1220ff'])
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/updates',
      body: { beginExclusive: 0, updateFormat: { includeReassignments: { filtersByParty: { [PARTY]: {} } } } },
    })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100, message: "The owner's wallet refused the read." } })
    expect(node.requests).toEqual([])
  })

  test('answers -32603 when the read is too large for the relay', async () => {
    coOwnParty()
    for (let i = 0; i < 200; i++) node.network.ledger.contracts.push(contractOf(PARTY, `00${i.toString(16)}`))
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body: { eventFormat: { filtersByParty: { [PARTY]: {} } }, activeAtOffset: 0 },
    })

    expect(node.requests).toHaveLength(1)
    expect(kit.answerTo(id)).toMatchObject({
      error: { code: -32603, message: expect.stringContaining('more than WalletConnect carries') },
    })
  })

  test("passes on the wallet's 4100 without the wallet's text when the owner's wallet is not connected", async () => {
    const topic = await connect()
    wallet.connected = false
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100, message: "The owner's wallet refused the read." } })
    expect(JSON.stringify(kit.answerTo(id))).not.toContain('Test Wallet')
    expect(node.requests).toEqual([])
    // Only the owner sees the wallet's own text.
    expect(controller.getState().notice).toContain('Not connected')
  })

  test("answers a fixed text when the owner's wallet cannot be reached, and tells only the owner", async () => {
    const reason =
      'Test Wallet has another account selected. Select the account with key fingerprint 1220a1a1a1a1…a1a1a1a1 in Test Wallet and try again.'
    await controller.stop()
    controller = newController({ ownerNode: () => Promise.reject(new Error(reason)) })
    await controller.start()
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      error: { code: -32603, message: "The owner's wallet cannot read the ledger now. Try again later." },
    })
    expect(controller.getState().notice).toBe(`A connected dApp could not read the ledger. ${reason}`)
  })

  test("passes on the node's refusal with -32602 and a fixed text, without the wallet's data", async () => {
    // The fake wallet passes the node's answer as the error's data. No wallet
    // marks that data as the node's own, so the dApp never gets it.
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/version' })

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      error: { code: -32602, message: "The owner's node refused the read." },
    })
    expect(node.requests).toEqual([{ method: 'GET', path: '/v2/version' }])
    expect(controller.getState().notice).toBeNull()
  })

  test.each([
    [4100, "The owner's wallet refused the read."],
    [4200, "The owner's wallet does not support the read."],
    [-32602, "The owner's node refused the read."],
    [-32603, "The owner's wallet could not read the ledger. Try again later."],
  ])("gives the dApp no text or data of the owner's wallet for a %s failure", async (code, text) => {
    const secret = 'Test Wallet selected owner key 1220SECRET'
    wallet.failWith.ledgerApi = { code, message: secret, data: { code: 'WALLET_ACCOUNT', cause: secret } }
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toEqual({ id, jsonrpc: '2.0', error: { code, message: text } })
    expect(JSON.stringify(kit.answers)).not.toContain('SECRET')
    expect(JSON.stringify(history.list())).not.toContain('SECRET')
  })

  test('refuses a read after the wallet moves to another network, and keeps the connection', async () => {
    const topic = await connect()
    walletNetwork = 'canton:mainnet'
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      error: { code: 4901, message: "The owner's wallet is on another network now. Try again later." },
    })
    expect(node.requests).toEqual([])
    expect(controller.getState().notice).toContain('your wallet is on canton:mainnet')
    expect(kit.sessions()).toHaveLength(1)

    // Once the wallet is back on the connection's network, reads work again.
    walletNetwork = 'canton:devnet'
    const again = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })
    expect(kit.answerTo(again)).toMatchObject({ result: { offset: 0 } })
  })

  test("answers a fixed text when the wallet's network cannot be read before a read", async () => {
    const topic = await connect()
    await controller.stop()
    controller = newController({ walletNetwork: () => Promise.reject(new Error('Test Wallet is locked.')) })
    await controller.start()
    const id = await kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    expect(kit.answerTo(id)).toMatchObject({
      error: { code: -32603, message: "The owner's wallet cannot read the ledger now. Try again later." },
    })
    expect(node.requests).toEqual([])
    expect(controller.getState().notice).toContain('Test Wallet is locked.')
  })

  test("refuses a read as another party, and the owner's node never sees it", async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_ledgerApi', {
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body: { eventFormat: { filtersByParty: { [OTHER]: {} } } },
    })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100 } })
    expect(node.requests).toEqual([])
  })

  test('writes a read refused with 4100 to the dApp history, and no other read', async () => {
    const topic = await connect()
    const read = (params: object) => kit.request(topic, 'canton_ledgerApi', params)
    await read({ requestMethod: 'get', resource: '/v2/state/ledger-end' })
    await read({ requestMethod: 'get', resource: '/v2/version' })
    await read({ requestMethod: 'get', resource: '/v2/state/ledger-end', query: { limit: 1 } })
    await read({
      requestMethod: 'post',
      resource: '/v2/state/active-contracts',
      body: { eventFormat: { filtersByParty: { [OTHER]: {} } }, activeAtOffset: 0 },
    })

    const refused = history.list().filter((entry) => entry.status === 'refused')
    expect(refused).toEqual([
      expect.objectContaining({
        dapp: { name: DAPP.name, url: DAPP.url },
        party: PARTY,
        method: 'canton_ledgerApi',
        detail: `A connected dApp can read only as the connected party, not as ${OTHER}.`,
      }),
    ])
  })

  test('answers -32603 to a read beyond the reads that a connection may have running', async () => {
    let release!: () => void
    const released = new Promise<void>((resolve) => {
      release = resolve
    })
    const route = vi.fn(async () => {
      await released
      return { offset: 7 }
    })
    await controller.stop()
    controller = newController({ ownerNode: async () => route })
    await controller.start()
    const topic = await connect()
    const read = () => kit.request(topic, 'canton_ledgerApi', { requestMethod: 'get', resource: '/v2/state/ledger-end' })

    const running = Array.from({ length: MAX_READS_IN_FLIGHT }, read)
    const extra = await read()
    expect(kit.answerTo(extra)).toMatchObject({ error: { code: -32603, message: expect.stringContaining('4 reads running') } })
    // Answers that need no ledger still come at once.
    const status = await kit.request(topic, 'canton_status', {})
    expect(kit.answerTo(status)).toMatchObject({ result: { connection: { isConnected: true } } })

    release()
    for (const id of await Promise.all(running)) expect(kit.answerTo(id)).toMatchObject({ result: { offset: 7 } })
    expect(route).toHaveBeenCalledTimes(MAX_READS_IN_FLIGHT)
    const after = await read()
    expect(kit.answerTo(after)).toMatchObject({ result: { offset: 7 } })
  })

  test('refuses a request on another chain than the connection', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_status', {}, { chainId: 'canton:mainnet' })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100, message: expect.stringContaining('canton:devnet') } })
  })

  test('refuses canton_signMessage, since the party has no single key', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_signMessage', { message: 'hello' })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4200, message: expect.stringContaining('no single key') } })
    expect(history.list()[0]).toMatchObject({ status: 'refused', method: 'canton_signMessage' })
  })
})

// Gate A: tests written by the independent test auditor from the PR body and
// the design doc. The owner's ledger user can see and do far more than the
// party. A dApp may only read, and only as the party.
describe('Gate A: requirement checks', () => {
  const ask = (topic: string, params: object) => kit.request(topic, 'canton_ledgerApi', params)

  test('a dApp cannot write or manage the node through canton_ledgerApi', async () => {
    const topic = await connect()
    const writes = [
      { requestMethod: 'post', resource: '/v2/commands/submit-and-wait', body: { commands: { actAs: [PARTY] } } },
      { requestMethod: 'post', resource: '/v2/interactive-submission/prepare', body: { actAs: [PARTY] } },
      { requestMethod: 'post', resource: '/v2/interactive-submission/execute', body: { partySignatures: {} } },
      { requestMethod: 'post', resource: '/v2/parties', body: { partyIdHint: 'mallory' } },
      { requestMethod: 'get', resource: '/v2/users' },
      { requestMethod: 'delete', resource: `/v2/users/${OWNER}` },
    ]
    for (const params of writes) {
      const id = await ask(topic, params)
      expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100 } })
    }
    expect(node.requests).toEqual([])

    // The connection still answers reads after the refusals.
    const id = await ask(topic, { requestMethod: 'get', resource: '/v2/state/ledger-end' })
    expect(kit.answerTo(id)).toMatchObject({ result: { offset: 0 } })
  })

  test("a dApp cannot read as the owner's own party, which the owner's wallet would allow", async () => {
    const owner = wallet.account.partyId
    const topic = await connect()
    const reads = [
      {
        requestMethod: 'post',
        resource: '/v2/state/active-contracts',
        body: { eventFormat: { filtersByParty: { [owner]: {} } }, activeAtOffset: 0 },
      },
      { requestMethod: 'get', resource: `/v2/parties/${encodeURIComponent(owner)}` },
      {
        requestMethod: 'post',
        resource: '/v2/events/events-by-contract-id',
        body: { contractId: '00ab', requestingParties: [PARTY, owner] },
      },
    ]
    for (const params of reads) {
      const id = await ask(topic, params)
      expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100 } })
    }
    expect(node.requests).toEqual([])
  })

  test("a dApp reads the party's own entry, and the node answers for that party only", async () => {
    const topic = await connect()
    const id = await ask(topic, { requestMethod: 'get', resource: `/v2/parties/${encodeURIComponent(PARTY)}` })

    expect(kit.answerTo(id)).toEqual({ id, jsonrpc: '2.0', result: { partyDetails: [] } })
    expect(node.requests).toEqual([{ method: 'GET', path: `/v2/parties/${encodeURIComponent(PARTY)}` }])
  })

  test('a dApp cannot read for every party through a filter for any party', async () => {
    const topic = await connect()
    const scoped = { eventFormat: { filtersByParty: { [PARTY]: {} } } }
    const reads = [
      {
        requestMethod: 'post',
        resource: '/v2/state/active-contracts',
        body: { eventFormat: { filtersByParty: { [PARTY]: {} }, filtersForAnyParty: {} }, activeAtOffset: 0 },
      },
      {
        requestMethod: 'post',
        resource: '/v2/updates',
        body: {
          beginExclusive: 0,
          updateFormat: { includeTransactions: scoped, includeReassignments: { filtersForAnyParty: {} } },
        },
      },
    ]
    for (const params of reads) {
      const id = await ask(topic, params)
      expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100, message: expect.stringContaining('any party') } })
    }
    expect(node.requests).toEqual([])
  })
  test("a dApp cannot read every party's topology events on the owner's node", async () => {
    const topic = await connect()
    const id = await ask(topic, {
      requestMethod: 'post',
      resource: '/v2/updates',
      body: {
        beginExclusive: 0,
        updateFormat: {
          includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
          includeTopologyEvents: { includeParticipantAuthorizationEvents: { parties: [] } },
        },
      },
    })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100, message: expect.stringContaining('any party') } })
    expect(node.requests).toEqual([])
  })
})

describe('transactions', () => {
  test('waits for review, proposes, and answers the request with the executed transaction', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-1', commands: [TRANSFER] })
    expect(controller.getState().transactions).toMatchObject([{ id, request: { party: PARTY, commandId: 'cmd-1' } }])
    expect(kit.answers).toEqual([])

    await controller.approveTransaction(id)

    expect(proposer.proposed).toMatchObject([
      { party: PARTY, commandId: 'cmd-1', commands: [TRANSFER], dapp: { name: DAPP.name, url: DAPP.url } },
    ])
    expect(controller.getState().transactions).toEqual([])
    expect(kit.events).toEqual([
      { topic, chainId: 'canton:devnet', name: 'txChanged', data: { status: 'pending', commandId: 'cmd-1' } },
    ])
    expect(history.list()[0]).toMatchObject({ status: 'proposed', proposalId: 'request-1', requestId: id })

    await controller.poll()
    expect(kit.answers).toEqual([])

    proposer.outcomes.set('request-1', { status: 'executed', updateId: 'update-9', completionOffset: 42 })
    await controller.poll()

    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      result: { status: 'executed', commandId: 'cmd-1', payload: { updateId: 'update-9', completionOffset: 42 } },
    })
    expect(history.list()[0]).toMatchObject({ status: 'executed', updateId: 'update-9', reported: 'answer' })
  })

  test("reads no outcome while the wallet is on another network, and reads it once the wallet is back", async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-8', commands: [TRANSFER] })
    await controller.approveTransaction(id)
    proposer.outcomes.set('request-1', { status: 'executed', updateId: 'update-8', completionOffset: 8 })

    walletNetwork = 'canton:mainnet'
    await controller.poll()
    expect(kit.answerTo(id)).toBeUndefined()
    expect(history.list()[0]).toMatchObject({ status: 'proposed', commandId: 'cmd-8' })

    walletNetwork = 'canton:devnet'
    await controller.poll()
    expect(kit.answerTo(id)).toMatchObject({ result: { status: 'executed', commandId: 'cmd-8' } })
  })

  test('sends a txChanged event when the dApp stopped waiting before the owners finished', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-2', commands: [TRANSFER] })
    await controller.approveTransaction(id)
    await kit.expireRequest(id)

    proposer.outcomes.set('request-1', { status: 'rejected' })
    await controller.poll()

    expect(kit.answers).toEqual([])
    expect(kit.events.at(-1)).toEqual({
      topic,
      chainId: 'canton:devnet',
      name: 'txChanged',
      data: { status: 'failed', commandId: 'cmd-2' },
    })
    expect(history.list()[0]).toMatchObject({
      status: 'not executed',
      detail: 'An owner rejected the transaction.',
      reported: 'event',
    })
  })

  test("sends the owner's rejection to the dApp and proposes nothing", async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })

    await controller.rejectTransaction(id)

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4001, message: 'The owner rejected the transaction.' } })
    expect(proposer.proposed).toEqual([])
    expect(history.list()[0]).toMatchObject({ status: 'rejected' })
  })

  test('handles a request that the relay delivers twice once', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    await kit.redeliver(id)

    expect(controller.getState().transactions).toHaveLength(1)
  })

  test("adds the owners' reason to a rejection", async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    await controller.approveTransaction(id)

    proposer.outcomes.set('request-1', { status: 'rejected', detail: 'Wrong amount.' })
    await controller.poll()

    expect(kit.answerTo(id)).toMatchObject({
      error: { code: 4001, message: 'An owner rejected the transaction. Wrong amount.' },
    })
  })

  test('refuses a transaction that acts as another party, before any review', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER], actAs: [PARTY, OTHER] })

    expect(kit.answerTo(id)).toMatchObject({ error: { code: 4100 } })
    expect(controller.getState().transactions).toEqual([])
  })

  test('drops a request that expires before review, and proposes nothing', async () => {
    const topic = await connect()
    const late = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] }, { expirySeconds: -1 })
    const dropped = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })

    await expect(controller.approveTransaction(late)).rejects.toThrow('This request expired')
    await kit.expireRequest(dropped)

    expect(proposer.proposed).toEqual([])
    expect(controller.getState().transactions).toEqual([])
    expect(
      history
        .list()
        .slice(0, 2)
        .map((e) => e.status),
    ).toEqual(['expired', 'expired'])
  })

  test('refuses a transaction that arrives after the wallet moves to another network', async () => {
    const topic = await connect()
    walletNetwork = 'canton:mainnet'
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })

    expect(kit.answerTo(id)).toMatchObject({
      error: { code: 4901, message: "The owner's wallet is on another network now. Try again later." },
    })
    expect(controller.getState().transactions).toEqual([])
    expect(controller.getState().notice).toContain('your wallet is on canton:mainnet')
    expect(history.list()[0]).toMatchObject({ status: 'refused', method: 'canton_prepareSignExecute' })
    expect(proposer.proposed).toEqual([])
    expect(kit.sessions()).toHaveLength(1)
  })

  test('refuses a transaction at the approval when the wallet moved to another network, and proposes nothing', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-4', commands: [TRANSFER] })
    walletNetwork = 'canton:mainnet'

    await expect(controller.approveTransaction(id)).rejects.toThrow('Nothing was proposed')

    expect(proposer.proposed).toEqual([])
    expect(controller.getState().transactions).toEqual([])
    expect(kit.answerTo(id)).toMatchObject({
      error: { code: 4901, message: "The owner's wallet is on another network now. Try again later." },
    })
    expect(history.list()[0]).toMatchObject({ status: 'refused', commandId: 'cmd-4' })
  })

  test.each<[string, (topic: string, id: number) => Promise<void>, string]>([
    ['the dApp ends the connection', (topic) => kit.dappDisconnects(topic), 'The connection ended before your review.'],
    ['the request expires', (_topic, id) => kit.expireRequest(id), 'The request expired during your review.'],
  ])('proposes nothing when %s while the wallet reads its network', async (_case, happen, detail) => {
    let during: (() => Promise<void>) | null = null
    await controller.stop()
    controller = newController({
      walletNetwork: async () => {
        await during?.()
        return walletNetwork
      },
    })
    await controller.start()
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-6', commands: [TRANSFER] })
    during = () => happen(topic, id)

    await expect(controller.approveTransaction(id)).rejects.toThrow(/nothing was proposed/i)

    expect(proposer.proposed).toEqual([])
    expect(controller.getState().transactions).toEqual([])
    expect(history.list().map((e) => e.status)).not.toContain('proposed')
    expect(history.list().find((e) => e.commandId === 'cmd-6')).toMatchObject({ status: 'expired', detail })
  })

  test("keeps a transaction for review while the wallet's network cannot be read", async () => {
    const topic = await connect()
    let locked = true
    await controller.stop()
    controller = newController({
      walletNetwork: async () => {
        if (locked) throw new Error('Test Wallet is locked.')
        return walletNetwork
      },
    })
    await controller.start()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    expect(controller.getState().transactions).toMatchObject([{ id, proposing: false }])

    await expect(controller.approveTransaction(id)).rejects.toThrow('Test Wallet is locked.')
    expect(controller.getState().transactions).toMatchObject([{ id, proposing: false }])
    expect(proposer.proposed).toEqual([])

    locked = false
    await controller.approveTransaction(id)
    expect(proposer.proposed).toHaveLength(1)
  })

  test('keeps the transaction for review when the transaction path is not wired in', async () => {
    await controller.stop()
    controller = newController({ proposer: NOT_WIRED })
    await controller.start()
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })

    await expect(controller.approveTransaction(id)).rejects.toThrow('cannot propose dApp transactions yet')
    expect(controller.getState().transactions).toMatchObject([{ id, proposing: false }])
  })

  test('after a reload, follows the proposal and does not ask for review again', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-3', commands: [TRANSFER] })
    await controller.approveTransaction(id)
    await controller.stop()

    // The page reloads: WalletKit and the history come back from storage.
    history = new History(OWNER)
    controller = newController()
    await controller.start()
    expect(controller.getState().transactions).toEqual([])

    proposer.outcomes.set('request-1', { status: 'executed', updateId: 'update-1', completionOffset: 7 })
    await controller.poll()
    expect(kit.answerTo(id)).toMatchObject({ result: { status: 'executed', commandId: 'cmd-3' } })
    expect(proposer.proposed).toHaveLength(1)
  })

  test('after a failed answer and a reload, answers the request and never offers it for review again', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-4', commands: [TRANSFER] })
    await controller.approveTransaction(id)
    proposer.outcomes.set('request-1', { status: 'executed', updateId: 'update-4', completionOffset: 9 })
    vi.spyOn(kit, 'respond').mockRejectedValueOnce(new Error('The relay did not answer.'))
    await controller.poll()

    expect(kit.answerTo(id)).toBeUndefined()
    expect(kit.pendingRequests().map((r) => r.id)).toEqual([id])
    expect(history.list()[0]).toMatchObject({ status: 'executed', reported: 'event', answerDue: true })

    // The page reloads: WalletKit, with the request, and the history come back from storage.
    await controller.stop()
    history = new History(OWNER)
    controller = newController()
    await controller.start()

    expect(controller.getState().transactions).toEqual([])
    expect(proposer.proposed).toHaveLength(1)
    expect(kit.answerTo(id)).toEqual({
      id,
      jsonrpc: '2.0',
      result: { status: 'executed', commandId: 'cmd-4', payload: { updateId: 'update-4', completionOffset: 9 } },
    })
    expect(history.list()[0]).toMatchObject({ status: 'executed', reported: 'answer', answerDue: false })
  })

  test('answers again at the next check after a failed answer, until WalletKit drops the request', async () => {
    const topic = await connect()
    const first = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    const second = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    await controller.approveTransaction(first)
    await controller.approveTransaction(second)
    proposer.outcomes.set('request-1', { status: 'rejected' })
    proposer.outcomes.set('request-2', { status: 'rejected' })
    const lost = new Error('The relay did not answer.')
    vi.spyOn(kit, 'respond').mockRejectedValueOnce(lost).mockRejectedValueOnce(lost)
    await controller.poll()
    expect(history.answersDue()).toHaveLength(2)

    await kit.expireRequest(second)
    await controller.poll()

    expect(kit.answerTo(first)).toMatchObject({ error: { code: 4001 } })
    expect(kit.answerTo(second)).toBeUndefined()
    expect(history.answersDue()).toEqual([])
  })

  test('gives a request without a command id the same id when it arrives again after a reload', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commands: [TRANSFER] })
    const [{ request }] = controller.getState().transactions
    expect(request.commandId).toBe(`decman-dapp-wc-${topic.slice(0, 8)}-${id}`)
    await controller.stop()

    history = new History(OWNER)
    controller = newController()
    await controller.start()

    expect(controller.getState().transactions).toMatchObject([{ id, request: { commandId: request.commandId } }])
  })

  test('refuses to reject a transaction while its proposal is being created', async () => {
    const topic = await connect()
    const id = await kit.request(topic, 'canton_prepareSignExecute', { commandId: 'cmd-5', commands: [TRANSFER] })
    let created!: () => void
    const propose = proposer.propose.bind(proposer)
    vi.spyOn(proposer, 'propose').mockImplementationOnce(async (request) => {
      await new Promise<void>((resolve) => {
        created = resolve
      })
      return propose(request)
    })

    const approving = controller.approveTransaction(id)
    expect(controller.getState().transactions).toMatchObject([{ id, proposing: true }])
    await expect(controller.rejectTransaction(id)).rejects.toThrow('being proposed')
    created()
    await approving

    expect(kit.answerTo(id)).toBeUndefined()
    expect(proposer.proposed).toHaveLength(1)
    expect(history.list().map((e) => e.status)).toEqual(['proposed', 'connected'])
  })
})

test('stays off when another tab of the same owner runs WalletConnect', async () => {
  const started = vi.fn(async () => kit)
  const other = newController({ lockTab: async () => null, startWalletKit: started })
  await other.start()

  expect(other.getState().status).toBe('other tab')
  expect(started).not.toHaveBeenCalled()
})

describe('start and stop', () => {
  afterEach(() => {
    vi.useRealTimers()
  })

  test('fails to start when the tab lock fails, and never starts WalletKit', async () => {
    const started = vi.fn(async () => kit)
    const other = newController({
      lockTab: () => Promise.reject(new Error('The browser refused the lock.')),
      startWalletKit: started,
    })

    await other.start()

    expect(other.getState()).toMatchObject({ status: 'failed', error: 'The browser refused the lock.' })
    expect(started).not.toHaveBeenCalled()
  })

  test('lets go of WalletKit and the tab when the restoration after a reload fails', async () => {
    await controller.stop()
    kit = new FakeWalletKit()
    vi.spyOn(kit, 'pendingProposals').mockImplementation(() => {
      throw new Error('WalletKit could not read its storage.')
    })
    const release = vi.fn()
    controller = newController({ lockTab: async () => release })

    await controller.start()

    expect(controller.getState()).toMatchObject({ status: 'failed', error: 'WalletKit could not read its storage.' })
    expect(kit.closed).toBe(true)
    expect(release).toHaveBeenCalledOnce()
    // WalletKit's events no longer reach the controller.
    await kit.propose(SDK_NAMESPACES)
    expect(controller.getState().proposals).toEqual([])
  })

  test('starts no checks when stop() comes during the restoration after a reload', async () => {
    const topic = await connect()
    await controller.stop()
    // The dApp asks while no tab runs WalletConnect. WalletKit keeps the request.
    await kit.request(topic, 'canton_status', {})
    let reached!: () => void
    const answering = new Promise<void>((resolve) => {
      reached = resolve
    })
    let answered!: () => void
    vi.spyOn(kit, 'respond').mockImplementationOnce(() => {
      reached()
      return new Promise<void>((resolve) => {
        answered = resolve
      })
    })
    vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
    const release = vi.fn()
    controller = newController({ lockTab: async () => release })

    const starting = controller.start()
    await answering
    await controller.stop()
    answered()
    await starting

    expect(controller.getState().status).toBe('stopped')
    expect(vi.getTimerCount()).toBe(0)
    expect(kit.closed).toBe(true)
    expect(release).toHaveBeenCalledOnce()
  })
})
