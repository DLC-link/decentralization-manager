// The JSON Ledger API calls that a connected dApp may send through
// `canton_ledgerApi`. The dApp sends them to the owner's node through the
// owner's wallet, with the owner's rights. So a dApp may only read, and a
// read must name the connected party and no other.
import { RPC_ERROR, RpcError } from './protocol'

/** A read to send. `limit` is the most items of the answer that the dApp gets. */
export type LedgerRead = { method: 'GET' | 'POST'; resource: string; body?: object; limit?: number }

const GET_PATHS: ReadonlySet<string> = new Set([
  '/v2/version',
  '/v2/state/ledger-end',
  '/v2/state/latest-pruned-offsets',
  '/v2/state/connected-synchronizers',
  '/v2/parties/participant-id',
  '/v2/packages',
])

// The fields that Canton's JSON Ledger API documents for each read body. The
// gate refuses any other field, so a field that a later Canton adds cannot
// widen a read unseen. `true` marks a field whose value names no party.
class MapOf {
  readonly of: Fields
  constructor(of: Fields) {
    this.of = of
  }
}
class ListOf {
  readonly of: Fields
  constructor(of: Fields) {
    this.of = of
  }
}
type Field = true | Fields | MapOf | ListOf
type Fields = { readonly [name: string]: Field }

const FILTERS: Fields = {
  cumulative: new ListOf({
    identifierFilter: {
      Empty: {},
      WildcardFilter: { value: { includeCreatedEventBlob: true } },
      InterfaceFilter: { value: { interfaceId: true, includeInterfaceView: true, includeCreatedEventBlob: true } },
      // Canton does not document includeInterfaceView here. The dApp SDK's
      // example sends it, and the owner's wallet takes it. It names no party.
      TemplateFilter: { value: { templateId: true, includeInterfaceView: true, includeCreatedEventBlob: true } },
    },
  }),
}
// The map's keys are parties. checkPartyScope checks them. The lists hold
// only the fields that the owner's wallet also takes, so a read that passes
// here does not fail there for a field.
const EVENT_FORMAT: Fields = { filtersByParty: new MapOf(FILTERS), filtersForAnyParty: FILTERS, verbose: true }
const TRANSACTION_FORMAT: Fields = { eventFormat: EVENT_FORMAT, transactionShape: true }
const UPDATE_FORMAT: Fields = {
  includeTransactions: TRANSACTION_FORMAT,
  includeReassignments: EVENT_FORMAT,
  includeTopologyEvents: { includeParticipantAuthorizationEvents: { parties: true } },
}

const POST_BODIES: Readonly<Record<string, Fields>> = {
  '/v2/state/active-contracts': { activeAtOffset: true, eventFormat: EVENT_FORMAT, streamContinuationToken: true },
  '/v2/updates': { beginExclusive: true, endInclusive: true, updateFormat: UPDATE_FORMAT, descendingOrder: true },
  '/v2/updates/update-by-id': { updateId: true, updateFormat: UPDATE_FORMAT },
  '/v2/updates/update-by-offset': { offset: true, updateFormat: UPDATE_FORMAT },
  '/v2/events/events-by-contract-id': { contractId: true, eventFormat: EVENT_FORMAT },
}

// The reads that take Canton's `limit` and `stream_idle_timeout_ms` query
// parameters. The dApp SDK sends them. The DecMan dApp does not forward
// them, because the owner's wallet refuses a query. It cuts the answer to
// `limit` items itself.
const LIMIT_PATHS: ReadonlySet<string> = new Set(['/v2/state/active-contracts', '/v2/updates'])
const QUERY_FIELDS: ReadonlySet<string> = new Set(['limit', 'stream_idle_timeout_ms'])

// The paths that submit or prepare a transaction, which a dApp sends with
// canton_prepareSignExecute instead.
const SUBMISSION_PATH = /^\/v2\/(commands|interactive-submission\/(prepare|execute))/u

// The fields of a read request that hold an event format.
const EVENT_FORMATS = new Set(['eventFormat', 'includeReassignments'])

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const isEmpty = (value: unknown) => value === undefined || (isRecord(value) && Object.keys(value).length === 0)

const refuse = (message: string) => new RpcError(RPC_ERROR.unauthorized, message)

/** The most characters of dApp text that a refusal repeats. */
const MAX_ECHO_CHARS = 100

/** dApp text, cut to a length that the dApp history can hold. */
const short = (text: string) => (text.length > MAX_ECHO_CHARS ? `${text.slice(0, MAX_ECHO_CHARS)}…` : text)

/** Throws unless `value` holds only the fields that `field` documents. `at` names its place in the body. */
function checkFields(value: unknown, field: Field, at: string): void {
  // Canton reads a null field as a missing one.
  if (field === true || value === null || value === undefined) return
  if (field instanceof ListOf) {
    if (!Array.isArray(value)) throw new RpcError(RPC_ERROR.invalidParams, `${short(at)} must be a list.`)
    value.forEach((item, index) => checkFields(item, field.of, `${at}[${index}]`))
    return
  }
  if (!isRecord(value)) throw new RpcError(RPC_ERROR.invalidParams, `${short(at)} must be an object.`)
  for (const [name, item] of Object.entries(value)) {
    // A map's keys are party ids. The place names them as <party>, so that the field's name stays readable.
    const place = `${at ? `${at}.` : ''}${field instanceof MapOf ? '<party>' : name}`
    if (field instanceof MapOf) checkFields(item, field.of, place)
    else if (Object.hasOwn(field, name)) checkFields(item, field[name], place)
    else throw refuse(`The DecMan dApp does not forward a read with the field ${short(name)}, at ${short(place)}.`)
  }
}

/** What a request body reads: the parties it names, and the parts that name no party. */
type Scope = {
  parties: Set<string>
  /** A part reads for every party on the node. */
  anyParty: boolean
  /** An event format names no party, and no filter for any party. */
  unnamedFormat: boolean
}

const isSet = (value: unknown) => value !== null && value !== undefined

/** Whether an event format has a filter for a named party or for any party. */
const hasFilters = (format: Record<string, unknown>) =>
  (isRecord(format.filtersByParty) && Object.keys(format.filtersByParty).length > 0) || isSet(format.filtersForAnyParty)

/**
 * Whether a participant authorization format asks for the events of every
 * party. Canton reads a missing or empty list of parties as every party.
 */
const forEveryParty = (format: unknown) =>
  isSet(format) && !(isRecord(format) && Array.isArray(format.parties) && format.parties.length > 0)

/** Adds what `value`, a part of a request body, reads to `scope`. */
function collectScope(value: unknown, scope: Scope): void {
  if (Array.isArray(value)) {
    value.forEach((item) => collectScope(item, scope))
    return
  }
  if (!isRecord(value)) return
  for (const [key, field] of Object.entries(value)) {
    if (key === 'filtersForAnyParty' && isSet(field)) scope.anyParty = true
    if (key === 'includeParticipantAuthorizationEvents' && forEveryParty(field)) scope.anyParty = true
    if (EVENT_FORMATS.has(key) && isRecord(field) && !hasFilters(field)) scope.unnamedFormat = true
    if (key === 'filtersByParty' && isRecord(field)) Object.keys(field).forEach((party) => scope.parties.add(party))
    // The parties of a participant authorization format.
    if (key === 'parties' && Array.isArray(field)) {
      field.forEach((party) => scope.parties.add(typeof party === 'string' ? party : JSON.stringify(party)))
    }
    collectScope(field, scope)
  }
}

/** Throws unless `body` reads as `party` alone. */
function checkPartyScope(body: object, party: string): void {
  const scope: Scope = { parties: new Set(), anyParty: false, unnamedFormat: false }
  collectScope(body, scope)
  const found = scope.parties
  if (scope.anyParty) throw refuse('A connected dApp cannot read for any party. Name the connected party.')
  if (scope.unnamedFormat) {
    throw refuse('An event format in the read names no party. Name the connected party in its filter.')
  }
  if (found.size === 0) throw refuse('The read names no party. Name the connected party in its filter.')
  const others = [...found].filter((p) => p !== party)
  if (others.length > 0)
    throw refuse(`A connected dApp can read only as the connected party, not as ${short(others.join(', '))}.`)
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
 * The `limit` of a read's query, or undefined without one. Throws for any
 * other query, or for a query on a read that Canton gives no limit.
 */
function queryLimit(query: unknown, resource: string): number | undefined {
  if (isEmpty(query)) return undefined
  if (!isRecord(query) || !LIMIT_PATHS.has(resource) || Object.keys(query).some((name) => !QUERY_FIELDS.has(name))) {
    throw new RpcError(
      RPC_ERROR.unsupported,
      'The DecMan dApp takes only the query parameters limit and stream_idle_timeout_ms, on the active contracts and updates reads.',
    )
  }
  const { limit, stream_idle_timeout_ms: idle } = query
  if (idle !== undefined && !(Number.isSafeInteger(idle) && (idle as number) >= 0)) {
    throw new RpcError(RPC_ERROR.invalidParams, 'The query parameter stream_idle_timeout_ms must be a whole number.')
  }
  if (limit === undefined) return undefined
  if (!(Number.isSafeInteger(limit) && (limit as number) > 0)) {
    throw new RpcError(RPC_ERROR.invalidParams, 'The query parameter limit must be a positive whole number.')
  }
  return limit as number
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
  if (!isEmpty(path) || /[?#]/u.test(resource)) {
    throw new RpcError(RPC_ERROR.unsupported, 'The DecMan dApp does not forward query or path parameters.')
  }
  const limit = queryLimit(query, resource)
  const method = typeof requestMethod === 'string' ? requestMethod.toUpperCase() : ''
  if (method === 'GET') {
    if (body !== undefined) throw new RpcError(RPC_ERROR.invalidParams, 'A GET request has no body.')
    if (GET_PATHS.has(resource) || isOwnPartyPath(resource, party)) return { method, resource }
  } else if (method === 'POST' && Object.hasOwn(POST_BODIES, resource)) {
    if (!isRecord(body)) throw new RpcError(RPC_ERROR.invalidParams, 'A POST request needs an object body.')
    checkFields(body, POST_BODIES[resource], '')
    checkPartyScope(body, party)
    return limit === undefined ? { method, resource, body } : { method, resource, body, limit }
  }
  if (SUBMISSION_PATH.test(resource)) {
    throw refuse('A connected dApp may only read through canton_ledgerApi. Send transactions with canton_prepareSignExecute.')
  }
  throw refuse(`${short(method) || 'This method'} ${short(resource)} is not a read that the DecMan dApp forwards.`)
}
