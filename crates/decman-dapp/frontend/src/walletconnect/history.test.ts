import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import { memoryStorage } from '../test/fakeWalletExtension'
import { HISTORY_LIMIT, History, type HistoryEntry } from './history'

const DAPP = { name: 'Example dApp', url: 'https://dapp.example' }
const entry = (status: HistoryEntry['status'], summary = 'Transfer'): Omit<HistoryEntry, 'id' | 'at'> => ({
  dapp: DAPP,
  party: 'shared::1220ab',
  summary,
  status,
})

beforeEach(() => {
  vi.stubGlobal('localStorage', memoryStorage())
})

afterEach(() => {
  vi.unstubAllGlobals()
})

test('keeps entries per owner across a reload, newest first', () => {
  const history = new History('alice::1220aa')
  history.add(entry('connected', 'first'))
  const second = history.add(entry('proposed', 'second'))
  history.update(second.id, { status: 'executed', updateId: 'update-1' })

  const reloaded = new History('alice::1220aa')
  expect(reloaded.list().map((e) => [e.summary, e.status])).toEqual([
    ['second', 'executed'],
    ['first', 'connected'],
  ])
  expect(new History('bob::1220bb').list()).toEqual([])
})

test('drops the oldest finished entries, never a proposal that waits for the owners', () => {
  const history = new History('alice::1220aa')
  history.add(entry('proposed', 'waiting'))
  for (let i = 0; i < HISTORY_LIMIT + 5; i += 1) history.add(entry('refused', `refused ${i}`))

  expect(history.list()).toHaveLength(HISTORY_LIMIT)
  expect(history.proposed().map((e) => e.summary)).toEqual(['waiting'])
  expect(history.list()[0].summary).toBe(`refused ${HISTORY_LIMIT + 4}`)
})

test("drops a dApp's refused requests before the owner's other records", () => {
  const history = new History('alice::1220aa')
  history.add(entry('executed', 'paid'))
  history.add(entry('connected', 'connection'))
  for (let i = 0; i < HISTORY_LIMIT + 50; i += 1) history.add(entry('refused', `refused ${i}`))

  expect(history.list()).toHaveLength(HISTORY_LIMIT)
  expect(history.list().filter((e) => e.status !== 'refused').map((e) => e.summary)).toEqual(['connection', 'paid'])
})

test('keeps only short texts and the name and URL of a dApp', () => {
  const history = new History('alice::1220aa')
  const dapp = { name: 'n'.repeat(1_000), url: `https://a.example/${'u'.repeat(1_000)}`, description: 'd'.repeat(1_000) }
  const added = history.add({ ...entry('refused', 's'.repeat(80_000)), dapp, detail: 'x'.repeat(80_000) })

  expect(Object.keys(added.dapp)).toEqual(['name', 'url'])
  expect(added.dapp.name.length).toBeLessThanOrEqual(101)
  expect(added.dapp.url.length).toBeLessThanOrEqual(301)
  expect(added.summary.length).toBeLessThanOrEqual(201)
  expect(added.detail?.length).toBeLessThanOrEqual(501)
  expect(JSON.stringify(new History('alice::1220aa').list()).length).toBeLessThan(2_000)
})

test('keeps every proposal that waits for the owners, past the limit', () => {
  const history = new History('alice::1220aa')
  for (let i = 0; i <= HISTORY_LIMIT; i += 1) history.add(entry('proposed', `waiting ${i}`))

  expect(history.list()).toHaveLength(HISTORY_LIMIT + 1)
  expect(history.proposed()).toHaveLength(HISTORY_LIMIT + 1)
})

test('drops settled entries when a proposal settles past the limit, and keeps the proposals that wait', () => {
  const history = new History('alice::1220aa')
  for (let i = 0; i <= HISTORY_LIMIT; i += 1) history.add(entry('proposed', `waiting ${i}`))
  const oldest = history.list().at(-1)!

  history.update(oldest.id, { status: 'executed' })

  expect(history.list()).toHaveLength(HISTORY_LIMIT)
  expect(history.proposed()).toHaveLength(HISTORY_LIMIT)
  expect(new History('alice::1220aa').list()).toHaveLength(HISTORY_LIMIT)
})

test('keeps an outcome whose answer is due, past the limit and when the owner clears the history', () => {
  const history = new History('alice::1220aa')
  const due = history.add(entry('proposed', 'due'))
  history.update(due.id, { status: 'executed', answerDue: true })
  for (let i = 0; i < HISTORY_LIMIT; i += 1) history.add(entry('refused', `refused ${i}`))
  expect(history.answersDue().map((e) => e.summary)).toEqual(['due'])

  history.clear()

  expect(history.list().map((e) => e.summary)).toEqual(['due'])
})

test('clears everything but the proposals that wait for the owners', () => {
  const history = new History('alice::1220aa')
  history.add(entry('proposed', 'waiting'))
  history.add(entry('executed', 'done'))
  const changes = vi.fn()
  history.subscribe(changes)

  history.clear()

  expect(history.list().map((e) => e.summary)).toEqual(['waiting'])
  expect(changes).toHaveBeenCalledOnce()
})
