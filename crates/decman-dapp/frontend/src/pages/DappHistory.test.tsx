// @vitest-environment jsdom
// The history of connected dApps, rendered. A fake WalletKit stands in for
// the relay.
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import { memoryStorage } from '../test/fakeWalletExtension'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { WalletConnectController } from '../walletconnect/controller'
import { History, type HistoryEntry } from '../walletconnect/history'
import { NOT_WIRED } from '../walletconnect/transactions'
import type { WalletConnect } from '../walletconnect/useWalletConnect'
import { DappHistory } from './DappHistory'

const OWNER = `alice::1220${'a1'.repeat(32)}`
const DAPP = { name: 'Example dApp', url: 'https://dapp.example' }

let wc: WalletConnect

beforeEach(async () => {
  vi.stubGlobal('localStorage', memoryStorage())
  const history = new History(OWNER)
  const kit = new FakeWalletKit()
  const controller = new WalletConnectController({
    startWalletKit: async () => kit,
    lockTab: async () => () => {},
    proposer: NOT_WIRED,
    ownerNode: () => Promise.reject(new Error('These tests read nothing.')),
    walletNetwork: async () => 'canton:devnet',
    history,
    origin: 'https://decman.example',
  })
  await controller.start()
  wc = { controller, history }
})

afterEach(async () => {
  cleanup()
  await wc.controller.stop()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

const add = (summary: string, status: HistoryEntry['status'], more: Partial<HistoryEntry> = {}) =>
  wc.history.add({ dapp: DAPP, party: null, summary, status, ...more })

test('clears the history but keeps the transactions that wait for the owners or for their answer', () => {
  add('Connection', 'connected')
  add('Exercise Transfer on waiting', 'proposed')
  add('Exercise Transfer on done', 'executed', { reported: 'answer' })
  const due = add('Exercise Transfer on due', 'proposed')
  wc.history.update(due.id, { status: 'executed', reported: 'event', answerDue: true })
  const confirm = vi.spyOn(window, 'confirm').mockReturnValueOnce(false).mockReturnValueOnce(true)
  render(<DappHistory wc={wc} />)

  fireEvent.click(screen.getByRole('button', { name: 'Clear history' }))
  expect(screen.getByText('Exercise Transfer on done')).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: 'Clear history' }))

  expect(confirm).toHaveBeenCalledTimes(2)
  expect(screen.queryByText('Exercise Transfer on done')).toBeNull()
  expect(screen.queryByText('Connection')).toBeNull()
  expect(screen.getByText('Exercise Transfer on waiting')).toBeTruthy()
  expect(screen.getByText('Exercise Transfer on due')).toBeTruthy()
})

test('says how each outcome went out, without a cause that the record does not hold', () => {
  add('answered', 'executed', { reported: 'answer' })
  add('by event', 'not executed', { reported: 'event' })
  add('not told', 'failed', { reported: 'not reported' })
  render(<DappHistory wc={wc} />)

  expect(screen.getByText('Answered').title).toBe('The outcome went out as the answer to the request.')
  expect(screen.getByText('By event').title).toBe(
    'The outcome went out as a txChanged event, not as the answer to the request.',
  )
  expect(screen.getByText('Not told').title).toBe('Neither the answer nor a txChanged event went out.')
})
