// The JSON Ledger API calls that a connected dApp may send through
// `canton_ledgerApi`. The dApp sends them to the owner's node through the
// owner's wallet, with the owner's rights. So a dApp may only read, and a
// read must name the connected party and no other.
import { RPC_ERROR, RpcError } from './protocol'

export type LedgerRead = { method: 'GET' | 'POST'; resource: string; body?: object }

const GET_PATHS: ReadonlySet<string> = new Set([
  '/v2/version',
  '/v2/state/ledger-end',
  '/v2/state/latest-pruned-offsets',
  '/v2/state/connected-synchronizers',
  '/v2/parties/participant-id',
  '/v2/packages',
])

const POST_PATHS: ReadonlySet<string> = new Set([
  '/v2/state/active-contracts',
  '/v2/updates',
  '/v2/updates/flats',
  '/v2/updates/trees',
  '/v2/updates/update-by-id',
  '/v2/updates/update-by-offset',
  '/v2/events/events-by-contract-id',
])

// The fields of a read request that name parties.
const PARTY_LISTS = new Set(['requestingParties', 'actAs', 'readAs', 'parties'])

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const isEmpty = (value: unknown) => value === undefined || (isRecord(value) && Object.keys(value).length === 0)

const refuse = (message: string) => new RpcError(RPC_ERROR.unauthorized, message)

/** Collects the parties that a request body names. Returns whether it also reads for any party. */
function collectParties(value: unknown, found: Set<string>): boolean {
  if (Array.isArray(value)) return value.reduce<boolean>((any, item) => collectParties(item, found) || any, false)
  if (!isRecord(value)) return false
  let anyParty = false
  for (const [key, field] of Object.entries(value)) {
    if (key === 'filtersForAnyParty' && field !== null && field !== undefined) anyParty = true
    if (key === 'filtersByParty' && isRecord(field)) Object.keys(field).forEach((party) => found.add(party))
    if (PARTY_LISTS.has(key) && Array.isArray(field)) {
      field.forEach((party) => found.add(typeof party === 'string' ? party : JSON.stringify(party)))
    }
    if (key === 'party' && typeof field === 'string') found.add(field)
    anyParty = collectParties(field, found) || anyParty
  }
  return anyParty
}

/** Throws unless `body` reads as `party` alone. */
function checkPartyScope(body: object, party: string): void {
  const found = new Set<string>()
  if (collectParties(body, found)) throw refuse('A connected dApp cannot read for any party. Name the connected party.')
  if (found.size === 0) throw refuse('The read names no party. Name the connected party in its filter.')
  const others = [...found].filter((p) => p !== party)
  if (others.length > 0)
    throw refuse(`A connected dApp can read only as the connected party, not as ${others.join(', ')}.`)
}

/** Whether `resource` is `/v2/parties/<party>`, the party's own entry. */
function isOwnPartyPath(resource: string, party: string): boolean {
  const prefix = '/v2/parties/'
  if (!resource.startsWith(prefix)) return false
  try {
    return decodeURIComponent(resource.slice(prefix.length)) === party
  } catch {
    return false
  }
}

/**
 * Checks the params of a `canton_ledgerApi` request from a dApp connected
 * as `party`. Returns the call to send, or throws the dApp's error.
 */
export function readLedgerRequest(params: unknown, party: string): LedgerRead {
  if (!isRecord(params)) throw new RpcError(RPC_ERROR.invalidParams, 'canton_ledgerApi needs an object of params.')
  const { requestMethod, resource, body, query, path } = params
  if (typeof resource !== 'string' || !resource.startsWith('/')) {
    throw new RpcError(RPC_ERROR.invalidParams, 'canton_ledgerApi needs a resource path that starts with /.')
  }
  if (!isEmpty(query) || !isEmpty(path) || /[?#]/u.test(resource)) {
    throw new RpcError(RPC_ERROR.unsupported, 'The DecMan dApp does not forward query or path parameters.')
  }
  const method = typeof requestMethod === 'string' ? requestMethod.toUpperCase() : ''
  if (method === 'GET') {
    if (body !== undefined) throw new RpcError(RPC_ERROR.invalidParams, 'A GET request has no body.')
    if (GET_PATHS.has(resource) || isOwnPartyPath(resource, party)) return { method, resource }
  } else if (method === 'POST' && POST_PATHS.has(resource)) {
    if (!isRecord(body)) throw new RpcError(RPC_ERROR.invalidParams, 'A POST request needs an object body.')
    checkPartyScope(body, party)
    return { method, resource, body }
  }
  throw refuse(
    `A connected dApp may only read through canton_ledgerApi, and ${method || 'this method'} ${resource} is not a read that the DecMan dApp forwards. Send transactions with canton_prepareSignExecute.`,
  )
}
