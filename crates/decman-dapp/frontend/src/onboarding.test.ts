// Party creation through the dApp's own modules, with each owner logged in
// with a wallet extension. Only the browser, the wallet extension and the
// participants' HTTP are fakes. The keys are real Ed25519 keys, and the Rust
// checks run in WebAssembly.
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

import {
  activeProposalsRequest,
  allocationRequests,
  createProposalCommand,
  isValidSignature,
  parseProposalContract,
  planParty,
  publicKeyNamespace,
  type PartyProposal,
} from './checks'
import { shortHex, toHex } from './format'
import {
  approveAsCovalidator,
  createProposal,
  hostOwnParties,
  hostStep,
  isUnconfirmed,
  proposalsOf,
  rejectProposal,
  partyHosted,
  selectAccountText,
  signProposal,
  submitToOwnNode,
  verifiedOwners,
} from './onboarding'
import { clearProposals, getProposals, type Proposal } from './proposalStore'
import { loadOwner, logIn, type Owner } from './session'
import { addCovalidator, clearCovalidators } from './settings'
import { checkOtherOwner, parseSigningInfo, signingInfoText } from './signingInfo'
import { FakeNetwork, FakeParticipant, LedgerRefusal, fakeFetch } from './test/fakeParticipants'
import { FakeWalletExtension, FakeWindow, memoryStorage, newAccount, type FakeAccount } from './test/fakeWalletExtension'
import { findWalletExtension } from './walletExtension'
import init from './wasm/decman_dapp'
import wasm from './wasm/decman_dapp_bg.wasm?url&inline'

const SV_URL = 'http://localhost/participants/sv'

type Who = 'alice' | 'bob'

let win: FakeWindow
let network: FakeNetwork
let nodes: Record<Who | 'sv', FakeParticipant>
let accounts: Record<Who, FakeAccount>
// One wallet extension for the whole browser, as in real life.
let wallet: FakeWalletExtension

beforeAll(async () => {
  await init({ module_or_path: wasm })
})

beforeEach(async () => {
  win = new FakeWindow()
  vi.stubGlobal('window', win)
  vi.stubGlobal('localStorage', memoryStorage())
  network = new FakeNetwork()
  nodes = {
    alice: new FakeParticipant(network, `alice-node::1220${'a1'.repeat(32)}`),
    bob: new FakeParticipant(network, `bob-node::1220${'b2'.repeat(32)}`),
    sv: new FakeParticipant(network, `sv::1220${'c3'.repeat(32)}`),
  }
  vi.stubGlobal('fetch', fakeFetch({ [SV_URL]: nodes.sv }))
  accounts = { alice: await newAccount('alice'), bob: await newAccount('bob') }
  wallet = new FakeWalletExtension(win, 'test-wallet', 'Test Wallet', accounts.alice)
  clearProposals()
  clearCovalidators()
})

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

/** Selects an account in the wallet. Each account's wallet reaches that owner's node. */
function select(who: Who): void {
  wallet.account = accounts[who]
  wallet.node = nodes[who]
}

const whoIs = (owner: Owner): Who => (owner.publicKey === toHex(accounts.alice.publicKey) ? 'alice' : 'bob')

/** Opens a new tab, with its own sessionStorage, and logs in there. */
async function logInTab(who: Who): Promise<Owner> {
  vi.stubGlobal('sessionStorage', memoryStorage())
  select(who)
  const extension = await findWalletExtension('test-wallet')
  if (!extension) throw new Error('The fake wallet extension did not announce itself.')
  return logIn(extension)
}

async function owners() {
  const alice = await logInTab('alice')
  const bob = await logInTab('bob')
  return { alice, bob }
}

/** `proposer` pastes the other owners' signing info and proposes a 2-of-2 party. */
async function propose(proposer: Owner, others: Owner[], covalidators: string[] = []) {
  const pasted = others.map((o) => parseSigningInfo(signingInfoText(o)))
  const proposal: PartyProposal = {
    partyHint: 'treasury',
    owners: [proposer, ...pasted].map((o) => ({
      partyId: o.partyId,
      publicKey: o.publicKey,
      participant: o.participantId,
    })),
    signingThreshold: 2,
    namespaceThreshold: 2,
    confirmationThreshold: 1,
    covalidators,
  }
  const plan = planParty(proposal)
  network.expect(plan.partyId, plan.hosts)
  select(whoIs(proposer))
  await createProposal(proposer, proposal)
  return plan
}

/** Alice proposes, and Bob signs in his own tab. Bob's account stays selected. */
async function signedByBoth(covalidators: string[] = []) {
  const { alice, bob } = await owners()
  const plan = await propose(alice, [bob], covalidators)
  select('bob')
  await signProposal(stored().proposal.id, bob)
  return { alice, bob, plan, id: stored().proposal.id }
}

/** The single stored proposal and the owners whose signature verifies. */
function stored(): { proposal: Proposal; verified: Set<string> } {
  const [proposal] = getProposals()
  return { proposal, verified: verifiedOwners(proposal.plan, proposal.onboarding, proposal.signatures) }
}

/** The allocate bodies that `node` received. */
const allocations = (node: FakeParticipant) =>
  node.requests.filter((r) => r.path === '/v2/parties/external/allocate').map((r) => r.body)

function expectedRequests(proposal: Proposal) {
  return allocationRequests(
    proposal.proposal,
    proposal.topologyVersion,
    proposal.synchronizerId,
    proposal.signatures.map(({ publicKey, signature }) => ({ publicKey, signature })),
  )
}

describe('login and signing info', { timeout: 20_000 }, () => {
  test('logging in reads the key and the node from the wallet, for this tab only', async () => {
    const alice = await logInTab('alice')

    const publicKey = toHex(accounts.alice.publicKey)
    expect(alice).toEqual({
      partyId: accounts.alice.partyId,
      publicKey,
      namespace: publicKeyNamespace(publicKey),
      participantId: nodes.alice.participantId,
      providerId: 'test-wallet',
      providerName: 'Test Wallet',
    })
    expect(wallet.requests).toEqual([
      { method: 'connect' },
      { method: 'getPrimaryAccount' },
      { method: 'ledgerApi', params: { requestMethod: 'get', resource: '/v2/parties/participant-id' } },
    ])
    expect(loadOwner()).toEqual(alice)
    vi.stubGlobal('sessionStorage', memoryStorage())
    expect(loadOwner()).toBeNull()
  })

  test('a refused connection logs nobody in', async () => {
    wallet.refuse.add('connect')

    await expect(logInTab('alice')).rejects.toThrow('The connection was refused in Test Wallet.')
    expect(loadOwner()).toBeNull()
  })

  test("an owner's copied signing info pastes into another owner's proposal", async () => {
    const { alice, bob } = await owners()

    const info = parseSigningInfo(signingInfoText(bob))

    expect(info).toEqual({ partyId: bob.partyId, publicKey: bob.publicKey, participantId: nodes.bob.participantId })
    expect(() => checkOtherOwner(alice, [], info)).not.toThrow()
    expect(() => checkOtherOwner(alice, [info], info)).toThrow(`${bob.partyId} is already an owner.`)
    expect(() => checkOtherOwner(alice, [info], { ...info, publicKey: alice.publicKey })).toThrow('This is your own')
    expect(() => checkOtherOwner(bob, [], info)).toThrow('This is your own signing info.')
    expect(() => parseSigningInfo('Bob')).toThrow('This is not signing info.')
    for (const partyId of ['bob', 'bob::', 'bob::foo::bar', 'bob:::1220b2', 'b ob::1220b2']) {
      expect(() => parseSigningInfo(JSON.stringify({ ...info, partyId }))).toThrow(
        'The party id in this signing info is not a party id.',
      )
    }
    expect(() => parseSigningInfo(JSON.stringify({ ...info, publicKey: 'ab' }))).toThrow(
      'The public key in this signing info is not a valid Ed25519 key.',
    )
  })
})

describe('owner signatures', { timeout: 20_000 }, () => {
  test("a proposal reaches the other owner's tab, which signs it in the wallet", async () => {
    const { alice, bob } = await owners()
    // Bob's tab holds its own copy of the store module. Only localStorage is shared.
    vi.resetModules()
    const bobsStore = await import('./proposalStore')
    const seen = vi.fn()
    const unsubscribe = bobsStore.subscribeProposals(seen)

    await propose(alice, [bob])
    expect(seen).not.toHaveBeenCalled()
    win.dispatchEvent(Object.assign(new Event('storage'), { key: 'decman-dapp-proposals-v2' }))

    expect(seen).toHaveBeenCalled()
    const [seenByBob] = bobsStore.getProposals()
    expect(seenByBob.proposal.owners.map((o) => o.partyId)).toEqual([alice.partyId, bob.partyId])
    unsubscribe()

    select('bob')
    await signProposal(seenByBob.id, bob)

    const { proposal, verified } = stored()
    expect(wallet.requests.at(-1)).toEqual({
      method: 'signMessage',
      params: {
        message: proposal.onboarding.transactions.map((t) => t.transaction),
        messageType: 'canton-topology-transactions',
      },
    })
    const signature = proposal.signatures.find((s) => s.publicKey === bob.publicKey)?.signature ?? ''
    expect(isValidSignature(bob.publicKey, proposal.onboarding.combinedHash, signature)).toBe(true)
    expect(verified).toEqual(new Set([alice.publicKey, bob.publicKey]))
  })

  test('proposing reads the synchronizer and the topology format through the wallet', async () => {
    const { alice, bob } = await owners()

    await propose(alice, [bob])

    expect(stored().verified).toEqual(new Set([alice.publicKey]))
    expect(stored().proposal.synchronizerId).toBe(network.synchronizerId)
    expect(nodes.alice.requests.map((r) => `${r.method} ${r.path}`)).toEqual([
      'GET /v2/parties/participant-id',
      'GET /v2/state/connected-synchronizers',
      'POST /v2/parties/external/generate-topology',
      'GET /v2/parties/participant-id',
    ])
  })

  test("signing waits until the wallet has the owner's account selected", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    // Alice's account is still selected in the wallet.
    const before = wallet.requests.length

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      `Test Wallet has another account selected. Select the account with key fingerprint ${shortHex(bob.namespace)} in Test Wallet and try again.`,
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a proposal that names another node for the owner is refused before the wallet signs, and the owner can reject it', async () => {
    const { alice, bob } = await owners()
    // Alice pastes Bob's key with a node that is not his.
    const proposal: PartyProposal = {
      partyHint: 'treasury',
      owners: [
        { partyId: alice.partyId, publicKey: alice.publicKey, participant: alice.participantId },
        { partyId: bob.partyId, publicKey: bob.publicKey, participant: nodes.sv.participantId },
      ],
      signingThreshold: 2,
      namespaceThreshold: 2,
      confirmationThreshold: 1,
      covalidators: [],
    }
    select('alice')
    await createProposal(alice, proposal)
    const { id } = stored().proposal
    select('bob')
    const before = wallet.requests.length

    await expect(signProposal(id, bob)).rejects.toThrow(
      `The proposal names ${nodes.sv.participantId} as your node, but your node is ${nodes.bob.participantId}. Do not sign it. Reject it, or ask the proposer to withdraw it.`,
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
    rejectProposal(id, bob)
    expect(stored().proposal.status).toBe('rejected')
  })

  test("a proposal that pairs the owner's key and node with another party is not the owner's to sign or reject", async () => {
    const { alice, bob } = await owners()
    // Alice pastes Bob's key and node with another party's id. Bob's wallet and login stay as they are.
    const proposal: PartyProposal = {
      partyHint: 'treasury',
      owners: [
        { partyId: alice.partyId, publicKey: alice.publicKey, participant: alice.participantId },
        { partyId: `carol::1220${'dd'.repeat(32)}`, publicKey: bob.publicKey, participant: bob.participantId },
      ],
      signingThreshold: 2,
      namespaceThreshold: 2,
      confirmationThreshold: 1,
      covalidators: [],
    }
    select('alice')
    await createProposal(alice, proposal)
    const { id } = stored().proposal
    select('bob')
    const before = wallet.requests.length

    expect(proposalsOf(getProposals(), bob)).toEqual([])
    await expect(signProposal(id, bob)).rejects.toThrow('You are not an owner of this party.')
    expect(() => rejectProposal(id, bob)).toThrow('You are not an owner of this party.')
    expect(wallet.requests.slice(before)).toEqual([])
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
    expect(stored().proposal.status).toBe('open')
  })

  test("signing waits until the wallet reaches the node that the proposal names for the owner", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.node = nodes.sv
    const before = wallet.requests.length

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      `Your wallet's node is ${nodes.sv.participantId}, but the proposal names ${nodes.bob.participantId} as your node.`,
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test("signing waits while the wallet's account has the owner's key but another party", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.account = { ...accounts.bob, partyId: `other::1220${'dd'.repeat(32)}` }

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow('Test Wallet has another account selected.')
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a signature by another key is refused and not stored', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.signingAccount = accounts.alice

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      `Test Wallet signed with another key. ${selectAccountText(bob)}`,
    )
    expect(stored().proposal.signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a refusal in the wallet says the owner refused to sign', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.refuse.add('signMessage')

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow('You refused to sign in Test Wallet.')
    expect(stored().verified).toEqual(new Set([alice.publicKey]))
  })

  test('a wallet without the topology message type is refused before it signs', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.supportedMessageTypes = []
    const before = wallet.requests.length

    await expect(signProposal(stored().proposal.id, bob)).rejects.toThrow(
      'Test Wallet cannot sign topology transactions. It must support the canton-topology-transactions message type.',
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
  })

  test('a site that is no longer connected connects again before it signs', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.connected = false
    const before = wallet.requests.length

    await signProposal(stored().proposal.id, bob)

    expect(wallet.requests.slice(before).map((r) => r.method)).toEqual([
      'status',
      'connect',
      'getPrimaryAccount',
      'ledgerApi',
      'signMessage',
    ])
    expect(stored().verified.has(bob.publicKey)).toBe(true)
  })
})

describe('proposal contract', { timeout: 20_000 }, () => {
  test("a signed proposal's create command reads back as the same party, closing in 7 days", async () => {
    const { alice, bob } = await owners()
    const plan = await propose(alice, [bob])
    const { proposal, topologyVersion, synchronizerId, signatures } = stored().proposal
    const now = new Date('2026-12-08T12:00:00.000Z')

    const command = createProposalCommand(
      { proposal, topologyVersion, synchronizerId, initiator: alice.partyId, signature: signatures[0].signature },
      now,
    )

    const { createArguments } = command.CreateCommand as { createArguments: Record<string, unknown> }
    expect(createArguments.deadline).toBe('2026-12-15T12:00:00.000Z')
    const contract = parseProposalContract(createArguments)
    expect(contract).toMatchObject({ initiator: alice.partyId, topologyVersion, synchronizerId, completedBy: null })
    expect(planParty(contract.proposal)).toEqual(plan)
    expect(activeProposalsRequest(bob.partyId, 7)).toMatchObject({
      activeAtOffset: 7,
      eventFormat: { filtersByParty: { [bob.partyId]: {} }, verbose: true },
    })
  })
})

describe('hosting', { timeout: 20_000 }, () => {
  test("each owner's tab submits the party to its own node, once", async () => {
    const { alice, bob } = await signedByBoth()
    const { allocate } = expectedRequests(stored().proposal)

    // Bob's account is selected, so Alice's tab waits for hers.
    expect(await hostOwnParties(alice)).toBe(
      `Your node cannot take its part in your new parties yet. Test Wallet has another account selected. ${selectAccountText(alice)}`,
    )
    expect(allocations(nodes.alice)).toEqual([])
    expect(await hostOwnParties(bob)).toBeNull()
    expect(allocations(nodes.bob)).toEqual([allocate])
    expect(wallet.requests.at(-1)).toEqual({
      method: 'ledgerApi',
      params: { requestMethod: 'post', resource: '/v2/parties/external/allocate', body: allocate },
    })
    expect(hostStep(stored().proposal, nodes.bob.participantId)).toBe('submitted')
    await hostOwnParties(bob)
    expect(allocations(nodes.bob)).toHaveLength(1)

    select('alice')
    expect(await hostOwnParties(alice)).toBeNull()
    expect(allocations(nodes.alice)).toEqual([allocate])
    // Both nodes have consented, so each now reports the party.
    await hostOwnParties(alice)
    select('bob')
    await hostOwnParties(bob)

    const { proposal } = stored()
    expect(partyHosted(proposal)).toBe(true)
    expect(isUnconfirmed(proposal)).toBe(false)
    expect(proposal.hosts[nodes.alice.participantId]).toMatchObject({ step: 'hosted', reportedBy: alice.partyId })
  })

  test('a node that says the party already exists counts as a success', async () => {
    const { bob, plan } = await signedByBoth()
    nodes.bob.allocateRefusals.push(
      new LedgerRefusal(400, {
        code: 'INVALID_ARGUMENT',
        cause: `The submitted request has invalid arguments: Party ${plan.partyId} already exists on synchronizer ${network.synchronizerId}`,
      }),
    )

    expect(await hostOwnParties(bob)).toBeNull()

    const { proposal } = stored()
    expect(proposal.hosts[nodes.bob.participantId]).toMatchObject({
      step: 'submitted',
      detail: 'Says the party already exists.',
    })
    expect(proposal.bundleAccepted).toBeUndefined()
  })

  test('a refused submission waits for Try again', async () => {
    const { bob, id } = await signedByBoth()
    nodes.bob.allocateRefusals.push(new LedgerRefusal(400, { code: 'INVALID_ARGUMENT', cause: 'No.' }))

    await hostOwnParties(bob)
    await hostOwnParties(bob)

    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(stored().proposal.hosts[nodes.bob.participantId]).toMatchObject({ step: 'failed', refusedByParticipant: true })
    await submitToOwnNode(id, bob)
    expect(allocations(nodes.bob)).toHaveLength(2)
    expect(hostStep(stored().proposal, nodes.bob.participantId)).toBe('submitted')
  })

  test('a wallet that reaches another node than the proposal names submits nothing', async () => {
    const { bob } = await signedByBoth()
    wallet.node = nodes.sv

    expect(await hostOwnParties(bob)).toBe(
      `Your wallet's node is ${nodes.sv.participantId}, but the proposal names ${nodes.bob.participantId} as your node. Use the wallet account you signed with.`,
    )
    expect(allocations(nodes.sv)).toEqual([])
    expect(hostStep(stored().proposal, nodes.bob.participantId)).toBe('waiting')
  })

  test('an account switch during the lookup stops the allocation', async () => {
    const { bob, plan } = await signedByBoth()
    // Another tab selects Alice's account while Bob's node looks the party up.
    const handle = nodes.bob.handle.bind(nodes.bob)
    vi.spyOn(nodes.bob, 'handle').mockImplementation((method, path, body) => {
      if (path === `/v2/parties/${encodeURIComponent(plan.partyId)}`) select('alice')
      return handle(method, path, body)
    })

    expect(await hostOwnParties(bob)).toBe(
      `Your wallet's node is ${nodes.alice.participantId}, but the proposal names ${nodes.bob.participantId} as your node. Use the wallet account you signed with.`,
    )
    expect(allocations(nodes.alice)).toEqual([])
    expect(allocations(nodes.bob)).toEqual([])
    expect(hostStep(stored().proposal, nodes.bob.participantId)).toBe('waiting')
  })

  test("a covalidator's stand-in approval follows the owners' nodes", async () => {
    await addCovalidator('SV', SV_URL, 'token')
    const sv = nodes.sv.participantId
    const { alice, bob, id } = await signedByBoth([sv])
    const { hostingApproval } = expectedRequests(stored().proposal)

    await expect(approveAsCovalidator(id, sv, alice)).rejects.toThrow("Every owner's node must receive the party first.")
    await hostOwnParties(bob)
    select('alice')
    await hostOwnParties(alice)
    await approveAsCovalidator(id, sv, alice)

    expect(allocations(nodes.sv)).toEqual([hostingApproval])
    expect(hostStep(stored().proposal, sv)).toBe('approved')
    await hostOwnParties(alice)
    select('bob')
    await hostOwnParties(bob)
    expect(partyHosted(stored().proposal)).toBe(true)
  })
})
