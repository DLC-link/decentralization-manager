import { describe, expect, test } from 'vitest'

import { SDK_NAMESPACES } from '../test/dappSdk'
import {
  MAX_ANSWER_CHARS,
  accountOf,
  checkAnswerSize,
  defaultChain,
  localAnswer,
  methodKind,
  partyOfAccount,
  readConnectionAsk,
  sessionAccount,
  sessionNamespaces,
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

describe('methods', () => {
  test('sort reads, transactions and the rest', () => {
    expect(methodKind('canton_ledgerApi')).toBe('read')
    expect(methodKind('canton_prepareSignExecute')).toBe('transaction')
    expect(methodKind('canton_prepareExecuteAndWait')).toBe('transaction')
    expect(methodKind('canton_signMessage')).toBe('unsupported')
    expect(methodKind('eth_sendTransaction')).toBe('unsupported')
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
  })
})
