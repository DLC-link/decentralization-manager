import { describe, expect, test } from 'vitest'

import { readLedgerRequest } from './ledgerReads'
import { RPC_ERROR, RpcError } from './protocol'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`

/** The error that `read` throws, so a test can check its code and message. */
function errorOf(read: () => unknown): RpcError {
  try {
    read()
  } catch (error) {
    if (error instanceof RpcError) return error
    throw error
  }
  throw new Error('The read passed.')
}

describe('ledger reads', () => {
  const contracts = (filters: object) => ({
    requestMethod: 'post',
    resource: '/v2/state/active-contracts',
    body: { eventFormat: filters },
  })

  test('allow reads that name the party alone, and a few reads with no party', () => {
    expect(readLedgerRequest(contracts({ filtersByParty: { [PARTY]: {} } }), PARTY)).toMatchObject({ method: 'POST' })
    expect(readLedgerRequest({ requestMethod: 'get', resource: '/v2/version' }, PARTY)).toEqual({
      method: 'GET',
      resource: '/v2/version',
    })
    const own = `/v2/parties/${encodeURIComponent(PARTY)}`
    expect(readLedgerRequest({ requestMethod: 'get', resource: own }, PARTY).resource).toBe(own)
  })

  test('refuse reads for another party, for any party, or for no party', () => {
    expect(() => readLedgerRequest(contracts({ filtersByParty: { [PARTY]: {}, [OTHER]: {} } }), PARTY)).toThrow(OTHER)
    expect(() => readLedgerRequest(contracts({ filtersForAnyParty: {} }), PARTY)).toThrow('any party')
    expect(() => readLedgerRequest(contracts({}), PARTY)).toThrow('names no party')
    const body = { contractId: '00ab', requestingParties: [OTHER] }
    expect(() =>
      readLedgerRequest({ requestMethod: 'post', resource: '/v2/events/events-by-contract-id', body }, PARTY),
    ).toThrow(OTHER)
    const other = `/v2/parties/${encodeURIComponent(OTHER)}`
    expect(() => readLedgerRequest({ requestMethod: 'get', resource: other }, PARTY)).toThrow('not a read')
  })

  test('refuse commands, other methods, and query or path parameters', () => {
    const submit = { requestMethod: 'post', resource: '/v2/commands/submit-and-wait', body: { actAs: [PARTY] } }
    expect(() => readLedgerRequest(submit, PARTY)).toThrow('canton_prepareSignExecute')
    expect(() => readLedgerRequest({ requestMethod: 'delete', resource: '/v2/version' }, PARTY)).toThrow('not a read')
    expect(() => readLedgerRequest({ requestMethod: 'get', resource: '/v2/version?x=1' }, PARTY)).toThrow('query')
    expect(() => readLedgerRequest({ requestMethod: 'get', resource: '/v2/version', query: { a: 1 } }, PARTY)).toThrow(
      'query',
    )
  })

  test.each([
    '/v2/version',
    '/v2/state/ledger-end',
    '/v2/state/latest-pruned-offsets',
    '/v2/state/connected-synchronizers',
    '/v2/parties/participant-id',
    '/v2/packages',
  ])('forward GET %s as it is', (resource) => {
    expect(readLedgerRequest({ requestMethod: 'GET', resource }, PARTY)).toEqual({ method: 'GET', resource })
  })

  test.each([
    ['/v2/state/active-contracts', { eventFormat: { filtersByParty: { [PARTY]: {} } }, activeAtOffset: 5 }],
    [
      '/v2/updates',
      {
        beginExclusive: 0,
        updateFormat: {
          includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
          includeReassignments: { filtersByParty: { [PARTY]: {} } },
        },
      },
    ],
    [
      '/v2/updates/update-by-id',
      { updateId: 'abc', updateFormat: { includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } } } },
    ],
    [
      '/v2/updates/update-by-offset',
      { offset: 3, updateFormat: { includeReassignments: { filtersByParty: { [PARTY]: {} } } } },
    ],
    ['/v2/events/events-by-contract-id', { contractId: '00ab', requestingParties: [PARTY] }],
  ])('forward POST %s with the same body when it names the party alone', (resource, body) => {
    const read = readLedgerRequest({ requestMethod: 'post', resource, body }, PARTY)
    expect(read).toEqual({ method: 'POST', resource, body })
    expect(read.body).toBe(body)
  })

  test('refuse a read for another party with 4100, wherever the body names it', () => {
    const post = (resource: string, body: object) => () =>
      readLedgerRequest({ requestMethod: 'post', resource, body }, PARTY)
    const nested = {
      updateFormat: {
        includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
        includeReassignments: { filtersByParty: { [OTHER]: {} } },
      },
    }
    for (const read of [
      post('/v2/updates', nested),
      post('/v2/updates', { beginExclusive: 0, filter: { filtersByParty: { [OTHER]: {} } } }),
      post('/v2/events/events-by-contract-id', { contractId: '00ab', requestingParties: [PARTY], readAs: [OTHER] }),
      post('/v2/state/active-contracts', { eventFormat: { filtersByParty: { [PARTY]: {} } }, actAs: [OTHER] }),
      post('/v2/state/active-contracts', { eventFormat: { filtersByParty: { [PARTY]: {} } }, party: OTHER }),
    ]) {
      const error = errorOf(read)
      expect(error.code).toBe(RPC_ERROR.unauthorized)
      expect(error.message).toContain(OTHER)
    }
    const odd = errorOf(post('/v2/events/events-by-contract-id', { contractId: '00ab', requestingParties: [{ p: 1 }] }))
    expect(odd).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('{"p":1}') })
  })

  test('refuse a read for any party with 4100, also inside an update format', () => {
    const anyParty = {
      updateFormat: {
        includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
        includeReassignments: { filtersForAnyParty: {} },
      },
    }
    const read = { requestMethod: 'post', resource: '/v2/updates', body: anyParty }
    const error = errorOf(() => readLedgerRequest(read, PARTY))
    expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('any party') })
    expect(errorOf(() => readLedgerRequest(contracts({}), PARTY)).code).toBe(RPC_ERROR.unauthorized)
  })

  test('take a null filter for any party as no filter', () => {
    const body = { eventFormat: { filtersByParty: { [PARTY]: {} }, filtersForAnyParty: null } }
    expect(readLedgerRequest({ requestMethod: 'post', resource: '/v2/state/active-contracts', body }, PARTY).body).toBe(
      body,
    )
  })

  test('refuse a read on a path that is not a read for its method, with 4100', () => {
    const scoped = { eventFormat: { filtersByParty: { [PARTY]: {} } } }
    for (const params of [
      { requestMethod: 'post', resource: '/v2/version', body: scoped },
      { requestMethod: 'get', resource: '/v2/state/active-contracts' },
      { requestMethod: 'post', resource: '/v2/interactive-submission/prepare', body: { actAs: [PARTY] } },
      { requestMethod: 'post', resource: '/v2/parties', body: { partyIdHint: 'x' } },
      { requestMethod: 'get', resource: '/v2/users' },
      { requestMethod: 'get', resource: '/v2/packages/abc' },
      { requestMethod: 'get', resource: '/v2/version/../users' },
      { requestMethod: 'put', resource: '/v2/version' },
      { resource: '/v2/version' },
    ]) {
      const error = errorOf(() => readLedgerRequest(params, PARTY))
      expect(error.code).toBe(RPC_ERROR.unauthorized)
      expect(error.message).toContain('canton_prepareSignExecute')
    }
  })

  test.each(['/v2/updates/flats', '/v2/updates/trees'])(
    'refuse %s, which current Canton no longer has, like any read it does not forward',
    (resource) => {
      const body = { beginExclusive: 0, filter: { filtersByParty: { [PARTY]: {} } } }
      const error = errorOf(() => readLedgerRequest({ requestMethod: 'post', resource, body }, PARTY))
      expect(error).toMatchObject({
        code: RPC_ERROR.unauthorized,
        message: expect.stringContaining(`POST ${resource} is not a read that the DecMan dApp forwards`),
      })
    },
  )

  test('refuse a malformed or trailing party path with 4100', () => {
    for (const resource of ['/v2/parties/%E0%A4%A', `/v2/parties/${encodeURIComponent(PARTY)}/`, '/v2/parties/']) {
      expect(errorOf(() => readLedgerRequest({ requestMethod: 'get', resource }, PARTY)).code).toBe(
        RPC_ERROR.unauthorized,
      )
    }
  })

  test('refuse malformed params with -32602', () => {
    for (const params of [
      null,
      'GET /v2/version',
      [{ requestMethod: 'get', resource: '/v2/version' }],
      { requestMethod: 'get' },
      { requestMethod: 'get', resource: 'v2/version' },
      { requestMethod: 'get', resource: 'https://node.example/v2/version' },
      { requestMethod: 'get', resource: '/v2/version', body: {} },
      { requestMethod: 'post', resource: '/v2/state/active-contracts' },
      { requestMethod: 'post', resource: '/v2/state/active-contracts', body: [{ filtersByParty: { [PARTY]: {} } }] },
      { requestMethod: 'post', resource: '/v2/state/active-contracts', body: '{"eventFormat":{}}' },
    ]) {
      expect(errorOf(() => readLedgerRequest(params, PARTY)).code).toBe(RPC_ERROR.invalidParams)
    }
  })

  test('refuse query or path parameters with 4200, and allow empty ones', () => {
    for (const params of [
      { requestMethod: 'get', resource: '/v2/version?x=1' },
      { requestMethod: 'get', resource: '/v2/version#top' },
      { requestMethod: 'get', resource: '/v2/version', query: { limit: 1 } },
      { requestMethod: 'get', resource: '/v2/version', path: { id: 'x' } },
    ]) {
      expect(errorOf(() => readLedgerRequest(params, PARTY)).code).toBe(RPC_ERROR.unsupported)
    }
    const empty = { requestMethod: 'get', resource: '/v2/version', query: {}, path: {} }
    expect(readLedgerRequest(empty, PARTY)).toEqual({ method: 'GET', resource: '/v2/version' })
  })

  // Canton reads topology events for every party when the parties list is
  // empty or missing (ParticipantAuthorizationTopologyFormat), and asks for
  // ReadAsAnyParty. So this is a read for any party.
  test.each([
    ['an empty parties list', { parties: [] }],
    ['no parties list', {}],
  ])('refuse a read of topology events for every party (%s) with 4100', (_case, participantAuthorization) => {
    const body = {
      beginExclusive: 0,
      updateFormat: {
        includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
        includeTopologyEvents: { includeParticipantAuthorizationEvents: participantAuthorization },
      },
    }
    const error = errorOf(() => readLedgerRequest({ requestMethod: 'post', resource: '/v2/updates', body }, PARTY))
    expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('any party') })
  })

  // The pointwise update reads take the same update format.
  const transactionsAnd = (participantAuthorization: unknown) => ({
    includeTransactions: { eventFormat: { filtersByParty: { [PARTY]: {} } } },
    includeTopologyEvents: { includeParticipantAuthorizationEvents: participantAuthorization },
  })
  test.each([
    ['/v2/updates/update-by-id', { updateId: 'abc', updateFormat: transactionsAnd({ parties: [] }) }],
    ['/v2/updates/update-by-offset', { offset: 7, updateFormat: transactionsAnd({}) }],
  ])('refuse topology events for every party on %s with 4100', (resource, body) => {
    const error = errorOf(() => readLedgerRequest({ requestMethod: 'post', resource, body }, PARTY))
    expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('any party') })
  })

  test("allow topology events for the connected party alone, and refuse another party's", () => {
    const read = (participantAuthorization: unknown) => () => {
      const body = { updateFormat: transactionsAnd(participantAuthorization) }
      return readLedgerRequest({ requestMethod: 'post', resource: '/v2/updates', body }, PARTY)
    }

    expect(read({ parties: [PARTY] })().method).toBe('POST')
    expect(read(null)().method).toBe('POST')
    expect(errorOf(read({ parties: [PARTY, OTHER] }))).toMatchObject({
      code: RPC_ERROR.unauthorized,
      message: expect.stringContaining(OTHER),
    })
  })

  // Canton refuses an event format without filters. The dApp refuses it
  // first, even when another part of the read names the connected party.
  const reassignments = (format: object) => ({
    updateFormat: { ...transactionsAnd(null), includeReassignments: format },
  })
  test.each([
    ['an empty format of reassignments', '/v2/updates', reassignments({})],
    [
      'a format of reassignments with no party in it',
      '/v2/updates',
      reassignments({ filtersByParty: {}, filtersForAnyParty: null }),
    ],
    [
      'an empty older filter',
      '/v2/state/active-contracts',
      { eventFormat: { filtersByParty: { [PARTY]: {} } }, filter: { filtersByParty: {} } },
    ],
    [
      'an empty event format of transactions',
      '/v2/updates',
      {
        updateFormat: {
          includeTransactions: { eventFormat: {} },
          includeReassignments: { filtersByParty: { [PARTY]: {} } },
        },
      },
    ],
  ])('refuse %s with 4100', (_case, resource, body) => {
    const error = errorOf(() => readLedgerRequest({ requestMethod: 'post', resource, body }, PARTY))
    expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('names no party') })
  })
})
