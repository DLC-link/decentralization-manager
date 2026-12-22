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
  proposalChoiceCommand,
  publicKeyNamespace,
  type PartyProposal,
} from './checks'
import { shortHex, toHex } from './format'
import {
  ALLOCATION_WAIT_MS,
  allocationWaitsLong,
  approveAsCovalidator,
  backgroundPolls,
  closeProposal,
  createProposal,
  hostDetail,
  hostStep,
  hostedByOwnNode,
  isComplete,
  isClosable,
  isExpired,
  isInvalid,
  pollLedger,
  proposalsOf,
  rejectProposal,
  selectAccountText,
  signProposal,
  submitToOwnNode,
  verifiedOwners,
  withdrawProposal,
} from './onboarding'
import { clearProposals, getSnapshot, subscribeSnapshot, type Proposal } from './proposalStore'
import { loadOwner, logIn, type Owner } from './session'
import { addCovalidator, clearBrowserData } from './settings'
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
  clearBrowserData()
})

afterEach(() => {
  vi.useRealTimers()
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

/** A 2-of-2 party of `proposer` and the owners whose signing info `proposer` pasted. */
function partyOf(proposer: Owner, others: Owner[], covalidators: string[] = []): PartyProposal {
  const pasted = others.map((o) => parseSigningInfo(signingInfoText(o)))
  return {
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
}

/** `proposer` proposes a 2-of-2 party with `others`. */
async function propose(proposer: Owner, others: Owner[], covalidators: string[] = []) {
  const proposal = partyOf(proposer, others, covalidators)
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
  await signProposal(current(), bob)
  return { alice, bob, plan }
}

/** The one proposal that the last read found. */
function current(): Proposal {
  const { proposals } = getSnapshot()
  expect(proposals).toHaveLength(1)
  return proposals[0]
}

/** The owners whose signature on the current proposal verifies. */
const verified = (p = current()) => verifiedOwners(p.plan, p.onboarding, p.signatures)

/** The allocate bodies that `node` received. */
const allocations = (node: FakeParticipant) =>
  node.requests.filter((r) => r.path === '/v2/parties/external/allocate').map((r) => r.body)

const reads = (node: FakeParticipant) => node.requests.filter((r) => r.path === '/v2/state/active-contracts').length

/** Whether a wallet request reads the id of the wallet's node. In a poll, only the submission does. */
const isNodeRead = (params: unknown) =>
  (params as { resource?: unknown } | undefined)?.resource === '/v2/parties/participant-id'

function expectedRequests(proposal: Proposal) {
  return allocationRequests(
    proposal.proposal,
    proposal.topologyVersion,
    proposal.synchronizerId,
    proposal.signatures.map(({ publicKey, signature }) => ({ publicKey, signature })),
  )
}

/** The contract's refusal of a command that the browser would not send, as its text. */
function refusalOf(submit: () => void): string {
  try {
    submit()
  } catch (error) {
    if (error instanceof LedgerRefusal) return (error.answer as { cause: string }).cause
    throw error
  }
  throw new Error('The ledger accepted the command.')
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
    expect(() => parseSigningInfo(JSON.stringify({ ...info, partyId: 'bob' }))).toThrow(
      'The party id in this signing info is not a party id.',
    )
    expect(() => parseSigningInfo(JSON.stringify({ ...info, publicKey: 'ab' }))).toThrow(
      'The public key in this signing info is not a valid Ed25519 key.',
    )
  })
})

describe('owner signatures', { timeout: 20_000 }, () => {
  test("the other owner reads the proposal from the ledger and signs it in the wallet", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')

    expect(await pollLedger(bob)).toBeNull()
    await signProposal(current(), bob)

    const proposal = current()
    expect(wallet.requests.find((r) => r.method === 'signMessage')).toEqual({
      method: 'signMessage',
      params: {
        message: proposal.onboarding.transactions.map((t) => t.transaction),
        messageType: 'canton-topology-transactions',
      },
    })
    const signature = proposal.signatures.find((s) => s.signer === bob.partyId)?.signature ?? ''
    expect(isValidSignature(bob.publicKey, proposal.onboarding.combinedHash, signature)).toBe(true)
    expect(verified()).toEqual(new Set([alice.publicKey, bob.publicKey]))
    expect(proposal.completedBy).toBe(bob.partyId)
    expect(isComplete(proposal)).toBe(true)
  })

  test('proposing reads the synchronizer and the topology format through the wallet', async () => {
    const { alice, bob } = await owners()

    await propose(alice, [bob])

    expect(verified()).toEqual(new Set([alice.publicKey]))
    expect(current().synchronizerId).toBe(network.synchronizerId)
    expect(nodes.alice.requests.map((r) => `${r.method} ${r.path}`)).toEqual([
      'GET /v2/parties/participant-id',
      'GET /v2/state/connected-synchronizers',
      'POST /v2/parties/external/generate-topology',
      'GET /v2/parties/participant-id',
      'GET /v2/state/ledger-end',
      'POST /v2/state/active-contracts',
    ])
  })

  test("signing waits until the wallet has the owner's account selected", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    // Alice's account is still selected in the wallet.
    const before = wallet.requests.length

    await expect(signProposal(current(), bob)).rejects.toThrow(
      `Test Wallet has another account selected. Select the account with key fingerprint ${shortHex(bob.namespace)} in Test Wallet and try again.`,
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
    expect(current().signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test("signing waits while the wallet's account has the owner's key but another party", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.account = { ...accounts.bob, partyId: `other::1220${'dd'.repeat(32)}` }

    await expect(signProposal(current(), bob)).rejects.toThrow('Test Wallet has another account selected.')
    expect(current().signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a proposal that names another node for the owner is refused before the wallet signs, and the owner can reject it', async () => {
    const { alice, bob } = await owners()
    // Alice pastes Bob's party and key with a node that is not his.
    const proposal = partyOf(alice, [bob])
    proposal.owners[1].participant = nodes.sv.participantId
    select('alice')
    await createProposal(alice, proposal)
    select('bob')
    await pollLedger(bob)
    const before = wallet.requests.length

    await expect(signProposal(current(), bob)).rejects.toThrow(
      `The proposal names ${nodes.sv.participantId} as your node, but your node is ${nodes.bob.participantId}. Do not sign it. Reject it, or ask the proposer to withdraw it.`,
    )
    expect(wallet.requests.slice(before)).toEqual([])
    expect(verified()).toEqual(new Set([alice.publicKey]))
    await rejectProposal(current(), bob)
    expect(getSnapshot().proposals).toEqual([])
    expect(network.ledger.contracts).toEqual([])
  })

  test("a proposal that pairs the owner's key and node with another party is not the owner's to sign or reject", async () => {
    const { alice, bob } = await owners()
    // Alice pastes Bob's key and node with another party's id. Bob's wallet and login stay as they are.
    const proposal = partyOf(alice, [bob])
    proposal.owners[1].partyId = `carol::1220${'dd'.repeat(32)}`
    select('alice')
    await createProposal(alice, proposal)
    const seen = current()
    select('bob')
    const before = wallet.requests.length

    expect(proposalsOf([seen], bob)).toEqual([])
    await expect(signProposal(seen, bob)).rejects.toThrow('You are not an owner of this party.')
    await expect(rejectProposal(seen, bob)).rejects.toThrow('You are not an owner of this party.')
    expect(wallet.requests.slice(before)).toEqual([])
    const [stored] = network.ledger.contracts
    expect(stored.argument.signatures.map((e) => e.addedBy)).toEqual([alice.partyId])
    expect(stored.argument.rejectedKeys).toEqual([])
  })

  test('signing waits until the wallet reaches the node that the proposal names for the owner', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    await pollLedger(bob)
    wallet.node = nodes.sv
    const before = wallet.requests.length

    await expect(signProposal(current(), bob)).rejects.toThrow(
      `Your wallet's node is ${nodes.sv.participantId}, but the proposal names ${nodes.bob.participantId} as your node.`,
    )
    expect(wallet.requests.slice(before).map((r) => r.method)).not.toContain('signMessage')
    expect(verified()).toEqual(new Set([alice.publicKey]))
  })

  test('a signature by another key is refused and not sent', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.signingAccount = accounts.alice

    await expect(signProposal(current(), bob)).rejects.toThrow(
      `Test Wallet signed with another key. ${selectAccountText(bob)}`,
    )
    expect(wallet.executed).toHaveLength(1)
    expect(current().signatures.map((s) => s.publicKey)).toEqual([alice.publicKey])
  })

  test('a refusal in the wallet says the owner refused to sign', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.refuse.add('signMessage')

    await expect(signProposal(current(), bob)).rejects.toThrow('You refused to sign in Test Wallet.')
    expect(verified()).toEqual(new Set([alice.publicKey]))
  })

  test('a refused transaction is not sent again', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.refuse.add('prepareExecuteAndWait')
    const before = wallet.requests.length

    await expect(signProposal(current(), bob)).rejects.toThrow('You refused the transaction in Test Wallet.')
    expect(wallet.requests.slice(before).filter((r) => r.method === 'prepareExecuteAndWait')).toHaveLength(1)
    expect(verified()).toEqual(new Set([alice.publicKey]))
  })

  test('a wallet without the topology message type is refused before it signs', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    wallet.supportedMessageTypes = []
    const before = wallet.requests.length

    await expect(signProposal(current(), bob)).rejects.toThrow(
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

    await signProposal(current(), bob)

    expect(wallet.requests.slice(before).map((r) => r.method)).toEqual([
      'status',
      'connect',
      'getPrimaryAccount',
      'ledgerApi',
      'signMessage',
      'status',
      'getPrimaryAccount',
      'prepareExecuteAndWait',
      'ledgerApi',
      'ledgerApi',
    ])
    expect(verified().has(bob.publicKey)).toBe(true)
  })

  test('a signature that meets a recreated contract goes to the new contract, with one prompt', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    const seen = current()
    network.ledger.recreate(seen.contractId)
    const before = wallet.requests.length

    await signProposal(seen, bob)

    const methods = wallet.requests.slice(before).map((r) => r.method)
    expect(methods.filter((m) => m === 'signMessage')).toHaveLength(1)
    expect(methods.filter((m) => m === 'prepareExecuteAndWait')).toHaveLength(2)
    expect(current().contractId).not.toBe(seen.contractId)
    expect(verified()).toEqual(new Set([alice.publicKey, bob.publicKey]))
  })
})

describe('proposal contract', { timeout: 20_000 }, () => {
  test("a signed proposal's create command reads back as the same party, closing in 7 days", async () => {
    const { alice, bob } = await owners()
    const plan = await propose(alice, [bob])
    const { proposal, topologyVersion, synchronizerId, signatures } = current()
    const now = new Date('2026-12-08T12:00:00.000Z')

    const command = createProposalCommand(
      { proposal, topologyVersion, synchronizerId, initiator: alice.partyId, signature: signatures[0].signature },
      now,
    )

    const { createArguments } = command.CreateCommand as { createArguments: Record<string, unknown> }
    expect(createArguments.deadline).toBe('2026-12-15T12:00:00.000Z')
    expect(createArguments.requestId).toBe(`decman-${current().onboarding.combinedHash}`)
    const contract = parseProposalContract(createArguments)
    expect(contract).toMatchObject({ initiator: alice.partyId, topologyVersion, synchronizerId, completedBy: null })
    expect(planParty(contract.proposal)).toEqual(plan)
    expect(activeProposalsRequest(bob.partyId, 7)).toMatchObject({
      activeAtOffset: 7,
      eventFormat: { filtersByParty: { [bob.partyId]: {} }, verbose: true },
    })
  })

  test('a poll reads the contracts again only when the ledger moved', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    expect(reads(nodes.alice)).toBe(1)

    await pollLedger(alice)
    await pollLedger(alice)
    expect(reads(nodes.alice)).toBe(1)

    network.ledger.offset += 1
    await pollLedger(alice)
    expect(reads(nodes.alice)).toBe(2)
  })

  test('a contract that the browser cannot rebuild shows as invalid', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    const [stored] = network.ledger.contracts
    // The contract's rules allow any order; the wallet signs only the dApp's.
    const argument = structuredClone(stored.argument)
    if (argument.payload.tag !== 'CreateParty') throw new Error('The proposal does not create a party.')
    argument.payload.value.topologyTransactions.reverse()
    network.ledger.contracts.push({ ...stored, contractId: '00bad', argument })
    network.ledger.offset += 1

    await pollLedger(alice)

    expect(getSnapshot().invalid).toEqual([
      {
        contractId: '00bad',
        reason: 'The proposal on the ledger is refused: its payload is not the transactions that its parameters describe.',
      },
    ])
    expect(current().contractId).toBe(stored.contractId)
  })

  test('a contract that says every owner signed counts only when every signature verifies', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    const signature = toHex(new Uint8Array(64))
    network.ledger.submit(
      bob.partyId,
      proposalChoiceCommand(current().contractId, {
        choice: 'sign',
        signer: bob.partyId,
        publicKey: bob.publicKey,
        signature,
      }),
    )

    expect(await pollLedger(alice)).toBeNull()

    expect(current().completedBy).toBe(bob.partyId)
    expect(isComplete(current())).toBe(false)
    expect(isInvalid(current())).toBe(true)
    expect(allocations(nodes.alice)).toEqual([])
  })

  test('a rejected proposal vanishes for every owner', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')

    await rejectProposal(current(), bob)

    expect(getSnapshot().proposals).toEqual([])
    select('alice')
    await pollLedger(alice)
    expect(getSnapshot().proposals).toEqual([])
  })

  test('a withdrawn proposal vanishes, and only the proposer can withdraw', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])

    await expect(withdrawProposal(current(), bob)).rejects.toThrow('Only the proposer can withdraw the proposal.')
    const byBob = proposalChoiceCommand(current().contractId, { choice: 'withdraw', actor: bob.partyId })
    expect(refusalOf(() => network.ledger.submit(bob.partyId, byBob))).toBe('Only the requester can withdraw the request.')
    await withdrawProposal(current(), alice)

    expect(getSnapshot().proposals).toEqual([])
  })

  test('after the deadline, the browser and the contract refuse Sign and Reject, and Close ends the proposal', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    const close = proposalChoiceCommand(current().contractId, { choice: 'close', signer: bob.partyId })
    await expect(closeProposal(current(), bob)).rejects.toThrow('Only a proposal past its deadline can be closed.')
    expect(refusalOf(() => network.ledger.submit(bob.partyId, close))).toBe(
      'An incomplete request can only be closed from its deadline on.',
    )
    vi.spyOn(Date, 'now').mockReturnValue(Date.parse(current().deadline) + 1)
    const before = wallet.requests.length

    expect(isExpired(current())).toBe(true)
    await expect(signProposal(current(), bob)).rejects.toThrow('The deadline has passed. Only Close is left.')
    await expect(rejectProposal(current(), bob)).rejects.toThrow('The deadline has passed. Only Close is left.')
    expect(wallet.requests.slice(before)).toEqual([])
    const late = (choice: Parameters<typeof proposalChoiceCommand>[1]) => () =>
      network.ledger.submit(bob.partyId, proposalChoiceCommand(current().contractId, choice))
    const signature = toHex(new Uint8Array(64))
    const sign = late({ choice: 'sign', signer: bob.partyId, publicKey: bob.publicKey, signature })
    expect(refusalOf(sign)).toBe("The request's deadline has passed.")
    expect(refusalOf(late({ choice: 'reject', signer: bob.partyId }))).toBe("The request's deadline has passed.")
    await closeProposal(current(), bob)

    expect(getSnapshot().proposals).toEqual([])
  })

  test('a complete party proposal stays: the contract keeps it until the deadline, and the browser after it', async () => {
    const { alice, bob } = await signedByBoth()
    const close = proposalChoiceCommand(current().contractId, { choice: 'close', signer: bob.partyId })
    expect(refusalOf(() => network.ledger.submit(bob.partyId, close))).toBe(
      'Before its deadline, a completed CreateParty request is the record of the party and cannot be closed.',
    )
    vi.spyOn(Date, 'now').mockReturnValue(Date.parse(current().deadline) + 1)

    await expect(closeProposal(current(), bob)).rejects.toThrow(
      'Every owner signed, so the proposal is the record of the party and stays.',
    )
    expect(isExpired(current())).toBe(false)
    expect(isClosable(current())).toBe(false)
    select('alice')
    await expect(createProposal(alice, current().proposal)).rejects.toThrow(
      'Your owners already have a proposal or a party with this party id.',
    )
    expect(network.ledger.contracts).toHaveLength(1)
  })

  test('an invalid complete proposal can be closed after its deadline, and its party id can be proposed again', async () => {
    const { alice, bob } = await owners()
    const plan = await propose(alice, [bob])
    // The contract takes any 64 bytes as Bob's signature, and so says every owner signed.
    const signature = toHex(new Uint8Array(64))
    network.ledger.submit(
      bob.partyId,
      proposalChoiceCommand(current().contractId, {
        choice: 'sign',
        signer: bob.partyId,
        publicKey: bob.publicKey,
        signature,
      }),
    )
    await pollLedger(alice)
    const invalid = current()
    expect(isInvalid(invalid)).toBe(true)
    await expect(closeProposal(invalid, alice)).rejects.toThrow('Only a proposal past its deadline can be closed.')
    await expect(createProposal(alice, invalid.proposal)).rejects.toThrow(
      'Your owners already have a proposal or a party with this party id.',
    )
    vi.spyOn(Date, 'now').mockReturnValue(Date.parse(invalid.deadline) + 1)

    expect(isClosable(invalid)).toBe(true)
    await closeProposal(invalid, alice)
    expect(getSnapshot().proposals).toEqual([])
    await createProposal(alice, invalid.proposal)

    const replacement = current()
    expect(replacement.plan.partyId).toBe(plan.partyId)
    expect(replacement.contractId).not.toBe(invalid.contractId)
    expect(replacement.completedBy).toBeNull()
  })
})

describe('deadlines', { timeout: 20_000 }, () => {
  test("the owner's pages render again when the deadline passes, with no ledger update, and then offer Close", async () => {
    // The clock moves with real time, so the wallet answers, and the test can jump it.
    vi.useFakeTimers({ shouldAdvanceTime: true })
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    await pollLedger(bob)
    const { deadline } = current()
    const offset = network.ledger.offset
    const read = reads(nodes.bob)
    const rendered = vi.fn()
    const unsubscribe = subscribeSnapshot(rendered)
    expect(isExpired(current())).toBe(false)

    vi.advanceTimersByTime(Date.parse(deadline) - Date.now() - 1_000)
    expect(rendered).not.toHaveBeenCalled()
    vi.advanceTimersByTime(2_000)

    expect(rendered).toHaveBeenCalledTimes(1)
    expect(isExpired(current())).toBe(true)
    expect(isClosable(current())).toBe(true)
    // A poll finds the ledger where it was, and reads no contract.
    expect(await pollLedger(bob)).toBeNull()
    expect(network.ledger.offset).toBe(offset)
    expect(reads(nodes.bob)).toBe(read)
    unsubscribe()
  })
})

describe('background polls', { timeout: 20_000 }, () => {
  // These tests set up with the real clock, then stop it. The bound only
  // passes when a test moves the clock, so no test depends on how fast the
  // machine runs.
  const TIMED_OUT = "Test Wallet did not answer this tab's reads in time. The tab tries again on its next poll."

  /** Lets the wallet's answers arrive, with the clock stopped, until `check` passes. */
  const settle = (check: () => void) => vi.waitFor(check, { interval: 0, timeout: 10_000 })

  test('a wallet read that does not settle in time does not stop the polls, and its late answer is dropped', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    // The wallet holds its answer to the first status request of Bob's tab.
    let held = false
    let release = () => {}
    wallet.beforeAnswer = (method) => {
      if (method !== 'status' || held) return undefined
      held = true
      return new Promise<void>((resolve) => (release = resolve))
    }
    vi.useFakeTimers()
    const notices: (string | null)[] = []
    const polls = backgroundPolls(bob, (notice) => notices.push(notice), 200)

    polls.run()
    await settle(() => expect(held).toBe(true))
    await vi.advanceTimersByTimeAsync(199)
    expect(notices).toEqual([])
    await vi.advanceTimersByTimeAsync(1)
    expect(notices).toEqual([TIMED_OUT])
    expect(reads(nodes.bob)).toBe(0)
    polls.run()
    await settle(() => expect(notices).toHaveLength(2))
    expect(notices[1]).toBeNull()
    expect(reads(nodes.bob)).toBe(1)
    expect(proposalsOf(getSnapshot().proposals, bob)).toHaveLength(1)

    // The first poll now gets its answer and ends. Its notice reaches no one.
    release()
    await vi.advanceTimersByTimeAsync(100)
    polls.stop()

    expect(notices).toEqual([TIMED_OUT, null])
  })

  test('a submission whose wallet read does not settle in time gives way to the next poll, and never allocates', async () => {
    const { bob } = await signedByBoth()
    const { allocate } = expectedRequests(current())
    // The wallet holds its answer to the submission's first read of the node's id.
    let held = false
    let release = () => {}
    wallet.beforeAnswer = (method, params) => {
      if (held || method !== 'ledgerApi') return undefined
      if ((params as { resource?: unknown }).resource !== '/v2/parties/participant-id') return undefined
      held = true
      return new Promise<void>((resolve) => (release = resolve))
    }
    vi.useFakeTimers()
    const notices: (string | null)[] = []
    const polls = backgroundPolls(bob, (notice) => notices.push(notice), 200)

    polls.run()
    await settle(() => expect(held).toBe(true))
    await vi.advanceTimersByTimeAsync(199)
    expect(notices).toEqual([])
    await vi.advanceTimersByTimeAsync(1)
    expect(notices).toEqual([TIMED_OUT])
    expect(allocations(nodes.bob)).toEqual([])
    // The bound of the first submission has passed too, so the next poll submits again.
    polls.run()
    await settle(() => expect(notices).toHaveLength(2))
    expect(notices[1]).toBeNull()
    expect(allocations(nodes.bob)).toEqual([allocate])
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')

    // The first submission now gets its answer, and ends without a second allocation.
    release()
    await vi.advanceTimersByTimeAsync(100)
    polls.stop()

    expect(allocations(nodes.bob)).toEqual([allocate])
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
  })

  test('an allocation that the wallet never answers lets Try again send another after 5 minutes, and a poll never does', async () => {
    const { bob } = await signedByBoth()
    const isAllocation = (method: string, params: unknown) =>
      method === 'ledgerApi' && (params as { resource?: unknown }).resource === '/v2/parties/external/allocate'
    const sent = () => wallet.requests.filter((r) => isAllocation(r.method, r.params)).length
    // The wallet never answers the first allocation.
    let held = false
    wallet.beforeAnswer = (method, params) => {
      if (held || !isAllocation(method, params)) return undefined
      held = true
      return new Promise<void>(() => {})
    }
    // Only the clock is fake, so the wallet's messages still flow.
    vi.useFakeTimers({ toFake: ['Date'] })
    const start = Date.now()

    void submitToOwnNode(current(), bob)
    await settle(() => expect(held).toBe(true))
    // Until the wait passes 5 minutes, neither a poll nor Try again sends another.
    vi.setSystemTime(start + ALLOCATION_WAIT_MS - 1)
    expect(await pollLedger(bob)).toBeNull()
    await submitToOwnNode(current(), bob)
    expect(allocationWaitsLong(current())).toBe(false)
    expect(sent()).toBe(1)

    // Then the page says so, and a poll still sends nothing.
    vi.setSystemTime(start + ALLOCATION_WAIT_MS)
    expect(allocationWaitsLong(current())).toBe(true)
    expect(await pollLedger(bob)).toBe(
      'Test Wallet has not answered the request to host treasury on your node for 5 minutes. Approve it in the wallet. If the wallet shows no request, use Try again on your node on the Proposals page.',
    )
    expect(sent()).toBe(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('waiting')

    // Try again sends a new allocation, which the wallet answers.
    await submitToOwnNode(current(), bob)
    expect(sent()).toBe(2)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
    expect(allocationWaitsLong(current())).toBe(false)
    expect(await pollLedger(bob)).toBeNull()
  })

  test('an approval that takes longer than the bound still completes, and the polls go on meanwhile', async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    select('bob')
    await pollLedger(bob)
    let asked = false
    let approve = () => {}
    wallet.beforeAnswer = (method) => {
      if (method !== 'signMessage') return undefined
      asked = true
      return new Promise<void>((resolve) => (approve = resolve))
    }
    vi.useFakeTimers()
    const notices: (string | null)[] = []
    const polls = backgroundPolls(bob, (notice) => notices.push(notice), 200)

    const signing = signProposal(current(), bob)
    await settle(() => expect(asked).toBe(true))
    // The owner takes twice the bound to approve. Meanwhile a poll runs.
    await vi.advanceTimersByTimeAsync(400)
    polls.run()
    await settle(() => expect(notices).toEqual([null]))
    polls.stop()
    vi.useRealTimers()
    approve()
    await signing

    expect(verified()).toEqual(new Set([alice.publicKey, bob.publicKey]))
  })
})

describe('logins', { timeout: 20_000 }, () => {
  /** Whether a wallet request is the read of the active contracts. */
  const isContractsRead = (method: string, params: unknown) =>
    method === 'ledgerApi' && (params as { resource?: unknown }).resource === '/v2/state/active-contracts'

  test("a late read from the previous login cannot replace the next owner's proposals", async () => {
    const { alice, bob } = await owners()
    await propose(alice, [bob])
    // The ledger moved, so Alice's next poll reads the contracts again. Its answer comes late.
    network.ledger.offset += 1
    let release = () => {}
    wallet.beforeAnswer = (method, params) =>
      isContractsRead(method, params) ? new Promise<void>((resolve) => (release = resolve)) : undefined
    const late = pollLedger(alice)
    await vi.waitFor(() => expect(reads(nodes.alice)).toBe(2))
    wallet.beforeAnswer = null

    // Alice logs out, and Bob logs in on the same tab. The app clears the proposals at both.
    clearProposals()
    expect(getSnapshot().proposals).toEqual([])
    const next = await logInTab('bob')
    clearProposals()
    expect(await pollLedger(next)).toBeNull()
    const bobs = getSnapshot()
    expect(bobs.party).toBe(bob.partyId)
    release()
    await late

    expect(getSnapshot()).toBe(bobs)
  })
})

describe('two computers', { timeout: 20_000 }, () => {
  type Computer = {
    win: FakeWindow
    local: ReturnType<typeof memoryStorage>
    session: ReturnType<typeof memoryStorage>
    onboarding: typeof import('./onboarding')
    store: typeof import('./proposalStore')
    owner: Owner
  }

  function use(computer: Pick<Computer, 'win' | 'local' | 'session'>): void {
    vi.stubGlobal('window', computer.win)
    vi.stubGlobal('localStorage', computer.local)
    vi.stubGlobal('sessionStorage', computer.session)
  }

  /** A browser with its own copy of every module, its own wallet and its owner's node. */
  async function openComputer(who: Who): Promise<Computer> {
    const browser = { win: new FakeWindow(), local: memoryStorage(), session: memoryStorage() }
    use(browser)
    vi.resetModules()
    // The fake fetch answers only the participants, so the module comes from its bytes.
    const bytes = Uint8Array.from(atob(wasm.slice(wasm.indexOf(',') + 1)), (c) => c.charCodeAt(0))
    await (await import('./wasm/decman_dapp')).default({ module_or_path: bytes })
    const onboarding = await import('./onboarding')
    const store = await import('./proposalStore')
    const own = new FakeWalletExtension(browser.win, 'test-wallet', 'Test Wallet', accounts[who])
    own.node = nodes[who]
    const extension = await (await import('./walletExtension')).findWalletExtension('test-wallet')
    if (!extension) throw new Error('The fake wallet extension did not announce itself.')
    const owner = await (await import('./session')).logIn(extension)
    return { ...browser, onboarding, store, owner }
  }

  /** Runs `step` on `computer`. */
  async function on<T>(computer: Computer, step: (c: Computer) => Promise<T>): Promise<T> {
    use(computer)
    return step(computer)
  }

  test('owners on two computers see one proposal through the ledger and each host the party', async () => {
    const a = await openComputer('alice')
    const b = await openComputer('bob')
    const proposal = partyOf(a.owner, [b.owner])
    const plan = planParty(proposal)
    network.expect(plan.partyId, plan.hosts)

    await on(a, (c) => c.onboarding.createProposal(c.owner, proposal))
    expect(b.store.getSnapshot().proposals).toEqual([])
    await on(b, (c) => c.onboarding.pollLedger(c.owner))
    const [seen] = b.store.getSnapshot().proposals
    expect(seen.plan).toEqual(plan)
    await on(b, (c) => c.onboarding.signProposal(seen, c.owner))
    for (const c of [a, b, a, b]) expect(await on(c, (x) => x.onboarding.pollLedger(x.owner))).toBeNull()

    for (const [c, own, other] of [
      [a, nodes.alice, nodes.bob],
      [b, nodes.bob, nodes.alice],
    ] as const) {
      const [party] = c.store.getSnapshot().proposals
      expect(c.onboarding.hostedByOwnNode(party, c.owner)).toBe(true)
      expect(c.onboarding.hostStep(party, own.participantId, c.owner)).toBe('hosted')
      expect(c.onboarding.hostStep(party, other.participantId, c.owner)).toBe('unknown')
      expect(allocations(own)).toHaveLength(1)
    }
  })
})

describe('hosting', { timeout: 20_000 }, () => {
  test("each owner's tab submits the party to its own node, once", async () => {
    const { alice, bob } = await signedByBoth()
    const { allocate } = expectedRequests(current())

    // Bob's account is selected, so Alice's tab waits for hers.
    expect(await pollLedger(alice)).toBe(
      `This tab cannot read your proposals now. Test Wallet has another account selected. ${selectAccountText(alice)}`,
    )
    expect(allocations(nodes.alice)).toEqual([])
    expect(await pollLedger(bob)).toBeNull()
    expect(allocations(nodes.bob)).toEqual([allocate])
    expect(wallet.requests.at(-1)).toEqual({
      method: 'ledgerApi',
      params: { requestMethod: 'post', resource: '/v2/parties/external/allocate', body: allocate },
    })
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
    await pollLedger(bob)
    expect(allocations(nodes.bob)).toHaveLength(1)

    select('alice')
    expect(await pollLedger(alice)).toBeNull()
    expect(allocations(nodes.alice)).toEqual([allocate])
    // Both nodes have consented, so each now reports the party.
    await pollLedger(alice)

    expect(hostedByOwnNode(current(), alice)).toBe(true)
    expect(hostStep(current(), nodes.bob.participantId, alice)).toBe('unknown')
  })

  test('a node that says the party already exists counts as a success', async () => {
    const { bob, plan } = await signedByBoth()
    nodes.bob.allocateRefusals.push(
      new LedgerRefusal(400, {
        code: 'INVALID_ARGUMENT',
        cause: `The submitted request has invalid arguments: Party ${plan.partyId} already exists on synchronizer ${network.synchronizerId}`,
      }),
    )

    expect(await pollLedger(bob)).toBeNull()

    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
    expect(hostDetail(current(), nodes.bob.participantId)).toBe('Says the party already exists.')
  })

  test("a node that refuses the owner's user the allocation says why, and waits for Try again", async () => {
    const { bob } = await signedByBoth()
    // Canton's answer to a user past its quota: a PERMISSION_DENIED with its details redacted.
    nodes.bob.allocateRefusals.push(
      new LedgerRefusal(403, {
        code: 'NA',
        cause: 'A security-sensitive error has been received',
        correlationId: null,
        traceId: '5c7b2f0e8d3a41f69b2c4e1a7d6f8e90',
        context: {},
        resources: [],
        errorCategory: -1,
        grpcCodeValue: 7,
        retryInfo: null,
        definiteAnswer: null,
      }),
    )

    expect(await pollLedger(bob)).toBeNull()
    await pollLedger(bob)

    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('failed')
    expect(hostDetail(current(), nodes.bob.participantId)).toBe(
      "Your user on your node may not allocate this party. A user without admin rights may allocate only as many parties as the node's max-self-allocated-parties setting allows. Its default is 0. Ask your node's operator for the rights or a higher limit.\n" +
        'The participant said: POST /v2/parties/external/allocate through Test Wallet failed: NA: A security-sensitive error has been received',
    )
  })

  test('a refused submission waits for Try again', async () => {
    const { bob } = await signedByBoth()
    nodes.bob.allocateRefusals.push(new LedgerRefusal(400, { code: 'INVALID_ARGUMENT', cause: 'No.' }))

    await pollLedger(bob)
    await pollLedger(bob)

    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('failed')
    await submitToOwnNode(current(), bob)
    expect(allocations(nodes.bob)).toHaveLength(2)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
  })

  test("the owner's account on another node than the proposal names fails, and the polls wait for Try again", async () => {
    const { bob } = await signedByBoth()
    const nodeReads = () => wallet.requests.filter((r) => isNodeRead(r.params)).length
    wallet.node = nodes.sv

    expect(await pollLedger(bob)).toBeNull()
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('failed')
    expect(hostDetail(current(), nodes.bob.participantId)).toBe(
      `Your wallet's node is ${nodes.sv.participantId}, but the proposal names ${nodes.bob.participantId} as your node. Use the wallet account you signed with.`,
    )
    // The next poll does not try again.
    const reads = nodeReads()
    expect(await pollLedger(bob)).toBeNull()
    expect(nodeReads()).toBe(reads)
    expect(allocations(nodes.sv)).toEqual([])

    // The owner fixes the wallet and tries again.
    wallet.node = nodes.bob
    await submitToOwnNode(current(), bob)
    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
  })

  test('an account switch during the lookup stops the allocation, and the next poll submits', async () => {
    const { bob, plan } = await signedByBoth()
    // Another tab selects Alice's account while Bob's node looks the party up.
    const handle = nodes.bob.handle.bind(nodes.bob)
    let switched = false
    vi.spyOn(nodes.bob, 'handle').mockImplementation((method, path, body) => {
      if (path === `/v2/parties/${encodeURIComponent(plan.partyId)}` && !switched) {
        switched = true
        select('alice')
      }
      return handle(method, path, body)
    })

    await expect(submitToOwnNode(current(), bob)).rejects.toThrow(
      `Test Wallet has another account selected. ${selectAccountText(bob)}`,
    )
    expect(allocations(nodes.alice)).toEqual([])
    expect(allocations(nodes.bob)).toEqual([])
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('waiting')

    select('bob')
    expect(await pollLedger(bob)).toBeNull()
    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
  })

  test('a read that fails during the submission leaves the node waiting, and the next poll submits', async () => {
    const { bob } = await signedByBoth()
    const handle = nodes.bob.handle.bind(nodes.bob)
    let failed = false
    vi.spyOn(nodes.bob, 'handle').mockImplementation((method, path, body) => {
      if (path === '/v2/parties/participant-id' && !failed) {
        failed = true
        throw new LedgerRefusal(503, { code: 'UNAVAILABLE', cause: 'The participant is busy.' })
      }
      return handle(method, path, body)
    })

    expect(await pollLedger(bob)).toContain('The participant is busy.')
    expect(allocations(nodes.bob)).toEqual([])
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('waiting')

    expect(await pollLedger(bob)).toBeNull()
    expect(allocations(nodes.bob)).toHaveLength(1)
    expect(hostStep(current(), nodes.bob.participantId, bob)).toBe('submitted')
  })

  test("a covalidator's stand-in approval waits for the owner's own node", async () => {
    await addCovalidator('SV', SV_URL, 'token')
    const sv = nodes.sv.participantId
    const { alice, bob } = await signedByBoth([sv])
    const { hostingApproval } = expectedRequests(current())
    select('alice')
    await pollLedger(alice)
    expect(hostStep(current(), sv, alice)).toBe('waiting')

    await expect(approveAsCovalidator(current(), sv, bob)).rejects.toThrow('Your node must receive the party first.')
    await approveAsCovalidator(current(), sv, alice)

    expect(allocations(nodes.sv)).toEqual([hostingApproval])
    expect(hostStep(current(), sv, alice)).toBe('approved')
    select('bob')
    await pollLedger(bob)
    expect(hostStep(current(), sv, bob)).toBe('hosted')
  })
})
