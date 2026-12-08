/** A long hex string as its start and end. */
export function shortHex(value: string): string {
  return value.length > 24 ? `${value.slice(0, 12)}…${value.slice(-8)}` : value
}

/** A Canton `name::namespace` id with the namespace shortened. */
export function shortUid(value: string): string {
  const [name, namespace] = value.split('::')
  return namespace === undefined ? shortHex(value) : `${name}::${shortHex(namespace)}`
}

/** The name part of a Canton `name::namespace` id. */
export function partyHint(value: string): string {
  return value.split('::')[0]
}

export function toHex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('')
}
