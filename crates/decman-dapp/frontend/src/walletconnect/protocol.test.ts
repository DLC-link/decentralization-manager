import { describe, expect, test } from 'vitest'

import { SDK_NAMESPACES, SDK_PROPOSAL } from '../test/dappSdk'
import {
  MAX_ANSWER_CHARS,
  RPC_ERROR,
  RpcError,
  SESSION_ERROR,
  accountOf,
  checkAnswerSize,
  localAnswer,
  methodKind,
  partyOfAccount,
  peerMetadata,
  readConnectionAsk,
  sessionAccount,
  sessionNamespaces,
  unsupportedReason,
  type ProposedNamespace,
} from './protocol'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const [DEVNET, MAINNET, TESTNET] = ['canton:devnet', 'canton:mainnet', 'canton:testnet']

describe('accounts', () => {
  test('encode the party so that the account has three parts, as WalletConnect checks', () => {
    const account = accountOf('canton:devnet', PARTY)
    expect(account.split(':')).toHaveLength(3)
    expect(partyOfAccount(account)).toBe(PARTY)
    expect(sessionAccount({ canton: { accounts: [account] } })).toEqual({ chain: 'canton:devnet', party: PARTY })
  })

  test('read no party from another namespace or a malformed account', () => {
    expect(partyOfAccount('eip155:1:0xabc')).toBeNull()
    expect(partyOfAccount(`canton:devnet:${PARTY}`)).toBeNull()
    expect(partyOfAccount('canton:devnet:%E0%A4%A')).toBeNull()
  })

  test('read no party from an account with an empty network or party', () => {
    expect(partyOfAccount('canton::shared%3A%3A1220ab')).toBeNull()
    expect(partyOfAccount('canton:devnet:')).toBeNull()
    expect(partyOfAccount('canton:devnet')).toBeNull()
  })

  test('read no session account without a Canton account', () => {
    expect(sessionAccount({})).toBeNull()
    expect(sessionAccount({ canton: {} })).toBeNull()
    expect(sessionAccount({ canton: { accounts: [] } })).toBeNull()
    expect(sessionAccount({ eip155: { accounts: ['eip155:1:0xabc'] } })).toBeNull()
    expect(sessionAccount({ canton: { accounts: ['eip155:1:0xabc'] } })).toBeNull()
  })
})

describe('connection asks', () => {
  const [required, optional] = [SDK_PROPOSAL.requiredNamespaces, SDK_PROPOSAL.optionalNamespaces]

  test("read the dApp SDK's proposal as it arrives, and mark the methods the dApp refuses", () => {
    const ask = readConnectionAsk(required, optional, DEVNET)
    expect(ask).toMatchObject({
      chains: [DEVNET],
      chain: DEVNET,
      unsupportedMethods: ['canton_signMessage'],
      refusal: null,
    })
    expect(sessionNamespaces(ask, PARTY).canton).toEqual({
      chains: [DEVNET],
      accounts: [accountOf(DEVNET, PARTY)],
      methods: SDK_NAMESPACES.canton.methods,
      events: ['accountsChanged', 'statusChanged', 'txChanged'],
    })
  })

  test("refuse with 5100 a dApp that does not ask for the wallet's network", () => {
    const ask = readConnectionAsk(required, optional, MAINNET)
    expect(ask.refusal).toEqual({
      error: SESSION_ERROR.unsupportedChains,
      reason: "The dApp asks for canton:devnet. The party is on canton:mainnet, the network of the owner's wallet.",
    })
    expect(() => sessionNamespaces(ask, PARTY)).toThrow('The DecMan dApp refuses this connection.')
  })

  test("offer only the wallet's network when the dApp lists it among others", () => {
    const ask = readConnectionAsk({}, { canton: { chains: [DEVNET, MAINNET] }, [TESTNET]: {} }, MAINNET)
    expect(ask).toMatchObject({ chains: [DEVNET, MAINNET, TESTNET], chain: MAINNET, refusal: null })
    expect(sessionNamespaces(ask, PARTY).canton).toMatchObject({
      chains: [MAINNET],
      accounts: [accountOf(MAINNET, PARTY)],
    })
  })

  test("refuse a dApp that requires another network, even when it lists the wallet's as optional", () => {
    const [mixedRequired, mixedOptional] = [{ [DEVNET]: { methods: ['canton_status'] } }, { canton: { chains: [MAINNET] } }]
    expect(readConnectionAsk(mixedRequired, mixedOptional, MAINNET).refusal).toEqual({
      error: SESSION_ERROR.unsupportedChains,
      reason: "The dApp asks for canton:devnet. The party is on canton:mainnet, the network of the owner's wallet.",
    })
    const ask = readConnectionAsk(mixedRequired, mixedOptional, DEVNET)
    expect(ask).toMatchObject({ chains: [DEVNET, MAINNET], chain: DEVNET, refusal: null })
    expect(sessionNamespaces(ask, PARTY).canton.chains).toEqual([DEVNET])
  })

  test.each(['devnet', 'canton:', 'eip155:1', 'canton:testnet (no real funds)', ''])(
    'refuse with 5100 when the wallet names its network %j',
    (network) => {
      const ask = readConnectionAsk(required, optional, network)
      expect(ask.refusal).toMatchObject({
        error: SESSION_ERROR.unsupportedChains,
        reason: expect.stringContaining('which is not a Canton network id'),
      })
      expect(() => sessionNamespaces(ask, PARTY)).toThrow('not a Canton network id')
    },
  )

  test.each<[string, unknown, unknown, string]>([
    [
      'by its name, as current clients send it',
      {},
      { ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'] } },
      'eip155',
    ],
    ['by its chain', SDK_NAMESPACES, { 'eip155:1': { methods: ['eth_sendTransaction'] } }, 'eip155:1'],
  ])('approve only the Canton part of a dApp that lists another namespace as optional (%s)', (_shape, must, may, other) => {
    const ask = readConnectionAsk(must, may, DEVNET)
    expect(ask.refusal).toBeNull()
    expect(ask.ignoredNamespaces).toEqual([other])
    expect(ask.methods).not.toContain('eth_sendTransaction')
    expect(Object.keys(sessionNamespaces(ask, PARTY))).toEqual(['canton'])
  })

  test.each<[string, unknown, string]>([
    ['by its name', { ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'] } }, 'eip155'],
    ['by its chain', { ...SDK_NAMESPACES, 'eip155:1': { methods: ['eth_sendTransaction'] } }, 'eip155:1'],
  ])('refuse with 5104 a dApp that requires another namespace, as older clients send it (%s)', (_shape, must, other) => {
    const ask = readConnectionAsk(must, undefined, DEVNET)
    expect(ask.refusal).toEqual({
      error: SESSION_ERROR.unsupportedNamespace,
      reason: `The dApp requires ${other} as well. The DecMan dApp offers only a Canton party.`,
    })
    expect(ask.methods).not.toContain('eth_sendTransaction')
  })

  test.each<[string, Record<string, unknown>, Record<string, unknown>]>([
    ['a namespace that is not an object', { [MAINNET]: null }, { canton: { chains: [MAINNET] } }],
    ['chains that are not a list', { canton: { chains: MAINNET } }, { [MAINNET]: {} }],
    ['a canton namespace without chains', { canton: { methods: ['canton_status'] } }, { [MAINNET]: {} }],
  ])('refuse with 5100 a dApp that requires %s', (_shape, must, valid) => {
    const ask = readConnectionAsk(must, valid, MAINNET)
    expect(ask.refusal).toEqual({
      error: SESSION_ERROR.unsupportedChains,
      reason: expect.stringMatching(/^The dApp requires canton(:mainnet)? in a form that names no list of Canton networks\.$/u),
    })
    // The same entry as optional is only dropped.
    expect(readConnectionAsk(undefined, { ...must, ...valid }, MAINNET).refusal).toBeNull()
  })

  test('refuse with 5100 a dApp that asks for no Canton network', () => {
    for (const ask of [
      readConnectionAsk({}, { canton: { methods: ['canton_status'] } }, DEVNET),
      readConnectionAsk(undefined, { canton: { chains: ['eip155:1'], methods: ['canton_status'] } }, DEVNET),
    ]) {
      expect(ask.chains).toEqual([])
      expect(ask.refusal).toEqual({ error: SESSION_ERROR.unsupportedChains, reason: 'The dApp asks for no Canton network.' })
    }
  })

  test('refuse with 5100 a dApp that requires several Canton networks at once', () => {
    for (const must of [{ canton: { chains: [DEVNET, MAINNET] } }, { [DEVNET]: {}, [MAINNET]: {} }]) {
      expect(readConnectionAsk(must, undefined, DEVNET).refusal).toEqual({
        error: SESSION_ERROR.unsupportedChains,
        reason: 'The dApp requires several Canton networks at once: canton:devnet, canton:mainnet. A party lives on one.',
      })
    }
  })

  test('count a required network once when the dApp names it twice', () => {
    const ask = readConnectionAsk(
      { canton: { chains: [DEVNET] }, [DEVNET]: { methods: ['canton_status'] } },
      { canton: { chains: [DEVNET] } },
      DEVNET,
    )
    expect(ask).toMatchObject({ chains: [DEVNET], chain: DEVNET, refusal: null })
  })

  test('list every method the dApp asked for, refused ones too, and txChanged once', () => {
    const must = {
      canton: { chains: [DEVNET], methods: ['canton_status', 'canton_signMessage'], events: ['txChanged'] },
    }
    const session = sessionNamespaces(readConnectionAsk(must, undefined, DEVNET), PARTY).canton
    expect(session.methods).toEqual(['canton_status', 'canton_signMessage'])
    expect(session.events).toEqual(['txChanged'])
  })
})

describe("a dApp's metadata", () => {
  test('keep the metadata of a dApp that sends it as WalletConnect defines it', () => {
    const dapp = { name: 'Ping', description: 'Pings a party.', url: 'https://ping.example', icons: ['https://ping.example/i.png'] }
    expect(peerMetadata(dapp)).toEqual(dapp)
  })

  test('read wrong types as missing, and name a dApp without a name', () => {
    expect(peerMetadata(undefined)).toEqual({ name: 'Unknown dApp', description: '', url: '', icons: [] })
    expect(peerMetadata('Ping')).toEqual({ name: 'Unknown dApp', description: '', url: '', icons: [] })
    expect(peerMetadata({ name: {}, description: 7, url: ['https://a.example'], icons: 'https://a.example/i.png' })).toEqual(
      { name: 'Unknown dApp', description: '', url: '', icons: [] },
    )
  })

  test('cut long texts, and keep only web URLs and a few https icons', () => {
    const dapp = peerMetadata({
      name: 'n'.repeat(10_000),
      description: 'd'.repeat(100_000),
      url: 'javascript:alert(1)',
      icons: ['http://a.example/1.png', 'data:image/png;base64,AAAA', `https://a.example/${'x'.repeat(600)}`, {}, ...Array.from({ length: 5 }, (_, i) => `https://a.example/${i}.png`)],
    })
    expect(dapp.name).toHaveLength(100)
    expect(dapp.description).toHaveLength(300)
    expect(dapp.url).toBe('')
    expect(dapp.icons).toEqual(['https://a.example/0.png', 'https://a.example/1.png', 'https://a.example/2.png'])
    expect(peerMetadata({ name: 'A', url: `https://a.example/${'p'.repeat(1_000)}` }).url).toHaveLength(300)
  })
})

describe('untrusted proposals', () => {
  test('read a malformed proposal without throwing, and keep only its strings', () => {
    const noNetwork = 'The dApp asks for no Canton network.'
    expect(readConnectionAsk(undefined, { canton: null }, DEVNET).refusal?.reason).toBe(noNetwork)
    expect(readConnectionAsk('canton', [SDK_NAMESPACES], DEVNET).refusal?.reason).toBe(noNetwork)
    expect(readConnectionAsk({ canton: 'x', 'canton:devnet': 7 }, null, DEVNET).chains).toEqual([])
    expect(readConnectionAsk({ canton: { chains: 'canton:devnet' } }, undefined, DEVNET).chains).toEqual([])
    const ask = readConnectionAsk(undefined, {
      canton: {
        chains: [7, 'canton:devnet', null],
        methods: [{}, 'canton_status', 5, ['canton_ledgerApi']],
        events: [null, 'txChanged', { a: 1 }],
      },
    }, DEVNET)
    expect(ask).toMatchObject({
      chains: ['canton:devnet'],
      methods: ['canton_status'],
      events: ['txChanged'],
      unsupportedMethods: [],
      refusal: null,
    })
  })

  test('list only canton_ method names and event names of a sane length', () => {
    const longest = `canton_${'a'.repeat(64)}`
    const ask = readConnectionAsk(
      {
        canton: {
          chains: ['canton:devnet'],
          methods: ['canton_status', `${longest}a`, longest, 'canton_sign-message', 'canton_', 'canton_ledgerApi '],
          events: ['txChanged', 'a'.repeat(65), 'status changed', ''],
        },
      },
      undefined,
      DEVNET,
    )
    expect(ask.methods).toEqual(['canton_status', longest])
    expect(ask.unsupportedMethods).toEqual([longest])
    expect(ask.events).toEqual(['txChanged'])
  })

  test('cap the dApp text that a reason repeats', () => {
    const method = `canton_${'x'.repeat(10_000)}`
    expect(unsupportedReason(method)).toBe(`The DecMan dApp does not support ${method.slice(0, 100)}….`)
    const ask = readConnectionAsk({ ...SDK_NAMESPACES, [`eip155${'x'.repeat(10_000)}`]: {} }, undefined, DEVNET)
    expect(ask.refusal?.reason.length).toBeLessThan(200)
    expect(ask.refusal?.reason).toMatch(/^The dApp requires eip155x+… as well\. The DecMan dApp offers only a Canton party\.$/u)
    const many = Object.fromEntries(Array.from({ length: 1_000 }, (_, i) => [`ns${i}${'y'.repeat(1_000)}`, {}]))
    const ignored = readConnectionAsk(undefined, { ...SDK_NAMESPACES, ...many }, DEVNET).ignoredNamespaces
    expect(ignored).toHaveLength(10)
    expect(ignored.every((ns) => ns.length <= 101)).toBe(true)
    const wallet = readConnectionAsk({}, SDK_NAMESPACES, `canton:${'y'.repeat(10_000)}`)
    expect(wallet.refusal?.reason.length).toBeLessThan(200)
  })

  test('accept only a CAIP-2 chain id in the Canton namespace', () => {
    const longest = `canton:${'a'.repeat(32)}`
    const ask = readConnectionAsk(undefined, {
      canton: {
        chains: [
          'canton:',
          'canton:dev net',
          'canton:testnet (no real funds)',
          'canton:a:b',
          `${longest}a`,
          'canton:devnet',
          'canton:my-net_1',
          longest,
        ],
      },
      'canton:': {},
    }, DEVNET)
    expect(ask.chains).toEqual(['canton:devnet', 'canton:my-net_1', longest])
    expect(readConnectionAsk(undefined, { 'canton:': {} }, DEVNET).refusal?.reason).toBe(
      'The dApp asks for no Canton network.',
    )
  })

  test('refuse with 5100 a dApp that requires a malformed Canton chain, even with a valid optional one', () => {
    const optional = { canton: { chains: [MAINNET], methods: ['canton_status'] } }
    const ask = readConnectionAsk({ canton: { chains: ['canton:devnet!'], methods: ['canton_status'] } }, optional, MAINNET)
    expect(ask.refusal).toEqual({
      error: { code: 5100, message: 'Unsupported chains.' },
      reason: 'The dApp requires "canton:devnet!", which is not a Canton network id.',
    })
    expect(() => sessionNamespaces(ask, PARTY)).toThrow('which is not a Canton network id')

    // The same holds for a chain in a namespace key, and for a chain that is not text.
    expect(readConnectionAsk({ 'canton:': {} }, optional, MAINNET).refusal?.error.code).toBe(5100)
    expect(readConnectionAsk({ canton: { chains: [MAINNET, 7] } }, optional, MAINNET).refusal?.reason).toBe(
      'The dApp requires 7, which is not a Canton network id.',
    )
    expect(readConnectionAsk({ canton: { chains: ['eip155:1'] } }, undefined, MAINNET).refusal?.reason).toBe(
      'The dApp requires "eip155:1", which is not a Canton network id.',
    )
    // A malformed optional chain is only dropped.
    expect(readConnectionAsk(undefined, { canton: { chains: ['canton:devnet!', MAINNET] } }, MAINNET).refusal).toBeNull()
  })
})

describe('methods', () => {
  test('sort reads, transactions and the rest', () => {
    expect(methodKind('canton_ledgerApi')).toBe('read')
    expect(methodKind('canton_prepareSignExecute')).toBe('transaction')
    expect(methodKind('canton_prepareExecuteAndWait')).toBe('transaction')
    expect(methodKind('canton_signMessage')).toBe('unsupported')
    expect(methodKind('eth_sendTransaction')).toBe('unsupported')
  })

  test.each([
    ['canton_status', 'read'],
    ['canton_getActiveNetwork', 'read'],
    ['canton_listAccounts', 'read'],
    ['canton_getPrimaryAccount', 'read'],
    ['canton_ledgerApi', 'read'],
    ['canton_prepareSignExecute', 'transaction'],
    ['canton_prepareExecute', 'transaction'],
    ['canton_prepareExecuteAndWait', 'transaction'],
    ['canton_signMessage', 'unsupported'],
    ['canton_connect', 'unsupported'],
    ['CANTON_STATUS', 'unsupported'],
    ['status', 'unsupported'],
    ['', 'unsupported'],
  ])('sort %s as a %s', (method, kind) => {
    expect(methodKind(method)).toBe(kind)
  })

  test('say why the dApp refuses a method', () => {
    expect(unsupportedReason('canton_signMessage')).toBe(
      'A party with several owners has no single key, so the DecMan dApp cannot sign a message for it.',
    )
    expect(unsupportedReason('eth_sendTransaction')).toBe('The DecMan dApp does not support eth_sendTransaction.')
  })

  test('answer the network with the session chain', () => {
    expect(localAnswer('canton_getActiveNetwork', PARTY, 'canton:mainnet', '')).toEqual({ networkId: 'canton:mainnet' })
    expect(localAnswer('canton_prepareSignExecute', PARTY, 'canton:devnet', '')).toBeUndefined()
    expect(localAnswer('canton_signMessage', PARTY, 'canton:devnet', '')).toBeUndefined()
  })

  test('answer status with a user URL for the SDK, without the ledger, and without any token', () => {
    const status = localAnswer('canton_status', PARTY, 'canton:devnet', 'https://decman.example')
    expect(status).toEqual({
      provider: {
        id: 'decman-dapp',
        providerType: 'remote',
        url: 'https://decman.example',
        userUrl: 'https://decman.example',
      },
      connection: { isConnected: true, isNetworkConnected: true },
      network: { networkId: 'canton:devnet' },
    })
    expect(localAnswer('canton_ledgerApi', PARTY, 'canton:devnet', '')).toBeUndefined()
  })

  test("answer status with the network not connected while the owner's wallet is on another network", () => {
    expect(localAnswer('canton_status', PARTY, 'canton:devnet', 'https://decman.example', false)).toMatchObject({
      connection: {
        isConnected: true,
        isNetworkConnected: false,
        networkReason: "The owner's wallet is on another network now.",
      },
      network: { networkId: 'canton:devnet' },
    })
  })

  test('refuse an answer too large for the relay', () => {
    expect(() => checkAnswerSize('x'.repeat(MAX_ANSWER_CHARS))).toThrow('more than WalletConnect carries')
    expect(() => checkAnswerSize({ offset: 1 })).not.toThrow()
    expect(() => checkAnswerSize(undefined)).not.toThrow()
  })
})

// Gate A: tests written by the independent test auditor from the PR body,
// the design doc and the reviewer's finding on the network choice.
describe('Gate A: requirement checks', () => {
  test.each<[string, Record<string, ProposedNamespace>, Record<string, ProposedNamespace>]>([
    ['required list, optional list', { canton: { chains: [DEVNET] } }, { canton: { chains: [MAINNET] } }],
    ['required list, optional key', { canton: { chains: [DEVNET] } }, { [MAINNET]: {} }],
    ['required key, optional key', { [DEVNET]: {} }, { [MAINNET]: {} }],
    ['required key, optional list first', { [DEVNET]: {} }, { canton: { chains: [MAINNET, DEVNET] } }],
  ])('an optional network never replaces the required one (%s)', (_shape, required, optional) => {
    const ask = readConnectionAsk(required, optional, DEVNET)
    expect(ask.refusal).toBeNull()
    expect(ask.chain).toBe(DEVNET)
    const session = sessionNamespaces(ask, PARTY)
    expect(session.canton.chains).toEqual([DEVNET])
    expect(session.canton.accounts).toEqual([`${DEVNET}:${encodeURIComponent(PARTY)}`])
    const onMainnet = readConnectionAsk(required, optional, MAINNET)
    expect(onMainnet.refusal?.error).toEqual(SESSION_ERROR.unsupportedChains)
    expect(() => sessionNamespaces(onMainnet, PARTY)).toThrow(`The dApp asks for ${DEVNET}.`)
  })

  test("a dApp that requires no network gets the wallet's network if it asks for it, and no other", () => {
    const optional = { canton: { chains: [DEVNET, TESTNET] } }
    for (const chain of [DEVNET, TESTNET]) {
      const ask = readConnectionAsk(undefined, optional, chain)
      expect(ask.refusal).toBeNull()
      const session = sessionNamespaces(ask, PARTY).canton
      expect(session.chains).toEqual([chain])
      expect(session.accounts).toHaveLength(1)
      expect(sessionAccount({ canton: session })).toEqual({ chain, party: PARTY })
    }
    expect(() => sessionNamespaces(readConnectionAsk(undefined, optional, MAINNET), PARTY)).toThrow(
      `The party is on ${MAINNET}`,
    )
  })

  test("the party's account carries no single key, and signing a message is refused", () => {
    const account = {
      primary: true,
      partyId: PARTY,
      status: 'allocated',
      hint: 'shared',
      publicKey: '',
      namespace: `1220${'5e'.repeat(32)}`,
      networkId: MAINNET,
      signingProviderId: 'decman-dapp',
    }
    expect(localAnswer('canton_listAccounts', PARTY, MAINNET, '')).toEqual([account])
    expect(localAnswer('canton_getPrimaryAccount', PARTY, MAINNET, '')).toEqual(account)
    expect(methodKind('canton_signMessage')).toBe('unsupported')
    expect(unsupportedReason('canton_signMessage')).toContain('no single key')
  })

  test('an answer of exactly 90,000 characters passes, and one more character fails with -32603', () => {
    // JSON adds two quotes around a string.
    expect(() => checkAnswerSize('x'.repeat(MAX_ANSWER_CHARS - 2))).not.toThrow()
    let error: unknown
    try {
      checkAnswerSize('x'.repeat(MAX_ANSWER_CHARS - 1))
    } catch (caught) {
      error = caught
    }
    expect(error).toBeInstanceOf(RpcError)
    expect(error).toMatchObject({ code: RPC_ERROR.internal, message: expect.stringContaining('90001 characters') })
  })
})
