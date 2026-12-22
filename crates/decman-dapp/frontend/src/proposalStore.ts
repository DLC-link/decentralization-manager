// The party proposals and transaction requests that the logged-in owner's
// party sees: the SigningRequest contracts on the ledger, read through the
// owner's wallet. The tab keeps the last read in memory. Nothing about the
// hosts goes on the ledger, so the tab also keeps what it saw each host do,
// and the transactions that it executed.
import { useSyncExternalStore } from 'react'

import {
  activeProposalsRequest,
  isValidSignature,
  onboardingTransactions,
  parseProposalContract,
  parseTransactionProposal,
  planParty,
  type Onboarding,
  type PartyPlan,
  type PartyProposal,
  type ProposalSignature,
  type TransactionProposal,
} from './checks'
import * as ledger from './ledger'

/** A proposal contract, rebuilt in the browser from its parameters. */
export type Proposal = {
  /** Each signature recreates the contract with a new id. */
  contractId: string
  createdAt: string
  /** The proposer's party. Only the proposer may withdraw. */
  initiator: string
  proposal: PartyProposal
  plan: PartyPlan
  synchronizerId: string
  topologyVersion: number
  onboarding: Onboarding
  signatures: ProposalSignature[]
  /** The signer whose signature met the threshold, as the contract says. */
  completedBy: string | null
  deadline: string
}

/**
 * A request to run a transaction as a shared party, checked against the
 * party's creation proposal.
 */
export type TransactionRequest = TransactionProposal & {
  /** Each signature recreates the contract with a new id. */
  contractId: string
  createdAt: string
  /** The contract's arguments, which the execute body is built from. */
  createArgument: unknown
  /** The complete creation proposal of the party. */
  party: Proposal
}

/** What this tab saw happen when it executed a transaction request. */
export type Execution = {
  updateId: string
  marked: boolean
  at: string
  /** The party that acted, and the request's description, for the list of runs. */
  partyId: string
  description: string | null
}

/** A proposal contract that the browser refused. */
export type InvalidContract = { contractId: string; reason: string }

export type HostStep = 'approved' | 'submitted' | 'hosted' | 'failed'

/** What this tab saw one host do. A host without a report is waiting. */
export type HostReport = { step: HostStep; detail?: string; at: string }

export type Snapshot = {
  /** The party whose contracts these are, and the ledger offset of the read. */
  party: string | null
  offset: number | null
  proposals: Proposal[]
  transactions: TransactionRequest[]
  invalid: InvalidContract[]
  /** The read returned the gateway's limit, so some proposals may be missing. */
  possiblyTruncated: boolean
  /** By party id and host. */
  hosts: Record<string, HostReport>
  /** The transaction requests that this tab executed, by request id. */
  executions: Record<string, Execution>
}

const EMPTY: Snapshot = {
  party: null,
  offset: null,
  proposals: [],
  transactions: [],
  invalid: [],
  possiblyTruncated: false,
  hosts: {},
  executions: {},
}

let snapshot = EMPTY
const listeners = new Set<() => void>()

/**
 * Each login of this tab has its own number. A read or a host report that an
 * earlier login started is dropped, so a late answer for the previous owner
 * cannot reach the next owner's snapshot.
 */
export type Login = number

let login: Login = 0

/** The current login, for a read or a host report to carry. */
export function currentLogin(): Login {
  return login
}

/** Forgets every proposal, transaction request, host report and run, at log in and at log out. */
export function clearProposals(): void {
  login += 1
  change(EMPTY)
}

// A browser timer waits at most 2^31 - 1 ms. A later deadline gets a timer
// that wakes the store early, and the store then waits again.
const MAX_TIMER_MS = 2_147_483_647

let deadlineTimer: ReturnType<typeof setTimeout> | undefined

/**
 * Wakes the subscribers when the next deadline passes. A deadline changes
 * what an owner can do, and no ledger update marks it. Without this, an idle
 * page keeps offering Sign and hides Close until something else renders it.
 */
function wakeAtNextDeadline(): void {
  clearTimeout(deadlineTimer)
  deadlineTimer = undefined
  const now = Date.now()
  const deadlines = [...snapshot.proposals, ...snapshot.transactions].map((p) => Date.parse(p.deadline))
  const next = Math.min(...deadlines.filter((at) => at > now))
  if (!Number.isFinite(next)) return
  deadlineTimer = setTimeout(() => change({ ...snapshot }), Math.min(next - now + 1, MAX_TIMER_MS))
}

function change(next: Snapshot): void {
  snapshot = next
  wakeAtNextDeadline()
  listeners.forEach((listener) => listener())
}

export function getSnapshot(): Snapshot {
  return snapshot
}

/** Calls `listener` on every change of the snapshot, and when a deadline passes. Returns the unsubscribe. */
export function subscribeSnapshot(listener: () => void): () => void {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

export function useSnapshot(): Snapshot {
  return useSyncExternalStore(subscribeSnapshot, getSnapshot)
}

type CreatedEvent = { contractId: string; createdAt: string; createArgument: unknown }

/** The created event of an active contract, or null for any other entry of an active-contracts answer. */
function createdEvent(entry: unknown): CreatedEvent | null {
  type Entry = { contractEntry?: { JsActiveContract?: { createdEvent?: Partial<CreatedEvent> } } }
  const event = (entry as Entry | null)?.contractEntry?.JsActiveContract?.createdEvent
  if (typeof event?.contractId !== 'string') return null
  return { contractId: event.contractId, createdAt: String(event.createdAt ?? ''), createArgument: event.createArgument }
}

function proposalOf({ contractId, createdAt, createArgument }: CreatedEvent): Proposal {
  const contract = parseProposalContract(createArgument)
  return {
    contractId,
    createdAt,
    initiator: contract.initiator,
    proposal: contract.proposal,
    plan: planParty(contract.proposal),
    synchronizerId: contract.synchronizerId,
    topologyVersion: contract.topologyVersion,
    onboarding: onboardingTransactions(contract.proposal, contract.topologyVersion),
    signatures: contract.signatures,
    completedBy: contract.completedBy,
    deadline: contract.deadline,
  }
}

/** The owners whose signature on the combined hash verifies. */
export function verifiedOwners(plan: PartyPlan, onboarding: Onboarding, signatures: ProposalSignature[]): Set<string> {
  const owners = plan.owners.map((o) => o.publicKey)
  return new Set(
    signatures
      .filter((s) => owners.includes(s.publicKey))
      .filter((s) => isValidSignature(s.publicKey, onboarding.combinedHash, s.signature))
      .map((s) => s.publicKey),
  )
}

/** The contract says every owner signed, and every signature verifies in the browser. */
export function isComplete(proposal: Proposal): boolean {
  const { plan, onboarding, signatures } = proposal
  return proposal.completedBy !== null && verifiedOwners(plan, onboarding, signatures).size === plan.owners.length
}

const isTransaction = (event: CreatedEvent) =>
  (event.createArgument as { payload?: { tag?: unknown } } | null)?.payload?.tag === 'SubmitTransaction'

/** Reads a transaction request for one of the parties in `proposals`. */
function transactionOf(event: CreatedEvent, proposals: Proposal[]): TransactionRequest {
  const partyId = (event.createArgument as { partyId?: unknown }).partyId
  const party = proposals.find((p) => p.plan.partyId === partyId && isComplete(p))
  if (!party) throw new Error(`The dApp knows no party ${String(partyId)} that you own.`)
  const request = parseTransactionProposal(event.createArgument, party.proposal)
  return { ...request, ...event, party }
}

const reason = (error: unknown) => (error instanceof Error ? error.message : String(error))

/**
 * Reads the request contracts that `party` sees, through `route` to the
 * party's node, unless the ledger has not moved since the last read. A
 * transaction request counts only for a party that a complete creation
 * proposal in the same read creates. A read that ends after `from` ended
 * keeps nothing.
 */
export async function refreshProposals(route: ledger.Route, party: string, from: Login = login): Promise<void> {
  const offset = await ledger.ledgerEnd(route)
  if (from !== login) return
  if (snapshot.party === party && snapshot.offset !== null && offset <= snapshot.offset) return
  const { contracts, possiblyTruncated } = await ledger.activeContracts(route, activeProposalsRequest(party, offset))
  if (from !== login) return
  const events = contracts.map(createdEvent).filter((event) => event !== null)
  const proposals: Proposal[] = []
  const transactions: TransactionRequest[] = []
  const invalid: InvalidContract[] = []
  for (const event of events.filter((e) => !isTransaction(e))) {
    try {
      proposals.push(proposalOf(event))
    } catch (error) {
      invalid.push({ contractId: event.contractId, reason: reason(error) })
    }
  }
  for (const event of events.filter(isTransaction)) {
    try {
      transactions.push(transactionOf(event, proposals))
    } catch (error) {
      invalid.push({ contractId: event.contractId, reason: reason(error) })
    }
  }
  // A read that started earlier may end later. The newest offset wins.
  if (snapshot.party === party && snapshot.offset !== null && offset < snapshot.offset) return
  change({ ...snapshot, party, offset, proposals, transactions, invalid, possiblyTruncated })
}

/**
 * Keeps what this tab saw when it executed a transaction request, unless
 * `from` has ended. Recording the same run on the request later keeps the
 * time that it ran.
 */
export function setExecution(requestId: string, execution: Omit<Execution, 'at'>, from: Login = login): void {
  if (from !== login) return
  const known = snapshot.executions[requestId]
  const at = known?.updateId === execution.updateId ? known.at : new Date().toISOString()
  change({ ...snapshot, executions: { ...snapshot.executions, [requestId]: { ...execution, at } } })
}

const hostKey = (partyId: string, participant: string) => `${partyId} ${participant}`

export function hostReport(partyId: string, participant: string): HostReport | undefined {
  return snapshot.hosts[hostKey(partyId, participant)]
}

/** Keeps a host's new report, unless `from` has ended. An unchanged report changes nothing. */
export function setHostReport(
  partyId: string,
  participant: string,
  next: Omit<HostReport, 'at'>,
  from: Login = login,
): void {
  if (from !== login) return
  const current = hostReport(partyId, participant)
  if (current?.step === next.step && current.detail === next.detail) return
  const report = { ...next, at: new Date().toISOString() }
  change({ ...snapshot, hosts: { ...snapshot.hosts, [hostKey(partyId, participant)]: report } })
}
