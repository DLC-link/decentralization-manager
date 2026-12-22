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
    const body = { contractId: '00ab', eventFormat: { filtersByParty: { [OTHER]: {} } } }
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
    ['/v2/events/events-by-contract-id', { contractId: '00ab', eventFormat: { filtersByParty: { [PARTY]: {} } } }],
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
    const scoped = { eventFormat: { filtersByParty: { [PARTY]: {} } } }
    const topology = (parties: unknown[]) => ({
      offset: 3,
      updateFormat: {
        includeTransactions: scoped,
        includeTopologyEvents: { includeParticipantAuthorizationEvents: { parties } },
      },
    })
    for (const read of [
      post('/v2/updates', nested),
      post('/v2/updates/update-by-id', {
        updateId: 'abc',
        updateFormat: { includeTransactions: { eventFormat: { filtersByParty: { [OTHER]: {} } } } },
      }),
      post('/v2/updates/update-by-offset', topology([PARTY, OTHER])),
      post('/v2/events/events-by-contract-id', { contractId: '00ab', eventFormat: { filtersByParty: { [OTHER]: {} } } }),
      post('/v2/state/active-contracts', { eventFormat: { filtersByParty: { [PARTY]: {}, [OTHER]: {} } } }),
    ]) {
      const error = errorOf(read)
      expect(error.code).toBe(RPC_ERROR.unauthorized)
      expect(error.message).toContain(OTHER)
    }
    const odd = errorOf(post('/v2/updates/update-by-offset', topology([{ p: 1 }])))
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
      { requestMethod: 'post', resource: '/v2/parties', body: { partyIdHint: 'x' } },
      { requestMethod: 'get', resource: '/v2/users' },
      { requestMethod: 'get', resource: '/v2/packages/abc' },
      { requestMethod: 'get', resource: '/v2/version/../users' },
      { requestMethod: 'put', resource: '/v2/version' },
      { resource: '/v2/version' },
      { requestMethod: 'post', resource: '/v2/interactive-submission/preferred-packages', body: scoped },
      { requestMethod: 'post', resource: '/v2/updates/update-by-hash', body: scoped },
      { requestMethod: 'post', resource: '/v2/state/active-contracts-page', body: scoped },
    ]) {
      const error = errorOf(() => readLedgerRequest(params, PARTY))
      expect(error.code).toBe(RPC_ERROR.unauthorized)
      expect(error.message).toMatch(/ is not a read that the DecMan dApp forwards\.$/u)
      expect(error.message).not.toContain('canton_prepareSignExecute')
    }
  })

  test('send a dApp that posts a transaction to canton_prepareSignExecute, with 4100', () => {
    for (const resource of [
      '/v2/commands/submit-and-wait',
      '/v2/commands/async/submit',
      '/v2/interactive-submission/prepare',
      '/v2/interactive-submission/execute',
      '/v2/interactive-submission/executeAndWait',
    ]) {
      const error = errorOf(() => readLedgerRequest({ requestMethod: 'post', resource, body: { actAs: [PARTY] } }, PARTY))
      expect(error).toMatchObject({
        code: RPC_ERROR.unauthorized,
        message: 'A connected dApp may only read through canton_ledgerApi. Send transactions with canton_prepareSignExecute.',
      })
    }
  })

  test('cap the dApp text that a refusal repeats', () => {
    const resource = `/v2/${'x'.repeat(10_000)}`
    expect(errorOf(() => readLedgerRequest({ requestMethod: 'get', resource }, PARTY)).message.length).toBeLessThan(200)
    const many = Object.fromEntries(Array.from({ length: 500 }, (_, i) => [`${OTHER}${i}`, {}]))
    const read = { requestMethod: 'post', resource: '/v2/state/active-contracts', body: { eventFormat: { filtersByParty: many } } }
    expect(errorOf(() => readLedgerRequest(read, PARTY)).message.length).toBeLessThan(200)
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

  // The shapes that the dApp SDK's ledger client sends (getActiveContracts,
  // fetchActiveContractsUntilComplete and fetchUpdates).
  const sdkContracts = { eventFormat: { filtersByParty: { [PARTY]: {} }, verbose: false }, activeAtOffset: 7 }
  const updates = {
    beginExclusive: 0,
    endInclusive: 7,
    updateFormat: {
      includeTransactions: {
        eventFormat: { filtersByParty: { [PARTY]: {} }, verbose: false },
        transactionShape: 'TRANSACTION_SHAPE_ACS_DELTA',
      },
    },
  }

  test.each<[string, string, object, object, number | undefined]>([
    ['getActiveContracts with a limit', '/v2/state/active-contracts', sdkContracts, { limit: 10 }, 10],
    ['getActiveContracts without a limit', '/v2/state/active-contracts', sdkContracts, {}, undefined],
    ['fetchActiveContractsUntilComplete', '/v2/updates', updates, { limit: 200 }, 200],
    ['fetchUpdates', '/v2/updates', updates, { limit: 100, stream_idle_timeout_ms: 1000 }, 100],
  ])("take the SDK's query of %s, and keep its limit instead of forwarding it", (_case, resource, body, query, limit) => {
    const read = readLedgerRequest({ requestMethod: 'post', resource, body, query }, PARTY)
    expect(read).toEqual({ method: 'POST', resource, body, ...(limit === undefined ? {} : { limit }) })
  })

  test('refuse a limit that is not a positive whole number with -32602', () => {
    for (const query of [{ limit: 0 }, { limit: -1 }, { limit: 1.5 }, { limit: '10' }, { limit: null }, { stream_idle_timeout_ms: 'x' }]) {
      const params = { requestMethod: 'post', resource: '/v2/updates', body: updates, query }
      expect(errorOf(() => readLedgerRequest(params, PARTY))).toMatchObject({ code: RPC_ERROR.invalidParams })
    }
  })

  test('refuse any other query, and a limit on a read that Canton gives no limit, with 4200', () => {
    for (const [resource, body, query] of [
      ['/v2/updates', updates, { limit: 5, offset: 3 }],
      ['/v2/updates/update-by-offset', { offset: 3, updateFormat: updates.updateFormat }, { limit: 5 }],
      ['/v2/state/active-contracts', sdkContracts, 'limit=5'],
    ] as const) {
      const params = { requestMethod: 'post', resource, body, query }
      expect(errorOf(() => readLedgerRequest(params, PARTY))).toMatchObject({ code: RPC_ERROR.unsupported })
    }
  })

  test('repeat at most 100 characters of the method of a read that it does not forward', () => {
    const error = errorOf(() => readLedgerRequest({ requestMethod: 'x'.repeat(80_000), resource: '/v2/version' }, PARTY))
    expect(error.code).toBe(RPC_ERROR.unauthorized)
    expect(error.message.length).toBeLessThan(200)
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

describe('documented fields', () => {
  const filters = {
    cumulative: [
      { identifierFilter: { Empty: {} } },
      { identifierFilter: { WildcardFilter: { value: { includeCreatedEventBlob: true } } } },
      {
        identifierFilter: {
          InterfaceFilter: { value: { interfaceId: '#pkg:M:I', includeInterfaceView: true, includeCreatedEventBlob: false } },
        },
      },
      {
        identifierFilter: {
          TemplateFilter: { value: { templateId: '#pkg:M:T', includeInterfaceView: true, includeCreatedEventBlob: true } },
        },
      },
    ],
  }
  const eventFormat = { filtersByParty: { [PARTY]: filters }, filtersForAnyParty: null, verbose: true }
  const updateFormat = {
    includeTransactions: { eventFormat, transactionShape: 'TRANSACTION_SHAPE_ACS_DELTA' },
    includeReassignments: eventFormat,
    includeTopologyEvents: { includeParticipantAuthorizationEvents: { parties: [PARTY] } },
  }
  const FULL: [string, Record<string, unknown>][] = [
    ['/v2/state/active-contracts', { activeAtOffset: 5, eventFormat, streamContinuationToken: 'abc' }],
    ['/v2/updates', { beginExclusive: 0, endInclusive: 9, updateFormat, descendingOrder: true }],
    ['/v2/updates/update-by-id', { updateId: 'abc', updateFormat }],
    ['/v2/updates/update-by-offset', { offset: 3, updateFormat }],
    ['/v2/events/events-by-contract-id', { contractId: '00ab', eventFormat }],
  ]
  const post = (resource: string, body: unknown) => ({ requestMethod: 'post', resource, body })

  test.each(FULL)('forward POST %s with every field that Canton documents for it and the wallet takes', (resource, body) => {
    expect(readLedgerRequest(post(resource, body), PARTY)).toEqual({ method: 'POST', resource, body })
  })

  const withField = (at: string[], name: string) => {
    // A JSON copy, so that the formats that FULL shares become separate objects.
    const body = JSON.parse(JSON.stringify(FULL[1][1])) as Record<string, unknown>
    let part: Record<string, unknown> = body
    for (const key of at) part = part[key] as Record<string, unknown>
    part[name] = {}
    return body
  }
  test.each<[string, string[], string, string]>([
    ['at the top', [], 'limit', 'limit'],
    ['the older filter', [], 'filter', 'filter'],
    ['the older verbose flag', [], 'verbose', 'verbose'],
    ['in the update format', ['updateFormat'], 'includeEverything', 'updateFormat.includeEverything'],
    [
      'in a transaction format',
      ['updateFormat', 'includeTransactions'],
      'requestingParties',
      'updateFormat.includeTransactions.requestingParties',
    ],
    [
      'in an event format',
      ['updateFormat', 'includeTransactions', 'eventFormat'],
      'filtersForEveryParty',
      'updateFormat.includeTransactions.eventFormat.filtersForEveryParty',
    ],
    [
      'in a topology format',
      ['updateFormat', 'includeTopologyEvents', 'includeParticipantAuthorizationEvents'],
      'allParties',
      'updateFormat.includeTopologyEvents.includeParticipantAuthorizationEvents.allParties',
    ],
    [
      "in a party's filters",
      ['updateFormat', 'includeReassignments', 'filtersByParty', PARTY],
      'partyFilter',
      'updateFormat.includeReassignments.filtersByParty.<party>.partyFilter',
    ],
  ])('refuse with 4100 a field that Canton does not document, %s', (_case, at, name, place) => {
    const error = errorOf(() => readLedgerRequest(post('/v2/updates', withField(at, name)), PARTY))
    expect(error).toMatchObject({
      code: RPC_ERROR.unauthorized,
      // The place names a party as <party>, so the field's name stays in the first 100 characters.
      message: `The DecMan dApp does not forward a read with the field ${name}, at ${place}.`,
    })
    expect(error.message).not.toContain(PARTY)
  })

  test('refuse with 4100 two documented fields that the owner\'s wallet does not take', () => {
    const scoped = { eventFormat: { filtersByParty: { [PARTY]: {} } } }
    const reads: [string, object, string][] = [
      ['/v2/state/active-contracts', { ...scoped, includeIncompleteReassignments: true }, 'includeIncompleteReassignments'],
      ['/v2/updates', { beginExclusive: 0, updateFormat: { includeTransactionsAndReassignments: scoped } }, 'includeTransactionsAndReassignments'],
    ]
    for (const [resource, body, name] of reads) {
      const error = errorOf(() => readLedgerRequest(post(resource, body), PARTY))
      expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('does not forward a read with the field') })
      expect(error.message).toContain(name)
    }
  })

  test("forward the dApp SDK ping example's update read, whose template filter has includeInterfaceView", () => {
    // From the SDK's examples/ping, as its build sends it.
    const body = {
      updateId: '1220abcd',
      updateFormat: {
        includeTransactions: {
          eventFormat: {
            filtersByParty: {
              [PARTY]: {
                cumulative: [
                  {
                    identifierFilter: {
                      TemplateFilter: {
                        value: {
                          templateId: '#canton-builtin-admin-workflow-ping:Canton.Internal.Ping:Ping',
                          includeInterfaceView: true,
                          includeCreatedEventBlob: true,
                        },
                      },
                    },
                  },
                ],
              },
            },
            verbose: false,
          },
          transactionShape: 'TRANSACTION_SHAPE_ACS_DELTA',
        },
      },
    }
    expect(readLedgerRequest(post('/v2/updates/update-by-id', body), PARTY)).toEqual({
      method: 'POST',
      resource: '/v2/updates/update-by-id',
      body,
    })
  })

  test('refuse with 4100 the older party fields and an unknown identifier filter', () => {
    const scoped = { eventFormat: { filtersByParty: { [PARTY]: {} } } }
    for (const [resource, body] of [
      ['/v2/events/events-by-contract-id', { contractId: '00ab', requestingParties: [PARTY] }],
      ['/v2/state/active-contracts', { ...scoped, actAs: [PARTY] }],
      ['/v2/state/active-contracts', { ...scoped, readAs: [PARTY] }],
      ['/v2/state/active-contracts', { ...scoped, party: PARTY }],
      [
        '/v2/state/active-contracts',
        { eventFormat: { filtersByParty: { [PARTY]: { cumulative: [{ identifierFilter: { PartyFilter: {} } }] } } } },
      ],
      [
        '/v2/state/active-contracts',
        { eventFormat: { filtersByParty: { [PARTY]: { cumulative: [{ identifierFilter: { Empty: { all: true } } }] } } } },
      ],
    ] as const) {
      const error = errorOf(() => readLedgerRequest(post(resource, body), PARTY))
      expect(error).toMatchObject({ code: RPC_ERROR.unauthorized, message: expect.stringContaining('does not forward a read with the field') })
    }
  })

  test('refuse with 4100 a field named after an object built-in', () => {
    const scoped = { filtersByParty: { [PARTY]: {} } }
    for (const body of [
      JSON.parse(`{"eventFormat":${JSON.stringify(scoped)},"__proto__":{"filtersForAnyParty":{}}}`),
      { eventFormat: scoped, constructor: {} },
      { eventFormat: { ...scoped, toString: 'x' } },
    ]) {
      const error = errorOf(() => readLedgerRequest(post('/v2/state/active-contracts', body), PARTY))
      expect(error.code).toBe(RPC_ERROR.unauthorized)
    }
  })

  test('refuse with -32602 a format of the wrong shape', () => {
    const wrong = [
      { eventFormat: 'all' },
      { eventFormat: { filtersByParty: { [PARTY]: { cumulative: {} } } } },
      { eventFormat: { filtersByParty: [PARTY] } },
    ]
    for (const body of wrong) {
      expect(errorOf(() => readLedgerRequest(post('/v2/state/active-contracts', body), PARTY)).code).toBe(
        RPC_ERROR.invalidParams,
      )
    }
  })
})
