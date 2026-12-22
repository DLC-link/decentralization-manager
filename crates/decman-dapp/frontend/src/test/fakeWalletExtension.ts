// A browser window and a wallet extension for the tests. The extension
// answers the window events and messages the way a CIP-103 wallet
// extension's content script does. It signs with real Ed25519 keys from
// WebCrypto, and sends ledgerApi calls to the fake participant of its node.
import { LedgerRefusal, standInHash, type FakeParticipant } from './fakeParticipants'

export const ORIGIN = 'http://localhost:5182'

const REQUEST_FRAME = 'SPLICE_WALLET_REQUEST'
const RESPONSE_FRAME = 'SPLICE_WALLET_RESPONSE'
const TOPOLOGY_MESSAGE_TYPE = 'canton-topology-transactions'
const PREPARED_MESSAGE_TYPE = 'canton-prepared-transaction'
const LEDGER_API_METHODS = ['get', 'post']
// The reads that the wallet's gateway allows for a shared party
// (bitsafe-canton-wallet#49).
const SHARED_PARTY_READS = new Set([
  '/v2/state/active-contracts',
  '/v2/updates',
  '/v2/updates/update-by-id',
  '/v2/updates/update-by-offset',
  '/v2/events/events-by-contract-id',
])

type Format = { filtersByParty?: object } | undefined
type ReadBody = {
  eventFormat?: Format
  updateFormat?: {
    includeTransactions?: { eventFormat?: Format }
    includeReassignments?: Format
    includeTransactionsAndReassignments?: { eventFormat?: Format }
  }
}

/** The parties whose filters a read body holds. */
function partiesOf(body: ReadBody | undefined): string[] {
  const update = body?.updateFormat
  const formats = [
    body?.eventFormat,
    update?.includeTransactions?.eventFormat,
    update?.includeReassignments,
    update?.includeTransactionsAndReassignments?.eventFormat,
  ]
  return [...new Set(formats.flatMap((format) => Object.keys(format?.filtersByParty ?? {})))]
}

// Canton's hash purposes for one topology transaction and for a set of them.
const TOPOLOGY_TRANSACTION_PURPOSE = 11
const MULTI_TOPOLOGY_TRANSACTION_PURPOSE = 55

/** The parts of a browser window that the wallet protocol uses. */
export type MessageWindow = EventTarget & {
  readonly location: { readonly origin: string }
  postMessage(data: unknown, targetOrigin: string): void
}

/** Delivers a copy of `data` later, like a browser, and only to this window's origin. */
function postMessageLikeABrowser(this: MessageWindow, data: unknown, targetOrigin: string): void {
  if (targetOrigin !== '*' && targetOrigin !== this.location.origin) return
  const copy = structuredClone(data)
  setTimeout(() => {
    this.dispatchEvent(Object.assign(new Event('message'), { data: copy, origin: this.location.origin, source: this }))
  }, 0)
}

export class FakeWindow extends EventTarget implements MessageWindow {
  readonly location = { origin: ORIGIN }
  readonly postMessage = postMessageLikeABrowser
}

/**
 * Makes jsdom's window deliver messages as a browser does. jsdom's own
 * postMessage sets neither the origin nor the source, which the wallet
 * protocol checks.
 */
export function deliverMessagesLikeABrowser(win: Window): void {
  Object.defineProperty(win, 'postMessage', { configurable: true, value: postMessageLikeABrowser })
}

export type FakeAccount = { keys: CryptoKeyPair; publicKey: Uint8Array<ArrayBuffer>; partyId: string }

export async function newAccount(hint = 'owner'): Promise<FakeAccount> {
  const keys = (await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify'])) as CryptoKeyPair
  const publicKey = new Uint8Array(await crypto.subtle.exportKey('raw', keys.publicKey))
  return { keys, publicKey, partyId: `${hint}::1220${hex(publicKey)}` }
}

const toBase64 = (bytes: Uint8Array) => btoa(String.fromCharCode(...bytes))
const fromBase64 = (text: string) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0))
const hex = (bytes: Uint8Array) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')

function concat(parts: Uint8Array[]): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(parts.reduce((total, part) => total + part.length, 0))
  parts.reduce((offset, part) => {
    out.set(part, offset)
    return offset + part.length
  }, 0)
  return out
}

function be32(value: number): Uint8Array {
  const bytes = new Uint8Array(4)
  new DataView(bytes.buffer).setUint32(0, value)
  return bytes
}

/** A SHA-256 multihash over `parts`. */
async function sha256(...parts: Uint8Array[]): Promise<Uint8Array<ArrayBuffer>> {
  const digest = new Uint8Array(await crypto.subtle.digest('SHA-256', concat(parts)))
  return concat([Uint8Array.of(0x12, 0x20), digest])
}

/**
 * The hash that one signature on `transactions` covers, as a wallet computes
 * it from the bytes: Canton's multi-transaction hash over the set of
 * transaction hashes, sorted.
 */
async function multiTransactionHash(transactions: Uint8Array[]): Promise<Uint8Array<ArrayBuffer>> {
  const hashes = await Promise.all(transactions.map((t) => sha256(be32(TOPOLOGY_TRANSACTION_PURPOSE), t)))
  const sorted = [...new Map(hashes.map((h) => [hex(h), h])).entries()]
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([, hash]) => hash)
  return sha256(
    be32(MULTI_TOPOLOGY_TRANSACTION_PURPOSE),
    be32(sorted.length),
    ...sorted.flatMap((h) => [be32(h.length), h]),
  )
}

class RpcError extends Error {
  readonly code: number
  readonly data: unknown

  constructor(code: number, message: string, data?: unknown) {
    super(message)
    this.code = code
    this.data = data
  }
}

type Frame = { type?: unknown; target?: unknown; request?: { id?: unknown; method?: unknown; params?: unknown } }

export class FakeWalletExtension {
  readonly id: string
  readonly name: string
  account: FakeAccount
  /** A key that signs in place of the selected account's, like a faulty wallet. */
  signingAccount: FakeAccount | null = null
  /** The node that the wallet's gateway reaches for ledgerApi. */
  node: FakeParticipant | null = null
  connected = false
  supportedMessageTypes = [TOPOLOGY_MESSAGE_TYPE, PREPARED_MESSAGE_TYPE]
  /** The wallet's network, as getActiveNetwork answers it. */
  networkId = 'canton:localnet'
  /** The methods that the user refuses in the wallet window. */
  readonly refuse = new Set<string>()
  /** The error that the wallet answers to each method, in place of its work. */
  readonly failWith: Record<string, { code: number; message: string; data?: unknown }> = {}
  /** How long the wallet takes to answer each method. */
  readonly delayMs: Record<string, number> = {}
  /** Every request, in the order the extension received them. */
  readonly requests: { method: string; params?: unknown }[] = []
  /** The methods, in the order the extension answered them. */
  readonly answered: string[] = []
  readonly signatures: Uint8Array[] = []
  /** Every command that the user approved, in order. */
  readonly executed: { commandId: string; command: unknown }[] = []
  /** An answer to prepareExecuteAndWait in place of the executed transaction, like a faulty wallet. */
  executeAnswer: unknown
  /** Holds the answer to a request, after the wallet handled it, until the promise settles. */
  beforeAnswer: ((method: string, params: unknown) => Promise<void> | undefined) | null = null
  /** The most contracts that the gateway returns for one active-contracts read. Null returns them all. */
  activeContractsLimit: number | null = null
  private readonly win: MessageWindow
  private readonly listening = new AbortController()

  constructor(win: MessageWindow, id: string, name: string, account: FakeAccount) {
    this.win = win
    this.id = id
    this.name = name
    this.account = account
    const { signal } = this.listening
    win.addEventListener(
      'canton:requestProvider',
      () => {
        win.dispatchEvent(new CustomEvent('canton:announceProvider', { detail: { id, name, target: id } }))
      },
      { signal },
    )
    win.addEventListener(
      'message',
      (event) => {
        const { data, origin, source } = event as MessageEvent
        if (source !== win || origin !== win.location.origin) return
        const frame = data as Frame
        // Only requests addressed to this extension.
        if (frame?.target !== id || frame.type !== REQUEST_FRAME) return
        const { id: requestId, method, params } = frame.request ?? {}
        if ((typeof requestId !== 'string' && typeof requestId !== 'number') || typeof method !== 'string') return
        this.requests.push(params === undefined ? { method } : { method, params })
        void this.answer(requestId, method, params)
      },
      { signal },
    )
  }

  /** Takes the extension out of the window, as when the user turns it off. */
  remove(): void {
    this.listening.abort()
  }

  /** Sends an event, which is a request frame without an id. */
  emit(method: string, params: unknown): void {
    this.win.postMessage(
      { type: REQUEST_FRAME, request: { jsonrpc: '2.0', method, params }, target: this.id },
      this.win.location.origin,
    )
  }

  private async answer(id: string | number, method: string, params: unknown): Promise<void> {
    let response
    try {
      response = { jsonrpc: '2.0', id, result: await this.handle(method, params) }
    } catch (e) {
      const error =
        e instanceof RpcError
          ? { code: e.code, message: e.message, ...(e.data === undefined ? {} : { data: e.data }) }
          : { code: -32603, message: String(e) }
      response = { jsonrpc: '2.0', id, error }
    }
    await this.beforeAnswer?.(method, params)
    await new Promise((resolve) => setTimeout(resolve, this.delayMs[method] ?? 0))
    this.answered.push(method)
    this.win.postMessage({ type: RESPONSE_FRAME, response }, this.win.location.origin)
  }

  private async handle(method: string, params: unknown): Promise<unknown> {
    if (this.refuse.has(method)) throw new RpcError(4001, 'Refused.')
    const failure = this.failWith[method]
    if (failure) throw new RpcError(failure.code, failure.message, failure.data)
    switch (method) {
      case 'status':
        return {
          provider: { id: this.id, supportedMessageTypes: this.supportedMessageTypes },
          connection: { isConnected: this.connected },
        }
      case 'connect':
        this.connected = true
        return { isConnected: true }
      case 'getActiveNetwork':
        return { networkId: this.networkId }
      case 'getPrimaryAccount':
        this.checkConnected()
        return { partyId: this.account.partyId, publicKey: toBase64(this.account.publicKey) }
      case 'signMessage':
        this.checkConnected()
        if ((params as { messageType?: unknown } | undefined)?.messageType === PREPARED_MESSAGE_TYPE) {
          return { signature: toBase64(await this.signPrepared(params)) }
        }
        return { signature: toBase64(await this.signTopology(params)) }
      case 'ledgerApi':
        this.checkConnected()
        return await this.ledgerApi(params)
      case 'prepareExecuteAndWait':
        this.checkConnected()
        return this.execute(params)
      default:
        throw new RpcError(-32601, 'Unknown method.')
    }
  }

  private checkConnected(): void {
    if (!this.connected) throw new RpcError(4100, 'Not connected.')
  }

  /** Checks the params as the wallet does, and runs the one command on the node's ledger as the account's party. */
  private execute(params: unknown): unknown {
    const p = (params ?? {}) as Record<string, unknown>
    const { commandId, commands } = p
    if (!Array.isArray(commands) || commands.length !== 1) throw new RpcError(-32602, 'Send exactly one command.')
    const own = (parties: unknown) =>
      parties === undefined || (Array.isArray(parties) && parties.every((x) => x === this.account.partyId))
    if (!own(p.actAs) || !own(p.readAs)) throw new RpcError(-32602, 'The wallet acts as its own party only.')
    if (typeof commandId !== 'string' || commandId.length === 0 || commandId.length > 255) {
      throw new RpcError(-32602, 'The command id is not valid.')
    }
    this.executed.push({ commandId, command: commands[0] })
    if (this.executeAnswer !== undefined) return this.executeAnswer
    if (!this.node) throw new RpcError(-32603, 'Something went wrong in the wallet.')
    const { ledger } = this.node.network
    try {
      ledger.submit(this.account.partyId, commands[0])
    } catch (e) {
      if (!(e instanceof LedgerRefusal)) throw e
      throw new RpcError(-32602, 'The ledger refused the transaction.', e.answer)
    }
    const completionOffset = ledger.offset
    const payload = { updateId: `update-${completionOffset}`, completionOffset }
    return { tx: { status: 'executed', commandId, payload } }
  }

  /**
   * Whether the account's key signs for `party`, as the gateway checks it: a
   * party other than the account's own, outside the key's namespace, whose
   * topology lists the key, and which the wallet's node hosts.
   */
  private coOwns(party: unknown): boolean {
    const namespace = (id: string) => id.split('::')[1]
    return (
      typeof party === 'string' &&
      party !== this.account.partyId &&
      namespace(party) !== namespace(this.account.partyId) &&
      !!this.node?.network.listsKey(party, hex(this.account.publicKey)) &&
      !!this.node.network.hosting.get(party)?.includes(this.node.participantId)
    )
  }

  /** The gateway's rule for a shared party's prepare and execute: each acts as one co-owned party. */
  private checkSubmission(resource: string, body: unknown): void {
    const forbidden = () => new RpcError(4100, 'The wallet does not allow this ledger read.')
    const b = (body ?? {}) as Record<string, unknown>
    if (resource === '/v2/interactive-submission/prepare') {
      if (!Array.isArray(b.actAs) || b.actAs.length !== 1 || !this.coOwns(b.actAs[0])) throw forbidden()
    }
    if (resource === '/v2/interactive-submission/executeAndWait') {
      const signatures = (b.partySignatures as { signatures?: { party?: unknown }[] } | undefined)?.signatures
      const acting = this.node?.network.prepared.get(String(b.preparedTransaction))?.party
      if (
        !Array.isArray(signatures) ||
        signatures.length !== 1 ||
        signatures[0].party !== acting ||
        !this.coOwns(acting)
      ) {
        throw forbidden()
      }
    }
  }

  /** Checks the params as the wallet does, and passes the call to the node. */
  private async ledgerApi(params: unknown): Promise<unknown> {
    const p = (params ?? {}) as Record<string, unknown>
    const { requestMethod, resource, body } = p
    if (typeof requestMethod !== 'string' || typeof resource !== 'string') throw new RpcError(-32602, 'Bad params.')
    if (p.query !== undefined || p.path !== undefined || resource.includes('?')) {
      throw new RpcError(4100, 'The wallet does not allow this ledger read.')
    }
    if (body !== undefined && (typeof body !== 'object' || body === null || Array.isArray(body))) {
      throw new RpcError(-32602, 'The body is not an object.')
    }
    if (!LEDGER_API_METHODS.includes(requestMethod)) throw new RpcError(4100, 'The wallet does not allow this ledger read.')
    this.checkSubmission(resource, body)
    // The gateway reads for the wallet's own party. A contracts, updates or
    // events read may instead name one shared party that the wallet co-owns.
    const parties = partiesOf(body as ReadBody | undefined)
    const own = parties.every((party) => party === this.account.partyId)
    const shared = SHARED_PARTY_READS.has(resource) && parties.length === 1 && this.coOwns(parties[0])
    if (!own && !shared) throw new RpcError(4100, 'The wallet does not allow this ledger read.')
    if (!this.node) throw new RpcError(-32603, 'Something went wrong in the wallet.')
    try {
      const answer = await this.node.handle(requestMethod.toUpperCase(), resource, body)
      const limit = this.activeContractsLimit
      if (resource === '/v2/state/active-contracts' && Array.isArray(answer) && limit !== null) {
        return answer.slice(0, limit)
      }
      return answer
    } catch (e) {
      if (!(e instanceof LedgerRefusal)) throw e
      // The wallet keeps the participant's answer as the error's data.
      if (e.status >= 400 && e.status < 500) throw new RpcError(-32602, 'The ledger refused the read.', e.answer)
      throw new RpcError(-32603, 'Something went wrong in the wallet.', e.answer)
    }
  }

  /**
   * Signs a shared party's prepared transaction, as the wallet's W2 signing
   * does. The wallet computes the hash from the bytes and never takes one
   * from the site. It refuses a transaction of the account's own party.
   */
  private async signPrepared(params: unknown): Promise<Uint8Array> {
    const p = (params ?? {}) as Record<string, unknown>
    if (!this.supportedMessageTypes.includes(PREPARED_MESSAGE_TYPE))
      throw new RpcError(4200, 'Message type not supported.')
    const allowed = ['message', 'messageType', 'hashingSchemeVersion']
    if (Object.keys(p).some((key) => !allowed.includes(key)) || typeof p.message !== 'string') {
      throw new RpcError(-32602, 'Bad params.')
    }
    const acting = this.node?.network.prepared.get(p.message)?.party
    if (acting === this.account.partyId) throw new RpcError(-32602, 'The transaction acts as your own party.')
    const hash = await standInHash(fromBase64(p.message))
    const { privateKey } = (this.signingAccount ?? this.account).keys
    const signature = new Uint8Array(await crypto.subtle.sign({ name: 'Ed25519' }, privateKey, hash))
    this.signatures.push(signature)
    return signature
  }

  private async signTopology(params: unknown): Promise<Uint8Array> {
    const p = (params ?? {}) as Record<string, unknown>
    if (p.messageType !== TOPOLOGY_MESSAGE_TYPE || !this.supportedMessageTypes.includes(TOPOLOGY_MESSAGE_TYPE)) {
      throw new RpcError(4200, 'Message type not supported.')
    }
    if (Object.keys(p).some((key) => key !== 'message' && key !== 'messageType') || !Array.isArray(p.message)) {
      throw new RpcError(-32602, 'Bad params.')
    }
    const transactions = (p.message as unknown[]).map((m) => fromBase64(String(m)))
    const hash = await multiTransactionHash(transactions)
    const { privateKey } = (this.signingAccount ?? this.account).keys
    const signature = new Uint8Array(await crypto.subtle.sign({ name: 'Ed25519' }, privateKey, hash))
    this.signatures.push(signature)
    return signature
  }
}

/** The part of `localStorage` that the dApp uses, kept in memory. */
export function memoryStorage(): Pick<Storage, 'getItem' | 'setItem' | 'removeItem'> {
  const items = new Map<string, string>()
  return {
    getItem: (key) => items.get(key) ?? null,
    setItem: (key, value) => void items.set(key, String(value)),
    removeItem: (key) => void items.delete(key),
  }
}
