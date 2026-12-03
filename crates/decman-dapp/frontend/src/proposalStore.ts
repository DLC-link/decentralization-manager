// Proposals, owner signatures and host reports, kept in localStorage and
// shared live between the tabs of this browser. The coordination contract on
// the ledger replaces this module, and until then two computers cannot share
// proposals.
import { useSyncExternalStore } from 'react'

import type { Onboarding, PartyPlan, PartyProposal } from './checks'

export type Signature = { publicKey: string; signature: string; signedAt: string }

export type HostStep = 'approved' | 'submitted' | 'hosted' | 'failed'

/** What one host did, as the tab that reached it saw it. A host without a report is waiting. */
export type HostReport = {
  step: HostStep
  detail?: string
  /** The participant itself refused with a 4xx, as opposed to a 5xx, a timeout or a network error. */
  refusedByParticipant?: boolean
  reportedBy: string
  at: string
}

export type Proposal = {
  id: string
  createdAt: string
  /** The proposer's public key. Only the proposer may withdraw. */
  proposerKey: string
  /** Each owner's name from their signing info, by public key. */
  ownerNames: Record<string, string>
  proposal: PartyProposal
  plan: PartyPlan
  synchronizerId: string
  topologyVersion: number
  onboarding: Onboarding
  signatures: Signature[]
  status: 'open' | 'withdrawn' | 'rejected'
  /** Who withdrew or rejected the proposal. */
  endedBy?: string
  /** Each host's last report, by participant id. */
  hosts: Record<string, HostReport>
  /**
   * Whether an owner's participant answered 2xx to the full bundle while it
   * did not host the party yet. That shows only that the participant
   * accepted the bundle at that moment.
   */
  bundleAccepted?: boolean
  /**
   * Whether an owner's call ended without a definite answer: a timeout, a
   * network error or a 5xx. The bundle may then sit at that participant.
   */
  ownerAnswerUncertain?: boolean
}

const STORAGE_KEY = 'decman-dapp-proposals-v1'

// Storage can be blocked, for example in a private window. The proposals then
// stay in this tab until it reloads.
let memory: string | null = null
let snapshot: { raw: string | null; proposals: Proposal[] } = { raw: null, proposals: [] }

function readRaw(): string | null {
  try {
    return localStorage.getItem(STORAGE_KEY)
  } catch {
    return memory
  }
}

function parse(raw: string | null): Proposal[] {
  if (!raw) return []
  try {
    const value: unknown = JSON.parse(raw)
    return Array.isArray(value) ? (value as Proposal[]) : []
  } catch {
    return []
  }
}

/** The stored proposals, read again from storage, so another tab's change shows at once. */
export function getProposals(): Proposal[] {
  const raw = readRaw()
  if (raw !== snapshot.raw) snapshot = { raw, proposals: parse(raw) }
  return snapshot.proposals
}

const listeners = new Set<() => void>()
let listening: EventTarget | null = null

const notify = () => listeners.forEach((listener) => listener())

/** The browser fires `storage` in every other tab of this origin after a change. */
function onStorage(event: Event): void {
  const { key } = event as StorageEvent
  if (key === STORAGE_KEY || key === null) notify()
}

export function subscribeProposals(listener: () => void): () => void {
  if (!listening) {
    listening = window
    listening.addEventListener('storage', onStorage)
  }
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
    if (listeners.size === 0 && listening) {
      listening.removeEventListener('storage', onStorage)
      listening = null
    }
  }
}

export function useProposals(): Proposal[] {
  return useSyncExternalStore(subscribeProposals, getProposals)
}

/** Changes the proposals, starting from the latest stored copy, so another tab's change stays. */
function changeProposals(change: (proposals: Proposal[]) => Proposal[]): void {
  const raw = JSON.stringify(change(getProposals()))
  memory = raw
  try {
    localStorage.setItem(STORAGE_KEY, raw)
  } catch {
    // Blocked storage. See `memory`.
  }
  notify()
}

export function addProposal(proposal: Proposal): void {
  changeProposals((proposals) => [proposal, ...proposals])
}

export function changeProposal(id: string, change: (proposal: Proposal) => Proposal): void {
  changeProposals((proposals) => proposals.map((p) => (p.id === id ? change(p) : p)))
}

export function clearProposals(): void {
  memory = null
  try {
    localStorage.removeItem(STORAGE_KEY)
  } catch {
    // Blocked storage. See `memory`.
  }
  notify()
}
