// @vitest-environment jsdom
// The owner's review of dApp transactions, rendered. A fake WalletKit stands
// in for the relay and the dApp at its other end. A stub proposer stands in
// for the transaction path, which is not wired in yet.
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import { SDK_NAMESPACES } from '../test/dappSdk'
import { memoryStorage } from '../test/fakeWalletExtension'
import { FakeWalletKit } from '../test/fakeWalletKit'
import { WalletConnectController } from '../walletconnect/controller'
import { History } from '../walletconnect/history'
import { NOT_WIRED, type TransactionProposer } from '../walletconnect/transactions'
import type { WalletConnect } from '../walletconnect/useWalletConnect'
import { DappRequests } from './DappRequests'

const OWNER = `alice::1220${'a1'.repeat(32)}`
const PARTY = `shared::1220${'5e'.repeat(32)}`
const TRANSFER = {
  ExerciseCommand: {
    templateId: '#splice-amulet:Splice.AmuletRules:TransferFactory',
    contractId: '00abc',
    choice: 'TransferFactory_Transfer',
    choiceArgument: { amount: '10.0' },
  },
}
const CREATE = { CreateCommand: { templateId: '#example:Main:Iou', createArguments: { owner: PARTY } } }

let kit: FakeWalletKit
let proposer: { propose: ReturnType<typeof vi.fn<TransactionProposer['propose']>>; outcome: () => Promise<null> }
let wc: WalletConnect
let topic: string

/** Starts WalletConnect with `withProposer`, and connects a dApp as PARTY. */
async function start(withProposer: TransactionProposer): Promise<void> {
  const history = new History(OWNER)
  const controller = new WalletConnectController({
    startWalletKit: async () => kit,
    lockTab: async () => () => {},
    proposer: withProposer,
    ownerNode: () => Promise.reject(new Error('These tests read nothing.')),
    walletNetwork: async () => 'canton:devnet',
    history,
    origin: 'https://decman.example',
  })
  await controller.start()
  wc = { controller, history }
  await controller.approveConnection(await kit.propose({}, { optionalNamespaces: SDK_NAMESPACES }), PARTY)
  topic = kit.sessions()[0].topic
}

beforeEach(async () => {
  vi.stubGlobal('localStorage', memoryStorage())
  kit = new FakeWalletKit()
  proposer = { propose: vi.fn<TransactionProposer['propose']>(async () => 'request-1'), outcome: async () => null }
  await start(proposer)
})

afterEach(async () => {
  cleanup()
  await wc.controller.stop()
  vi.unstubAllGlobals()
})

const ask = (params: object, expirySeconds = 300) =>
  kit.request(topic, 'canton_prepareSignExecute', params, { expirySeconds })
const proposeButton = () => screen.getByRole('button', { name: /Propose to the owners|Proposing/ }) as HTMLButtonElement
const rejectButton = () => screen.getByRole('button', { name: 'Reject' }) as HTMLButtonElement

test('shows each command with its template, choice, contract and arguments', async () => {
  await ask({ commandId: 'cmd-1', commands: [TRANSFER, CREATE] })
  render(<DappRequests wc={wc} />)

  expect(screen.getByText('cmd-1')).toBeTruthy()
  expect(screen.getByText('Exercise')).toBeTruthy()
  expect(screen.getByText('TransferFactory_Transfer')).toBeTruthy()
  expect(screen.getByText('#splice-amulet:Splice.AmuletRules:TransferFactory')).toBeTruthy()
  expect(screen.getByTitle('00abc')).toBeTruthy()
  expect(screen.getByText(/"amount": "10.0"/)).toBeTruthy()
  expect(screen.getByText('Create')).toBeTruthy()
  expect(screen.getByText('#example:Main:Iou')).toBeTruthy()
  expect(screen.getByText(new RegExp(`"owner": "${PARTY}"`))).toBeTruthy()
})

test('shows how long the dApp waits, and turns off an expired request', async () => {
  await ask({ commands: [TRANSFER] })
  await ask({ commands: [TRANSFER] }, -1)
  render(<DappRequests wc={wc} />)

  const [waiting, expired] = screen.getAllByRole('button', { name: 'Propose to the owners' }) as HTMLButtonElement[]
  expect(screen.getByText(/^The dApp waits [45]:\d\d$/)).toBeTruthy()
  expect(screen.getByText('Expired')).toBeTruthy()
  expect(waiting.disabled).toBe(false)
  expect(expired.disabled).toBe(true)
})

test('turns both actions off while the proposal is created, then lists it as waiting for the owners', async () => {
  await ask({ commands: [TRANSFER] })
  let created!: (requestId: string) => void
  proposer.propose.mockImplementationOnce(
    () =>
      new Promise<string>((resolve) => {
        created = resolve
      }),
  )
  render(<DappRequests wc={wc} />)

  fireEvent.click(proposeButton())

  await waitFor(() => expect(proposeButton().textContent).toBe('Proposing…'))
  expect(proposeButton().disabled).toBe(true)
  expect(rejectButton().disabled).toBe(true)
  await act(async () => created('request-1'))
  await waitFor(() => expect(screen.getByText('No transaction waits for your review.')).toBeTruthy())
  expect(screen.getByText('Waiting for the owners')).toBeTruthy()
  expect(kit.answers).toEqual([])
})

test("sends the owner's rejection to the dApp", async () => {
  const id = await ask({ commands: [TRANSFER] })
  render(<DappRequests wc={wc} />)

  fireEvent.click(rejectButton())

  await waitFor(() => expect(screen.getByText('No transaction waits for your review.')).toBeTruthy())
  expect(kit.answerTo(id)).toMatchObject({ error: { code: 4001, message: 'The owner rejected the transaction.' } })
  expect(proposer.propose).not.toHaveBeenCalled()
})

test('shows why a proposal failed, and the owner can try again', async () => {
  await ask({ commands: [TRANSFER] })
  proposer.propose.mockRejectedValueOnce(new Error("The owner's node did not answer."))
  render(<DappRequests wc={wc} />)

  fireEvent.click(proposeButton())

  await waitFor(() => expect(screen.getByText("The owner's node did not answer.")).toBeTruthy())
  expect(proposeButton().disabled).toBe(false)
  expect(rejectButton().disabled).toBe(false)
  fireEvent.click(proposeButton())
  await waitFor(() => expect(screen.getByText('Waiting for the owners')).toBeTruthy())
  expect(proposer.propose).toHaveBeenCalledTimes(2)
})

test('in the build without the transaction path, turns Propose off, says why and still rejects', async () => {
  await wc.controller.stop()
  kit = new FakeWalletKit()
  await start(NOT_WIRED)
  const id = await ask({ commands: [TRANSFER] })
  render(<DappRequests wc={wc} />)

  expect(screen.getByText(/This build of the DecMan dApp cannot propose dApp transactions yet\./)).toBeTruthy()
  expect(screen.queryByText(/Approving creates a proposal/)).toBeNull()
  expect(proposeButton().disabled).toBe(true)
  expect(proposeButton().title).toBe(NOT_WIRED.unavailable)
  fireEvent.click(rejectButton())

  await waitFor(() => expect(kit.answerTo(id)).toMatchObject({ error: { code: 4001 } }))
})
