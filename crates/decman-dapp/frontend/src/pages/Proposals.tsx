import { useState } from 'react'

import { isValidSignature } from '../checks'
import { partyHint } from '../format'
import {
  NOT_CONFIRMED,
  NOT_CONFIRMED_NOTE,
  approveAsCovalidator,
  hostStep,
  isUnconfirmed,
  namesOtherNode,
  ownerParty,
  ownersReached,
  partyHosted,
  proposalsOf,
  recheckProposal,
  refusedEverywhere,
  rejectProposal,
  roleOf,
  signProposal,
  submitToOwnNode,
  untouched,
  verifiedOwners,
  withdrawProposal,
} from '../onboarding'
import { useProposals, type HostStep, type Proposal } from '../proposalStore'
import type { Owner } from '../session'
import { useCovalidators } from '../settings'
import { Badge, EmptyState, ErrorText, Hex, PartyId, Person, Section, Stepper, Uid, useAction, type Tone } from '../ui'

export function Proposals({ owner, onOpenParty }: { owner: Owner; onOpenParty: (partyId: string) => void }) {
  const proposals = proposalsOf(useProposals(), owner)
  return (
    <Section title="Party proposals">
      <p className="hint">
        Each owner signs one hash, which covers every topology transaction that creates the party. The browser checks
        every signature with the Rust code before it counts it. Every owner must sign. Then each owner's tab sends the
        party to that owner's node through their wallet, by itself.
      </p>
      {proposals.length === 0 && (
        <EmptyState icon="signature">No proposals for you yet. Start one from New party.</EmptyState>
      )}
      {proposals.map((proposal) => (
        <ProposalCard key={proposal.id} proposal={proposal} owner={owner} onOpenParty={onOpenParty} />
      ))}
    </Section>
  )
}

export const HOST_STEP: Record<HostStep | 'waiting', [Tone, string]> = {
  waiting: ['muted', 'Waiting'],
  approved: ['accent', 'Approved hosting'],
  submitted: ['accent', 'Received the party'],
  hosted: ['ok', 'Hosts the party'],
  failed: ['error', 'Failed'],
}

function statusOf(proposal: Proposal, complete: boolean): [Tone, string] {
  if (proposal.status === 'withdrawn') return ['muted', 'Withdrawn']
  if (proposal.status === 'rejected') return ['muted', 'Rejected']
  if (!complete) return ['warn', 'Collecting signatures']
  if (partyHosted(proposal)) return isUnconfirmed(proposal) ? ['warn', NOT_CONFIRMED] : ['ok', 'Every host reports the party']
  if (Object.values(proposal.hosts).some((h) => h.step === 'failed')) return ['error', 'Failed']
  return ['accent', 'Creating']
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
  let checked: ReturnType<typeof recheckProposal>
  try {
    checked = recheckProposal(proposal)
  } catch (mismatch) {
    return (
      <article className="card">
        <h3>
          <PartyId value={proposal.plan.partyId} />
        </h3>
        <p className="error">{mismatch instanceof Error ? mismatch.message : String(mismatch)}</p>
      </article>
    )
  }
  const { plan, onboarding } = checked
  const signatureOf = (publicKey: string) => proposal.signatures.find((s) => s.publicKey === publicKey)
  const verifiedKeys = verifiedOwners(plan, onboarding, proposal.signatures)
  const verified = verifiedKeys.size
  const complete = verified === plan.owners.length
  const open = proposal.status === 'open'
  const signed = verifiedKeys.has(owner.publicKey)
  const storedBadly = !signed && !!signatureOf(owner.publicKey)
  const isProposer = owner.publicKey === proposal.proposerKey
  const refused = refusedEverywhere(proposal)
  const ownNode = plan.owners.find((o) => o.publicKey === owner.publicKey)?.participant ?? ''
  const otherNode = namesOtherNode(plan, owner)
  const current = partyHosted(proposal) ? 4 : !complete ? 1 : !ownersReached(proposal) ? 2 : 3
  const [tone, label] = statusOf(proposal, complete)

  return (
    <article className="card">
      <div className="card-head">
        <h3>
          <PartyId value={plan.partyId} />
        </h3>
        <span className="badges">
          <Badge tone={tone}>{label}</Badge>
        </span>
      </div>
      <Stepper
        steps={["Proposed", `Owners signed ${verified}/${plan.owners.length}`, "Owners' nodes received it", 'Every host reports the party']}
        current={current}
        failed={open && complete && Object.values(proposal.hosts).some((h) => h.step === 'failed')}
      />
      <div className="chips">
        <span className="chip" title={ownerParty(plan, proposal.proposerKey)}>
          Proposed by {partyHint(ownerParty(plan, proposal.proposerKey))}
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
                <td>{transaction.mapping}</td>
                <td>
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
                <td>
                  <Person name={o.publicKey === owner.publicKey ? `${name} (you)` : name} title={o.partyId} />
                </td>
                <td>
                  <Uid value={o.participant} />
                </td>
                <td>
                  {!signature ? (
                    <Badge tone="muted">Waiting</Badge>
                  ) : isValidSignature(o.publicKey, onboarding.combinedHash, signature.signature) ? (
                    <Badge tone="ok">Verified in the browser</Badge>
                  ) : (
                    <Badge tone="error">Does not verify</Badge>
                  )}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      {complete && open && <HostResults proposal={proposal} owner={owner} ownNode={ownNode} />}
      {proposal.endedBy && (
        <p className="muted">
          {proposal.status === 'withdrawn' ? 'Withdrawn' : 'Rejected'} by{' '}
          <span title={proposal.endedBy}>{partyHint(proposal.endedBy)}</span>.
        </p>
      )}
      {isUnconfirmed(proposal) && <p className="warning">{NOT_CONFIRMED_NOTE}</p>}
      {otherNode && !signed && (
        <p className="error">
          This proposal names <Uid value={ownNode} /> as your node, but your node is <Uid value={owner.participantId} />.
          Do not sign it. Reject it, or ask the proposer to withdraw it.
        </p>
      )}
      {open && (
        <div className="actions">
          {partyHosted(proposal) && <button onClick={() => onOpenParty(plan.partyId)}>Open party</button>}
          {!signed && !otherNode && (
            <button
              disabled={signing}
              onClick={() =>
                run(async () => {
                  setSigning(true)
                  try {
                    await signProposal(proposal.id, owner)
                  } finally {
                    setSigning(false)
                  }
                })
              }
            >
              {signing ? `Waiting for ${owner.providerName}…` : storedBadly ? 'Sign again' : 'Sign'}
            </button>
          )}
          {!signed && !isProposer && untouched(proposal) && (
            <button
              className="ghost"
              onClick={() =>
                window.confirm('Reject this proposal? The party needs every owner, so this ends it.') &&
                run(() => rejectProposal(proposal.id, owner))
              }
            >
              Reject
            </button>
          )}
          {isProposer && ((untouched(proposal) && !complete) || refused) && (
            <button
              className="ghost"
              onClick={() =>
                window.confirm('Withdraw this proposal? No owner can sign it afterwards.') &&
                run(() => withdrawProposal(proposal.id, owner))
              }
            >
              Withdraw
            </button>
          )}
          {complete && hostStep(proposal, ownNode) === 'failed' && (
            <button onClick={() => run(() => submitToOwnNode(proposal.id, owner))}>Try again on your node</button>
          )}
          {refused && (
            <span className="muted">
              Every owner's node refused the party. The proposer can withdraw the proposal, or each owner can try again.
            </span>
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
  return (
    <>
      <table>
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
            const step = hostStep(proposal, participant)
            const report = proposal.hosts[participant]
            const [tone, label] = HOST_STEP[step]
            const covalidator = roleOf(plan, participant) === 'covalidator'
            const known = covalidators.some((c) => c.participantId === participant)
            return (
              <tr key={participant}>
                <td title={participant}>
                  <Person name={nameOf(participant)} />
                </td>
                <td>{covalidator ? 'Covalidator' : participant === ownNode ? 'Owner, your node' : 'Owner'}</td>
                <td>
                  <Badge tone={tone}>{label}</Badge>
                </td>
                <td className={`detail ${step === 'failed' ? 'error' : 'muted'}`}>
                  {report ? `${report.detail ?? ''} Reported by ${partyHint(report.reportedBy)}.` : ''}
                  {!report && participant === ownNode && 'Your tab sends the party to your node by itself.'}
                  {covalidator && (step === 'waiting' || step === 'failed') && (
                    <div>
                      {known ? (
                        <button
                          disabled={!ownersReached(proposal)}
                          onClick={() => run(() => approveAsCovalidator(proposal.id, participant, owner))}
                        >
                          Approve for this covalidator (stand-in)
                        </button>
                      ) : (
                        'Add this covalidator on the Settings page to send its stand-in approval.'
                      )}
                    </div>
                  )}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      {plan.hosts.some((h) => roleOf(plan, h) === 'covalidator') && (
        <p className="hint">
          The approve button stands in for the covalidator's DecMan, which finds the pending hosting request and
          approves it by itself in real life. It works once every owner's node has received the party.
        </p>
      )}
      <ErrorText error={error} />
    </>
  )
}
