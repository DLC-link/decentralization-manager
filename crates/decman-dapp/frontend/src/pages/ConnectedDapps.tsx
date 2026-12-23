import { useState } from 'react'

import { isComplete, proposalsOf } from '../onboarding'
import { useSnapshot } from '../proposalStore'
import type { Owner } from '../session'
import { EmptyState, ErrorText, Notice, PartyId, Section, Status, useAction, type StatusKind } from '../ui'
import { DappName, WalletConnectGate, WalletKitNotice } from '../walletconnect/components'
import type { ConnectionProposal } from '../walletconnect/controller'
import { methodKind } from '../walletconnect/protocol'
import { useWalletConnectState, type WalletConnect } from '../walletconnect/useWalletConnect'

export function ConnectedDapps({ owner, wc }: { owner: Owner; wc: WalletConnect | null }) {
  const state = useWalletConnectState(wc)
  // The parties load with the ledger, so they may arrive after a request.
  const parties = proposalsOf(useSnapshot().proposals, owner)
    .filter(isComplete)
    .map((p) => p.plan.partyId)
  return (
    <WalletConnectGate wc={wc} state={state}>
      {wc && (
        <>
          <Pair wc={wc} />
          {state.notice && <Notice kind="warning">{state.notice}</Notice>}
          {state.proposals.map((proposal) => (
            <ConnectionReview key={proposal.id} proposal={proposal} parties={parties} wc={wc} />
          ))}
          <Connections wc={wc} />
          <WalletKitNotice />
        </>
      )}
    </WalletConnectGate>
  )
}

function Pair({ wc }: { wc: WalletConnect }) {
  const [uri, setUri] = useState('')
  const [pairing, setPairing] = useState(false)
  const [error, run] = useAction()
  const pair = () =>
    run(async () => {
      setPairing(true)
      try {
        await wc.controller.pair(uri)
        setUri('')
      } finally {
        setPairing(false)
      }
    })
  return (
    <Section title="Connect a dApp">
      <p className="hint">
        To another dApp, the DecMan dApp is the wallet of your party. In the dApp, choose WalletConnect and copy its
        connection URI, which starts with wc:. Paste it here. You then review the dApp and choose which party it gets.
      </p>
      <div className="pair">
        <input
          value={uri}
          onChange={(e) => setUri(e.target.value)}
          placeholder="wc:…"
          aria-label="WalletConnect URI"
          autoComplete="off"
          disabled={pairing}
        />
        <button onClick={pair} disabled={pairing || uri.trim() === ''}>
          {pairing ? 'Pairing…' : 'Pair'}
        </button>
      </div>
      <ErrorText error={error} />
    </Section>
  )
}

const VERIFY: Record<string, [StatusKind, string]> = {
  VALID: ['ok', 'Domain verified by WalletConnect'],
  INVALID: ['failed', 'Domain does not match the dApp'],
  UNKNOWN: ['warning', 'Domain not verified'],
}

/** One connection request, and the owner's choice of party. `parties` are the owner's parties. */
export function ConnectionReview({
  proposal,
  parties,
  wc,
}: {
  proposal: ConnectionProposal
  parties: string[]
  wc: WalletConnect
}) {
  // The choice is kept by party id. The first party to load is the first
  // choice. A refresh that reorders the parties never changes the choice.
  // When the chosen party leaves the parties, no party is chosen until the
  // owner chooses one, even if that party comes back.
  const [chosen, setChosen] = useState<string | null>(null)
  const [lost, setLost] = useState(false)
  if (chosen === null && !lost && parties.length > 0) setChosen(parties[0])
  if (chosen !== null && !parties.includes(chosen)) {
    setChosen(null)
    setLost(true)
  }
  const party = chosen
  const [error, run] = useAction()
  const { dapp, verified, ask } = proposal
  const [kind, label] = verified?.isScam
    ? (['failed', 'Known scam domain'] as const)
    : VERIFY[verified?.validation ?? 'UNKNOWN']

  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <DappName dapp={dapp} />
        </h3>
        <span title={verified?.origin ? `Verified origin: ${verified.origin}` : undefined}>
          <Status kind={kind}>{label}</Status>
        </span>
      </div>
      {dapp.description && <p>{dapp.description}</p>}
      <div className="form">
        {parties.length > 0 && (
          <label>
            Party to offer
            <select value={party ?? ''} onChange={(e) => setChosen(e.target.value)}>
              {party === null && (
                <option value="" disabled>
                  Choose a party
                </option>
              )}
              {parties.map((p) => (
                <option key={p} value={p}>
                  {p}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>
      <p className="hint">
        Network: <code>{ask.chain}</code>. This is the network of your wallet, where your node hosts the party. The
        dApp gets the party only there.
      </p>
      {chosen === null && !lost && (
        <Notice kind="warning">You have no party yet. A party exists once every owner has signed its proposal.</Notice>
      )}
      {chosen === null && lost && (
        <Notice kind="warning">The party that you chose left your parties. Choose a party again to approve.</Notice>
      )}
      {party && (
        <p className="hint">
          The dApp sees <PartyId value={party} /> as its account. It can read as this party and ask for transactions.
          {!wc.controller.cannotPropose && " Each transaction waits for your review, and then for the owners' signatures."}
        </p>
      )}
      {wc.controller.cannotPropose && (
        <Notice kind="warning">
          {wc.controller.cannotPropose} So no transaction that this dApp asks for runs. It can still read as the party.
        </Notice>
      )}
      <h3>Methods the dApp asks for</h3>
      <div className="chips">
        {ask.methods.map((method) => (
          <span key={method} className="chip" title={methodKind(method) === 'unsupported' ? 'Refused when called' : ''}>
            {method}
            {methodKind(method) === 'unsupported' && <span className="muted">&nbsp;(refused)</span>}
          </span>
        ))}
      </div>
      {ask.ignoredNamespaces.length > 0 && (
        <p className="hint">
          The dApp also lists {ask.ignoredNamespaces.join(', ')} as optional. The DecMan dApp offers only the Canton
          party, so the dApp gets no account there.
        </p>
      )}
      <p className="hint">Expires {new Date(proposal.expiresAt).toLocaleTimeString()}.</p>
      <div className="actions">
        <button
          disabled={party === null || proposal.answering}
          onClick={() => party && run(() => wc.controller.approveConnection(proposal.id, party))}
        >
          Approve
        </button>
        <button
          className="ghost"
          disabled={proposal.answering}
          onClick={() => run(() => wc.controller.rejectConnection(proposal.id))}
        >
          Reject
        </button>
      </div>
      <ErrorText error={error} />
    </article>
  )
}

function Connections({ wc }: { wc: WalletConnect }) {
  const { connections } = useWalletConnectState(wc)
  const [error, run] = useAction()
  return (
    <Section title="Connected dApps">
      {connections.length === 0 ? (
        <EmptyState icon="wallet">No dApp is connected.</EmptyState>
      ) : (
        <table>
          <thead>
            <tr>
              <th>dApp</th>
              <th>Party</th>
              <th>Network</th>
              <th>Expires</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {connections.map((c) => (
              <tr key={c.topic}>
                <td data-label="dApp" className="dapp-cell">
                  <DappName dapp={c.dapp} />
                </td>
                <td data-label="Party">
                  {c.party ? <PartyId value={c.party} /> : <span className="muted">none</span>}
                </td>
                <td data-label="Network" className="short">
                  {c.chain}
                </td>
                <td data-label="Expires">{new Date(c.expiresAt).toLocaleString()}</td>
                <td>
                  <button className="ghost" onClick={() => run(() => wc.controller.disconnect(c.topic))}>
                    Disconnect
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <ErrorText error={error} />
    </Section>
  )
}
