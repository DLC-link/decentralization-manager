// The rules of the Canton namespace of WalletConnect, as the DecMan dApp
// follows them when it acts as a party's wallet toward other dApps.
//
// No standard defines Canton over WalletConnect yet. This module follows the
// convention of Digital Asset's dApp SDK (`@canton-network/dapp-sdk`), whose
// WalletConnect adapter connects dApps to wallets:
// - the namespace is `canton`, and a chain is a CAIP-2 id such as `canton:devnet`;
// - an account is the chain and the URL-encoded party id, `canton:devnet:alice%3A%3A1220...`;
// - a method is a CIP-103 method with a `canton_` prefix;
// - `canton_prepareSignExecute` carries a CIP-103 prepare request and answers
//   with the executed transaction.
// The convention may change once Canton over WalletConnect is standardized.
import { partyHint } from '../format'
import type { PeerMetadata } from './walletKit'

export const NAMESPACE = 'canton'

export const METHOD = {
  status: 'canton_status',
  getActiveNetwork: 'canton_getActiveNetwork',
  listAccounts: 'canton_listAccounts',
  getPrimaryAccount: 'canton_getPrimaryAccount',
  ledgerApi: 'canton_ledgerApi',
  signMessage: 'canton_signMessage',
  prepareSignExecute: 'canton_prepareSignExecute',
} as const

// The dApp SDK sends prepareExecute and prepareExecuteAndWait as
// prepareSignExecute. Another client may send the CIP-103 names as they are.
const TRANSACTION_METHODS: ReadonlySet<string> = new Set([
  METHOD.prepareSignExecute,
  'canton_prepareExecute',
  'canton_prepareExecuteAndWait',
])

const READ_METHODS: ReadonlySet<string> = new Set([
  METHOD.status,
  METHOD.getActiveNetwork,
  METHOD.listAccounts,
  METHOD.getPrimaryAccount,
  METHOD.ledgerApi,
])

/** The CIP-103 event that reports a transaction's state. The dApp gets it even if it did not ask for it. */
export const TX_CHANGED = 'txChanged'

/** The CIP-103 error codes that the dApp may get. CIP-103 takes 4901 from EIP-1193. */
export const RPC_ERROR = {
  userRejected: 4001,
  unauthorized: 4100,
  unsupported: 4200,
  /** The wallet is disconnected from the chain of the request. */
  chainDisconnected: 4901,
  invalidParams: -32602,
  internal: -32603,
} as const

/** WalletConnect's own codes for a refused or ended session. */
export const SESSION_ERROR = {
  userRejected: { code: 5000, message: 'User rejected.' },
  unsupportedChains: { code: 5100, message: 'Unsupported chains.' },
  unsupportedNamespace: { code: 5104, message: 'Unsupported namespace key.' },
  userDisconnected: { code: 6000, message: 'User disconnected.' },
} as const

export type SessionError = { code: number; message: string }

/**
 * The relay refuses large messages. Digital Asset's example wallet answers
 * with an error above 90,000 characters, and so does this dApp.
 */
export const MAX_ANSWER_CHARS = 90_000

/** An error answer for the dApp, with its JSON-RPC code. */
export class RpcError extends Error {
  readonly code: number

  constructor(code: number, message: string) {
    super(message)
    this.code = code
  }
}

export type MethodKind = 'read' | 'transaction' | 'unsupported'

/** How the dApp answers a method: from the ledger, after the owners sign, or not at all. */
export function methodKind(method: string): MethodKind {
  if (READ_METHODS.has(method)) return 'read'
  if (TRANSACTION_METHODS.has(method)) return 'transaction'
  return 'unsupported'
}

/** The most characters of dApp text that the DecMan dApp repeats in a reason. */
const MAX_ECHO_CHARS = 100

/** The most entries of a dApp's list that the DecMan dApp repeats. */
const MAX_LISTED = 10

/** dApp text, cut to a length that the history and the pages can hold. */
export const echo = (text: string) => (text.length > MAX_ECHO_CHARS ? `${text.slice(0, MAX_ECHO_CHARS)}…` : text)

/** Why the dApp refuses a method that a session may still list. */
export function unsupportedReason(method: string): string {
  if (method === METHOD.signMessage) {
    return 'A party with several owners has no single key, so the DecMan dApp cannot sign a message for it.'
  }
  return `The DecMan dApp does not support ${echo(method)}.`
}

export const accountOf = (chain: string, party: string) => `${chain}:${encodeURIComponent(party)}`

/** The party of a `canton:<reference>:<party>` account, or null for any other account. */
export function partyOfAccount(account: string): string | null {
  const [namespace, reference, address, ...rest] = account.split(':')
  if (namespace !== NAMESPACE || !reference || !address || rest.length > 0) return null
  try {
    return decodeURIComponent(address)
  } catch {
    return null
  }
}

/**
 * One namespace of a session proposal, as WalletConnect sends it. WalletKit
 * does not check a proposal's shape, so the rules read each field as unknown.
 */
export type ProposedNamespace = { chains?: string[]; methods?: string[]; events?: string[] }

/** Why the DecMan dApp refuses a connection, and the WalletConnect error that tells the dApp. */
export type Refusal = { reason: string; error: SessionError }

/** What a dApp asks for in the Canton namespace, and why the DecMan dApp cannot give it, if it cannot. */
export type ConnectionAsk = {
  /** The Canton networks that the dApp asks for. */
  chains: string[]
  /**
   * The network that the session offers the party on. It is the network of
   * the owner's wallet, because the owner's node hosts the party there.
   */
  chain: string
  methods: string[]
  events: string[]
  /** Methods that the session will list, but that the DecMan dApp refuses when called. */
  unsupportedMethods: string[]
  /** Other namespaces that the dApp lists as optional. The session leaves them out. */
  ignoredNamespaces: string[]
  refusal: Refusal | null
}

const isCanton = (key: string) => key === NAMESPACE || key.startsWith(`${NAMESPACE}:`)
const unique = (values: string[]) => [...new Set(values)]

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

/** The string entries of a list from a dApp. Anything else counts as no entry. */
const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === 'string') : []

/** A CAIP-2 chain id in the Canton namespace, such as `canton:devnet`. */
const CANTON_CHAIN = /^canton:[-_a-zA-Z0-9]{1,32}$/u
/** A Canton method name, as CIP-103 names them with a `canton_` prefix. */
const CANTON_METHOD = /^canton_[A-Za-z]{1,64}$/u
/** An event name, as CIP-103 names them. */
const EVENT = /^[A-Za-z]{1,64}$/u

const isCantonChain = (chain: string) => CANTON_CHAIN.test(chain)

/** The Canton chains, methods and events of a session proposal's namespaces. */
function cantonPart(namespaces: unknown) {
  const entries = Object.entries(isRecord(namespaces) ? namespaces : {}).filter(([key]) => isCanton(key))
  const parts = entries.filter((part): part is [string, Record<string, unknown>] => isRecord(part[1]))
  // A namespace that is not an object, or a `canton` namespace without a list of chains.
  const malformed = entries
    .filter(([key, ns]) => !isRecord(ns) || (key === NAMESPACE && !Array.isArray(ns.chains)))
    .map(([key]) => key)
  // A namespace key can name a chain itself, as in `canton:devnet`.
  const listed: unknown[] = parts.flatMap(([key, ns]) =>
    key === NAMESPACE ? (Array.isArray(ns.chains) ? (ns.chains as unknown[]) : []) : [key],
  )
  const valid = (chain: unknown): chain is string => typeof chain === 'string' && isCantonChain(chain)
  return {
    malformed: unique(malformed),
    chains: unique(listed.filter(valid)),
    /** The listed chains that are not Canton chain ids, as text. */
    invalidChains: unique(listed.filter((chain) => !valid(chain)).map((chain) => JSON.stringify(chain) ?? 'undefined')),
    methods: unique(parts.flatMap(([, ns]) => strings(ns.methods)).filter((method) => CANTON_METHOD.test(method))),
    events: unique(parts.flatMap(([, ns]) => strings(ns.events)).filter((event) => EVENT.test(event))),
  }
}

/** The namespace keys of a proposal that are not Canton's. */
const otherNamespaces = (namespaces: unknown) =>
  Object.keys(isRecord(namespaces) ? namespaces : {}).filter((key) => !isCanton(key))

const refuse = (error: SessionError, reason: string): Refusal => ({ reason, error })

/**
 * Reads a session proposal for a party on `network`, the network of the
 * owner's wallet. The DecMan dApp offers one party on that network only.
 *
 * Current WalletConnect clients move the required namespaces into the
 * optional ones and send none as required. So the rules read both as what
 * the dApp asks for. Only an older client still marks a namespace as
 * required. WalletConnect checks an approval only against the required
 * namespaces, so the session leaves out another namespace that is optional.
 */
export function readConnectionAsk(required: unknown, optional: unknown, network: string): ConnectionAsk {
  const must = cantonPart(required)
  const may = cantonPart(optional)
  const chains = unique([...must.chains, ...may.chains])
  const methods = unique([...must.methods, ...may.methods])
  const ask = {
    chains,
    chain: network,
    methods,
    events: unique([...must.events, ...may.events]),
    unsupportedMethods: methods.filter((method) => methodKind(method) === 'unsupported'),
    ignoredNamespaces: unique(otherNamespaces(optional)).slice(0, MAX_LISTED).map(echo),
  }
  // A dApp that requires a network accepts no other in its place.
  const accepted = must.chains.length > 0 ? must.chains : chains
  const others = otherNamespaces(required)
  let refusal: Refusal | null = null
  if (others.length > 0) {
    refusal = refuse(
      SESSION_ERROR.unsupportedNamespace,
      `The dApp requires ${echo(others.join(', '))} as well. The DecMan dApp offers only a Canton party.`,
    )
  } else if (must.malformed.length > 0) {
    refusal = refuse(
      SESSION_ERROR.unsupportedChains,
      `The dApp requires ${echo(must.malformed.join(', '))} in a form that names no list of Canton networks.`,
    )
  } else if (must.invalidChains.length > 0) {
    // WalletConnect accepts no session for a required chain that the party is not on.
    refusal = refuse(
      SESSION_ERROR.unsupportedChains,
      `The dApp requires ${echo(must.invalidChains.join(', '))}, which is not a Canton network id.`,
    )
  } else if (chains.length === 0) {
    refusal = refuse(SESSION_ERROR.unsupportedChains, 'The dApp asks for no Canton network.')
  } else if (must.chains.length > 1) {
    refusal = refuse(
      SESSION_ERROR.unsupportedChains,
      `The dApp requires several Canton networks at once: ${echo(must.chains.join(', '))}. A party lives on one.`,
    )
  } else if (!isCantonChain(network)) {
    refusal = refuse(
      SESSION_ERROR.unsupportedChains,
      `The owner's wallet names its network ${echo(network)}, which is not a Canton network id.`,
    )
  } else if (!accepted.includes(network)) {
    refusal = refuse(
      SESSION_ERROR.unsupportedChains,
      `The dApp asks for ${echo(accepted.join(', '))}. The party is on ${network}, the network of the owner's wallet.`,
    )
  }
  return { ...ask, refusal }
}

/** The most characters of each part of a dApp's metadata that the DecMan dApp keeps. */
const MAX_METADATA = { name: 100, description: 300, url: 300, icon: 500 } as const
/** The most icons of a dApp that the DecMan dApp keeps. */
const MAX_ICONS = 3

export const UNKNOWN_DAPP: PeerMetadata = { name: 'Unknown dApp', description: '', url: '', icons: [] }

const cut = (value: unknown, max: number) => (typeof value === 'string' ? value.slice(0, max) : '')
const isWebUrl = (value: string, schemes: string[]) => {
  try {
    return schemes.includes(new URL(value).protocol)
  } catch {
    return false
  }
}

/**
 * A dApp's metadata, as the pages and the history may hold it. WalletKit
 * does not check its shape. Each text is cut to a fixed length, the URL
 * must be http or https, and only a few https icons stay.
 */
export function peerMetadata(value: unknown): PeerMetadata {
  if (!isRecord(value)) return UNKNOWN_DAPP
  const url = cut(value.url, MAX_METADATA.url)
  return {
    name: cut(value.name, MAX_METADATA.name) || UNKNOWN_DAPP.name,
    description: cut(value.description, MAX_METADATA.description),
    url: isWebUrl(url, ['http:', 'https:']) ? url : '',
    icons: strings(value.icons)
      .filter((icon) => icon.length <= MAX_METADATA.icon && isWebUrl(icon, ['https:']))
      .slice(0, MAX_ICONS),
  }
}

/** The session namespaces that approve `ask` with `party` as the one account. */
export function sessionNamespaces(ask: ConnectionAsk, party: string) {
  if (ask.refusal) throw new Error(`The DecMan dApp refuses this connection. ${ask.refusal.reason}`)
  return {
    [NAMESPACE]: {
      chains: [ask.chain],
      accounts: [accountOf(ask.chain, party)],
      methods: ask.methods,
      events: unique([...ask.events, TX_CHANGED]),
    },
  }
}

/** The account that a session offers: its chain and party. */
export function sessionAccount(
  namespaces: Record<string, { accounts?: string[] }>,
): { chain: string; party: string } | null {
  const account = namespaces[NAMESPACE]?.accounts?.[0]
  const party = account ? partyOfAccount(account) : null
  if (!account || !party) return null
  return { chain: account.split(':').slice(0, 2).join(':'), party }
}

/** The CIP-103 account of a party with several owners. It has no single public key. */
function walletOf(party: string, chain: string) {
  return {
    primary: true,
    partyId: party,
    status: 'allocated',
    hint: partyHint(party),
    publicKey: '',
    namespace: party.split('::')[1] ?? '',
    networkId: chain,
    signingProviderId: 'decman-dapp',
  }
}

/**
 * The answer to a read method that needs no ledger, or undefined for any
 * other method. `onNetwork` says whether the owner's wallet is on `chain`.
 */
export function localAnswer(method: string, party: string, chain: string, origin: string, onNetwork = true): unknown {
  switch (method) {
    case METHOD.status:
      // The dApp SDK's open() shows the wallet at userUrl, and throws without it.
      return {
        provider: { id: 'decman-dapp', providerType: 'remote', url: origin, userUrl: origin },
        connection: onNetwork
          ? { isConnected: true, isNetworkConnected: true }
          : { isConnected: true, isNetworkConnected: false, networkReason: "The owner's wallet is on another network now." },
        network: { networkId: chain },
      }
    case METHOD.getActiveNetwork:
      return { networkId: chain }
    case METHOD.listAccounts:
      return [walletOf(party, chain)]
    case METHOD.getPrimaryAccount:
      return walletOf(party, chain)
    default:
      return undefined
  }
}

/** Throws unless an answer fits in one relay message. */
export function checkAnswerSize(answer: unknown): void {
  const size = JSON.stringify(answer ?? null).length
  if (size > MAX_ANSWER_CHARS) {
    throw new RpcError(
      RPC_ERROR.internal,
      `The answer has ${size} characters, more than WalletConnect carries. Ask for less, for example with a narrower filter.`,
    )
  }
}
