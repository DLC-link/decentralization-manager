// The party proposals that the logged-in owner's party sees: the
// SigningRequest contracts on the ledger, read through the owner's wallet.
// The tab keeps the last read in memory. Nothing about the hosts goes on the
// ledger, so the tab also keeps what it saw each host do.
import { useSyncExternalStore } from 'react'

import {
  activeProposalsRequest,
  onboardingTransactions,
  parseProposalContract,
  planParty,
  type Onboarding,
  type PartyPlan,
  type PartyProposal,
  type ProposalSignature,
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
  invalid: InvalidContract[]
  /** The read returned the gateway's limit, so some proposals may be missing. */
  possiblyTruncated: boolean
  /** By party id and host. */
  hosts: Record<string, HostReport>
}

const EMPTY: Snapshot = { party: null, offset: null, proposals: [], invalid: [], possiblyTruncated: false, hosts: {} }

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

/** Forgets every proposal and host report, at log in and at log out. */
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
  const next = Math.min(...snapshot.proposals.map((p) => Date.parse(p.deadline)).filter((at) => at > now))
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

/**
 * Reads the proposal contracts that `party` sees, through `route` to the
 * party's node, unless the ledger has not moved since the last read. A read
 * that ends after `from` ended keeps nothing.
 */
export async function refreshProposals(route: ledger.Route, party: string, from: Login = login): Promise<void> {
  const offset = await ledger.ledgerEnd(route)
  if (from !== login) return
  if (snapshot.party === party && snapshot.offset !== null && offset <= snapshot.offset) return
  const { contracts, possiblyTruncated } = await ledger.activeContracts(route, activeProposalsRequest(party, offset))
  if (from !== login) return
  const proposals: Proposal[] = []
  const invalid: InvalidContract[] = []
  for (const event of contracts.map(createdEvent)) {
    if (!event) continue
    try {
      proposals.push(proposalOf(event))
    } catch (error) {
      invalid.push({ contractId: event.contractId, reason: error instanceof Error ? error.message : String(error) })
    }
  }
  // A read that started earlier may end later. The newest offset wins.
  if (snapshot.party === party && snapshot.offset !== null && offset < snapshot.offset) return
  change({ ...snapshot, party, offset, proposals, invalid, possiblyTruncated })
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
