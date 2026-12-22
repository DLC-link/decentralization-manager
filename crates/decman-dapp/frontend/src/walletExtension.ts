// A small client for the page protocol of CIP-103 wallet extensions. The page
// asks for wallets with a window event, and each wallet answers with an event
// that names it. Requests and answers travel as window messages in JSON-RPC
// 2.0. The dApp needs only discovery, connect, status, getPrimaryAccount,
// signMessage, ledgerApi and prepareExecuteAndWait.
import { toHex } from './format'

const REQUEST_PROVIDER = 'canton:requestProvider'
const ANNOUNCE_PROVIDER = 'canton:announceProvider'
const REQUEST_FRAME = 'SPLICE_WALLET_REQUEST'
const RESPONSE_FRAME = 'SPLICE_WALLET_RESPONSE'

/** The message type of a list of base64 topology transactions. */
export const TOPOLOGY_MESSAGE_TYPE = 'canton-topology-transactions'

/** The message type of one base64 prepared transaction of a shared party. */
export const PREPARED_TRANSACTION_MESSAGE_TYPE = 'canton-prepared-transaction'

export const WALLET_ERROR = { userRejected: 4001, unauthorized: 4100, unsupported: 4200, disconnected: 4900 } as const
const INTERNAL_ERROR = -32603

// Extensions answer the discovery event at once. The wait catches one that
// answers a little later.
const DISCOVERY_MS = 500

const BASE64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/u

/** A transaction that the ledger executed, as the wallet reports it. */
export type ExecutedTransaction = { commandId: string; updateId: string; completionOffset: number }

/** A wallet extension that answered the discovery event. Requests go to `target`. */
export type WalletExtension = { id: string; name: string; target: string }

/** An error answer from a wallet extension, with its JSON-RPC code and any data. */
export class WalletExtensionError extends Error {
  readonly code: number
  readonly data: unknown

  constructor(message: string, code: number, data?: unknown) {
    super(message)
    this.code = code
    this.data = data
  }
}

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null
const nonEmpty = (value: unknown): value is string => typeof value === 'string' && value.length > 0

function extensionOf(detail: unknown): WalletExtension | null {
  if (!isRecord(detail)) return null
  const { id, name, target } = detail
  return nonEmpty(id) && nonEmpty(name) && nonEmpty(target) ? { id, name, target } : null
}

/**
 * Asks every wallet extension in this browser to announce itself. Stops early
 * once `wanted` answers.
 */
async function discover(wanted?: string): Promise<WalletExtension[]> {
  const found = new Map<string, WalletExtension>()
  let stop = () => {}
  const done = new Promise<void>((resolve) => {
    stop = resolve
    setTimeout(resolve, DISCOVERY_MS)
  })
  const onAnnounce = (event: Event) => {
    const extension = extensionOf((event as CustomEvent<unknown>).detail)
    if (!extension || found.has(extension.id)) return
    found.set(extension.id, extension)
    if (extension.id === wanted) stop()
  }
  window.addEventListener(ANNOUNCE_PROVIDER, onAnnounce)
  try {
    window.dispatchEvent(new Event(REQUEST_PROVIDER))
    await done
  } finally {
    window.removeEventListener(ANNOUNCE_PROVIDER, onAnnounce)
  }
  return [...found.values()]
}

export function discoverWalletExtensions(): Promise<WalletExtension[]> {
  return discover()
}

/** The wallet extension with `id`, or null if it does not answer. */
export async function findWalletExtension(id: string): Promise<WalletExtension | null> {
  return (await discover(id)).find((extension) => extension.id === id) ?? null
}

/**
 * Sends one JSON-RPC request and waits for the answer with the same id. The
 * user may take minutes to approve in the wallet, so there is no timeout.
 */
export function walletRequest(extension: WalletExtension, method: string, params?: unknown): Promise<unknown> {
  const id = crypto.randomUUID()
  return new Promise((resolve, reject) => {
    const onMessage = (event: MessageEvent) => {
      if (event.source !== window || event.origin !== window.location.origin) return
      const frame: unknown = event.data
      if (!isRecord(frame) || frame.type !== RESPONSE_FRAME) return
      const { response } = frame
      if (!isRecord(response) || response.id !== id) return
      window.removeEventListener('message', onMessage)
      if (response.error === undefined) {
        resolve(response.result)
        return
      }
      const error = isRecord(response.error) ? response.error : {}
      const message = nonEmpty(error.message) ? error.message : 'The wallet sent an error without a message.'
      reject(new WalletExtensionError(message, typeof error.code === 'number' ? error.code : INTERNAL_ERROR, error.data))
    }
    window.addEventListener('message', onMessage)
    const request = { jsonrpc: '2.0', id, method, ...(params === undefined ? {} : { params }) }
    window.postMessage({ type: REQUEST_FRAME, request, target: extension.target }, window.location.origin)
  })
}

/** Throws unless `value` is base64 of exactly `length` bytes. Returns the bytes as hex. */
function base64ToHex(value: unknown, length: number, what: string): string {
  if (typeof value !== 'string' || !BASE64.test(value)) throw new Error(`The wallet sent ${what} that is not base64.`)
  const bytes = Uint8Array.from(atob(value), (c) => c.charCodeAt(0))
  if (bytes.length !== length) throw new Error(`The wallet sent ${what} of ${bytes.length} bytes, not ${length}.`)
  return toHex(bytes)
}

/** Asks the user to connect this site in the wallet. */
export async function connectWallet(extension: WalletExtension): Promise<{ isConnected: boolean; reason?: string }> {
  const result = await walletRequest(extension, 'connect')
  const connection = isRecord(result) ? result : {}
  return {
    isConnected: connection.isConnected === true,
    ...(nonEmpty(connection.reason) ? { reason: connection.reason } : {}),
  }
}

/** Whether this site is connected, and the message types that signMessage accepts. */
export async function walletStatus(
  extension: WalletExtension,
): Promise<{ isConnected: boolean; supportedMessageTypes: string[] }> {
  const status = await walletRequest(extension, 'status')
  const provider = isRecord(status) && isRecord(status.provider) ? status.provider : {}
  const connection = isRecord(status) && isRecord(status.connection) ? status.connection : {}
  const types = Array.isArray(provider.supportedMessageTypes) ? (provider.supportedMessageTypes as unknown[]) : []
  return {
    isConnected: connection.isConnected === true,
    supportedMessageTypes: types.filter((t): t is string => typeof t === 'string'),
  }
}

/** The wallet's network, as a CAIP-2 chain id such as `canton:devnet`. */
export async function activeNetwork(extension: WalletExtension): Promise<string> {
  const network = await walletRequest(extension, 'getActiveNetwork')
  const networkId = isRecord(network) ? network.networkId : undefined
  if (!nonEmpty(networkId)) throw new Error('The wallet sent no network id.')
  return networkId
}

/** The party of the account selected in the wallet, and its raw Ed25519 public key as hex. */
export async function primaryAccount(extension: WalletExtension): Promise<{ partyId: string; publicKey: string }> {
  const account = await walletRequest(extension, 'getPrimaryAccount')
  const { partyId, publicKey } = isRecord(account) ? account : {}
  if (!nonEmpty(partyId)) throw new Error('The wallet sent no party id.')
  return { partyId, publicKey: base64ToHex(publicKey, 32, 'a public key') }
}

/**
 * Asks the wallet to sign `transactions`, each base64. The wallet computes
 * the multi-transaction hash itself and signs it with the selected account's
 * key. Returns the 64-byte Ed25519 signature as hex.
 */
export async function signTopologyTransactions(extension: WalletExtension, transactions: string[]): Promise<string> {
  const result = await walletRequest(extension, 'signMessage', {
    message: transactions,
    messageType: TOPOLOGY_MESSAGE_TYPE,
  })
  return base64ToHex(isRecord(result) ? result.signature : undefined, 64, 'a signature')
}

/**
 * Asks the wallet to sign a shared party's prepared transaction as one of its
 * owners. The wallet decodes the transaction, shows it, computes its hash
 * with `hashingSchemeVersion` and signs that hash. It does not submit the
 * transaction. Returns the 64-byte Ed25519 signature as hex.
 */
export async function signPreparedTransaction(
  extension: WalletExtension,
  preparedTransaction: string,
  hashingSchemeVersion: string,
): Promise<string> {
  const result = await walletRequest(extension, 'signMessage', {
    message: preparedTransaction,
    messageType: PREPARED_TRANSACTION_MESSAGE_TYPE,
    hashingSchemeVersion,
  })
  return base64ToHex(isRecord(result) ? result.signature : undefined, 64, 'a signature')
}

/**
 * Asks the wallet to prepare one command as the selected account's party,
 * have the user approve it, sign it and submit it. Waits until the ledger
 * has executed it. Each call has a new command id, so the answer must name
 * this command.
 */
export async function walletPrepareExecuteAndWait(
  extension: WalletExtension,
  command: object,
): Promise<ExecutedTransaction> {
  const commandId = `decman-dapp-${crypto.randomUUID()}`
  const result = await walletRequest(extension, 'prepareExecuteAndWait', { commandId, commands: [command] })
  const tx = isRecord(result) && isRecord(result.tx) ? result.tx : {}
  const { updateId, completionOffset } = isRecord(tx.payload) ? tx.payload : {}
  const executed = tx.status === 'executed' && tx.commandId === commandId
  if (!executed || !nonEmpty(updateId) || typeof completionOffset !== 'number') {
    throw new Error('The wallet did not confirm that the ledger executed the transaction.')
  }
  return { commandId, updateId, completionOffset }
}

/**
 * Sends one request to the JSON Ledger API of the wallet's node. The wallet
 * adds the authorization. `resource` is a path without a query string, and
 * `body` must be an object. CIP-103 names the method in lower case.
 */
export function walletLedgerApi(
  extension: WalletExtension,
  method: 'GET' | 'POST',
  resource: string,
  body?: object,
): Promise<unknown> {
  return walletRequest(extension, 'ledgerApi', {
    requestMethod: method.toLowerCase(),
    resource,
    ...(body === undefined ? {} : { body }),
  })
}
