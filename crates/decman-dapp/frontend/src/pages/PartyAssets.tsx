import { useEffect, useState } from 'react'

import { partyHint } from '../format'
import { useSnapshot } from '../proposalStore'
import type { Owner } from '../session'
import { useRegistries } from '../settings'
import {
  acceptOffer,
  assetsOf,
  incompleteRead,
  sendFromParty,
  showAmount,
  type Balance,
  type InstrumentId,
  type OutgoingOffer,
  type PartyAssets as Assets,
  type TransferOffer,
} from '../tokenStandard'
import { EmptyState, ErrorText, Notice, Person, Section, Status, useAction } from '../ui'

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))
const instrumentKey = ({ admin, id }: InstrumentId) => `${id} ${admin}`

/**
 * Reads the party's holdings and offers, again each time the owner's node
 * reports a new ledger end.
 */
function useAssets(owner: Owner, partyId: string): [Assets | null, string | null, () => void] {
  const { offset } = useSnapshot()
  const [assets, setAssets] = useState<Assets | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [reads, setReads] = useState(0)
  useEffect(() => {
    let stopped = false
    assetsOf(owner, partyId).then(
      (next) => {
        if (stopped) return
        setAssets(next)
        setError(null)
      },
      (e: unknown) => {
        if (!stopped) setError(`This tab cannot read the party's holdings now. ${message(e)}`)
      },
    )
    return () => {
      stopped = true
    }
  }, [owner, partyId, offset, reads])
  return [assets, error, () => setReads((n) => n + 1)]
}

/** The shared party's holdings and offers, and the form that proposes a send. */
export function PartyAssets({ owner, partyId }: { owner: Owner; partyId: string }) {
  const [assets, error, reread] = useAssets(owner, partyId)
  const incomplete = assets && incompleteRead(assets)
  const registries = useRegistries()
  const instruments = [...(assets?.balances ?? []), ...(assets?.incoming ?? [])].map((a) => a.instrumentId)
  const unknown = instruments
    .filter((i, n) => instruments.findIndex((j) => instrumentKey(j) === instrumentKey(i)) === n)
    .filter((i) => !registries.some((r) => r.adminId === i.admin))
  return (
    <>
      <Section title="Holdings">
        <p className="hint">
          The party's Token Standard holdings, read through your wallet. A locked holding backs an offer that waits for
          its receiver, or a transfer in progress.
        </p>
        {error && <Notice kind="warning">{error}</Notice>}
        {incomplete && <Notice kind="warning">{incomplete}</Notice>}
        {assets && assets.balances.length === 0 && (
          <EmptyState icon="wallet">The party holds no tokens yet.</EmptyState>
        )}
        {assets && assets.balances.length > 0 && <Balances balances={assets.balances} />}
        {unknown.map((i) => (
          <p key={instrumentKey(i)} className="hint">
            To send or accept {i.id}, add the registry of {partyHint(i.admin)} in Settings.
          </p>
        ))}
        <button className="ghost" onClick={reread}>
          Read again
        </button>
      </Section>
      {assets && <Offers owner={owner} partyId={partyId} incoming={assets.incoming} outgoing={assets.outgoing} />}
      {assets && assets.balances.length > 0 && <SendForm owner={owner} partyId={partyId} balances={assets.balances} />}
    </>
  )
}

function Balances({ balances }: { balances: Balance[] }) {
  return (
    <table>
      <thead>
        <tr>
          <th>Instrument</th>
          <th>Admin</th>
          <th>Unlocked</th>
          <th>Locked</th>
          <th>Holdings</th>
        </tr>
      </thead>
      <tbody>
        {balances.map((b) => (
          <tr key={instrumentKey(b.instrumentId)}>
            <Instrument instrumentId={b.instrumentId} />
            <td data-label="Unlocked">{b.unlocked}</td>
            <td data-label="Locked">{b.locked}</td>
            <td data-label="Holdings">{b.holdings}</td>
          </tr>
        ))}
      </tbody>
    </table>
  )
}

/** An instrument's id and its admin, with the admin's full party id on hover. Two admins may use one id. */
function Instrument({ instrumentId }: { instrumentId: InstrumentId }) {
  return (
    <>
      <td data-label="Instrument">{instrumentId.id}</td>
      <td data-label="Admin" title={instrumentId.admin}>{partyHint(instrumentId.admin)}</td>
    </>
  )
}

function Offers({
  owner,
  partyId,
  incoming,
  outgoing,
}: {
  owner: Owner
  partyId: string
  incoming: TransferOffer[]
  outgoing: OutgoingOffer[]
}) {
  if (incoming.length === 0 && outgoing.length === 0) return null
  return (
    <Section title="Transfer offers">
      <p className="hint">
        A transfer to a party without a preapproval waits as an offer until the receiver accepts it. The party accepts
        through a transaction request, which the owners sign.
      </p>
      <table>
        <thead>
          <tr>
            <th>Direction</th>
            <th>Other party</th>
            <th>Amount</th>
            <th>Instrument</th>
            <th>Admin</th>
            <th>Accept before</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {incoming.map((offer) => (
            <tr key={offer.contractId}>
              <td data-label="Direction">To the party</td>
              <td data-label="Other party">
                <Person name={partyHint(offer.sender)} title={offer.sender} />
              </td>
              <td data-label="Amount">{showAmount(offer.amount)}</td>
              <Instrument instrumentId={offer.instrumentId} />
              <td data-label="Accept before">{new Date(offer.executeBefore).toLocaleString()}</td>
              <td>
                <AcceptButton owner={owner} partyId={partyId} offer={offer} />
              </td>
            </tr>
          ))}
          {outgoing.map((offer) => (
            <tr key={offer.contractId}>
              <td data-label="Direction">From the party</td>
              <td data-label="Other party">
                <Person name={partyHint(offer.receiver)} title={offer.receiver} />
              </td>
              <td data-label="Amount">{showAmount(offer.amount)}</td>
              <Instrument instrumentId={offer.instrumentId} />
              <td data-label="Accept before">{new Date(offer.executeBefore).toLocaleString()}</td>
              {offer.expired ? (
                <td>
                  <Status kind="warning">Expired</Status>
                </td>
              ) : (
                <td className="muted">Waits for the receiver</td>
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </Section>
  )
}

function AcceptButton({ owner, partyId, offer }: { owner: Owner; partyId: string; offer: TransferOffer }) {
  const [error, run] = useAction()
  const [state, setState] = useState<'idle' | 'busy' | 'proposed'>('idle')
  const accept = () =>
    run(async () => {
      setState('busy')
      try {
        await acceptOffer(owner, partyId, offer)
        setState('proposed')
      } catch (e) {
        setState('idle')
        throw e
      }
    })
  if (state === 'proposed') return <span className="muted">Proposed. See the requests below.</span>
  return (
    <>
      <button disabled={state === 'busy'} onClick={accept}>
        {state === 'busy' ? 'Waiting for your wallet…' : 'Propose to accept'}
      </button>
      <ErrorText error={error} />
    </>
  )
}

function SendForm({ owner, partyId, balances }: { owner: Owner; partyId: string; balances: Balance[] }) {
  const [instrument, setInstrument] = useState(instrumentKey(balances[0].instrumentId))
  const [receiver, setReceiver] = useState('')
  const [amount, setAmount] = useState('')
  const [note, setNote] = useState('')
  const [busy, setBusy] = useState(false)
  const [proposed, setProposed] = useState<string | null>(null)
  const [error, run] = useAction()
  // A read can drop the chosen instrument. The form then waits for the owner to choose again.
  const selected = balances.find((b) => instrumentKey(b.instrumentId) === instrument)

  const send = () =>
    run(async () => {
      if (!selected) throw new Error('Choose the instrument to send.')
      setBusy(true)
      setProposed(null)
      try {
        const request = { instrumentId: selected.instrumentId, receiver, amount, description: note }
        setProposed(await sendFromParty(owner, partyId, request))
        setReceiver('')
        setAmount('')
        setNote('')
      } finally {
        setBusy(false)
      }
    })

  return (
    <Section title="Send">
      <p className="hint">
        The registry builds the transfer, and your node prepares it as the party. You sign it in your wallet, and the
        request waits for the other owners. The transfer spends the party's unlocked holdings of the instrument and
        returns the change to the party.
      </p>
      <div className="form">
        <label>
          Instrument
          <select value={selected ? instrument : ''} onChange={(e) => setInstrument(e.target.value)} disabled={busy}>
            {!selected && (
              <option value="" disabled>
                Choose an instrument
              </option>
            )}
            {balances.map((b) => (
              <option key={instrumentKey(b.instrumentId)} value={instrumentKey(b.instrumentId)}>
                {b.instrumentId.id} of {partyHint(b.instrumentId.admin)} ({b.unlocked} unlocked)
              </option>
            ))}
          </select>
        </label>
        <label>
          Receiver party id
          <input value={receiver} onChange={(e) => setReceiver(e.target.value)} disabled={busy} />
        </label>
        <label>
          Amount
          <input value={amount} onChange={(e) => setAmount(e.target.value)} disabled={busy} inputMode="decimal" />
        </label>
        <label>
          Note for the other owners (optional)
          <input value={note} onChange={(e) => setNote(e.target.value)} disabled={busy} />
        </label>
        <p className="hint">
          The request shows the dApp's summary of the send as its title, and your note after it. The dApp checks neither
          against the transaction.
        </p>
        <button onClick={send} disabled={busy || !selected}>
          {busy ? 'Waiting for your wallet…' : 'Propose the send'}
        </button>
      </div>
      {!selected && (
        <Notice kind="warning">
          The party no longer holds the instrument that you chose. Choose the instrument again.
        </Notice>
      )}
      {proposed && <p className="muted">Proposed. The request waits for the other owners below.</p>}
      <ErrorText error={error} />
    </Section>
  )
}
