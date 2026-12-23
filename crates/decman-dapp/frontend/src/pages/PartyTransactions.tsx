import { useState } from 'react'

import { partyHint } from '../format'
import { hostedByOwnNode } from '../onboarding'
import { useSnapshot, type TransactionRequest } from '../proposalStore'
import type { Owner } from '../session'
import {
  closeTransaction,
  executeTransaction,
  hasSignedTransaction,
  isPastDeadline,
  markExecuted,
  rejectTransaction,
  requestText,
  signTransaction,
  transactionOutcome,
  verifiedSigners,
  withdrawTransaction,
  type TransactionOutcome,
} from '../transactions'
import { Confirmations, EmptyState, ErrorText, Hex, Person, Section, Status, useAction, type StatusKind } from '../ui'

/** The requests of `partyId` that `owner` has not signed or rejected and can still sign. */
export function requestsToSign(transactions: TransactionRequest[], partyId: string, owner: Owner): number {
  return transactions.filter(
    (t) =>
      t.partyId === partyId &&
      t.completedBy === null &&
      !isPastDeadline(t) &&
      !hasSignedTransaction(t, owner) &&
      !t.rejections.includes(owner.partyId),
  ).length
}

function outcomeStatus(outcome: TransactionOutcome): [StatusKind, string] {
  switch (outcome.state) {
    case 'signing':
      return ['pending', `Signed ${outcome.signed} of ${outcome.threshold}`]
    case 'ready':
      return ['ok', 'Ready to run']
    case 'executed':
      return ['ok', outcome.marked ? 'Ran' : 'Ran, not recorded on the request']
    case 'expired':
      return ['warning', 'Expired']
    case 'gone':
      return ['stopped', 'No longer open']
  }
}

/**
 * The key of a request's card. Each signature recreates the contract with a
 * new id, but the request id stays, so the card and a pending wallet
 * approval in it survive another owner's signature. A copy of a request
 * with the same request id gets its contract id too.
 */
function cardKey(requests: TransactionRequest[], index: number): string {
  const { requestId, contractId } = requests[index]
  const first = requests.findIndex((r) => r.requestId === requestId) === index
  return first ? requestId : `${requestId} ${contractId}`
}

/**
 * The transaction requests of one shared party, and the transactions that
 * this tab ran for it. Each owner signs a request in their own wallet, and
 * any owner runs it once enough owners signed.
 */
export function PartyTransactions({ owner, partyId }: { owner: Owner; partyId: string }) {
  const { transactions, executions } = useSnapshot()
  const requests = transactions.filter((t) => t.partyId === partyId)
  const ran = Object.entries(executions).filter(
    ([requestId, run]) => run.partyId === partyId && !requests.some((r) => r.requestId === requestId),
  )
  return (
    <Section title="Transaction requests">
      <p className="hint">
        Each request is a contract on the ledger that every owner sees. An owner's node prepared the transaction as the
        party alone. Your wallet shows what the transaction does before you sign, and computes the hash itself. Once
        enough owners have signed, any owner can run it on their own node.
      </p>
      {requests.length === 0 && <EmptyState icon="signature">No open transaction requests for this party.</EmptyState>}
      {requests.map((request, index) => (
        <RequestCard
          key={cardKey(requests, index)}
          request={request}
          owner={owner}
          hosted={hostedByOwnNode(request.party, owner)}
        />
      ))}
      {ran.length > 0 && (
        <>
          <h3>Run in this tab</h3>
          <table>
            <thead>
              <tr>
                <th>Request</th>
                <th>Update id</th>
                <th>Ran</th>
              </tr>
            </thead>
            <tbody>
              {ran.map(([requestId, run]) => (
                <tr key={requestId}>
                  <td data-label="Request" title={requestId}>{requestText(run.description).summary ?? requestId}</td>
                  <td data-label="Update id">
                    <Hex value={run.updateId} />
                  </td>
                  <td data-label="Ran">{new Date(run.at).toLocaleString()}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
    </Section>
  )
}

function RequestCard({ request, owner, hosted }: { request: TransactionRequest; owner: Owner; hosted: boolean }) {
  const [error, run] = useAction()
  // A wallet may wait minutes for the owner's approval.
  const [busy, setBusy] = useState(false)
  const act = (action: () => Promise<unknown>) =>
    run(async () => {
      setBusy(true)
      try {
        await action()
      } finally {
        setBusy(false)
      }
    })
  const outcome = transactionOutcome(request.requestId)
  const [kind, label] = outcomeStatus(outcome)
  const verified = verifiedSigners(request)
  const open = request.completedBy === null && !isPastDeadline(request)
  const decided = hasSignedTransaction(request, owner) || request.rejections.includes(owner.partyId)
  const { plan } = request.party
  const { summary, note } = requestText(request.description)
  return (
    <article className="card">
      <div className="card-head">
        <h3>{summary ?? 'No description'}</h3>
        <Status kind={kind}>{label}</Status>
      </div>
      <p className="hint">
        The dApp does not check this summary{note !== null && ' or the note'} against the transaction. Your wallet shows
        what you sign.
      </p>
      {note !== null && (
        <p className="detail">
          <span className="muted">Note from the proposer:</span> {note}
        </p>
      )}
      <div className="chips">
        <span className="chip" title={request.requester}>
          Proposed by {partyHint(request.requester)}
        </span>
        {request.application && (
          <span className="chip" title={request.application.url ?? undefined}>
            For {request.application.name}
          </span>
        )}
        <span className="chip">
          Signing {request.signingThreshold} of {plan.owners.length}
        </span>
        <span className="chip">Prepared {new Date(request.preparationTime).toLocaleString()}</span>
        <span className="chip">Open until {new Date(request.deadline).toLocaleString()}</span>
      </div>
      <p className="signs">
        <span className="muted">Every owner signs</span> <Hex value={request.hash} />
      </p>
      <Confirmations
        members={plan.owners.map((o) => ({
          key: o.publicKey,
          name: o.publicKey === owner.publicKey ? `${partyHint(o.partyId)} (you)` : partyHint(o.partyId),
          done: verified.has(o.publicKey),
        }))}
        threshold={request.signingThreshold}
        verb="signed"
      />
      <table>
        <thead>
          <tr>
            <th>Owner</th>
            <th>Signature</th>
          </tr>
        </thead>
        <tbody>
          {plan.owners.map((o) => {
            const name = partyHint(o.partyId)
            const signature = request.signatures.find((s) => s.publicKey === o.publicKey)
            return (
              <tr key={o.publicKey}>
                <td data-label="Owner">
                  <Person name={o.publicKey === owner.publicKey ? `${name} (you)` : name} title={o.partyId} />
                </td>
                <td data-label="Signature">
                  {request.rejections.includes(o.partyId) ? (
                    <Status kind="failed">Rejected</Status>
                  ) : !signature ? (
                    <Status kind="pending">Waiting</Status>
                  ) : verified.has(o.publicKey) ? (
                    <Status kind="ok">Verified in the browser</Status>
                  ) : (
                    <Status kind="failed">Does not verify</Status>
                  )}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      {outcome.state === 'executed' && (
        <p className="muted">
          This tab ran the transaction in update <Hex value={outcome.updateId} />.
        </p>
      )}
      <div className="actions">
        {open && !decided && (
          <>
            <button disabled={busy} onClick={() => act(() => signTransaction(request, owner))}>
              {busy ? 'Waiting for your wallet…' : 'Sign in your wallet'}
            </button>
            <button className="ghost" disabled={busy} onClick={() => act(() => rejectTransaction(request, owner))}>
              Reject
            </button>
          </>
        )}
        {outcome.state === 'ready' && (
          <button
            disabled={busy || !hosted}
            title={hosted ? undefined : 'Your node does not host the party yet, so it cannot run the transaction.'}
            onClick={() => act(() => executeTransaction(request, owner))}
          >
            {busy ? 'Running…' : 'Run on your node'}
          </button>
        )}
        {outcome.state === 'executed' && !outcome.marked && (
          <button disabled={busy} onClick={() => act(() => markExecuted(request, owner, outcome.updateId))}>
            Record the run on the request
          </button>
        )}
        {request.completedBy === null && request.requester === owner.partyId && !isPastDeadline(request) && (
          <button className="ghost" disabled={busy} onClick={() => act(() => withdrawTransaction(request, owner))}>
            Withdraw
          </button>
        )}
        {outcome.state === 'expired' && (
          <button className="ghost" disabled={busy} onClick={() => act(() => closeTransaction(request, owner))}>
            Close
          </button>
        )}
      </div>
      <ErrorText error={error} />
    </article>
  )
}
