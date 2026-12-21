import { useEffect, useState, useSyncExternalStore } from 'react'

import { Badge, EmptyState, ErrorText, Hex, PartyId, Section, useAction } from '../ui'
import { DappName, WalletConnectGate } from '../walletconnect/components'
import type { PendingTransaction } from '../walletconnect/controller'
import { summarizeCommand } from '../walletconnect/transactions'
import { useWalletConnectState, type WalletConnect } from '../walletconnect/useWalletConnect'

/** The time now, once a second, for the countdowns. */
function useNow(): number {
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [])
  return now
}

function timeLeft(expiresAt: number, now: number): string {
  const seconds = Math.max(0, Math.round((expiresAt - now) / 1000))
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`
}

export function DappRequests({ wc }: { wc: WalletConnect | null }) {
  const state = useWalletConnectState(wc)
  return (
    <WalletConnectGate wc={wc} state={state}>
      {wc && (
        <>
          <Section title="Transactions to review">
            {wc.controller.cannotPropose ? (
              <p className="warning">
                {wc.controller.cannotPropose} A connected dApp asks your party to submit each transaction below.
                Proposing is off, so none of them runs. Reject a transaction to tell the dApp at once. Otherwise the
                request expires.
              </p>
            ) : (
              <p className="hint">
                A connected dApp asks your party to submit each transaction below. Read it before you approve.
                Approving creates a proposal, and each owner signs it in their wallet. The dApp learns the outcome once
                the transaction runs, or once the owners reject it or let it expire.
              </p>
            )}
            {state.transactions.length === 0 && (
              <EmptyState icon="check">No transaction waits for your review.</EmptyState>
            )}
            {state.transactions.map((tx) => (
              <TransactionReview key={tx.id} tx={tx} wc={wc} />
            ))}
          </Section>
          <Waiting wc={wc} />
        </>
      )}
    </WalletConnectGate>
  )
}

function TransactionReview({ tx, wc }: { tx: PendingTransaction; wc: WalletConnect }) {
  const now = useNow()
  const [error, run] = useAction()
  const { request } = tx
  const expired = tx.expiresAt !== null && now >= tx.expiresAt
  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <DappName dapp={request.dapp} />
        </h3>
        <span className="badges">
          {tx.expiresAt === null ? (
            <Badge tone="muted">No expiry</Badge>
          ) : (
            <Badge tone={expired ? 'error' : 'warn'}>
              {expired ? 'Expired' : `The dApp waits ${timeLeft(tx.expiresAt, now)}`}
            </Badge>
          )}
        </span>
      </div>
      <dl>
        <dt>Acts as</dt>
        <dd>
          <PartyId value={request.party} />
        </dd>
        <dt>Network</dt>
        <dd>{tx.chain}</dd>
        <dt>Command id</dt>
        <dd>
          <code>{request.commandId}</code>
        </dd>
        {request.synchronizerId && (
          <>
            <dt>Synchronizer</dt>
            <dd>
              <Hex value={request.synchronizerId} />
            </dd>
          </>
        )}
        <dt>Disclosed contracts</dt>
        <dd>{request.disclosedContracts.length}</dd>
      </dl>
      {request.commands.map((command, index) => {
        const summary = summarizeCommand(command)
        return (
          <div key={index} className="detail">
            <strong>{summary.kind}</strong> {summary.choice && <code>{summary.choice}</code>} on{' '}
            <code>{summary.templateId}</code>
            {summary.contractId && (
              <>
                {' '}
                contract <Hex value={summary.contractId} />
              </>
            )}
            <details>
              <summary>Arguments</summary>
              <pre>{JSON.stringify(summary.arguments, null, 2)}</pre>
            </details>
          </div>
        )
      })}
      <div className="actions">
        <button
          disabled={tx.proposing || expired || wc.controller.cannotPropose !== null}
          title={wc.controller.cannotPropose ?? undefined}
          onClick={() => run(() => wc.controller.approveTransaction(tx.id))}
        >
          {tx.proposing ? 'Proposing…' : 'Propose to the owners'}
        </button>
        <button
          className="ghost"
          disabled={tx.proposing}
          onClick={() => run(() => wc.controller.rejectTransaction(tx.id))}
        >
          Reject
        </button>
      </div>
      <ErrorText error={error} />
    </article>
  )
}

function Waiting({ wc }: { wc: WalletConnect }) {
  const entries = useSyncExternalStore(wc.history.subscribe, wc.history.list).filter((e) => e.status === 'proposed')
  if (entries.length === 0) return null
  return (
    <Section title="Waiting for the owners">
      <p className="hint">These dApp transactions are proposals now. They wait until enough owners sign them.</p>
      <table>
        <tbody>
          {entries.map((e) => (
            <tr key={e.id}>
              <td>
                <DappName dapp={e.dapp} />
              </td>
              <td>{e.summary}</td>
              <td>{new Date(e.at).toLocaleString()}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </Section>
  )
}
