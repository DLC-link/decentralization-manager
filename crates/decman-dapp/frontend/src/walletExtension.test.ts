import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { toHex } from './mock/keys'
import { FakeWalletExtension, FakeWindow, ORIGIN, newAccount } from './test/fakeWalletExtension'
import {
  WALLET_ERROR,
  WalletExtensionError,
  connectWallet,
  discoverWalletExtensions,
  findWalletExtension,
  primaryAccountKey,
  signTopologyTransactions,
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

  test("reads the account's key as hex", async () => {
    const { fake, extension } = await connected()
    await connectWallet(extension)

    expect(await primaryAccountKey(extension)).toBe(toHex(fake.account.publicKey))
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
