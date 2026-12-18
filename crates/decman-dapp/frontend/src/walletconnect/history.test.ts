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
