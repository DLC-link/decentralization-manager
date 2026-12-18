import { describe, expect, test } from 'vitest'

import { readLedgerRequest } from './ledgerReads'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`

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
})
