// Calls to a participant's JSON Ledger API. The dApp reaches an owner's node
// only through the owner's wallet, and a covalidator directly with a URL and
// a token. Each call keeps the participant's own error text.
import { WALLET_ERROR, WalletExtensionError, walletLedgerApi, type WalletExtension } from './walletExtension'

/** A participant's JSON Ledger API. */
export type Connection = { apiUrl: string; token: string }

/** Sends one call to a participant. */
export type Route = (method: 'GET' | 'POST', path: string, body?: object) => Promise<unknown>

// A participant that never answers would otherwise hold a call forever.
const CALL_TIMEOUT_MS = 30_000

export type ConnectedSynchronizer = { synchronizerAlias: string; synchronizerId: string }

/** The most contracts that the wallet's gateway returns for one active-contracts read. */
export const ACTIVE_CONTRACTS_LIMIT = 100

/**
 * Whether an HTTP status shows that the participant refused the request. A
 * 5xx can come from a proxy or a gateway after the request reached the
 * participant. So can 408, a gateway's timeout, and 429, a gateway's rate
 * limit. Any other 4xx is the participant's own answer.
 */
export function isDefiniteRefusal(status: number): boolean {
  return status >= 400 && status < 500 && status !== 408 && status !== 429
}

// The wallet answers with these codes before the call reaches the node, or
// when the node refused it. Any other code leaves the outcome open.
const DEFINITE_WALLET_CODES = new Set<number>([
  WALLET_ERROR.userRejected,
  WALLET_ERROR.unauthorized,
  WALLET_ERROR.unsupported,
  -32601,
  -32602,
])

/** A participant's error answer, kept whole so that callers can classify it. */
export class LedgerError extends Error {
  readonly answer: unknown
  /** Whether the participant, or the wallet in front of it, refused the request for certain. */
  readonly isRefusal: boolean
  /** The HTTP status of a direct call. */
  readonly status?: number
  /** The wallet's own error code, for a call through a wallet. */
  readonly wallet?: { code: number }

  constructor(
    message: string,
    answer: unknown,
    isRefusal: boolean,
    status?: number,
    wallet?: { code: number },
  ) {
    super(message)
    this.answer = answer
    this.isRefusal = isRefusal
    this.status = status
    this.wallet = wallet
  }
}

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null

/** Calls the JSON Ledger API at `connection` with its token. */
export function jsonApi(connection: Connection): Route {
  return async (method, path, body) => {
    const url = `${connection.apiUrl.replace(/\/+$/, '')}${path}`
    let response: Response
    try {
      response = await fetch(url, {
        method,
        headers: {
          Authorization: `Bearer ${connection.token}`,
          ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(CALL_TIMEOUT_MS),
      })
    } catch (error) {
      throw new Error(`Cannot reach ${url}: ${error instanceof Error ? error.message : String(error)}`)
    }
    const text = await response.text()
    if (!response.ok) {
      throw new LedgerError(
        `${method} ${url} failed with ${response.status}: ${participantError(text)}`,
        parsed(text),
        isDefiniteRefusal(response.status),
        response.status,
      )
    }
    return text ? (JSON.parse(text) as unknown) : {}
  }
}

/**
 * Calls the JSON Ledger API of the node behind `extension`, which adds its
 * own authorization. The wallet may pass the participant's answer as the
 * error's data. Otherwise its message is all there is.
 */
export function throughWallet(extension: WalletExtension): Route {
  return async (method, path, body) => {
    try {
      return await walletLedgerApi(extension, method, path, body)
    } catch (error) {
      if (!(error instanceof WalletExtensionError)) throw error
      const answer = isRecord(error.data) ? error.data : { cause: error.message }
      throw new LedgerError(
        `${method} ${path} through ${extension.name} failed: ${participantError(JSON.stringify(answer))}`,
        answer,
        DEFINITE_WALLET_CODES.has(error.code),
        undefined,
        { code: error.code },
      )
    }
  }
}

function parsed(text: string): unknown {
  try {
    return JSON.parse(text) as unknown
  } catch {
    return text
  }
}

/** The readable part of a JSON Ledger API error. */
function participantError(text: string): string {
  try {
    const error = JSON.parse(text) as { code?: string; cause?: string }
    if (error.cause) return error.code ? `${error.code}: ${error.cause}` : error.cause
  } catch {
    // Not JSON. The raw text is still the best explanation.
  }
  return text || 'the participant sent no details'
}

export async function participantId(route: Route): Promise<string> {
  const response = (await route('GET', '/v2/parties/participant-id')) as { participantId?: string }
  if (!response.participantId) throw new Error('The participant did not return its id.')
  return response.participantId
}

export async function connectedSynchronizers(route: Route): Promise<ConnectedSynchronizer[]> {
  const response = (await route('GET', '/v2/state/connected-synchronizers')) as {
    connectedSynchronizers?: ConnectedSynchronizer[]
  }
  return response.connectedSynchronizers ?? []
}

/** Builds a one-key party's topology. The participant allocates nothing. */
export function generateTopology(route: Route, request: object): Promise<unknown> {
  return route('POST', '/v2/parties/external/generate-topology', request)
}

export function allocateExternalParty(route: Route, request: object): Promise<unknown> {
  return route('POST', '/v2/parties/external/allocate', request)
}

export function getParty(route: Route, partyId: string): Promise<unknown> {
  return route('GET', `/v2/parties/${encodeURIComponent(partyId)}`)
}

/** The offset of the ledger's end. */
export async function ledgerEnd(route: Route): Promise<number> {
  const response = (await route('GET', '/v2/state/ledger-end')) as { offset?: unknown }
  if (typeof response.offset !== 'number') throw new Error('The participant did not return its ledger end.')
  return response.offset
}

/**
 * The active contracts that `request` selects. The dApp reads one page, so
 * an answer at the gateway's limit may leave contracts out.
 */
export async function activeContracts(
  route: Route,
  request: object,
): Promise<{ contracts: unknown[]; possiblyTruncated: boolean }> {
  const response = await route('POST', '/v2/state/active-contracts', request)
  if (!Array.isArray(response)) throw new Error('The participant did not return a list of active contracts.')
  return { contracts: response, possiblyTruncated: response.length >= ACTIVE_CONTRACTS_LIMIT }
}

/** Prepares a transaction. The node returns its bytes and the hash to sign. */
export function prepareSubmission(route: Route, request: object): Promise<unknown> {
  return route('POST', '/v2/interactive-submission/prepare', request)
}

/** Runs a prepared transaction with its signatures, and waits until the ledger has it. */
export async function executeAndWait(
  route: Route,
  request: object,
): Promise<{ updateId: string; completionOffset: number }> {
  const response = (await route('POST', '/v2/interactive-submission/executeAndWait', request)) as {
    updateId?: unknown
    completionOffset?: unknown
  }
  if (
    typeof response.updateId !== 'string' ||
    response.updateId === '' ||
    typeof response.completionOffset !== 'number'
  ) {
    throw new Error('The participant did not confirm that the ledger executed the transaction.')
  }
  return { updateId: response.updateId, completionOffset: response.completionOffset }
}
