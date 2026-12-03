// Two tabs of one browser, each with its own copy of the store module. They
// share only localStorage and the storage event.
import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import { FakeWindow, memoryStorage } from './test/fakeWalletExtension'

type Store = typeof import('./proposalStore')

let win: FakeWindow

beforeEach(() => {
  win = new FakeWindow()
  vi.stubGlobal('window', win)
  vi.stubGlobal('localStorage', memoryStorage())
})

afterEach(() => {
  vi.unstubAllGlobals()
})

async function openTab(): Promise<Store> {
  vi.resetModules()
  return import('./proposalStore')
}

/** Only the fields these tests read. */
const proposal = (id: string) => ({ id, signatures: [] }) as unknown as Parameters<Store['addProposal']>[0]

test("a tab hears of another tab's proposal through the storage event", async () => {
  const first = await openTab()
  const second = await openTab()
  const heard = vi.fn()
  second.subscribeProposals(heard)

  first.addProposal(proposal('p1'))
  expect(heard).not.toHaveBeenCalled()
  win.dispatchEvent(Object.assign(new Event('storage'), { key: 'decman-dapp-proposals-v1' }))

  expect(heard).toHaveBeenCalledOnce()
  expect(second.getProposals().map((p) => p.id)).toEqual(['p1'])
})

test("a change starts from the stored copy, so another tab's change stays", async () => {
  const first = await openTab()
  const second = await openTab()
  first.addProposal(proposal('p1'))
  expect(second.getProposals()).toHaveLength(1)

  first.changeProposal('p1', (p) => ({ ...p, signatures: [{ publicKey: 'a', signature: 'sa', signedAt: '' }] }))
  second.changeProposal('p1', (p) => ({
    ...p,
    signatures: [...p.signatures, { publicKey: 'b', signature: 'sb', signedAt: '' }],
  }))

  expect(first.getProposals()[0].signatures.map((s) => s.publicKey)).toEqual(['a', 'b'])
})
