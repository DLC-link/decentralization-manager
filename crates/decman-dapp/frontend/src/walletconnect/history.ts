// What happened to the connections and requests of connected dApps, kept in
// localStorage per owner. An entry holds names, ids and outcomes, and nothing
// secret. A transaction that waits for the owners stays here too, so a reload
// keeps following it. So does an outcome that the dApp has not received yet.
import type { TransactionOutcome } from './transactions'

export type HistoryStatus =
  | 'connected'
  | 'connection rejected'
  | 'connection refused'
  | 'disconnected'
  | 'refused'
  | 'rejected'
  | 'expired'
  | 'proposed'
  | 'executed'
  | 'not executed'
  | 'failed'

/** How the dApp learned the outcome of a transaction. */
export type Reported = 'answer' | 'event' | 'not reported'

export type HistoryEntry = {
  id: string
  /** When the entry last changed, as an ISO time. */
  at: string
  dapp: { name: string; url: string }
  party: string | null
  /** The WalletConnect method, or absent for a connection. */
  method?: string
  summary: string
  status: HistoryStatus
  detail?: string
  /** For a transaction: what is needed to report its outcome to the dApp. */
  topic?: string
  chain?: string
  requestId?: number
  commandId?: string
  proposalId?: string
  updateId?: string
  reported?: Reported
  /** For a settled transaction: its outcome, so the request can be answered again. */
  outcome?: TransactionOutcome
  /** Whether WalletKit still holds the request, and the dApp has not received the answer. */
  answerDue?: boolean
}

/**
 * The history keeps this many entries. It is a soft bound. Past it, the
 * oldest refused requests go first, then the oldest other settled entries,
 * also when a proposal settles. So a dApp's refused calls cannot push out the
 * owner's other records. A proposal that waits for the owners always stays,
 * because the dApp still needs its outcome. An outcome whose answer is due
 * stays too. So the history grows past the bound while more proposals wait.
 */
export const HISTORY_LIMIT = 200

/** The most characters of an entry's texts. A dApp's text can reach them. */
const MAX_TEXT = { name: 100, url: 300, summary: 200, detail: 500 } as const

const cut = (text: string, max: number) => (text.length > max ? `${text.slice(0, max)}…` : text)

/** Whether an entry stays, whatever the bound and whatever the owner clears. */
const mustKeep = (entry: HistoryEntry) => entry.status === 'proposed' || entry.answerDue === true

/** Drops the oldest entries that may go, until the bound holds or only those that must stay are left. */
function trim(entries: HistoryEntry[]): HistoryEntry[] {
  let excess = entries.length - HISTORY_LIMIT
  if (excess <= 0) return entries
  const kept = [...entries]
  for (const mayGo of [(e: HistoryEntry) => e.status === 'refused' && !mustKeep(e), (e: HistoryEntry) => !mustKeep(e)]) {
    for (let i = kept.length - 1; i >= 0 && excess > 0; i -= 1) {
      if (mayGo(kept[i])) {
        kept.splice(i, 1)
        excess -= 1
      }
    }
  }
  return kept
}

const storageKey = (owner: string) => `decman-dapp-walletconnect-history-v1:${owner}`

export class History {
  private entries: HistoryEntry[]
  private readonly key: string
  private readonly listeners = new Set<() => void>()

  constructor(owner: string) {
    this.key = storageKey(owner)
    this.entries = this.load()
  }

  private load(): HistoryEntry[] {
    try {
      const value: unknown = JSON.parse(localStorage.getItem(this.key) ?? '[]')
      return Array.isArray(value) ? (value as HistoryEntry[]) : []
    } catch {
      return []
    }
  }

  private save(): void {
    try {
      localStorage.setItem(this.key, JSON.stringify(this.entries))
    } catch {
      // Blocked or full storage. The history then lasts until the page reloads.
    }
    this.listeners.forEach((listener) => listener())
  }

  /** The entries, newest first. The array changes identity on every change. */
  readonly list = (): HistoryEntry[] => this.entries

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  add(entry: Omit<HistoryEntry, 'id' | 'at'>): HistoryEntry {
    const added: HistoryEntry = {
      ...entry,
      // Only the name and URL, whatever else the caller's object holds.
      dapp: { name: cut(entry.dapp.name, MAX_TEXT.name), url: cut(entry.dapp.url, MAX_TEXT.url) },
      summary: cut(entry.summary, MAX_TEXT.summary),
      ...(entry.detail === undefined ? {} : { detail: cut(entry.detail, MAX_TEXT.detail) }),
      id: crypto.randomUUID(),
      at: new Date().toISOString(),
    }
    this.entries = trim([added, ...this.entries])
    this.save()
    return added
  }

  /** Changes an entry. A proposal that settles may bring the history back to its bound. */
  update(id: string, change: Partial<Omit<HistoryEntry, 'id'>>): void {
    this.entries = trim(this.entries.map((e) => (e.id === id ? { ...e, ...change, at: new Date().toISOString() } : e)))
    this.save()
  }

  /** The transactions whose proposals wait for the owners. */
  proposed(): HistoryEntry[] {
    return this.entries.filter((e) => e.status === 'proposed')
  }

  /** The transaction that the owner proposed for request `requestId` on `topic`, if any. */
  forRequest(topic: string, requestId: number): HistoryEntry | undefined {
    return this.entries.find((e) => e.topic === topic && e.requestId === requestId)
  }

  /** The settled transactions whose requests still wait for the answer. */
  answersDue(): HistoryEntry[] {
    return this.entries.filter((e) => e.answerDue === true)
  }

  clear(): void {
    this.entries = this.entries.filter(mustKeep)
    this.save()
  }
}
