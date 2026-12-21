// The DecMan dApp as a party's wallet over WalletConnect. A fake WalletKit
// stands in for the relay and the dApp at its other end. Reads go through
// the fake wallet extension to a fake participant.
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { throughWallet } from '../ledger'
import { DAPP, SDK_NAMESPACES } from '../test/dappSdk'
import type { PeerMetadata } from './walletKit'
import { FakeNetwork, FakeParticipant, type RequestArguments } from '../test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, memoryStorage, newAccount } from '../test/fakeWalletExtension'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { findWalletExtension } from '../walletExtension'
import { WalletConnectController } from './controller'
import { History } from './history'
import { accountOf } from './protocol'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`
const OWNER = `alice::1220${'a1'.repeat(32)}`

let kit: FakeWalletKit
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
    payload: { tag: 'SubmitTransaction', value: { preparedTransaction: '', preparedTransactionHash: '' } },
    completionRule: { threshold: '1', requiredKeys: [] },
    deadline: '2030-01-01T00:00:00Z',
    signatures: [],
    rejectedKeys: [],
    completedBy: null,
  }
  return { contractId, createdAt: '2026-01-01T00:00:00Z', argument }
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
    expect(history.list()[0]).toMatchObject({ status: 'connected', party: PARTY, dapp: DAPP })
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
    expect(history.list()[0].dapp).toEqual(unknown)

    const id = await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES, metadata })
    expect(controller.getState().proposals).toMatchObject([{ id, dapp: unknown }])
    await controller.approveConnection(id, PARTY)
    expect(controller.getState().connections).toMatchObject([{ dapp: unknown }])
    expect(history.list()[0]).toMatchObject({ status: 'connected', dapp: unknown })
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

  test('ends a connection on disconnect', async () => {
    const topic = await connect()

    await controller.disconnect(topic)

    expect(kit.disconnects).toEqual([{ topic, reason: { code: 6000, message: 'User disconnected.' } }])
    expect(controller.getState().connections).toEqual([])
    expect(history.list().map((e) => e.status)).toEqual(['disconnected', 'connected'])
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

    expect(kit.answerTo(id)).toMatchObject({
      error: { code: -32603, message: expect.stringContaining('does not allow this ledger read') },
    })
    expect(node.requests).toEqual([])
  })

  test("reads the party's contracts through the owner's wallet when its key signs for the party", async () => {
    // The wallet's gateway reads contracts for one shared party whose
    // signing keys list the wallet's key (bitsafe-canton-wallet#49).
    node.network.signing.set(PARTY, { keys: [wallet.account.publicKey], threshold: 1 })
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
