// @vitest-environment jsdom
// The review of a connection request, rendered. A fake WalletKit stands in
// for the relay and the dApp at its other end.
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import { SDK_NAMESPACES } from '../test/dappSdk'
import { memoryStorage } from '../test/fakeWalletExtension'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { WalletConnectController } from '../walletconnect/controller'
import { History } from '../walletconnect/history'
import { accountOf } from '../walletconnect/protocol'
import { NOT_WIRED, type TransactionProposer } from '../walletconnect/transactions'
import type { WalletConnect } from '../walletconnect/useWalletConnect'
import { ConnectionReview } from './ConnectedDapps'

const OWNER = `alice::1220${'a1'.repeat(32)}`
const TREASURY = `treasury::1220${'5e'.repeat(32)}`
const PAYROLL = `payroll::1220${'6f'.repeat(32)}`

/** A transaction path that is wired in, as far as these pages see it. */
const WIRED: TransactionProposer = {
  propose: async () => 'request-1',
  outcome: async () => null,
}

let kit: FakeWalletKit
let wc: WalletConnect
/** The network of the owner's wallet. */
let walletNetwork: string

async function startWith(proposer: TransactionProposer): Promise<void> {
  await wc?.controller.stop()
  const history = new History(OWNER)
  const controller = new WalletConnectController({
    startWalletKit: async () => kit,
    lockTab: async () => () => {},
    proposer,
    ownerNode: () => Promise.reject(new Error('These tests read nothing.')),
    walletNetwork: async () => walletNetwork,
    history,
    origin: 'https://decman.example',
  })
  await controller.start()
  wc = { controller, history }
}

beforeEach(async () => {
  vi.stubGlobal('localStorage', memoryStorage())
  kit = new FakeWalletKit()
  walletNetwork = 'canton:devnet'
  await startWith(NOT_WIRED)
})

afterEach(async () => {
  cleanup()
  await wc.controller.stop()
  vi.unstubAllGlobals()
})

/**
 * The first connection request, after the dApp sends `required` and
 * `optional`. By default the dApp sends what Digital Asset's dApp SDK sends:
 * no required namespace, and the canton namespace as optional.
 */
async function request(
  required: Parameters<FakeWalletKit['propose']>[0] = {},
  optional: Parameters<FakeWalletKit['propose']>[1] = { optionalNamespaces: SDK_NAMESPACES },
) {
  await kit.propose(required, optional)
  return wc.controller.getState().proposals[0]
}

const partySelect = () => screen.getByRole('combobox', { name: 'Party to offer' }) as HTMLSelectElement
const approveButton = () => screen.getByRole('button', { name: 'Approve' }) as HTMLButtonElement

describe('the party to offer', () => {
  test('stays the first choice when a ledger refresh reorders the parties', async () => {
    const proposal = await request()
    const view = render(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)
    expect(partySelect().value).toBe(TREASURY)

    view.rerender(<ConnectionReview proposal={proposal} parties={[PAYROLL, TREASURY]} wc={wc} />)
    expect(partySelect().value).toBe(TREASURY)
    fireEvent.click(approveButton())

    await waitFor(() => expect(kit.approved).toHaveLength(1))
    expect(kit.approved[0].namespaces.canton.accounts).toEqual([accountOf('canton:devnet', TREASURY)])
  })

  test("stays the owner's choice when a ledger refresh reorders the parties", async () => {
    const proposal = await request()
    const view = render(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)
    fireEvent.change(partySelect(), { target: { value: PAYROLL } })

    view.rerender(<ConnectionReview proposal={proposal} parties={[PAYROLL, TREASURY]} wc={wc} />)
    view.rerender(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)

    expect(partySelect().value).toBe(PAYROLL)
  })

  test('must be chosen again when it disappears, and nothing is approved until then', async () => {
    const proposal = await request()
    const view = render(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)
    fireEvent.change(partySelect(), { target: { value: PAYROLL } })

    view.rerender(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

    expect(screen.getByText(/The party that you chose left your parties/)).toBeTruthy()
    expect(partySelect().value).toBe('')
    expect(approveButton().disabled).toBe(true)
    fireEvent.click(approveButton())
    expect(kit.approved).toEqual([])

    fireEvent.change(partySelect(), { target: { value: TREASURY } })
    expect(approveButton().disabled).toBe(false)
    expect(screen.queryByText(/The party that you chose left your parties/)).toBeNull()
  })

  test('stays unchosen when the party that disappeared comes back, until the owner chooses', async () => {
    const proposal = await request()
    const view = render(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)
    fireEvent.change(partySelect(), { target: { value: PAYROLL } })
    view.rerender(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

    view.rerender(<ConnectionReview proposal={proposal} parties={[TREASURY, PAYROLL]} wc={wc} />)

    expect(partySelect().value).toBe('')
    expect(approveButton().disabled).toBe(true)
    expect(screen.getByText(/The party that you chose left your parties/)).toBeTruthy()
    fireEvent.click(approveButton())
    expect(kit.approved).toEqual([])
    fireEvent.change(partySelect(), { target: { value: PAYROLL } })
    expect(approveButton().disabled).toBe(false)
  })
})

test("offers the party on the network of the owner's wallet, with no choice of network", async () => {
  walletNetwork = 'canton:mainnet'
  const proposal = await request({}, {
    optionalNamespaces: { canton: { ...SDK_NAMESPACES.canton, chains: ['canton:devnet', 'canton:mainnet'] } },
  })
  render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

  expect(screen.queryByRole('combobox', { name: 'Network' })).toBeNull()
  expect(screen.getByText('canton:mainnet').closest('p')?.textContent).toContain('the network of your wallet')
  fireEvent.click(approveButton())

  await waitFor(() => expect(kit.approved).toHaveLength(1))
  expect(kit.approved[0].namespaces.canton.accounts).toEqual([accountOf('canton:mainnet', TREASURY)])
})

test('names the namespaces that the dApp lists as optional and does not get', async () => {
  const proposal = await request({}, {
    optionalNamespaces: {
      ...SDK_NAMESPACES,
      eip155: { chains: ['eip155:1'], methods: ['eth_sendTransaction'], events: ['chainChanged'] },
    },
  })
  render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

  expect(screen.getByText(/also lists eip155 as optional/u).textContent).toContain('no account there')
  fireEvent.click(approveButton())

  await waitFor(() => expect(kit.approved).toHaveLength(1))
  expect(Object.keys(kit.approved[0].namespaces)).toEqual(['canton'])
})

test('names no left-out namespace for a dApp that asks only for Canton', async () => {
  const proposal = await request()
  render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

  expect(screen.queryByText(/as optional/u)).toBeNull()
})

test('disables both answers while one is on its way', async () => {
  const proposal = await request()
  let approve: (() => void) | undefined
  const approveSession = kit.approveSession.bind(kit)
  vi.spyOn(kit, 'approveSession').mockImplementationOnce(async (...args) => {
    await new Promise<void>((resolve) => {
      approve = resolve
    })
    return approveSession(...args)
  })
  const view = render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

  fireEvent.click(approveButton())
  view.rerender(<ConnectionReview proposal={wc.controller.getState().proposals[0]} parties={[TREASURY]} wc={wc} />)

  expect(approveButton().disabled).toBe(true)
  expect((screen.getByRole('button', { name: 'Reject' }) as HTMLButtonElement).disabled).toBe(true)
  // The controller reads the wallet's network again before it hands the approval to WalletKit.
  await waitFor(() => expect(approve).toBeDefined())
  approve?.()
  await waitFor(() => expect(wc.controller.getState().connections).toHaveLength(1))
})

describe('the transactions of a connected dApp', () => {
  test('say plainly that this build cannot propose them', async () => {
    const proposal = await request()
    render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

    expect(screen.getByText(/cannot propose dApp transactions yet/)).toBeTruthy()
    expect(screen.queryByText(/then for the owners' signatures/)).toBeNull()
  })

  test("wait for the owner's review and the owners' signatures once proposals are wired in", async () => {
    await startWith(WIRED)
    const proposal = await request()
    render(<ConnectionReview proposal={proposal} parties={[TREASURY]} wc={wc} />)

    expect(screen.getByText(/then for the owners' signatures/)).toBeTruthy()
    expect(screen.queryByText(/cannot propose/)).toBeNull()
  })
})
