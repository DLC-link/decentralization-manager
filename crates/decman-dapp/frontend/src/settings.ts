// The covalidators and the token registries that this browser knows, in
// localStorage. A covalidator hosts a party but holds no owner key. The dApp
// reaches it with a JSON Ledger API URL and a token, to send the approval
// that stands in for the covalidator's DecMan. A registry serves the choice
// contexts of one instrument admin's tokens.
import { useSyncExternalStore } from 'react'

import { jsonApi, participantId } from './ledger'
import { registryAdmin } from './registry'

export type Covalidator = { id: string; name: string; apiUrl: string; token: string; participantId: string }

/** A Token Standard registry. `url` ends before `/registry/`, and `adminId` is the admin it reported. */
export type Registry = { id: string; url: string; token: string; adminId: string }

const listeners = new Set<() => void>()
let listening: EventTarget | null = null
const notify = () => listeners.forEach((listener) => listener())
const STORAGE_KEYS: string[] = []

/** Another tab changed a list. */
function onStorage(event: Event): void {
  const { key } = event as StorageEvent
  if (key === null || STORAGE_KEYS.includes(key)) notify()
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

/** A list in localStorage that every tab of this browser shares. */
function storedList<T>(key: string): { get: () => T[]; save: (items: T[] | null) => void } {
  STORAGE_KEYS.push(key)
  let memory: string | null = null
  let snapshot: { raw: string | null; items: T[] } = { raw: null, items: [] }
  const readRaw = (): string | null => {
    try {
      return localStorage.getItem(key)
    } catch {
      return memory
    }
  }
  const get = (): T[] => {
    const raw = readRaw()
    if (raw !== snapshot.raw) {
      let items: T[] = []
      try {
        const value: unknown = raw ? JSON.parse(raw) : []
        if (Array.isArray(value)) items = value as T[]
      } catch {
        // Unreadable data counts as an empty list.
      }
      snapshot = { raw, items }
    }
    return snapshot.items
  }
  const save = (items: T[] | null): void => {
    memory = items ? JSON.stringify(items) : null
    try {
      if (memory) localStorage.setItem(key, memory)
      else localStorage.removeItem(key)
    } catch {
      // Blocked storage, for example in a private window. See `memory`.
    }
    notify()
  }
  return { get, save }
}

const covalidatorList = storedList<Covalidator>('decman-dapp-covalidators-v1')
const registryList = storedList<Registry>('decman-dapp-registries-v1')

export const getCovalidators = covalidatorList.get
const save = covalidatorList.save
export const getRegistries = registryList.get

export function covalidatorOf(participant: string): Covalidator | undefined {
  return getCovalidators().find((c) => c.participantId === participant)
}

/** The registry of the instrument admin `adminId`. */
export function registryOf(adminId: string): Registry | undefined {
  return getRegistries().find((r) => r.adminId === adminId)
}

export function useCovalidators(): Covalidator[] {
  return useSyncExternalStore(subscribe, getCovalidators)
}

export function useRegistries(): Registry[] {
  return useSyncExternalStore(subscribe, getRegistries)
}

/** Deletes the covalidators and the registries that this browser keeps. */
export function clearBrowserData(): void {
  save(null)
  registryList.save(null)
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

function checkedUrl(apiUrl: string, name = 'JSON Ledger API URL', example = '/participants/sv'): string {
  const url = apiUrl.trim()
  if (!url) throw new Error(`Enter the ${name}.`)
  const bad = badCharacters(url)
  if (bad) throw new Error(`The URL contains ${bad}, which a URL cannot have. Correct the URL and try again.`)
  if (/^https?:\/\//iu.test(url)) return url
  // The browser reads "//host" and "/\host" as another site, not as a path on this one.
  if (url.startsWith('/') && onThisSite(url)) return url
  throw new Error(`The URL must start with http://, https:// or a path on this site, such as ${example}.`)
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

/**
 * Adds a registry after it reports its instrument admin. The browser keeps
 * one registry for each admin. The token is for test networks only, where a
 * validator's scan proxy serves the registry. The browser stores it as
 * plain text.
 */
export async function addRegistry(url: string, token: string): Promise<void> {
  const connection = { url: checkedUrl(url, 'registry URL', '/registries/localnet'), token: checkedToken(token) }
  const adminId = await registryAdmin(connection)
  if (registryOf(adminId)) throw new Error(`A registry for ${adminId} is already saved. Remove it first.`)
  registryList.save([...getRegistries(), { id: crypto.randomUUID(), ...connection, adminId }])
}

export function removeRegistry(id: string): void {
  registryList.save(getRegistries().filter((r) => r.id !== id))
}
