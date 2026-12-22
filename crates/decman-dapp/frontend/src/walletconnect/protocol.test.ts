import { describe, expect, test } from 'vitest'

import { SDK_NAMESPACES } from '../test/dappSdk'
import {
  MAX_ANSWER_CHARS,
  RPC_ERROR,
  RpcError,
  accountOf,
  checkAnswerSize,
  defaultChain,
  localAnswer,
  methodKind,
  partyOfAccount,
  readConnectionAsk,
  sessionAccount,
  sessionNamespaces,
  unsupportedReason,
  type ProposedNamespace,
} from './protocol'

const PARTY = `shared::1220${'5e'.repeat(32)}`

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
  test("read the dApp SDK's namespace and mark the methods the dApp refuses", () => {
    const ask = readConnectionAsk(SDK_NAMESPACES, undefined)
    expect(ask).toMatchObject({ chains: ['canton:devnet'], unsupportedMethods: ['canton_signMessage'], refusal: null })
    expect(sessionNamespaces(ask, 'canton:devnet', PARTY).canton.events).toEqual([
      'accountsChanged',
      'statusChanged',
      'txChanged',
    ])
  })

  // The dApp requires canton:devnet and would also take canton:mainnet.
  const MIXED: [Record<string, ProposedNamespace>, Record<string, ProposedNamespace>] = [
    { 'canton:devnet': { methods: ['canton_status'] } },
    { canton: { chains: ['canton:mainnet'], methods: ['canton_ledgerApi'] }, eip155: { chains: ['eip155:1'] } },
  ]

  test('read chains named as namespace keys and in optional namespaces', () => {
    const ask = readConnectionAsk(...MIXED)
    expect(ask).toMatchObject({
      chains: ['canton:devnet', 'canton:mainnet'],
      methods: ['canton_status', 'canton_ledgerApi'],
      refusal: null,
    })
    expect(defaultChain(ask, { 'canton:devnet': {} })).toBe('canton:devnet')
  })

  test('refuse a dApp that requires another namespace, no Canton chain, or several at once', () => {
    expect(readConnectionAsk({ ...SDK_NAMESPACES, eip155: { chains: ['eip155:1'] } }, undefined).refusal).toContain(
      'eip155',
    )
    expect(readConnectionAsk({ canton: { methods: ['canton_status'] } }, undefined).refusal).toContain(
      'no Canton network',
    )
    expect(readConnectionAsk({ canton: { chains: ['canton:devnet', 'canton:mainnet'] } }, undefined).refusal).toContain(
      'several Canton networks',
    )
  })

  test('refuse a dApp that requires several Canton networks named as namespace keys', () => {
    const ask = readConnectionAsk({ 'canton:devnet': {}, 'canton:mainnet': {} }, undefined)
    expect(ask.refusal).toBe(
      'The dApp requires several Canton networks at once: canton:devnet, canton:mainnet. A party lives on one.',
    )
  })

  test('count a required network once when the dApp names it twice', () => {
    const ask = readConnectionAsk(
      { canton: { chains: ['canton:devnet'] }, 'canton:devnet': { methods: ['canton_status'] } },
      { canton: { chains: ['canton:devnet'] } },
    )
    expect(ask).toMatchObject({ chains: ['canton:devnet'], choices: ['canton:devnet'], refusal: null })
  })

  test('ignore a chain of another namespace listed under canton', () => {
    const ask = readConnectionAsk({ canton: { chains: ['eip155:1'], methods: ['canton_status'] } }, undefined)
    expect(ask.chains).toEqual([])
    expect(ask.refusal).toBe('The dApp asks for no Canton network.')
  })

  test("keep another namespace's methods and events out of the session", () => {
    const ask = readConnectionAsk(SDK_NAMESPACES, {
      eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'], events: ['chainChanged'] },
    })
    expect(ask.refusal).toBeNull()
    expect(ask.methods).not.toContain('eth_sendTransaction')
    expect(ask.unsupportedMethods).toEqual(['canton_signMessage'])
    const session = sessionNamespaces(ask, 'canton:devnet', PARTY)
    expect(Object.keys(session)).toEqual(['canton'])
    expect(session.canton.events).not.toContain('chainChanged')
  })

  test('list every method the dApp asked for, refused ones too, and txChanged once', () => {
    const required = {
      canton: { chains: ['canton:devnet'], methods: ['canton_status', 'canton_signMessage'], events: ['txChanged'] },
    }
    const ask = readConnectionAsk(required, undefined)
    const session = sessionNamespaces(ask, 'canton:devnet', PARTY).canton
    expect(session.methods).toEqual(['canton_status', 'canton_signMessage'])
    expect(session.events).toEqual(['txChanged'])
  })

  test('offer the first network asked for when the dApp requires none', () => {
    const optional = { 'canton:testnet': {}, canton: { chains: ['canton:mainnet'] } }
    const ask = readConnectionAsk(undefined, optional)
    expect(defaultChain(ask, undefined)).toBe('canton:testnet')
    expect(ask.choices).toContain(defaultChain(ask, undefined))
  })

  test('approve only a chain that the dApp asked for', () => {
    const ask = readConnectionAsk(SDK_NAMESPACES, undefined)
    expect(() => sessionNamespaces(ask, 'canton:mainnet', PARTY)).toThrow('did not ask for canton:mainnet')
  })

  test('approve only the required chain, never an optional one in its place', () => {
    const ask = readConnectionAsk(...MIXED)
    expect(ask.choices).toEqual(['canton:devnet'])
    expect(() => sessionNamespaces(ask, 'canton:mainnet', PARTY)).toThrow('The dApp requires canton:devnet.')
    expect(sessionNamespaces(ask, 'canton:devnet', PARTY).canton).toMatchObject({
      chains: ['canton:devnet'],
      accounts: [accountOf('canton:devnet', PARTY)],
    })
  })

  test('approve any chain that the dApp asks for when it requires none', () => {
    const ask = readConnectionAsk(undefined, { canton: { chains: ['canton:devnet', 'canton:mainnet'] } })
    expect(ask).toMatchObject({ choices: ['canton:devnet', 'canton:mainnet'], refusal: null })
    expect(sessionNamespaces(ask, 'canton:mainnet', PARTY).canton.accounts).toEqual([
      accountOf('canton:mainnet', PARTY),
    ])
    expect(sessionNamespaces(ask, 'canton:devnet', PARTY).canton.chains).toEqual(['canton:devnet'])
  })
})

describe('untrusted proposals', () => {
  test('read a malformed proposal without throwing, and keep only its strings', () => {
    expect(readConnectionAsk({ canton: null }, undefined).refusal).toBe('The dApp asks for no Canton network.')
    expect(readConnectionAsk('canton', [SDK_NAMESPACES]).refusal).toBe('The dApp asks for no Canton network.')
    expect(readConnectionAsk({ canton: 'x', 'canton:devnet': 7 }, null).chains).toEqual([])
    expect(readConnectionAsk({ canton: { chains: 'canton:devnet' } }, undefined).chains).toEqual([])
    const ask = readConnectionAsk(undefined, {
      canton: {
        chains: [7, 'canton:devnet', null],
        methods: [{}, 'canton_status', 5, ['canton_ledgerApi']],
        events: [null, 'txChanged', { a: 1 }],
      },
    })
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
    )
    expect(ask.methods).toEqual(['canton_status', longest])
    expect(ask.unsupportedMethods).toEqual([longest])
    expect(ask.events).toEqual(['txChanged'])
  })

  test('cap the dApp text that a reason repeats', () => {
    const method = `canton_${'x'.repeat(10_000)}`
    expect(unsupportedReason(method)).toBe(`The DecMan dApp does not support ${method.slice(0, 100)}….`)
    const ask = readConnectionAsk({ ...SDK_NAMESPACES, [`eip155${'x'.repeat(10_000)}`]: {} }, undefined)
    expect(ask.refusal?.length).toBeLessThan(200)
    expect(ask.refusal).toMatch(/^The dApp also requires eip155x+…\. The DecMan dApp offers only a Canton party\.$/u)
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
    })
    expect(ask.chains).toEqual(['canton:devnet', 'canton:my-net_1', longest])
    expect(readConnectionAsk({ 'canton:': {} }, undefined).refusal).toBe('The dApp asks for no Canton network.')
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

  test('answer status and network without the ledger, and without any token', () => {
    const status = localAnswer('canton_status', PARTY, 'canton:devnet', 'https://decman.example')
    expect(status).toEqual({
      provider: { id: 'decman-dapp', providerType: 'remote', url: 'https://decman.example' },
      connection: { isConnected: true, isNetworkConnected: true },
      network: { networkId: 'canton:devnet' },
    })
    expect(localAnswer('canton_ledgerApi', PARTY, 'canton:devnet', '')).toBeUndefined()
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
  const DEVNET = 'canton:devnet'
  const MAINNET = 'canton:mainnet'

  test.each<[string, Record<string, ProposedNamespace>, Record<string, ProposedNamespace>]>([
    ['required list, optional list', { canton: { chains: [DEVNET] } }, { canton: { chains: [MAINNET] } }],
    ['required list, optional key', { canton: { chains: [DEVNET] } }, { [MAINNET]: {} }],
    ['required key, optional key', { [DEVNET]: {} }, { [MAINNET]: {} }],
    ['required key, optional list first', { [DEVNET]: {} }, { canton: { chains: [MAINNET, DEVNET] } }],
  ])('an optional network never replaces the required one (%s)', (_shape, required, optional) => {
    const ask = readConnectionAsk(required, optional)
    expect(ask.refusal).toBeNull()
    expect(ask.choices).toEqual([DEVNET])
    expect(defaultChain(ask, required)).toBe(DEVNET)
    expect(() => sessionNamespaces(ask, MAINNET, PARTY)).toThrow(RegExp(`requires ${DEVNET}\.`))
    const session = sessionNamespaces(ask, DEVNET, PARTY)
    expect(session.canton.chains).toEqual([DEVNET])
    expect(session.canton.accounts).toEqual([`${DEVNET}:${encodeURIComponent(PARTY)}`])
  })

  test('a dApp that requires no network gets any network it asks for and no other', () => {
    const ask = readConnectionAsk(undefined, { canton: { chains: [DEVNET, 'canton:testnet'] } })
    expect(ask.refusal).toBeNull()
    for (const chain of [DEVNET, 'canton:testnet']) {
      const session = sessionNamespaces(ask, chain, PARTY).canton
      expect(session.chains).toEqual([chain])
      expect(session.accounts).toHaveLength(1)
      expect(sessionAccount({ canton: session })).toEqual({ chain, party: PARTY })
    }
    expect(() => sessionNamespaces(ask, MAINNET, PARTY)).toThrow(`did not ask for ${MAINNET}`)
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
