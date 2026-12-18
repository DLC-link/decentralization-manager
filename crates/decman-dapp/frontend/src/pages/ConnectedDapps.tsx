import { useState } from 'react'

import { isComplete, proposalsOf } from '../onboarding'
import { useSnapshot } from '../proposalStore'
import type { Owner } from '../session'
import { Badge, EmptyState, ErrorText, PartyId, Section, useAction } from '../ui'
import { DappName, WalletConnectGate, WalletKitNotice } from '../walletconnect/components'
import type { ConnectionProposal } from '../walletconnect/controller'
import { methodKind } from '../walletconnect/protocol'
import { useWalletConnectState, type WalletConnect } from '../walletconnect/useWalletConnect'

export function ConnectedDapps({ owner, wc }: { owner: Owner; wc: WalletConnect | null }) {
  const state = useWalletConnectState(wc)
  return (
    <WalletConnectGate wc={wc} state={state}>
      {wc && (
        <>
          <Pair wc={wc} />
          {state.notice && <p className="warning">{state.notice}</p>}
          {state.proposals.map((proposal) => (
            <ConnectionReview key={proposal.id} proposal={proposal} owner={owner} wc={wc} />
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

const VERIFY: Record<string, ['ok' | 'warn' | 'error', string]> = {
  VALID: ['ok', 'Domain verified by WalletConnect'],
  INVALID: ['error', 'Domain does not match the dApp'],
  UNKNOWN: ['warn', 'Domain not verified'],
}

function ConnectionReview({ proposal, owner, wc }: { proposal: ConnectionProposal; owner: Owner; wc: WalletConnect }) {
  const parties = proposalsOf(useSnapshot().proposals, owner)
    .filter(isComplete)
    .map((p) => p.plan.partyId)
  const [chosen, setParty] = useState('')
  // The parties load with the ledger, so the first one may arrive after this card.
  const party = parties.includes(chosen) ? chosen : (parties[0] ?? '')
  const [chain, setChain] = useState(proposal.defaultChain)
  const [error, run] = useAction()
  const { dapp, verified, ask } = proposal
  const [tone, label] = verified?.isScam
    ? (['error', 'Known scam domain'] as const)
    : VERIFY[verified?.validation ?? 'UNKNOWN']

  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <DappName dapp={dapp} />
        </h3>
        <span className="badges">
          <span title={verified?.origin ? `Verified origin: ${verified.origin}` : undefined}>
            <Badge tone={tone}>{label}</Badge>
          </span>
        </span>
      </div>
      {dapp.description && <p>{dapp.description}</p>}
      <div className="form">
        {parties.length > 0 && (
          <label>
            Party to offer
            <select value={party} onChange={(e) => setParty(e.target.value)}>
              {parties.map((p) => (
                <option key={p} value={p}>
                  {p}
                </option>
              ))}
            </select>
          </label>
        )}
        <label>
          Network
          <select value={chain} onChange={(e) => setChain(e.target.value)}>
            {ask.chains.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </label>
      </div>
      {parties.length === 0 && (
        <p className="warning">You have no party yet. A party exists once every owner has signed its proposal.</p>
      )}
      {party && (
        <p className="hint">
          The dApp sees <PartyId value={party} /> as its account. It can read as this party and ask for transactions.
          Each transaction waits for your review, and then for the owners' signatures.
        </p>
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
      <p className="hint">Expires {new Date(proposal.expiresAt).toLocaleTimeString()}.</p>
      <div className="actions">
        <button disabled={!party} onClick={() => run(() => wc.controller.approveConnection(proposal.id, party, chain))}>
          Approve
        </button>
        <button className="ghost" onClick={() => run(() => wc.controller.rejectConnection(proposal.id))}>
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
                <td>
                  <DappName dapp={c.dapp} />
                </td>
                <td>{c.party ? <PartyId value={c.party} /> : <span className="muted">none</span>}</td>
                <td>{c.chain}</td>
                <td>{new Date(c.expiresAt).toLocaleString()}</td>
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
