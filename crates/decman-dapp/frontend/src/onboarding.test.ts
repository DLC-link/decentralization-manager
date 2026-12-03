// The owners' signatures on a party proposal, through the dApp's own modules.
// Only the browser, the wallet extension and the participants' HTTP are
// fakes. The Rust checks run in WebAssembly.
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import { isValidSignature, type PartyProposal } from './checks'
import { shortHex } from './format'
import { toHex } from './mock/keys'
import { getState, resetState, update, type Wallet } from './mock/store'
import { createExtensionWallet, createProposal, createWallet, signProposal, verifiedOwners } from './onboarding'
import { FakeNetwork, FakeParticipant, fakeFetch } from './test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, memoryStorage, newAccount } from './test/fakeWalletExtension'
import { findWalletExtension } from './walletExtension'
import init from './wasm/decman_dapp'
import wasm from './wasm/decman_dapp_bg.wasm?url&inline'

const ALICE_URL = 'http://localhost/participants/app-provider'
const BOB_URL = 'http://localhost/participants/app-user'

let win: FakeWindow

beforeAll(async () => {
  await init({ module_or_path: wasm })
})

beforeEach(() => {
  win = new FakeWindow()
  vi.stubGlobal('window', win)
  vi.stubGlobal('localStorage', memoryStorage())
  const network = new FakeNetwork()
  vi.stubGlobal(
    'fetch',
    fakeFetch({
      [ALICE_URL]: new FakeParticipant(network, `app-provider::1220${'a1'.repeat(32)}`),
      [BOB_URL]: new FakeParticipant(network, `app-user::1220${'b2'.repeat(32)}`),
    }),
  )
  resetState()
})

afterEach(() => {
  vi.unstubAllGlobals()
})

function wallet(name: string): Wallet {
  const found = getState().wallets.find((w) => w.name === name)
  if (!found) throw new Error(`No wallet named ${name}.`)
  return found
}

/** Alice keeps a browser key. Bob's key is in the fake wallet extension. */
async function owners() {
  const fake = new FakeWalletExtension(win, 'test-wallet', 'Test Wallet', await newAccount())
  const extension = await findWalletExtension('test-wallet')
  if (!extension) throw new Error('The fake wallet extension did not announce itself.')
  await Promise.all([
    createWallet('Alice', ALICE_URL, 'token'),
    createExtensionWallet('Bob', BOB_URL, 'token', extension),
  ])
  const alice = wallet('Alice')
  const bob = wallet('Bob')
  const proposal: PartyProposal = {
    partyHint: 'treasury',
    owners: [alice, bob].map((w) => ({ publicKey: w.publicKey, participant: w.participant.participantId })),
    signingThreshold: 2,
    namespaceThreshold: 2,
    confirmationThreshold: 1,
    covalidators: [],
  }
  return { fake, alice, bob, proposal }
}

/** The single stored proposal and the owners whose signature verifies. */
function stored() {
  const [proposal] = getState().proposals
  return { proposal, verified: verifiedOwners(proposal.plan, proposal.onboarding, proposal.signatures) }
}

describe('owner signatures', { timeout: 20_000 }, () => {
  test('connecting a wallet extension stores its key and no private key', async () => {
    const { fake, bob } = await owners()

    expect(bob).toMatchObject({ kind: 'extension', providerId: 'test-wallet', providerName: 'Test Wallet' })
    expect(bob).not.toHaveProperty('privateKeyJwk')
    expect(bob.publicKey).toBe(toHex(fake.account.publicKey))
  })

  test('a wallet extension signs the transactions, and the browser checks the signature', async () => {
    const { fake, alice, bob, proposal } = await owners()
    await createProposal(proposal, alice, [])

    await signProposal(stored().proposal.id, bob)

    const { proposal: signed, verified } = stored()
    expect(fake.requests.at(-1)).toEqual({
      method: 'signMessage',
      params: {
        message: signed.onboarding.transactions.map((t) => t.transaction),
        messageType: 'canton-topology-transactions',
      },
    })
    const signature = signed.signatures.find((s) => s.publicKey === bob.publicKey)?.signature ?? ''
    expect(isValidSignature(bob.publicKey, signed.onboarding.combinedHash, signature)).toBe(true)
    expect(verified).toEqual(new Set([alice.publicKey, bob.publicKey]))
  })

  test('a wallet extension can propose and sign as the proposer', async () => {
    const { bob, proposal } = await owners()

    await createProposal(proposal, bob, [])

    expect(stored().verified).toEqual(new Set([bob.publicKey]))
  })

  test('a signature by another key is refused and not stored', async () => {
    const { fake, alice, bob, proposal } = await owners()
    await createProposal(proposal, alice, [])
    // The user selected another account in the wallet.
    fake.account = await newAccount()

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      `Test Wallet signed with another key. Select the account with key fingerprint ${shortHex(bob.namespace)} in Test Wallet and try again.`,
    )
    expect(fake.signatures).toHaveLength(1)
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a refusal in the wallet says the owner refused to sign', async () => {
    const { fake, alice, bob, proposal } = await owners()
    await createProposal(proposal, alice, [])
    fake.refuse.add('signMessage')

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow('Bob refused to sign in Test Wallet.')
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a wallet without the topology message type is refused before it signs', async () => {
    const { fake, alice, bob, proposal } = await owners()
    await createProposal(proposal, alice, [])
    fake.supportedMessageTypes = []

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      'Test Wallet cannot sign topology transactions. It must support the canton-topology-transactions message type.',
    )
    expect(fake.requests.map((r) => r.method)).not.toContain('signMessage')
  })

  test('a site that is no longer connected connects again before it signs', async () => {
    const { fake, alice, bob, proposal } = await owners()
    await createProposal(proposal, alice, [])
    fake.connected = false
    const before = fake.requests.length

    await signProposal(stored().proposal.id, bob)

    expect(fake.requests.slice(before).map((r) => r.method)).toEqual(['status', 'connect', 'signMessage'])
    expect(stored().verified.has(bob.publicKey)).toBe(true)
  })

  test('a wallet saved before wallet extensions signs with its browser key', async () => {
    const { bob, proposal } = await owners()
    // Records from before this change have no kind.
    update((s) => ({
      ...s,
      wallets: s.wallets.map((w) => {
        if (w.kind !== 'browserKey') return w
        const { kind, ...legacy } = w
        return legacy
      }),
    }))
    const alice = wallet('Alice')
    expect(alice).not.toHaveProperty('kind')

    await createProposal(proposal, alice, [])

    expect(stored().verified).toEqual(new Set([alice.publicKey]))
    expect(bob.kind).toBe('extension')
  })

  test('an account whose key is already saved is refused', async () => {
    const { fake } = await owners()
    const extension = await findWalletExtension(fake.id)
    if (!extension) throw new Error('The fake wallet extension did not announce itself.')

    await expect(createExtensionWallet('Carol', ALICE_URL, 'token', extension)).rejects.toThrow(
      'Bob already holds this key. Select another account in Test Wallet.',
    )
    expect(getState().wallets).toHaveLength(2)
  })
})
