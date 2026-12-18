// The DecMan dApp as a party's wallet over WalletConnect. A fake WalletKit
// stands in for the relay and the dApp at its other end. Reads go through
// the fake wallet extension to a fake participant. A fake proposer stands in
// for the transaction path.
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { throughWallet } from '../ledger'
import { FakeNetwork, FakeParticipant } from '../test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, memoryStorage, newAccount } from '../test/fakeWalletExtension'
import { DAPP, SDK_NAMESPACES } from '../test/dappSdk'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { findWalletExtension } from '../walletExtension'
import { WalletConnectController } from './controller'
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
let history: History
let controller: WalletConnectController

function newController(deps: Partial<ConstructorParameters<typeof WalletConnectController>[0]> = {}) {
  return new WalletConnectController({
    startWalletKit: async () => kit,
    lockTab: async () => () => {},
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
  const wallet = new FakeWalletExtension(win, 'test-wallet', 'Test Wallet', await newAccount('alice'))
  wallet.node = node
  wallet.connected = true
  kit = new FakeWalletKit()
  proposer = new FakeProposer()
  history = new History(OWNER)
  controller = newController()
  await controller.start()
})

afterEach(async () => {
  await controller.stop()
  vi.unstubAllGlobals()
})

/** A dApp connects with Digital Asset's dApp SDK, and the owner offers PARTY. Returns the session topic. */
async function connect(): Promise<string> {
  const id = await kit.propose(SDK_NAMESPACES)
  await controller.approveConnection(id, PARTY, 'canton:devnet')
  return kit.sessions()[0].topic
}

describe('connections', () => {
  test('offers the chosen party as the one account, and adds the txChanged event', async () => {
    const id = await kit.propose(SDK_NAMESPACES, {
      verifyContext: { verified: { origin: DAPP.url, validation: 'VALID' } },
    })
    const [proposal] = controller.getState().proposals
    expect(proposal).toMatchObject({ id, dapp: DAPP, defaultChain: 'canton:devnet', verified: { validation: 'VALID' } })
    expect(proposal.ask.unsupportedMethods).toEqual(['canton_signMessage'])

    await controller.approveConnection(id, PARTY, 'canton:devnet')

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

  test('refuses a dApp that also requires another namespace, and says why', async () => {
    const id = await kit.propose({
      ...SDK_NAMESPACES,
      eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'] },
    })

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5104, message: 'Unsupported namespace key.' } }])
    expect(controller.getState().proposals).toEqual([])
    expect(controller.getState().notice).toContain('also requires eip155')
    expect(history.list()[0]).toMatchObject({ status: 'connection refused' })
  })

  test("sends the owner's rejection with WalletConnect's code", async () => {
    const id = await kit.propose(SDK_NAMESPACES)
    await controller.rejectConnection(id)

    expect(kit.rejectedProposals).toEqual([{ id, reason: { code: 5000, message: 'User rejected.' } }])
    expect(history.list()[0]).toMatchObject({ status: 'connection rejected' })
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
    // The wallet's gateway reads contracts only for the wallet's own party.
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
})

test('stays off when another tab of the same owner runs WalletConnect', async () => {
  const started = vi.fn(async () => kit)
  const other = newController({ lockTab: async () => null, startWalletKit: started })
  await other.start()

  expect(other.getState().status).toBe('other tab')
  expect(started).not.toHaveBeenCalled()
})
