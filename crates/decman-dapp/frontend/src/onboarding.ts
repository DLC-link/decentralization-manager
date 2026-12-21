// Creating a party. The Rust code builds the topology transactions and the
// request bodies. This file signs through the owner's wallet, keeps the
// proposal in the shared store, and sends each host its part: an owner's node
// through that owner's wallet, and a covalidator through its JSON Ledger API.
import {
  allocateRefusal,
  allocationRequests,
  generateTopologyRequest,
  isValidSignature,
  onboardingTransactions,
  partyHostedLocally,
  planParty,
  topologyVersionOfGenerated,
  type AllocationRequests,
  type Onboarding,
  type PartyPlan,
  type PartyProposal,
} from './checks'
import { shortHex } from './format'
import * as ledger from './ledger'
import {
  addProposal,
  changeProposal,
  getProposals,
  type HostReport,
  type HostStep,
  type Proposal,
  type Signature,
} from './proposalStore'
import { walletFailure, type Owner } from './session'
import { covalidatorOf } from './settings'
import {
  TOPOLOGY_MESSAGE_TYPE,
  WALLET_ERROR,
  WalletExtensionError,
  connectWallet,
  findWalletExtension,
  primaryAccount,
  signTopologyTransactions,
  walletStatus,
  type WalletExtension,
} from './walletExtension'

// Canton refuses a namespace definition at serial 1 that differs from the one
// these owners already have. The cause is often another threshold, but the
// participant's own text says what Canton found.
const NAMESPACE_CONFLICT =
  "These owners' namespace already exists with a different definition, for example another namespace threshold."

export const NOT_CONFIRMED = 'Not confirmed as created by this proposal'

export const NOT_CONFIRMED_NOTE =
  "No owner's participant confirmed that it accepted this proposal's bundle. The party may have existed already, or a reply was lost to a timeout or a reload."

/** Shown on every party page, since the dApp reads no topology yet. */
export const TOPOLOGY_NOTE =
  "The thresholds and hosts shown come from the proposal. The dApp cannot read the party's topology yet."

const now = () => new Date().toISOString()
const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

const OTHER_NODE = 'Do not sign it. Reject it, or ask the proposer to withdraw it.'

const SIGNED_WITH = 'Use the wallet account you signed with.'

/** The text of a failed call. A covalidator's refused token most likely expired. */
const failureText = (error: unknown) =>
  error instanceof ledger.LedgerError && error.status === 401
    ? `${message(error)}\nThe token may have expired. Use Replace token on the Settings page.`
    : message(error)

// ---- The owner's wallet ----------------------------------------------------

export function selectAccountText(owner: Owner): string {
  return `Select the account with key fingerprint ${shortHex(owner.namespace)} in ${owner.providerName} and try again.`
}

/**
 * The owner's wallet extension, connected, with the owner's account
 * selected. The wallet has one selected account for the whole browser, so
 * another tab may have changed it. Without `connect`, a wallet that is no
 * longer connected stays so, and the user sees no prompt.
 */
async function ownerWallet(
  owner: Owner,
  { connect }: { connect: boolean },
): Promise<{ extension: WalletExtension; supportedMessageTypes: string[] }> {
  const { providerName } = owner
  const extension = await findWalletExtension(owner.providerId)
  if (!extension) {
    throw new Error(`${providerName} did not answer. Check that the wallet extension is installed and turned on, and try again.`)
  }
  try {
    const status = await walletStatus(extension)
    if (!status.isConnected) {
      if (!connect) throw new Error(`${providerName} is not connected to this site. Sign anything, or log in again.`)
      if (!(await connectWallet(extension)).isConnected) throw new Error(`${providerName} did not connect.`)
    }
    const account = await primaryAccount(extension)
    if (account.publicKey !== owner.publicKey || account.partyId !== owner.partyId) {
      throw new Error(`${providerName} has another account selected. ${selectAccountText(owner)}`)
    }
    return { extension, supportedMessageTypes: status.supportedMessageTypes }
  } catch (error) {
    throw new Error(walletFailure(error, providerName, `The connection was refused in ${providerName}.`))
  }
}

/** Refuses unless the wallet still has the owner's account selected. */
async function checkWalletAccount(owner: Owner, extension: WalletExtension): Promise<void> {
  const account = await primaryAccount(extension)
  if (account.publicKey !== owner.publicKey || account.partyId !== owner.partyId) {
    throw new Error(`${owner.providerName} has another account selected. ${selectAccountText(owner)}`)
  }
}

/**
 * Refuses unless the wallet's node is `participant`, the node that the
 * proposal names for the owner. `then` says what the owner can do instead.
 */
async function checkWalletNode(extension: WalletExtension, participant: string, then: string): Promise<void> {
  const reached = await ledger.participantId(ledger.throughWallet(extension))
  if (reached !== participant) {
    throw new Error(`Your wallet's node is ${reached}, but the proposal names ${participant} as your node. ${then}`)
  }
}

/**
 * The owner's signature on the combined hash, as hex, from the owner's
 * wallet. The proposal must name the wallet's node as the owner's node: a
 * signature on another node's hosting completes a party that the owner's
 * node never hosts.
 */
async function ownerSignature(owner: Owner, onboarding: Onboarding, participant: string): Promise<string> {
  const { providerName } = owner
  const unsupported = `${providerName} cannot sign topology transactions. It must support the ${TOPOLOGY_MESSAGE_TYPE} message type.`
  // Checked before each signature, right before the wallet signs.
  const { extension, supportedMessageTypes } = await ownerWallet(owner, { connect: true })
  if (!supportedMessageTypes.includes(TOPOLOGY_MESSAGE_TYPE)) throw new Error(unsupported)
  await checkWalletNode(extension, participant, 'Select the account that you logged in with, and try again.')
  let signature: string
  try {
    // The wallet computes the combined hash from the transactions itself.
    signature = await signTopologyTransactions(
      extension,
      onboarding.transactions.map((t) => t.transaction),
    )
  } catch (error) {
    if (error instanceof WalletExtensionError && error.code === WALLET_ERROR.unsupported) throw new Error(unsupported)
    throw new Error(walletFailure(error, providerName, `You refused to sign in ${providerName}.`))
  }
  if (!isValidSignature(owner.publicKey, onboarding.combinedHash, signature)) {
    throw new Error(`${providerName} signed with another key. ${selectAccountText(owner)}`)
  }
  return signature
}

// ---- Proposals -------------------------------------------------------------

/**
 * Whether the proposal's owner `o` is the logged-in owner: the same party
 * and the same key. A proposal that pairs the owner's key with another
 * party, or the owner's party with another key, does not name this owner.
 */
export function isYou(o: { partyId: string; publicKey: string }, owner: Owner): boolean {
  return o.publicKey === owner.publicKey && o.partyId === owner.partyId
}

function isOwner(plan: PartyPlan, owner: Owner): boolean {
  return plan.owners.some((o) => isYou(o, owner))
}

/** The participant that the proposal names as `owner`'s node. */
function ownParticipant(plan: PartyPlan, owner: Owner): string {
  const own = plan.owners.find((o) => isYou(o, owner))
  if (!own) throw new Error('You are not an owner of this party.')
  return own.participant
}

/**
 * Whether the proposal names another node than the owner's as the owner's
 * node. The owner must not sign it, and can reject it.
 */
export function namesOtherNode(plan: PartyPlan, owner: Owner): boolean {
  return ownParticipant(plan, owner) !== owner.participantId
}

/** A host is an owner's participant or a covalidator. */
export function roleOf(plan: PartyPlan, participant: string): 'owner' | 'covalidator' {
  return plan.owners.some((o) => o.participant === participant) ? 'owner' : 'covalidator'
}

/** The party of the owner with `publicKey`. */
export function ownerParty(plan: PartyPlan, publicKey: string): string {
  return plan.owners.find((o) => o.publicKey === publicKey)?.partyId ?? shortHex(publicKey)
}

/** The proposals in which `owner` is an owner. */
export function proposalsOf(proposals: Proposal[], owner: Owner): Proposal[] {
  return proposals.filter((p) => isOwner(p.plan, owner))
}

/** Refuses a party id that an open proposal in this browser already holds. A party id names one party. */
function checkNewPartyId(partyId: string): void {
  if (getProposals().some((p) => p.plan.partyId === partyId && p.status === 'open' && !refusedEverywhere(p))) {
    throw new Error(
      'This browser already has a proposal or a party with this party id. A party id names one party, so choose another party name.',
    )
  }
}

/**
 * Checks the proposal, reads the synchronizer and its topology format from
 * the owner's node, builds the transactions the owners sign, and signs them
 * as the proposer.
 */
export async function createProposal(owner: Owner, proposal: PartyProposal): Promise<void> {
  const plan = planParty(proposal)
  const isYou = plan.owners.some(
    (o) => o.publicKey === owner.publicKey && o.partyId === owner.partyId && o.participant === owner.participantId,
  )
  if (!isYou) {
    throw new Error('You must be one of the owners, on your own node.')
  }
  checkNewPartyId(plan.partyId)
  const { extension } = await ownerWallet(owner, { connect: true })
  const node = ledger.throughWallet(extension)
  const synchronizers = await ledger.connectedSynchronizers(node)
  if (synchronizers.length !== 1) {
    throw new Error(`Your node is connected to ${synchronizers.length} synchronizers. The dApp needs exactly one.`)
  }
  const { synchronizerId } = synchronizers[0]
  // The node builds a one-key party's topology, which shows the format that
  // the synchronizer accepts. It allocates nothing.
  const generated = await ledger.generateTopology(node, generateTopologyRequest(synchronizerId, owner.publicKey))
  const topologyVersion = topologyVersionOfGenerated(generated)

  const entry: Proposal = {
    id: crypto.randomUUID(),
    createdAt: now(),
    proposerKey: owner.publicKey,
    proposal,
    plan,
    synchronizerId,
    topologyVersion,
    onboarding: onboardingTransactions(proposal, topologyVersion),
    signatures: [],
    status: 'open',
    hosts: {},
  }
  // Creating the proposal carries the proposer's signature, after the same
  // check as any other signature.
  const { onboarding } = recheckProposal(entry)
  const signature = await ownerSignature(owner, onboarding, owner.participantId)
  entry.signatures = [{ publicKey: owner.publicKey, signature, signedAt: now() }]
  checkNewPartyId(plan.partyId)
  addProposal(entry)
}

function findProposal(id: string): Proposal {
  const proposal = getProposals().find((p) => p.id === id)
  if (!proposal) throw new Error('The proposal no longer exists.')
  return proposal
}

/**
 * The plan and transactions, computed again from the proposal itself. The
 * stored copies are only a hint: an honest client checks them against what
 * it computes, and refuses to sign if they differ.
 */
export function recheckProposal(proposal: Proposal): { plan: PartyPlan; onboarding: Onboarding } {
  const plan = planParty(proposal.proposal)
  const onboarding = onboardingTransactions(proposal.proposal, proposal.topologyVersion)
  if (
    JSON.stringify(plan) !== JSON.stringify(proposal.plan) ||
    JSON.stringify(onboarding) !== JSON.stringify(proposal.onboarding)
  ) {
    throw new Error('The stored proposal does not match the transactions it describes. Do not sign it.')
  }
  return { plan, onboarding }
}

/** The owners whose signature on the combined hash verifies. */
export function verifiedOwners(plan: PartyPlan, onboarding: Onboarding, signatures: Signature[]): Set<string> {
  const owners = plan.owners.map((o) => o.publicKey)
  return new Set(
    signatures
      .filter((s) => owners.includes(s.publicKey))
      .filter((s) => isValidSignature(s.publicKey, onboarding.combinedHash, s.signature))
      .map((s) => s.publicKey),
  )
}

/** Whether every owner's signature verifies. The party then exists, or its hosts are taking it on. */
export function isComplete(proposal: Proposal): boolean {
  try {
    const { plan, onboarding } = recheckProposal(proposal)
    return verifiedOwners(plan, onboarding, proposal.signatures).size === plan.owners.length
  } catch {
    return false
  }
}

export async function signProposal(id: string, owner: Owner): Promise<void> {
  const proposal = findProposal(id)
  const { plan, onboarding } = recheckProposal(proposal)
  if (!isOwner(plan, owner)) throw new Error('You are not an owner of this party.')
  if (proposal.status !== 'open') throw new Error('The proposal is no longer open.')
  // A stored signature that fails to verify is replaced, not kept.
  if (verifiedOwners(plan, onboarding, proposal.signatures).has(owner.publicKey)) return
  const participant = ownParticipant(plan, owner)
  if (participant !== owner.participantId) {
    throw new Error(`The proposal names ${participant} as your node, but your node is ${owner.participantId}. ${OTHER_NODE}`)
  }
  const signature = await ownerSignature(owner, onboarding, participant)
  const entry: Signature = { publicKey: owner.publicKey, signature, signedAt: now() }
  changeProposal(id, (p) => ({
    ...p,
    signatures: [...p.signatures.filter((s) => s.publicKey !== owner.publicKey), entry],
  }))
}

/** Whether no host has received anything for the proposal. */
export function untouched(proposal: Proposal): boolean {
  return proposal.status === 'open' && Object.keys(proposal.hosts).length === 0
}

/** The participants that host the party for its owners. */
function ownerHosts(plan: PartyPlan): string[] {
  return plan.hosts.filter((h) => roleOf(plan, h) === 'owner')
}

/**
 * Whether every owner's node refused the bundle for certain, none ever
 * accepted it, and no owner's call ever ended without a definite answer.
 */
export function refusedEverywhere(proposal: Proposal): boolean {
  const owners = ownerHosts(proposal.plan)
  return (
    proposal.status === 'open' &&
    !proposal.bundleAccepted &&
    !proposal.ownerAnswerUncertain &&
    owners.length > 0 &&
    owners.every((h) => proposal.hosts[h]?.step === 'failed' && proposal.hosts[h]?.refusedByParticipant)
  )
}

/**
 * The proposer ends the proposal before every owner has signed it, or after
 * every owner's node refused it.
 */
export function withdrawProposal(id: string, owner: Owner): void {
  const proposal = findProposal(id)
  const { plan } = recheckProposal(proposal)
  if (proposal.proposerKey !== owner.publicKey || !isOwner(plan, owner)) {
    throw new Error('Only the proposer can withdraw the proposal.')
  }
  if (!refusedEverywhere(proposal)) {
    if (!untouched(proposal)) throw new Error('A node may already hold the signed bundle. The proposal can only be tried again.')
    if (isComplete(proposal)) throw new Error('Every owner has signed, so the proposal can no longer be withdrawn.')
  }
  changeProposal(id, (p) => ({ ...p, status: 'withdrawn', endedBy: owner.partyId }))
}

/**
 * An owner who has not signed declines. Creation needs every owner, so one
 * rejection ends the proposal.
 */
export function rejectProposal(id: string, owner: Owner): void {
  const proposal = findProposal(id)
  const { plan, onboarding } = recheckProposal(proposal)
  if (!isOwner(plan, owner)) throw new Error('You are not an owner of this party.')
  if (!untouched(proposal)) throw new Error('The proposal is no longer open.')
  if (verifiedOwners(plan, onboarding, proposal.signatures).has(owner.publicKey)) {
    throw new Error('You have already signed.')
  }
  changeProposal(id, (p) => ({ ...p, status: 'rejected', endedBy: owner.partyId }))
}

// ---- Hosting ---------------------------------------------------------------

export function hostStep(proposal: Proposal, participant: string): HostStep | 'waiting' {
  return proposal.hosts[participant]?.step ?? 'waiting'
}

/** Whether every owner's node has received the bundle or hosts the party. */
export function ownersReached(proposal: Proposal): boolean {
  return ownerHosts(proposal.plan).every((h) => ['submitted', 'hosted'].includes(hostStep(proposal, h)))
}

export function partyHosted(proposal: Proposal): boolean {
  return proposal.plan.hosts.every((h) => hostStep(proposal, h) === 'hosted')
}

/** Every host reports the party, but no owner's node took this proposal's bundle. */
export function isUnconfirmed(proposal: Proposal): boolean {
  return partyHosted(proposal) && !proposal.bundleAccepted
}

/** Keeps a host's new report. An unchanged report is not written again. */
function report(id: string, participant: string, next: Omit<HostReport, 'at'>): void {
  const current = findProposal(id).hosts[participant]
  if (
    current?.step === next.step &&
    current.detail === next.detail &&
    current.refusedByParticipant === next.refusedByParticipant
  ) {
    return
  }
  changeProposal(id, (p) => ({ ...p, hosts: { ...p.hosts, [participant]: { ...next, at: now() } } }))
}

async function hostsParty(route: ledger.Route, partyId: string): Promise<boolean> {
  return partyHostedLocally(await ledger.getParty(route, partyId), partyId)
}

/** The allocate bodies. Throws unless every owner signed. */
function requestsOf(proposal: Proposal): AllocationRequests {
  return allocationRequests(
    proposal.proposal,
    proposal.topologyVersion,
    proposal.synchronizerId,
    proposal.signatures.map(({ publicKey, signature }) => ({ publicKey, signature })),
  )
}

/** Marks a host that received its part as hosting, once it reports the party as local. */
async function watch(id: string, participant: string, route: ledger.Route, by: Owner): Promise<void> {
  const proposal = findProposal(id)
  const current = proposal.hosts[participant]
  if (!current || current.step === 'hosted' || current.step === 'failed') return
  try {
    if (await hostsParty(route, proposal.plan.partyId)) {
      report(id, participant, { step: 'hosted', detail: 'Hosts the party.', reportedBy: by.partyId })
    }
  } catch (error) {
    report(id, participant, { step: current.step, detail: `Still waiting: ${failureText(error)}`, reportedBy: by.partyId })
  }
}

// Submissions that this tab runs now, so that a click and the automatic
// submission do not send the same bundle at once.
const submitting = new Set<string>()

/**
 * Sends every transaction and every owner signature to the owner's node,
 * which is that node's consent to host the party. A node that already hosts
 * the party is skipped, and one that says the party already exists counts as
 * a success.
 */
async function submit(id: string, owner: Owner, extension: WalletExtension): Promise<void> {
  if (submitting.has(id)) return
  submitting.add(id)
  try {
    const proposal = findProposal(id)
    const { plan } = recheckProposal(proposal)
    const participant = ownParticipant(plan, owner)
    if (proposal.status !== 'open') throw new Error('The proposal is no longer open.')
    const requests = requestsOf(proposal)
    const node = ledger.throughWallet(extension)
    await checkWalletNode(extension, participant, SIGNED_WITH)
    const reportedBy = owner.partyId
    const hosted = await hostsParty(node, plan.partyId)
    // Another tab may have selected another account during the lookup. The
    // lookup's answer and the allocation must both come from the owner's
    // account on the owner's node, so both are checked again right here.
    await checkWalletNode(extension, participant, SIGNED_WITH)
    await checkWalletAccount(owner, extension)
    if (hosted) {
      report(id, participant, { step: 'hosted', detail: 'Already hosts the party.', reportedBy })
      return
    }
    try {
      await ledger.allocateExternalParty(node, requests.allocate)
    } catch (error) {
      const answer = error instanceof ledger.LedgerError ? error.answer : undefined
      const refusal = allocateRefusal(answer, plan.partyId)
      if (refusal === 'partyExists') {
        report(id, participant, { step: 'submitted', detail: 'Says the party already exists.', reportedBy })
        return
      }
      const definite = error instanceof ledger.LedgerError && error.isRefusal
      if (!definite) changeProposal(id, (p) => ({ ...p, ownerAnswerUncertain: true }))
      const said = failureText(error)
      report(id, participant, {
        step: 'failed',
        detail: refusal === 'namespaceConflict' ? `${NAMESPACE_CONFLICT}\nThe participant said: ${said}` : said,
        refusedByParticipant: definite,
        reportedBy,
      })
      return
    }
    report(id, participant, { step: 'submitted', detail: 'Received every transaction and the owner signatures.', reportedBy })
    changeProposal(id, (p) => ({ ...p, bundleAccepted: true }))
  } finally {
    submitting.delete(id)
  }
}

/** Sends the allocation to the owner's node again, after a failed attempt. */
export async function submitToOwnNode(id: string, owner: Owner): Promise<void> {
  const { extension } = await ownerWallet(owner, { connect: true })
  await submit(id, owner, extension)
}

/**
 * Does this tab's part for every proposal that every owner has signed: sends
 * the allocation to the owner's own node once, then watches that node and
 * each approved covalidator until they host the party. A failed submission
 * waits for Try again. Returns what kept the owner's node from its part, for
 * the page to show.
 */
export async function hostOwnParties(owner: Owner): Promise<string | null> {
  const complete = proposalsOf(getProposals(), owner).filter((p) => p.status === 'open' && isComplete(p))
  for (const proposal of complete) {
    for (const participant of proposal.plan.hosts) {
      const covalidator = roleOf(proposal.plan, participant) === 'covalidator' && covalidatorOf(participant)
      if (covalidator) await watch(proposal.id, participant, ledger.jsonApi(covalidator), owner)
    }
  }
  const own = complete.filter((p) => ['waiting', 'submitted'].includes(hostStep(p, ownParticipant(p.plan, owner))))
  if (own.length === 0) return null
  let extension: WalletExtension
  try {
    extension = (await ownerWallet(owner, { connect: false })).extension
  } catch (error) {
    return `Your node cannot take its part in your new parties yet. ${message(error)}`
  }
  let notice: string | null = null
  for (const proposal of own) {
    const participant = ownParticipant(proposal.plan, owner)
    try {
      if (hostStep(proposal, participant) === 'waiting') await submit(proposal.id, owner, extension)
      else await watch(proposal.id, participant, ledger.throughWallet(extension), owner)
    } catch (error) {
      notice ??= message(error)
    }
  }
  return notice
}

/**
 * Sends a covalidator's hosting approval, which stands in for the approval
 * that the covalidator's DecMan gives in real life. The owners' nodes go
 * first, the order that the localnet integration test covers.
 */
export async function approveAsCovalidator(id: string, participant: string, owner: Owner): Promise<void> {
  const proposal = findProposal(id)
  const { plan } = recheckProposal(proposal)
  if (!isOwner(plan, owner)) throw new Error('You are not an owner of this party.')
  if (roleOf(plan, participant) !== 'covalidator') throw new Error('This host is not a covalidator.')
  if (proposal.status !== 'open') throw new Error('The proposal is no longer open.')
  if (!ownersReached(proposal)) throw new Error("Every owner's node must receive the party first.")
  const covalidator = covalidatorOf(participant)
  if (!covalidator) throw new Error(`This browser does not know covalidator ${participant}. Add it on the Settings page.`)
  const requests = requestsOf(proposal)
  const route = ledger.jsonApi(covalidator)
  const reportedBy = owner.partyId
  if (await hostsParty(route, plan.partyId)) {
    report(id, participant, { step: 'hosted', detail: 'Already hosts the party.', reportedBy })
    return
  }
  try {
    await ledger.allocateExternalParty(route, requests.hostingApproval)
  } catch (error) {
    const answer = error instanceof ledger.LedgerError ? error.answer : undefined
    if (allocateRefusal(answer, plan.partyId) === 'partyExists') {
      report(id, participant, { step: 'approved', detail: 'Says the party already exists.', reportedBy })
      return
    }
    const definite = error instanceof ledger.LedgerError && error.isRefusal
    report(id, participant, { step: 'failed', detail: failureText(error), refusedByParticipant: definite, reportedBy })
    return
  }
  report(id, participant, { step: 'approved', detail: 'Signed its hosting approval.', reportedBy })
}
