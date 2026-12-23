import { useSyncExternalStore } from 'react'

import { partyHint } from '../format'
import { EmptyState, Hex, Section, Status, type StatusKind } from '../ui'
import { WalletConnectGate } from '../walletconnect/components'
import type { HistoryStatus, Reported } from '../walletconnect/history'
import { useWalletConnectState, type WalletConnect } from '../walletconnect/useWalletConnect'

const STATUS: Record<HistoryStatus, [StatusKind, string]> = {
  connected: ['ok', 'Connected'],
  'connection rejected': ['stopped', 'Connection rejected'],
  'connection refused': ['failed', 'Connection refused'],
  disconnected: ['stopped', 'Disconnected'],
  refused: ['failed', 'Refused'],
  rejected: ['stopped', 'Rejected by you'],
  expired: ['stopped', 'Expired'],
  proposed: ['pending', 'Waiting for the owners'],
  executed: ['ok', 'Executed'],
  'not executed': ['warning', 'Not executed'],
  failed: ['failed', 'Failed'],
}

// How the DecMan dApp sent the outcome, as it recorded it. The record does
// not say why an answer could not go out.
const REPORTED: Record<Reported, [string, string]> = {
  answer: ['Answered', 'The outcome went out as the answer to the request.'],
  event: ['By event', 'The outcome went out as a txChanged event, not as the answer to the request.'],
  'not reported': ['Not told', 'Neither the answer nor a txChanged event went out.'],
}

const CLEAR_QUESTION =
  'Clear the history? Transactions that wait for the owners stay. So do outcomes that a dApp has not received yet.'

const WHEN: Intl.DateTimeFormatOptions = { dateStyle: 'short', timeStyle: 'short' }

export function DappHistory({ wc }: { wc: WalletConnect | null }) {
  const state = useWalletConnectState(wc)
  return (
    <WalletConnectGate wc={wc} state={state}>
      {wc && <Entries wc={wc} />}
    </WalletConnectGate>
  )
}

function Entries({ wc }: { wc: WalletConnect }) {
  const entries = useSyncExternalStore(wc.history.subscribe, wc.history.list)
  return (
    <Section title="History">
      <p className="hint">
        The connections and transaction requests of connected dApps, newest first. Reads are not listed. This browser
        keeps the history for you alone.
      </p>
      {entries.length === 0 ? (
        <EmptyState icon="clock">Nothing yet.</EmptyState>
      ) : (
        <table>
          <thead>
            <tr>
              <th>When</th>
              <th>dApp</th>
              <th>Party</th>
              <th>What</th>
              <th>Outcome</th>
              <th>dApp told</th>
            </tr>
          </thead>
          <tbody>
            {entries.map((e) => {
              const [kind, label] = STATUS[e.status]
              return (
                <tr key={e.id}>
                  <td data-label="When" className="short">{new Date(e.at).toLocaleString(undefined, WHEN)}</td>
                  <td data-label="dApp" className="short" title={e.dapp.url}>
                    {e.dapp.name || 'Unnamed dApp'}
                  </td>
                  <td data-label="Party" className="short" title={e.party ?? undefined}>
                    {e.party ? partyHint(e.party) : <span className="muted">none</span>}
                  </td>
                  <td data-label="What">
                    {e.summary}
                    {e.method && e.method !== e.summary && <div className="muted">{e.method}</div>}
                  </td>
                  <td data-label="Outcome">
                    <Status kind={kind}>{label}</Status>
                    {e.updateId && (
                      <div className="muted">
                        Update <Hex value={e.updateId} />
                      </div>
                    )}
                    {e.detail && <div className="muted">{e.detail}</div>}
                  </td>
                  <td data-label="dApp told" className="short" title={e.reported ? REPORTED[e.reported][1] : undefined}>
                    {e.reported ? REPORTED[e.reported][0] : ''}
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      )}
      {entries.length > 0 && (
        <button className="ghost" onClick={() => window.confirm(CLEAR_QUESTION) && wc.history.clear()}>
          Clear history
        </button>
      )}
    </Section>
  )
}
