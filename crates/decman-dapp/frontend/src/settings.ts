// The covalidators that this browser knows, in localStorage. A covalidator
// hosts a party but holds no owner key. The dApp reaches it with a JSON
// Ledger API URL and a token, to send the approval that stands in for the
// covalidator's DecMan.
import { useSyncExternalStore } from 'react'

import { jsonApi, participantId } from './ledger'

export type Covalidator = { id: string; name: string; apiUrl: string; token: string; participantId: string }

const STORAGE_KEY = 'decman-dapp-covalidators-v1'

let memory: string | null = null
let snapshot: { raw: string | null; covalidators: Covalidator[] } = { raw: null, covalidators: [] }

function readRaw(): string | null {
  try {
    return localStorage.getItem(STORAGE_KEY)
  } catch {
    return memory
  }
}

export function getCovalidators(): Covalidator[] {
  const raw = readRaw()
  if (raw !== snapshot.raw) {
    let covalidators: Covalidator[] = []
    try {
      const value: unknown = raw ? JSON.parse(raw) : []
      if (Array.isArray(value)) covalidators = value as Covalidator[]
    } catch {
      // Unreadable data counts as no covalidators.
    }
    snapshot = { raw, covalidators }
  }
  return snapshot.covalidators
}

export function covalidatorOf(participant: string): Covalidator | undefined {
  return getCovalidators().find((c) => c.participantId === participant)
}

const listeners = new Set<() => void>()
let listening: EventTarget | null = null
const notify = () => listeners.forEach((listener) => listener())

/** Another tab added a covalidator or replaced a token. */
function onStorage(event: Event): void {
  const { key } = event as StorageEvent
  if (key === STORAGE_KEY || key === null) notify()
}

function subscribe(listener: () => void): () => void {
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

export function useCovalidators(): Covalidator[] {
  return useSyncExternalStore(subscribe, getCovalidators)
}

function save(covalidators: Covalidator[] | null): void {
  memory = covalidators ? JSON.stringify(covalidators) : null
  try {
    if (memory) localStorage.setItem(STORAGE_KEY, memory)
    else localStorage.removeItem(STORAGE_KEY)
  } catch {
    // Blocked storage, for example in a private window. See `memory`.
  }
  notify()
}

export function clearCovalidators(): void {
  save(null)
}

/** Whether `url`, a path, stays on this site. */
function onThisSite(url: string): boolean {
  try {
    return new URL(url, location.href).origin === location.origin
  } catch {
    return false
  }
}

// Text copied from a terminal or a document can bring a space or a symbol
// along. The participant then answers 404 or 401, which hides the cause.
const NOT_PRINTABLE_ASCII = /[^\x21-\x7e]/gu

/** `c` named for a person. A character that may look like nothing gets its code point. */
function characterName(c: string): string {
  if (c === ' ') return 'a space'
  if (c === '\t') return 'a tab'
  if (c === '\n' || c === '\r') return 'a line break'
  const code = `U+${(c.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, '0')}`
  return /[\p{L}\p{N}\p{P}\p{S}]/u.test(c) ? `"${c}" (${code})` : `the character ${code}`
}

/** The characters of `value` that a URL or a token cannot have, named for a person. */
function badCharacters(value: string): string | null {
  const names = [...new Set((value.match(NOT_PRINTABLE_ASCII) ?? []).map(characterName))]
  if (names.length === 0) return null
  return names.length === 1 ? names[0] : `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`
}

function checkedUrl(apiUrl: string): string {
  const url = apiUrl.trim()
  if (!url) throw new Error('Enter the JSON Ledger API URL.')
  const bad = badCharacters(url)
  if (bad) throw new Error(`The URL contains ${bad}, which a URL cannot have. Correct the URL and try again.`)
  if (/^https?:\/\//iu.test(url)) return url
  // The browser reads "//host" and "/\host" as another site, not as a path on this one.
  if (url.startsWith('/') && onThisSite(url)) return url
  throw new Error('The URL must start with http://, https:// or a path on this site, such as /participants/sv.')
}

function checkedToken(token: string): string {
  const value = token.trim()
  if (/^bearer\s/iu.test(value)) throw new Error('Remove the word "Bearer" from the start of the token.')
  const bad = badCharacters(value)
  if (bad) throw new Error(`The token contains ${bad}, which a token cannot have. Paste it again.`)
  return value
}

/** Adds a covalidator after its participant reports its id. */
export async function addCovalidator(name: string, apiUrl: string, token: string): Promise<void> {
  if (!name.trim()) throw new Error('Enter a name.')
  const connection = { apiUrl: checkedUrl(apiUrl), token: checkedToken(token) }
  const id = await participantId(jsonApi(connection))
  if (getCovalidators().some((c) => c.participantId === id)) {
    throw new Error(`A covalidator for participant ${id} is already saved.`)
  }
  save([...getCovalidators(), { id: crypto.randomUUID(), name: name.trim(), ...connection, participantId: id }])
}

/**
 * Replaces a covalidator's token, for participants whose tokens expire. The
 * participant must accept the new token and report the same id. Any valid
 * token passes that check, so it does not prove the token has
 * participant-admin rights.
 */
export async function replaceToken(id: string, token: string): Promise<void> {
  const covalidator = getCovalidators().find((c) => c.id === id)
  if (!covalidator) throw new Error('This covalidator no longer exists.')
  const newToken = checkedToken(token)
  const reported = await participantId(jsonApi({ apiUrl: covalidator.apiUrl, token: newToken }))
  if (reported !== covalidator.participantId) {
    throw new Error(
      `The participant at ${covalidator.apiUrl} now reports id ${reported}, not ${covalidator.participantId}. Add it again as a new covalidator.`,
    )
  }
  save(getCovalidators().map((c) => (c.id === id ? { ...c, token: newToken } : c)))
}
