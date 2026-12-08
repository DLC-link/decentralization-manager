import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { toHex } from './format'
import { FakeNetwork, FakeParticipant, LedgerRefusal } from './test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, ORIGIN, newAccount } from './test/fakeWalletExtension'
import {
  WALLET_ERROR,
  WalletExtensionError,
  connectWallet,
  discoverWalletExtensions,
  findWalletExtension,
  primaryAccount,
  signTopologyTransactions,
  walletLedgerApi,
  walletRequest,
  walletStatus,
} from './walletExtension'

let win: FakeWindow

beforeEach(() => {
  win = new FakeWindow()
  vi.stubGlobal('window', win)
})

afterEach(() => {
  vi.unstubAllGlobals()
})

async function connected(id = 'wallet-a', name = 'Wallet A') {
  const fake = new FakeWalletExtension(win, id, name, await newAccount())
  const extension = await findWalletExtension(id)
  if (!extension) throw new Error(`${name} did not announce itself.`)
  return { fake, extension }
}

describe('discovery', () => {
  test('lists each wallet extension that announces itself', async () => {
    new FakeWalletExtension(win, 'wallet-a', 'Wallet A', await newAccount())
    new FakeWalletExtension(win, 'wallet-b', 'Wallet B', await newAccount())
    // An answer without a target cannot receive requests.
    win.addEventListener('canton:requestProvider', () => {
      win.dispatchEvent(new CustomEvent('canton:announceProvider', { detail: { id: 'broken', name: 'Broken' } }))
    })

    expect(await discoverWalletExtensions()).toEqual([
      { id: 'wallet-a', name: 'Wallet A', target: 'wallet-a' },
      { id: 'wallet-b', name: 'Wallet B', target: 'wallet-b' },
    ])
  })

  test('finds nothing when no wallet extension answers', async () => {
    expect(await discoverWalletExtensions()).toEqual([])
    expect(await findWalletExtension('wallet-a')).toBeNull()
  })
})

describe('requests', () => {
  test('matches each answer to its request by id', async () => {
    const { fake, extension } = await connected()
    fake.connected = true
    fake.delayMs.status = 50

    const status = walletRequest(extension, 'status')
    const account = walletRequest(extension, 'getPrimaryAccount')
    // Neither an event nor an answer to another request settles a request.
    fake.emit('accountsChanged', [])
    win.postMessage({ type: 'SPLICE_WALLET_RESPONSE', response: { jsonrpc: '2.0', id: 'other', result: {} } }, ORIGIN)

    await expect(status).resolves.toMatchObject({ provider: { id: 'wallet-a' } })
    await expect(account).resolves.toMatchObject({ partyId: expect.stringMatching(/^owner::/) })
    expect(fake.answered).toEqual(['getPrimaryAccount', 'status'])
  })

  test('sends a request only to its own wallet extension', async () => {
    const a = await connected('wallet-a', 'Wallet A')
    const b = await connected('wallet-b', 'Wallet B')

    await walletStatus(b.extension)

    expect(a.fake.requests).toEqual([])
    expect(b.fake.requests).toEqual([{ method: 'status' }])
  })

  test('reports a refusal with code 4001', async () => {
    const { fake, extension } = await connected()
    fake.refuse.add('connect')

    const refusal = connectWallet(extension)

    await expect(refusal).rejects.toBeInstanceOf(WalletExtensionError)
    await expect(refusal).rejects.toMatchObject({ code: WALLET_ERROR.userRejected })
    expect(fake.connected).toBe(false)
  })

  test('reads the connection and the message types from status', async () => {
    const { fake, extension } = await connected()
    fake.supportedMessageTypes = []

    expect(await walletStatus(extension)).toEqual({ isConnected: false, supportedMessageTypes: [] })
    await connectWallet(extension)
    fake.supportedMessageTypes = ['canton-topology-transactions']
    expect(await walletStatus(extension)).toEqual({
      isConnected: true,
      supportedMessageTypes: ['canton-topology-transactions'],
    })
  })

  test("reads the account's party and its key as hex", async () => {
    const { fake, extension } = await connected()
    await connectWallet(extension)

    expect(await primaryAccount(extension)).toEqual({
      partyId: fake.account.partyId,
      publicKey: toHex(fake.account.publicKey),
    })
  })

  test('sends the transactions with the message type and returns the signature as hex', async () => {
    const { fake, extension } = await connected()
    await connectWallet(extension)
    const transactions = [btoa('first transaction'), btoa('second transaction')]

    const signature = await signTopologyTransactions(extension, transactions)

    expect(fake.requests.at(-1)).toEqual({
      method: 'signMessage',
      params: { message: transactions, messageType: 'canton-topology-transactions' },
    })
    expect(signature).toBe(toHex(fake.signatures[0]))
    expect(signature).toMatch(/^[0-9a-f]{128}$/)
  })
})

describe('ledger API', () => {
  async function withNode() {
    const { fake, extension } = await connected()
    fake.node = new FakeParticipant(new FakeNetwork(), 'node-a::1220aa')
    await connectWallet(extension)
    return { fake, node: fake.node, extension }
  }

  test("sends a call to the wallet's node and returns the node's answer", async () => {
    const { fake, extension } = await withNode()

    expect(await walletLedgerApi(extension, 'GET', '/v2/parties/participant-id')).toEqual({
      participantId: 'node-a::1220aa',
    })
    expect(fake.requests.at(-1)).toEqual({
      method: 'ledgerApi',
      params: { requestMethod: 'get', resource: '/v2/parties/participant-id' },
    })
  })

  test('sends a body as an object', async () => {
    const { fake, node, extension } = await withNode()
    const body = { synchronizer: 'global-domain::1220ab', onboardingTransactions: [] }

    await walletLedgerApi(extension, 'POST', '/v2/parties/external/allocate', body)

    expect(fake.requests.at(-1)).toEqual({
      method: 'ledgerApi',
      params: { requestMethod: 'post', resource: '/v2/parties/external/allocate', body },
    })
    expect(node.requests.at(-1)).toEqual({ method: 'POST', path: '/v2/parties/external/allocate', body })
  })

  test("keeps the participant's answer of a refusal as the error's data", async () => {
    const { node, extension } = await withNode()
    const answer = { code: 'INVALID_ARGUMENT', cause: 'The submitted request has invalid arguments.' }
    node.allocateRefusals.push(new LedgerRefusal(400, answer))

    const refusal = walletLedgerApi(extension, 'POST', '/v2/parties/external/allocate', {})

    await expect(refusal).rejects.toBeInstanceOf(WalletExtensionError)
    await expect(refusal).rejects.toMatchObject({ code: -32602, data: answer })
  })
})
