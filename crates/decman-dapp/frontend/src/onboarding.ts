// Creating a party. The Rust code builds the topology transactions, the
// request bodies and the proposal contract's commands. This file signs
// through the owner's wallet, keeps the proposal in a contract on the ledger,
// and sends each host its part: an owner's node through that owner's wallet,
// and a covalidator through its JSON Ledger API.
import {
  allocateRefusal,
  allocationRequests,
  createProposalCommand,
  generateTopologyRequest,
  isValidSignature,
  onboardingTransactions,
  partyHostedLocally,
  planParty,
  proposalChoiceCommand,
  topologyVersionOfGenerated,
  type AllocateRefusal,
  type AllocationRequests,
  type LedgerCommand,
  type Onboarding,
  type PartyPlan,
  type PartyProposal,
  type ProposalChoice,
} from './checks'
import { partyHint, shortHex } from './format'
import * as ledger from './ledger'
import {
  currentLogin,
  getSnapshot,
  hostReport,
  isComplete,
  refreshProposals,
  setHostReport,
  type HostReport,
  type Login,
  type HostStep,
  type Proposal,
  verifiedOwners,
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
  walletPrepareExecuteAndWait,
  walletStatus,
  type WalletExtension,
} from './walletExtension'

// Canton refuses a namespace definition at serial 1 that differs from the one
// these owners already have. The cause is often another threshold, but the
// participant's own text says what Canton found.
const NAMESPACE_CONFLICT =
  "These owners' namespace already exists with a different definition, for example another namespace threshold."

// Canton refuses an allocation by a user without the rights, or past its
// quota, with a redacted PERMISSION_DENIED. Its text names no cause.
const NOT_PERMITTED =
  "Your user on your node may not allocate this party. A user without admin rights may allocate only as many parties as the node's max-self-allocated-parties setting allows. Its default is 0. Ask your node's operator for the rights or a higher limit."

/** What the page adds to a refusal's own text, for the refusals that the dApp can explain. */
const EXPLAINED_REFUSALS: Partial<Record<AllocateRefusal, string>> = {
  namespaceConflict: NAMESPACE_CONFLICT,
  notPermitted: NOT_PERMITTED,
}

/** Shown on every party page, since the dApp reads no topology yet. */
export const TOPOLOGY_NOTE =
  "The thresholds and hosts shown come from the proposal. The dApp cannot read the party's topology yet."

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
export async function ownerWallet(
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

const otherNodeText = (reached: string, participant: string, then: string) =>
  `Your wallet's node is ${reached}, but the proposal names ${participant} as your node. ${then}`

/**
 * Refuses unless the wallet's node is `participant`, the node that the
 * proposal names for the owner. `then` says what the owner can do instead.
 */
async function checkWalletNode(extension: WalletExtension, participant: string, then: string): Promise<void> {
  const reached = await ledger.participantId(ledger.throughWallet(extension))
  if (reached !== participant) throw new Error(otherNodeText(reached, participant, then))
}

/**
 * A submission error that does not go away by itself. The submission
 * reports it as failed, so that the polls wait for Try again.
 */
class LastingError extends Error {}

/**
 * Refuses unless the wallet reaches the node that the proposal names for
 * the owner. Another tab may select another account, which reaches its own
 * node, and select the owner's account again later. That error passes by
 * itself. The owner's own account on another node is a LastingError.
 */
async function checkOwnNode(owner: Owner, extension: WalletExtension, participant: string): Promise<void> {
  const reached = await ledger.participantId(ledger.throughWallet(extension))
  if (reached === participant) return
  await checkWalletAccount(owner, extension)
  throw new LastingError(otherNodeText(reached, participant, SIGNED_WITH))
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

/** The proposals in which `owner` is an owner. */
export function proposalsOf(proposals: Proposal[], owner: Owner): Proposal[] {
  return proposals.filter((p) => isOwner(p.plan, owner))
}

export { isComplete, verifiedOwners }

/** The contract says every owner signed, but a signature does not verify. Its party must not be used. */
export function isInvalid(proposal: Proposal): boolean {
  return proposal.completedBy !== null && !isComplete(proposal)
}

/** The deadline has passed, by this browser's clock. */
function isPastDeadline(proposal: Proposal): boolean {
  return Date.parse(proposal.deadline) <= Date.now()
}

/** The deadline passed before every owner signed. Only Close is left. */
export function isExpired(proposal: Proposal): boolean {
  return proposal.completedBy === null && isPastDeadline(proposal)
}

/**
 * Whether an owner can close the proposal: its deadline passed, and it is
 * no valid party. That is an expired proposal, or an invalid one whose
 * contract says every owner signed. A valid complete proposal is the record
 * of its party and stays.
 */
export function isClosable(proposal: Proposal): boolean {
  return isPastDeadline(proposal) && (proposal.completedBy === null || isInvalid(proposal))
}

export function hasSigned(proposal: Proposal, owner: Owner): boolean {
  return proposal.signatures.some((s) => s.signer === owner.partyId)
}

/** Refuses a party id that an open or complete proposal already holds. A party id names one party. */
function checkNewPartyId(partyId: string): void {
  if (getSnapshot().proposals.some((p) => p.plan.partyId === partyId && !isClosable(p))) {
    throw new Error(
      'Your owners already have a proposal or a party with this party id. A party id names one party, so choose another party name.',
    )
  }
}

/**
 * Sends one command as the owner's party, through the owner's wallet, then
 * reads the proposals again. Throws the wallet's own error.
 */
export async function send(owner: Owner, command: LedgerCommand): Promise<void> {
  const from = currentLogin()
  const { extension } = await ownerWallet(owner, { connect: true })
  try {
    await walletPrepareExecuteAndWait(extension, command)
  } finally {
    await refreshProposals(ledger.throughWallet(extension), owner.partyId, from).catch(() => undefined)
  }
}

export const refusedIn = (owner: Owner) => `You refused the transaction in ${owner.providerName}.`

/**
 * Checks the proposal, reads the synchronizer and its topology format from
 * the owner's node, builds the transactions the owners sign, signs them as
 * the proposer, and creates the proposal contract with that signature.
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
  const signature = await ownerSignature(owner, onboardingTransactions(proposal, topologyVersion), owner.participantId)
  const initiator = owner.partyId
  const command = createProposalCommand({ proposal, topologyVersion, synchronizerId, initiator, signature })
  try {
    await send(owner, command)
  } catch (error) {
    throw new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
  }
}

/** Refuses a choice that the owner cannot make on the proposal any more. */
function checkOpen(proposal: Proposal, owner: Owner): void {
  if (!isOwner(proposal.plan, owner)) throw new Error('You are not an owner of this party.')
  if (proposal.completedBy !== null) throw new Error('Every owner has signed, so the proposal is no longer open.')
  // The contract refuses a signature or a rejection from the deadline on, by
  // ledger time. The browser refuses it too, before the wallet prompts.
  if (isExpired(proposal)) throw new Error('The deadline has passed. Only Close is left.')
  if (hasSigned(proposal, owner)) throw new Error('You have already signed.')
}

/**
 * Signs the proposal in the owner's wallet and adds the signature to the
 * contract. If another owner's signature recreated the contract first, the
 * same signature goes to the new contract, once, without a second prompt.
 */
export async function signProposal(proposal: Proposal, owner: Owner): Promise<void> {
  checkOpen(proposal, owner)
  const participant = ownParticipant(proposal.plan, owner)
  if (participant !== owner.participantId) {
    throw new Error(`The proposal names ${participant} as your node, but your node is ${owner.participantId}. ${OTHER_NODE}`)
  }
  const signature = await ownerSignature(owner, proposal.onboarding, participant)
  const sign = (contractId: string) =>
    send(
      owner,
      proposalChoiceCommand(contractId, { choice: 'sign', signer: owner.partyId, publicKey: owner.publicKey, signature }),
    )
  try {
    await sign(proposal.contractId)
  } catch (error) {
    const fail = () => new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
    if (error instanceof WalletExtensionError && error.code === WALLET_ERROR.userRejected) throw fail()
    const { combinedHash } = proposal.onboarding
    const now = getSnapshot().proposals.find((p) => p.onboarding.combinedHash === combinedHash)
    if (!now || now.contractId === proposal.contractId) throw fail()
    if (hasSigned(now, owner)) return
    checkOpen(now, owner)
    try {
      await sign(now.contractId)
    } catch (retry) {
      throw new Error(walletFailure(retry, owner.providerName, refusedIn(owner)))
    }
  }
}

async function exercise(owner: Owner, proposal: Proposal, choice: ProposalChoice): Promise<void> {
  try {
    await send(owner, proposalChoiceCommand(proposal.contractId, choice))
  } catch (error) {
    throw new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
  }
}

/** An owner who has not signed declines. Creation needs every owner, so the contract ends. */
export async function rejectProposal(proposal: Proposal, owner: Owner): Promise<void> {
  checkOpen(proposal, owner)
  await exercise(owner, proposal, { choice: 'reject', signer: owner.partyId })
}

/** The proposer ends the proposal before every owner has signed it. */
export async function withdrawProposal(proposal: Proposal, owner: Owner): Promise<void> {
  if (proposal.initiator !== owner.partyId) throw new Error('Only the proposer can withdraw the proposal.')
  if (proposal.completedBy !== null) throw new Error('Every owner has signed, so the proposal can no longer be withdrawn.')
  await exercise(owner, proposal, { choice: 'withdraw', actor: owner.partyId })
}

/**
 * Any owner ends a proposal whose deadline passed before every owner signed,
 * or an invalid one whose contract says every owner signed. The contract
 * closes any request from its deadline on, a complete one too. The dApp
 * keeps a valid complete one, since its party list comes from it.
 */
export async function closeProposal(proposal: Proposal, owner: Owner): Promise<void> {
  if (!isOwner(proposal.plan, owner)) throw new Error('You are not an owner of this party.')
  if (!isPastDeadline(proposal)) throw new Error('Only a proposal past its deadline can be closed.')
  if (!isClosable(proposal)) throw new Error('Every owner signed, so the proposal is the record of the party and stays.')
  await exercise(owner, proposal, { choice: 'close', signer: owner.partyId })
}

// ---- Hosting ---------------------------------------------------------------

/**
 * What this tab knows of a host. Only the owner's node and the covalidators
 * that this browser knows are visible from here.
 */
export function hostStep(proposal: Proposal, participant: string, owner: Owner): HostStep | 'waiting' | 'unknown' {
  const { plan } = proposal
  const own = participant === ownParticipant(plan, owner)
  if (!own && !(roleOf(plan, participant) === 'covalidator' && covalidatorOf(participant))) return 'unknown'
  return hostReport(plan.partyId, participant)?.step ?? 'waiting'
}

/** The text that this tab keeps of a host's last result. */
export function hostDetail(proposal: Proposal, participant: string): string | undefined {
  return hostReport(proposal.plan.partyId, participant)?.detail
}

/** Whether the owner's node has received the party or hosts it. */
export function ownNodeReached(proposal: Proposal, owner: Owner): boolean {
  return ['submitted', 'hosted'].includes(hostStep(proposal, ownParticipant(proposal.plan, owner), owner))
}

export function hostedByOwnNode(proposal: Proposal, owner: Owner): boolean {
  return hostStep(proposal, ownParticipant(proposal.plan, owner), owner) === 'hosted'
}

function report(from: Login, proposal: Proposal, participant: string, next: Omit<HostReport, 'at'>): void {
  setHostReport(proposal.plan.partyId, participant, next, from)
}

async function hostsParty(route: ledger.Route, partyId: string): Promise<boolean> {
  return partyHostedLocally(await ledger.getParty(route, partyId), partyId)
}

/** Marks a host as hosting once it reports the party as local. */
async function check(from: Login, proposal: Proposal, participant: string, route: ledger.Route): Promise<void> {
  const current = hostReport(proposal.plan.partyId, participant)
  if (current?.step === 'hosted') return
  try {
    if (await hostsParty(route, proposal.plan.partyId)) {
      report(from, proposal, participant, { step: 'hosted', detail: 'Hosts the party.' })
    }
  } catch (error) {
    if (current) report(from, proposal, participant, { step: current.step, detail: `Still waiting: ${failureText(error)}` })
  }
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

/**
 * How long one background poll may take before the next poll may start. A
 * submission's reads before the allocation have the same bound.
 */
export const POLL_TIMEOUT_MS = 60_000

/**
 * How long an allocation waits for the owner's wallet before Try again may
 * send another. The wallet call itself has no bound, since the owner may
 * take minutes to approve.
 */
export const ALLOCATION_WAIT_MS = 5 * 60_000

/** A submission that this tab runs now. */
interface Attempt {
  /** Its reads before the allocation ran past their bound. */
  expired: boolean
  /** When it sent the allocation, by this browser's clock. */
  allocatingSince: number | null
}

// Submissions that this tab runs now, so that a click and the automatic
// submission do not send the same bundle at once. An attempt whose reads ran
// past their bound gives way to the next attempt, and never allocates. An
// allocation that has waited ALLOCATION_WAIT_MS gives way to Try again, but
// not to a poll, so the owner never gets a second wallet prompt unasked.
const submitting = new Map<string, Attempt>()

const waitsLong = (attempt: Attempt) =>
  attempt.allocatingSince !== null && Date.now() - attempt.allocatingSince >= ALLOCATION_WAIT_MS

/** Whether this tab's allocation of the party has waited ALLOCATION_WAIT_MS for the owner's wallet. */
export function allocationWaitsLong(proposal: Proposal): boolean {
  const attempt = submitting.get(proposal.plan.partyId)
  return attempt !== undefined && waitsLong(attempt)
}

/** The page's notice while an allocation waits long for the wallet. */
function allocationWaitText(owner: Owner, proposal: Proposal): string {
  const minutes = ALLOCATION_WAIT_MS / 60_000
  return `${owner.providerName} has not answered the request to host ${partyHint(proposal.plan.partyId)} on your node for ${minutes} minutes. Approve it in the wallet. If the wallet shows no request, use Try again on your node on the Proposals page.`
}

/**
 * The checks before the allocation: the allocate bodies, the owner's node,
 * and whether that node already hosts the party. An error that does not go
 * away by itself is a LastingError. A wallet read that fails, or another
 * selected account, may pass by itself.
 */
async function checkBeforeAllocation(
  proposal: Proposal,
  owner: Owner,
  extension: WalletExtension,
  participant: string,
): Promise<{ requests: AllocationRequests; hosted: boolean }> {
  let requests: AllocationRequests
  try {
    requests = requestsOf(proposal)
  } catch (error) {
    // The contract's signatures and synchronizer do not change.
    throw new LastingError(message(error))
  }
  await checkOwnNode(owner, extension, participant)
  const hosted = await hostsParty(ledger.throughWallet(extension), proposal.plan.partyId)
  // Another tab may have selected another account during the lookup. The
  // lookup's answer and the allocation must both come from the owner's
  // account on the owner's node, so both are checked again right here.
  await checkOwnNode(owner, extension, participant)
  await checkWalletAccount(owner, extension)
  return { requests, hosted }
}

/**
 * Sends every transaction and every owner signature to the owner's node,
 * which is that node's consent to host the party. A node that already hosts
 * the party is skipped, and one that says the party already exists counts as
 * a success. A check that fails for good reports the node as failed, so the
 * polls wait for Try again. Any other error is thrown, and the next poll
 * tries again. The reads before the allocation have `timeoutMs`. The
 * allocation has no bound. Once it has waited ALLOCATION_WAIT_MS, a `retry`
 * may send another while it waits. A late answer still writes its report.
 */
async function submit(
  from: Login,
  proposal: Proposal,
  owner: Owner,
  extension: WalletExtension,
  timeoutMs: number,
  retry = false,
): Promise<void> {
  const { plan } = proposal
  const running = submitting.get(plan.partyId)
  if (running && !running.expired && !(retry && waitsLong(running))) return
  const attempt: Attempt = { expired: false, allocatingSince: null }
  submitting.set(plan.partyId, attempt)
  const bound = setTimeout(() => (attempt.expired = true), timeoutMs)
  try {
    const participant = ownParticipant(plan, owner)
    const node = ledger.throughWallet(extension)
    let checked: { requests: AllocationRequests; hosted: boolean }
    try {
      checked = await checkBeforeAllocation(proposal, owner, extension, participant)
    } catch (error) {
      // A later attempt may run now, so an expired one reports nothing.
      if (!(error instanceof LastingError) || attempt.expired) throw error
      report(from, proposal, participant, { step: 'failed', detail: error.message })
      return
    }
    const { requests, hosted } = checked
    // A later attempt may run now. This one ends without a word.
    if (attempt.expired) return
    clearTimeout(bound)
    if (hosted) {
      report(from, proposal, participant, { step: 'hosted', detail: 'Already hosts the party.' })
      return
    }
    attempt.allocatingSince = Date.now()
    try {
      await ledger.allocateExternalParty(node, requests.allocate)
    } catch (error) {
      const answer = error instanceof ledger.LedgerError ? error.answer : undefined
      const refusal = allocateRefusal(answer, plan.partyId)
      if (refusal === 'partyExists') {
        report(from, proposal, participant, { step: 'submitted', detail: 'Says the party already exists.' })
        return
      }
      const said = failureText(error)
      const explained = EXPLAINED_REFUSALS[refusal]
      const detail = explained ? `${explained}\nThe participant said: ${said}` : said
      report(from, proposal, participant, { step: 'failed', detail })
      return
    }
    report(from, proposal, participant, { step: 'submitted', detail: 'Received every transaction and the owner signatures.' })
  } finally {
    clearTimeout(bound)
    if (submitting.get(plan.partyId) === attempt) submitting.delete(plan.partyId)
  }
}

/**
 * Sends the allocation to the owner's node again, after a failed attempt or
 * one that has waited ALLOCATION_WAIT_MS for the wallet.
 */
export async function submitToOwnNode(proposal: Proposal, owner: Owner): Promise<void> {
  const from = currentLogin()
  if (!isComplete(proposal)) throw new Error('Every owner must sign first.')
  const { extension } = await ownerWallet(owner, { connect: true })
  await submit(from, proposal, owner, extension, POLL_TIMEOUT_MS, true)
}

/**
 * One poll of this tab. Reads the owner's proposals when the ledger moved.
 * Then, for each complete party, checks the covalidators that this browser
 * knows, and sends the party to the owner's node once. A failed submission
 * waits for Try again. A read that fails, or another selected account, stops
 * the submission until the next poll. The submission's reads before the
 * allocation have `timeoutMs`. Returns what the page should say, if anything.
 */
export async function pollLedger(owner: Owner, timeoutMs = POLL_TIMEOUT_MS): Promise<string | null> {
  const from = currentLogin()
  let extension: WalletExtension
  try {
    extension = (await ownerWallet(owner, { connect: false })).extension
  } catch (error) {
    return `This tab cannot read your proposals now. ${message(error)}`
  }
  const node = ledger.throughWallet(extension)
  try {
    await refreshProposals(node, owner.partyId, from)
  } catch (error) {
    return `This tab cannot read your proposals now. ${message(error)}`
  }
  let notice: string | null = null
  for (const proposal of proposalsOf(getSnapshot().proposals, owner).filter(isComplete)) {
    const { plan } = proposal
    try {
      const own = ownParticipant(plan, owner)
      await check(from, proposal, own, node)
      if (hostStep(proposal, own, owner) === 'waiting') await submit(from, proposal, owner, extension, timeoutMs)
      if (allocationWaitsLong(proposal)) notice ??= allocationWaitText(owner, proposal)
      for (const participant of plan.hosts) {
        const covalidator = roleOf(plan, participant) === 'covalidator' && covalidatorOf(participant)
        if (covalidator) await check(from, proposal, participant, ledger.jsonApi(covalidator))
      }
    } catch (error) {
      notice ??= message(error)
    }
  }
  return notice
}

/**
 * Runs the background polls of `owner`, one at a time, and passes each
 * settled poll's notice to `onNotice`. A poll that has not settled after
 * `timeoutMs`, for example because the wallet never answered a read, no
 * longer holds the next poll, and its late notice is dropped. The polls
 * show no wallet prompt, so this bound never cuts an approval short.
 */
export function backgroundPolls(
  owner: Owner,
  onNotice: (notice: string | null) => void,
  timeoutMs = POLL_TIMEOUT_MS,
): { run: () => void; stop: () => void } {
  let stopped = false
  // The poll in progress, and whether a run was asked for meanwhile.
  let running: object | null = null
  let again = false
  let timer: ReturnType<typeof setTimeout> | undefined
  const end = (poll: object, notice: string | null) => {
    if (running !== poll) return
    clearTimeout(timer)
    running = null
    if (stopped) return
    onNotice(notice)
    if (again) run()
  }
  const run = () => {
    if (stopped) return
    if (running) {
      again = true
      return
    }
    const poll = {}
    running = poll
    again = false
    timer = setTimeout(
      () => end(poll, `${owner.providerName} did not answer this tab's reads in time. The tab tries again on its next poll.`),
      timeoutMs,
    )
    pollLedger(owner, timeoutMs).then(
      (notice) => end(poll, notice),
      (error: unknown) => end(poll, message(error)),
    )
  }
  const stop = () => {
    stopped = true
    clearTimeout(timer)
  }
  return { run, stop }
}

/**
 * Sends a covalidator's hosting approval, which stands in for the approval
 * that the covalidator's DecMan gives in real life. The owner's own node
 * goes first.
 */
export async function approveAsCovalidator(proposal: Proposal, participant: string, owner: Owner): Promise<void> {
  const from = currentLogin()
  const { plan } = proposal
  if (!isOwner(plan, owner)) throw new Error('You are not an owner of this party.')
  if (roleOf(plan, participant) !== 'covalidator') throw new Error('This host is not a covalidator.')
  if (!isComplete(proposal)) throw new Error('Every owner must sign first.')
  if (!ownNodeReached(proposal, owner)) throw new Error('Your node must receive the party first.')
  const covalidator = covalidatorOf(participant)
  if (!covalidator) throw new Error(`This browser does not know covalidator ${participant}. Add it on the Settings page.`)
  const requests = requestsOf(proposal)
  const route = ledger.jsonApi(covalidator)
  if (await hostsParty(route, plan.partyId)) {
    report(from, proposal, participant, { step: 'hosted', detail: 'Already hosts the party.' })
    return
  }
  try {
    await ledger.allocateExternalParty(route, requests.hostingApproval)
  } catch (error) {
    const answer = error instanceof ledger.LedgerError ? error.answer : undefined
    if (allocateRefusal(answer, plan.partyId) === 'partyExists') {
      report(from, proposal, participant, { step: 'approved', detail: 'Says the party already exists.' })
      return
    }
    report(from, proposal, participant, { step: 'failed', detail: failureText(error) })
    return
  }
  report(from, proposal, participant, { step: 'approved', detail: 'Signed its hosting approval.' })
}
