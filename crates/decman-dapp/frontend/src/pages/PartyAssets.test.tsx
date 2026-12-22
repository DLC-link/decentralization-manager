// @vitest-environment jsdom
// The shared party's holdings, offers and send form, rendered in a jsdom tab
// with the dApp's own modules.
import { fireEvent, render, screen, within } from '@testing-library/react'
import { describe, expect, test } from 'vitest'

import type { TokenContract } from '../test/fakeParticipants'
import { setUpJsdomTab, sharedParty, tab } from '../test/jsdomTab'
import type { InstrumentId } from '../tokenStandard'
import { PartyAssets } from './PartyAssets'

const AMULET = { admin: `DSO::1220${'d5'.repeat(32)}`, id: 'Amulet' }
const GOLD_A = { admin: `issuer-a::1220${'e6'.repeat(32)}`, id: 'Gold' }
const GOLD_B = { admin: `issuer-b::1220${'f7'.repeat(32)}`, id: 'Gold' }

setUpJsdomTab()

const cid = (n: number) => `00${n.toString(16).padStart(66, '0')}`

function holding(n: number, instrumentId: InstrumentId, amount: string): TokenContract {
  const owner = tab.partyId
  return {
    contractId: cid(n),
    interfaceId: `${'71'.repeat(32)}:Splice.Api.Token.HoldingV1:Holding`,
    view: { owner, instrumentId, amount, lock: null, meta: { values: {} } },
    stakeholders: [owner],
  }
}

function offer(
  n: number,
  sender: string,
  receiver: string,
  instrumentId: InstrumentId,
  executeBefore = '2030-01-01T00:00:00Z',
): TokenContract {
  const transfer = { sender, receiver, amount: '7.0', instrumentId, executeBefore }
  return {
    contractId: cid(n),
    interfaceId: `${'55'.repeat(32)}:Splice.Api.Token.TransferInstructionV1:TransferInstruction`,
    view: { transfer, status: { tag: 'TransferPendingReceiverAcceptance', value: {} }, meta: { values: {} } },
    stakeholders: [sender, receiver],
  }
}

const sendButton = () => screen.getByRole('button', { name: 'Propose the send' }) as HTMLButtonElement

describe("a shared party's assets", { timeout: 20_000 }, () => {
  test('a read that drops the chosen instrument makes the owner choose again', async () => {
    const { alice, bob } = await sharedParty()
    tab.network.ledger.tokens.push(holding(1, AMULET, '10.0'), holding(2, GOLD_A, '5.0'))
    render(<PartyAssets owner={alice} partyId={tab.partyId} />)
    const instrument = (await screen.findByRole('combobox')) as HTMLSelectElement
    expect(screen.getByRole('columnheader', { name: 'Unlocked' })).toBeTruthy()
    expect(Array.from(instrument.options).map((o) => o.textContent)).toEqual([
      'Amulet of DSO (10.0 unlocked)',
      'Gold of issuer-a (5.0 unlocked)',
    ])
    fireEvent.change(instrument, { target: { value: `Gold ${GOLD_A.admin}` } })
    fireEvent.change(screen.getByLabelText('Receiver party id'), { target: { value: bob.partyId } })
    fireEvent.change(screen.getByLabelText('Amount'), { target: { value: '5' } })
    expect(sendButton().disabled).toBe(false)

    // Another transaction spends the party's Gold while the owner fills in the form.
    tab.network.ledger.tokens.splice(1, 1)
    fireEvent.click(screen.getByRole('button', { name: 'Read again' }))

    expect(await screen.findByText(/^The party no longer holds the instrument that you chose\./)).toBeTruthy()
    expect(instrument.value).toBe('')
    expect(sendButton().disabled).toBe(true)
    fireEvent.click(sendButton())
    expect(tab.nodes.alice.requests.filter((r) => r.path === '/v2/interactive-submission/prepare')).toEqual([])
    expect((screen.getByLabelText('Amount') as HTMLInputElement).value).toBe('5')

    fireEvent.change(instrument, { target: { value: `Amulet ${AMULET.admin}` } })
    expect(sendButton().disabled).toBe(false)
  })

  test("the send form's note field says where the note appears", async () => {
    const { alice } = await sharedParty()
    tab.network.ledger.tokens.push(holding(1, AMULET, '10.0'))

    render(<PartyAssets owner={alice} partyId={tab.partyId} />)

    const note = (await screen.findByLabelText('Note for the other owners (optional)')) as HTMLInputElement
    fireEvent.change(note, { target: { value: 'Pay the March invoice' } })
    expect(note.value).toBe('Pay the March invoice')
    expect(
      screen.getByText(
        "The request shows the dApp's summary of the send as its title, and your note after it. The dApp checks neither against the transaction.",
      ),
    ).toBeTruthy()
  })

  test('each offer names the admin of its instrument', async () => {
    const { alice, bob } = await sharedParty()
    tab.network.ledger.tokens.push(
      offer(1, alice.partyId, tab.partyId, GOLD_A),
      offer(2, alice.partyId, tab.partyId, GOLD_B),
      offer(3, tab.partyId, bob.partyId, GOLD_B),
    )

    render(<PartyAssets owner={alice} partyId={tab.partyId} />)

    const table = (await screen.findByRole('heading', { name: 'Transfer offers' })).parentElement?.querySelector(
      'table',
    )
    if (!table) throw new Error('The offers have no table.')
    const rows = within(table).getAllByRole('row').slice(1) as HTMLTableRowElement[]
    // Direction, amount, instrument and admin. The other party's cell also holds an avatar.
    const cells = rows.map((row) => [0, 2, 3, 4].map((n) => row.cells[n].textContent))
    expect(cells).toEqual([
      ['To the party', '7.0', 'Gold', 'issuer-a'],
      ['To the party', '7.0', 'Gold', 'issuer-b'],
      ['From the party', '7.0', 'Gold', 'issuer-b'],
    ])
    expect(rows.map((row) => row.cells[4].title)).toEqual([GOLD_A.admin, GOLD_B.admin, GOLD_B.admin])
  })

  test('an expired offer from the party says that it expired', async () => {
    const { alice, bob } = await sharedParty()
    const expired = new Date(Date.now() - 60_000).toISOString()
    tab.network.ledger.tokens.push(
      offer(1, tab.partyId, bob.partyId, AMULET, expired),
      offer(2, tab.partyId, bob.partyId, GOLD_A),
    )

    render(<PartyAssets owner={alice} partyId={tab.partyId} />)

    const table = (await screen.findByRole('heading', { name: 'Transfer offers' })).parentElement?.querySelector(
      'table',
    )
    if (!table) throw new Error('The offers have no table.')
    const rows = within(table).getAllByRole('row').slice(1) as HTMLTableRowElement[]
    expect(rows.map((row) => [row.cells[3].textContent, row.cells[6].textContent])).toEqual([
      ['Amulet', 'Expired'],
      ['Gold', 'Waits for the receiver'],
    ])
  })

  test('a holding that the node cannot read leaves a warning', async () => {
    const { alice } = await sharedParty()
    tab.network.ledger.tokens.push(holding(1, AMULET, '10.0'), {
      ...holding(2, AMULET, '50.0'),
      viewError: 'The view failed.',
    })

    render(<PartyAssets owner={alice} partyId={tab.partyId} />)

    expect(
      await screen.findByText("Your node could not read one of the party's holdings, so it is missing."),
    ).toBeTruthy()
  })
})
