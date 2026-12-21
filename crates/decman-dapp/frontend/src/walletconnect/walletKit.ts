// The boundary to Reown's WalletKit, the wallet side of WalletConnect. The
// rest of the dApp uses only `WalletKitPort`, so tests can stand in for the
// relay. WalletKit keeps its sessions and keys in the browser's storage, under
// a prefix per owner.
import type { ProposedNamespace } from './protocol'

export type Namespaces = Record<string, { chains?: string[]; accounts: string[]; methods: string[]; events: string[] }>

export type PeerMetadata = { name: string; description: string; url: string; icons: string[] }

export type Session = { topic: string; expiry: number; namespaces: Namespaces; peer: { metadata: PeerMetadata } }

/** What WalletConnect's Verify API says about the dApp's domain. */
export type VerifyContext = {
  verified: { origin: string; validation: 'UNKNOWN' | 'VALID' | 'INVALID'; isScam?: boolean }
}

export type ProposalParams = {
  id: number
  /** In seconds. */
  expiryTimestamp: number
  proposer: { metadata: PeerMetadata }
  requiredNamespaces: Record<string, ProposedNamespace>
  optionalNamespaces?: Record<string, ProposedNamespace>
}

export type SessionProposal = { id: number; verifyContext?: VerifyContext; params: ProposalParams }

export type SessionRequest = {
  id: number
  topic: string
  verifyContext?: VerifyContext
  params: {
    chainId: string
    /** `expiryTimestamp` is in seconds. */
    request: { method: string; params: unknown; expiryTimestamp?: number }
  }
}

export type JsonRpcAnswer =
  | { id: number; jsonrpc: '2.0'; result: unknown }
  | { id: number; jsonrpc: '2.0'; error: { code: number; message: string } }

export type WalletKitEvents = {
  session_proposal: SessionProposal
  session_request: SessionRequest
  session_request_expire: { id: number }
  proposal_expire: { id: number }
  session_delete: { id: number; topic: string }
}

export type Reason = { code: number; message: string }

/** The parts of WalletKit that the dApp uses. */
export interface WalletKitPort {
  pair(uri: string): Promise<void>
  approveSession(id: number, namespaces: Namespaces): Promise<Session>
  rejectSession(id: number, reason: Reason): Promise<void>
  respond(topic: string, response: JsonRpcAnswer): Promise<void>
  emitEvent(topic: string, chainId: string, name: string, data: unknown): Promise<void>
  disconnect(topic: string, reason: Reason): Promise<void>
  sessions(): Session[]
  pendingProposals(): ProposalParams[]
  pendingRequests(): SessionRequest[]
  on<E extends keyof WalletKitEvents>(event: E, listener: (args: WalletKitEvents[E]) => void): void
  off<E extends keyof WalletKitEvents>(event: E, listener: (args: WalletKitEvents[E]) => void): void
  /** Closes the relay connection. */
  close(): Promise<void>
}

/** How the DecMan dApp names itself to the dApps that connect. */
const METADATA: PeerMetadata = {
  name: 'DecMan dApp',
  description: 'The wallet of a Canton party with several owners.',
  url: typeof window === 'undefined' ? 'http://localhost' : window.location.origin,
  icons: [],
}

/**
 * Starts WalletKit with `projectId`. `storagePrefix` keeps each owner's
 * sessions apart. WalletKit loads only here, so a dApp without a project id
 * never downloads it.
 */
export async function startWalletKit(projectId: string, storagePrefix: string): Promise<WalletKitPort> {
  const [{ WalletKit }, { Core }] = await Promise.all([import('@reown/walletkit'), import('@walletconnect/core')])
  const core = new Core({ projectId, customStoragePrefix: storagePrefix })
  // WalletKit hands over one request at a time by default, and the next one
  // only after an answer. A transaction waits for the owners, which would
  // hold up every other request, so each request comes at once.
  const kit = await WalletKit.init({ core, metadata: METADATA, signConfig: { disableRequestQueue: true } })
  return {
    pair: async (uri) => {
      await kit.pair({ uri })
    },
    approveSession: (id, namespaces) => kit.approveSession({ id, namespaces }),
    rejectSession: (id, reason) => kit.rejectSession({ id, reason }),
    respond: (topic, response) => kit.respondSessionRequest({ topic, response }),
    emitEvent: (topic, chainId, name, data) => kit.emitSessionEvent({ topic, chainId, event: { name, data } }),
    disconnect: (topic, reason) => kit.disconnectSession({ topic, reason }),
    sessions: () => Object.values(kit.getActiveSessions()),
    pendingProposals: () => Object.values(kit.getPendingSessionProposals()),
    pendingRequests: () => kit.getPendingSessionRequests(),
    on: (event, listener) => {
      kit.on(event, listener as never)
    },
    off: (event, listener) => {
      kit.off(event, listener as never)
    },
    close: () => core.relayer.transportClose(),
  }
}

/** Why WalletConnect does not start in a browser without the Web Locks API. */
export const NO_WEB_LOCKS =
  'This browser gives the DecMan dApp no Web Locks API, so it cannot keep WalletConnect to one tab. ' +
  'Open the dApp over HTTPS or on localhost, in a current browser.'

/**
 * Holds a lock named `name` while this tab lives, if no other tab holds it.
 * Returns the release, or null when another tab holds the lock. Fails when
 * the browser has no Web Locks API or refuses the lock. Without the lock,
 * two tabs could answer the same requests, so the caller must not start.
 */
export async function holdTabLock(name: string): Promise<(() => void) | null> {
  const locks = typeof navigator === 'undefined' ? undefined : navigator.locks
  if (!locks) throw new Error(NO_WEB_LOCKS)
  return new Promise((resolve, reject) => {
    // The request settles when the tab releases the lock. A browser that
    // refuses the lock rejects it before the callback runs.
    locks
      .request(name, { ifAvailable: true }, (lock) => {
        if (!lock) {
          resolve(null)
          return undefined
        }
        return new Promise<void>((release) => resolve(release))
      })
      .catch(reject)
  })
}
