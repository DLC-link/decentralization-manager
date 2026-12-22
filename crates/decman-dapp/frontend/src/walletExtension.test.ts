import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import { activeProposalsRequest } from './checks'
import { toHex } from './format'
import { activeContracts, ledgerEnd, throughWallet } from './ledger'
import { FakeNetwork, FakeParticipant, LedgerRefusal } from './test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, ORIGIN, newAccount } from './test/fakeWalletExtension'
import {
  WALLET_ERROR,
  WalletExtensionError,
  activeNetwork,
  connectWallet,
  discoverWalletExtensions,
  findWalletExtension,
  primaryAccount,
  signTopologyTransactions,
  walletLedgerApi,
  walletPrepareExecuteAndWait,
  walletRequest,
  walletStatus,
} from './walletExtension'
import init from './wasm/decman_dapp'
import wasm from './wasm/decman_dapp_bg.wasm?url&inline'

let win: FakeWindow

beforeAll(async () => {
  await init({ module_or_path: wasm })
})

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

  test("reads the wallet's network id", async () => {
    const { fake, extension } = await connected()
    fake.networkId = 'canton:devnet'

    expect(await activeNetwork(extension)).toBe('canton:devnet')
  })

  test.each([undefined, '', 7])('refuses a network id of %s', async (networkId) => {
    const { fake, extension } = await connected()
    ;(fake as { networkId: unknown }).networkId = networkId

    await expect(activeNetwork(extension)).rejects.toThrow('The wallet sent no network id.')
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

async function withNode() {
  const { fake, extension } = await connected()
  fake.node = new FakeParticipant(new FakeNetwork(), 'node-a::1220aa')
  await connectWallet(extension)
  return { fake, node: fake.node, extension }
}

/** A signing request by `party`, with made-up keys and transactions that meet the contract's rules. */
const createFor = (party: string) => ({
  CreateCommand: {
    templateId: '#canton-signature-request:Signing.Request:SigningRequest',
    createArguments: {
      requester: party,
      requestId: 'request-1',
      signers: [party, 'other::1220ee'].map((signer, i) => ({
        key: {
          fingerprint: `1220${i}`,
          format: 'CRYPTO_KEY_FORMAT_DER_X509_SUBJECT_PUBLIC_KEY_INFO',
          keyData: 'AA==',
          keySpec: 'SIGNING_KEY_SPEC_EC_CURVE25519',
        },
        party: signer,
        participantId: 'node-a::1220aa',
        name: null,
      })),
      supervisor: null,
      partyId: 'treasury::1220ab',
      synchronizerId: 'global-domain::1220ab',
      description: null,
      payload: {
        tag: 'CreateParty',
        value: {
          partyHint: 'treasury',
          namespaceThreshold: '1',
          signingThreshold: '1',
          participantThreshold: '1',
          hosting: [{ participantId: 'node-a::1220aa', permission: 'Confirmation', role: 'OwnerParticipant' }],
          topologyTransactions: [{ transaction: 'AA==', hash: 'AA==' }],
          multiHash: 'AA==',
        },
      },
      completionRule: { threshold: '2', requiredKeys: [] },
      deadline: '2026-12-15T12:00:00.000Z',
      signatures: [],
      rejectedKeys: [],
      completedBy: null,
    },
  },
})

describe('commands', () => {
  test('sends one command with a new command id and no actAs, and returns the executed update', async () => {
    const { fake, extension } = await withNode()
    const command = createFor(fake.account.partyId)

    const first = await walletPrepareExecuteAndWait(extension, command)
    const second = await walletPrepareExecuteAndWait(extension, command)

    expect(fake.requests.filter((r) => r.method === 'prepareExecuteAndWait').map((r) => r.params)).toEqual([
      { commandId: first.commandId, commands: [command] },
      { commandId: second.commandId, commands: [command] },
    ])
    expect(first.commandId).not.toBe(second.commandId)
    expect(fake.executed.map((e) => e.command)).toEqual([command, command])
    expect(second).toEqual({ commandId: second.commandId, updateId: 'update-2', completionOffset: 2 })
  })

  test('an answer that does not confirm this command as executed is refused', async () => {
    const { fake, extension } = await withNode()
    const command = createFor(fake.account.partyId)
    const payload = { updateId: 'u', completionOffset: 1 }
    const otherCommand = { tx: { status: 'executed', commandId: 'other', payload } }

    for (const answer of [null, otherCommand]) {
      fake.executeAnswer = answer
      await expect(walletPrepareExecuteAndWait(extension, command)).rejects.toThrow(
        'The wallet did not confirm that the ledger executed the transaction.',
      )
    }
    fake.refuse.add('prepareExecuteAndWait')
    const refusal = walletPrepareExecuteAndWait(extension, command)
    await expect(refusal).rejects.toMatchObject({ code: WALLET_ERROR.userRejected })
  })
})

describe('ledger API', () => {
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

  test("reads the ledger end and the proposals that the wallet's own party sees", async () => {
    const { fake, node, extension } = await withNode()
    const party = fake.account.partyId
    await walletPrepareExecuteAndWait(extension, createFor(party))
    const route = throughWallet(extension)

    const request = activeProposalsRequest(party, await ledgerEnd(route))

    expect(request).toMatchObject({ activeAtOffset: 1 })
    const { contracts, possiblyTruncated } = await activeContracts(route, request)
    expect(possiblyTruncated).toBe(false)
    const createArgument = createFor(party).CreateCommand.createArguments
    expect(contracts).toMatchObject([{ contractEntry: { JsActiveContract: { createdEvent: { createArgument } } } }])
    expect(node.requests.at(-1)).toEqual({ method: 'POST', path: '/v2/state/active-contracts', body: request })
    await expect(activeContracts(route, activeProposalsRequest('eve::1220ee', 1))).rejects.toThrow(
      'The wallet does not allow this ledger read.',
    )
  })

  test("a read at the gateway's 100-contract limit says that it may leave contracts out", async () => {
    const { fake, node, extension } = await withNode()
    const party = fake.account.partyId
    const route = throughWallet(extension)
    const request = activeProposalsRequest(party, 1)
    const create = (count: number) =>
      Array.from({ length: count }, () => node.network.ledger.submit(party, createFor(party)))

    create(99)
    expect((await activeContracts(route, request)).possiblyTruncated).toBe(false)
    create(1)
    expect(await activeContracts(route, request)).toMatchObject({ contracts: { length: 100 }, possiblyTruncated: true })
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
