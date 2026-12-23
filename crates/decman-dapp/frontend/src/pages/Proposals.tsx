import { useState } from 'react'

import { isValidSignature } from '../checks'
import { partyHint } from '../format'
import {
  allocationWaitsLong,
  approveAsCovalidator,
  closeProposal,
  hasSigned,
  hostDetail,
  hostStep,
  hostedByOwnNode,
  isComplete,
  isClosable,
  isInvalid,
  isYou,
  namesOtherNode,
  ownNodeReached,
  proposalsOf,
  rejectProposal,
  roleOf,
  signProposal,
  submitToOwnNode,
  verifiedOwners,
  withdrawProposal,
} from '../onboarding'
import { useSnapshot, type HostStep, type Proposal } from '../proposalStore'
import type { Owner } from '../session'
import { useCovalidators } from '../settings'
import {
  Confirmations,
  EmptyState,
  ErrorText,
  Hex,
  Notice,
  PartyId,
  Person,
  Section,
  Status,
  Stepper,
  Uid,
  useAction,
  type StatusKind,
} from '../ui'

export function Proposals({ owner, onOpenParty }: { owner: Owner; onOpenParty: (partyId: string) => void }) {
  const { proposals, invalid } = useSnapshot()
  const mine = proposalsOf(proposals, owner)
  return (
    <Section title="Party proposals">
      <p className="hint">
        Each proposal is a contract on the ledger that every owner sees. Each owner signs one hash, which covers every
        topology transaction that creates the party. The browser checks every signature with the Rust code before it
        counts it. Every owner must sign before the deadline. Then each owner's tab sends the party to that owner's node
        through their wallet, by itself.
      </p>
      {mine.length === 0 && invalid.length === 0 && (
        <EmptyState icon="signature">No proposals for you yet. Start one from New party.</EmptyState>
      )}
      {invalid.map((contract) => (
        <article key={contract.contractId} className="card">
          <h3>
            Proposal contract <Hex value={contract.contractId} />
          </h3>
          <Notice kind="failed">{contract.reason}</Notice>
        </article>
      ))}
      {mine.map((proposal) => (
        <ProposalCard key={proposal.contractId} proposal={proposal} owner={owner} onOpenParty={onOpenParty} />
      ))}
    </Section>
  )
}

export const HOST_STEP: Record<HostStep | 'waiting' | 'unknown', [StatusKind, string]> = {
  waiting: ['pending', 'Waiting'],
  approved: ['solid', 'Approved hosting'],
  submitted: ['solid', 'Received the party'],
  hosted: ['ok', 'Hosts the party'],
  failed: ['failed', 'Failed'],
  unknown: ['pending', 'Not visible from this browser'],
}

/** The host steps at which a host has approved hosting the party. */
const APPROVED: string[] = ['approved', 'submitted', 'hosted']

function statusOf(proposal: Proposal, owner: Owner): [StatusKind, string] {
  if (isInvalid(proposal)) return ['failed', 'Invalid']
  if (!isComplete(proposal)) return ['pending', 'Collecting signatures']
  if (hostedByOwnNode(proposal, owner)) return ['ok', 'Your node hosts the party']
  if (proposal.plan.hosts.some((h) => hostStep(proposal, h, owner) === 'failed')) return ['failed', 'Failed']
  return ['solid', 'Creating']
}

/** A proposal past its deadline that is no valid party shows only that, and Close. */
function ExpiredCard({ proposal, owner }: { proposal: Proposal; owner: Owner }) {
  const [error, run] = useAction()
  const deadline = new Date(proposal.deadline).toLocaleString()
  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <PartyId value={proposal.plan.partyId} />
        </h3>
        {isInvalid(proposal) ? <Status kind="failed">Invalid</Status> : <Status kind="stopped">Expired</Status>}
      </div>
      {isInvalid(proposal) ? (
        <Notice kind="failed">
          The contract says that every owner signed, but not every signature verifies in this browser. The deadline
          passed on {deadline}. Close the proposal to free its party id.
        </Notice>
      ) : (
        <p className="muted">The deadline passed on {deadline} before every owner signed.</p>
      )}
      <div className="actions">
        <button className="ghost" onClick={() => run(() => closeProposal(proposal, owner))}>
          Close
        </button>
      </div>
      <ErrorText error={error} />
    </article>
  )
}

function ProposalCard({
  proposal,
  owner,
  onOpenParty,
}: {
  proposal: Proposal
  owner: Owner
  onOpenParty: (partyId: string) => void
}) {
  const [error, run] = useAction()
  // A wallet may wait minutes for the owner's approval.
  const [signing, setSigning] = useState(false)
  if (isClosable(proposal)) return <ExpiredCard proposal={proposal} owner={owner} />
  const { plan, onboarding } = proposal
  const signatureOf = (publicKey: string) => proposal.signatures.find((s) => s.publicKey === publicKey)
  const verifiedKeys = verifiedOwners(plan, onboarding, proposal.signatures)
  const verified = verifiedKeys.size
  const complete = isComplete(proposal)
  const open = proposal.completedBy === null
  const signed = hasSigned(proposal, owner)
  const isProposer = owner.partyId === proposal.initiator
  const ownNode = plan.owners.find((o) => isYou(o, owner))?.participant ?? ''
  const otherNode = namesOtherNode(plan, owner)
  const ownFailed = hostStep(proposal, ownNode, owner) === 'failed'
  const hosted = hostedByOwnNode(proposal, owner)
  const current = hosted ? 4 : !complete ? 1 : !ownNodeReached(proposal, owner) ? 2 : 3
  const [kind, label] = statusOf(proposal, owner)

  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <PartyId value={plan.partyId} />
        </h3>
        <Status kind={kind}>{label}</Status>
      </div>
      <Stepper
        steps={[
          'Proposed',
          `Owners signed ${verified}/${plan.owners.length}`,
          'Your node received it',
          'Your node hosts it',
        ]}
        current={current}
        failed={complete && ownFailed}
      />
      <div className="chips">
        <span className="chip" title={proposal.initiator}>
          Proposed by {partyHint(proposal.initiator)}
        </span>
        <span className="chip">
          Signing {plan.signingThreshold} of {plan.owners.length}
        </span>
        <span className="chip">
          Namespace {plan.namespaceThreshold} of {plan.owners.length}
        </span>
        <span className="chip">
          Confirmation {plan.confirmationThreshold} of {plan.hosts.length} hosts
        </span>
        <span className="chip">Topology format v{proposal.topologyVersion}</span>
        <span className="chip">
          <Uid value={proposal.synchronizerId} />
        </span>
        {open && <span className="chip">Open until {new Date(proposal.deadline).toLocaleString()}</span>}
      </div>
      <div className="hosts">
        <span className="muted">Hosts</span>
        {plan.hosts.map((host) => (
          <span key={host} className="chip">
            <Uid value={host} />
          </span>
        ))}
      </div>
      <p className="signs">
        <span className="muted">Every owner signs</span> <Hex value={onboarding.combinedHash} />
      </p>
      <Confirmations
        members={plan.owners.map((o) => ({
          key: o.publicKey,
          name: isYou(o, owner) ? `${partyHint(o.partyId)} (you)` : partyHint(o.partyId),
          done: verifiedKeys.has(o.publicKey),
        }))}
        threshold={plan.owners.length}
        verb="signed"
      />
      <details>
        <summary>{onboarding.transactions.length} topology transactions</summary>
        <table>
          <thead>
            <tr>
              <th>Creates</th>
              <th>Hash</th>
            </tr>
          </thead>
          <tbody>
            {onboarding.transactions.map((transaction) => (
              <tr key={transaction.hash}>
                <td data-label="Creates">{transaction.mapping}</td>
                <td data-label="Hash">
                  <Hex value={transaction.hash} />
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </details>
      <table>
        <thead>
          <tr>
            <th>Owner</th>
            <th>Node</th>
            <th>Signature</th>
          </tr>
        </thead>
        <tbody>
          {plan.owners.map((o) => {
            const signature = signatureOf(o.publicKey)
            const name = partyHint(o.partyId)
            return (
              <tr key={o.publicKey}>
                <td data-label="Owner">
                  <Person name={isYou(o, owner) ? `${name} (you)` : name} title={o.partyId} />
                </td>
                <td data-label="Node">
                  <Uid value={o.participant} />
                </td>
                <td data-label="Signature">
                  {!signature ? (
                    <Status kind="pending">Waiting</Status>
                  ) : isValidSignature(o.publicKey, onboarding.combinedHash, signature.signature) ? (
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
      {isInvalid(proposal) && (
        <Notice kind="failed">
          The contract says that every owner signed, but not every signature verifies in this browser. Do not use this
          party.
        </Notice>
      )}
      {open && otherNode && !signed && (
        <Notice kind="failed">
          This proposal names <Uid value={ownNode} /> as your node, but your node is <Uid value={owner.participantId} />.
          Do not sign it. Reject it, or ask the proposer to withdraw it.
        </Notice>
      )}
      {complete && <HostResults proposal={proposal} owner={owner} ownNode={ownNode} />}
      {(open || complete) && (
        <div className="actions">
          {hosted && <button onClick={() => onOpenParty(plan.partyId)}>Open party</button>}
          {open && !signed && !otherNode && (
            <button
              disabled={signing}
              onClick={() =>
                run(async () => {
                  setSigning(true)
                  try {
                    await signProposal(proposal, owner)
                  } finally {
                    setSigning(false)
                  }
                })
              }
            >
              {signing ? `Waiting for ${owner.providerName}…` : 'Sign'}
            </button>
          )}
          {open && !signed && !isProposer && (
            <button
              className="ghost"
              onClick={() =>
                window.confirm('Reject this proposal? The party needs every owner, so this ends it.') &&
                run(() => rejectProposal(proposal, owner))
              }
            >
              Reject
            </button>
          )}
          {open && isProposer && (
            <button
              className="ghost"
              onClick={() =>
                window.confirm('Withdraw this proposal? No owner can sign it afterwards.') &&
                run(() => withdrawProposal(proposal, owner))
              }
            >
              Withdraw
            </button>
          )}
          {complete && (ownFailed || allocationWaitsLong(proposal)) && (
            <button onClick={() => run(() => submitToOwnNode(proposal, owner))}>Try again on your node</button>
          )}
        </div>
      )}
      <ErrorText error={error} />
    </article>
  )
}

function HostResults({ proposal, owner, ownNode }: { proposal: Proposal; owner: Owner; ownNode: string }) {
  const covalidators = useCovalidators()
  const [error, run] = useAction()
  const { plan } = proposal
  const nameOf = (participant: string) =>
    roleOf(plan, participant) === 'owner'
      ? plan.owners
          .filter((o) => o.participant === participant)
          .map((o) => partyHint(o.partyId))
          .join(', ')
      : (covalidators.find((c) => c.participantId === participant)?.name ?? 'Covalidator')
  const covalidatorHosts = plan.hosts.filter((h) => roleOf(plan, h) === 'covalidator')
  return (
    <>
      {covalidatorHosts.length > 0 && (
        <Confirmations
          label="Covalidator approvals"
          members={covalidatorHosts.map((participant) => ({
            key: participant,
            name: nameOf(participant),
            done: APPROVED.includes(hostStep(proposal, participant, owner)),
          }))}
          threshold={covalidatorHosts.length}
          verb="approved"
        />
      )}
      <table className="host-results">
        <thead>
          <tr>
            <th>Host</th>
            <th>Role</th>
            <th>Result</th>
            <th>Participant's answer</th>
          </tr>
        </thead>
        <tbody>
          {plan.hosts.map((participant) => {
            const step = hostStep(proposal, participant, owner)
            const [kind, label] = HOST_STEP[step]
            const covalidator = roleOf(plan, participant) === 'covalidator'
            return (
              <tr key={participant}>
                <td data-label="Host" title={participant}>
                  <Person name={nameOf(participant)} />
                </td>
                <td data-label="Role" className="short">
                  {covalidator ? 'Covalidator' : participant === ownNode ? 'Owner, your node' : 'Owner'}
                </td>
                <td data-label="Result">
                  <Status kind={kind}>{label}</Status>
                </td>
                <td data-label="Participant's answer" className="detail muted">
                  {hostDetail(proposal, participant)}
                  {step === 'waiting' && participant === ownNode && 'Your tab sends the party to your node by itself.'}
                  {covalidator && (step === 'waiting' || step === 'failed') && (
                    <div>
                      <button
                        disabled={!ownNodeReached(proposal, owner)}
                        onClick={() => run(() => approveAsCovalidator(proposal, participant, owner))}
                      >
                        Approve for this covalidator (stand-in)
                      </button>
                    </div>
                  )}
                  {covalidator &&
                    step === 'unknown' &&
                    'Add this covalidator on the Settings page to send its stand-in approval.'}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      <p className="hint">
        This browser sees only your node and the covalidators on its Settings page.
        {plan.hosts.some((h) => roleOf(plan, h) === 'covalidator') &&
          " The approve button stands in for the covalidator's DecMan, which finds the pending hosting request and approves it by itself in real life. It works once your node has received the party."}
      </p>
      <ErrorText error={error} />
    </>
  )
}
