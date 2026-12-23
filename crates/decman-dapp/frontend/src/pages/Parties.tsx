import { partyHint } from '../format'
import { TOPOLOGY_NOTE, hostStep, hostedByOwnNode, isComplete, proposalsOf, roleOf } from '../onboarding'
import { useSnapshot, type Proposal } from '../proposalStore'
import type { Owner } from '../session'
import { Avatar, EmptyState, Hex, PartyId, Person, Section, Status, Uid } from '../ui'
import { PartyAssets } from './PartyAssets'
import { PartyTransactions, requestsToSign } from './PartyTransactions'
import { HOST_STEP } from './Proposals'

/** The parties of `owner`: the complete party proposals on the ledger. */
function useParties(owner: Owner): Proposal[] {
  return proposalsOf(useSnapshot().proposals, owner).filter(isComplete)
}

function HostingStatus({ party, owner }: { party: Proposal; owner: Owner }) {
  return hostedByOwnNode(party, owner) ? (
    <Status kind="ok">Your node hosts it</Status>
  ) : (
    <Status kind="warning">Your node does not host it yet</Status>
  )
}

export function Parties({ owner, onOpenParty }: { owner: Owner; onOpenParty: (partyId: string) => void }) {
  const parties = useParties(owner)
  const { transactions } = useSnapshot()
  return (
    <Section title="Your parties">
      {parties.length === 0 && (
        <EmptyState icon="party">No parties yet. A party appears here once every owner has signed its proposal.</EmptyState>
      )}
      <div className="tiles">
        {parties.map((party) => (
          <button key={party.contractId} className="tile" onClick={() => onOpenParty(party.plan.partyId)}>
            <PartyId value={party.plan.partyId} />
            <HostingStatus party={party} owner={owner} />
            <ToSign count={requestsToSign(transactions, party.plan.partyId, owner)} />
            <span className="avatars">
              {party.plan.owners.map((o) => (
                <Avatar key={o.publicKey} name={partyHint(o.partyId)} />
              ))}
            </span>
            <span className="muted">
              {party.plan.owners.length} owners · {party.plan.hosts.length} hosts · signing {party.plan.signingThreshold}{' '}
              of {party.plan.owners.length}
            </span>
          </button>
        ))}
      </div>
    </Section>
  )
}

function ToSign({ count }: { count: number }) {
  if (count === 0) return null
  return <span className="tag">{count === 1 ? '1 request to sign' : `${count} requests to sign`}</span>
}

export function PartyDetail({ owner, partyId }: { owner: Owner; partyId: string }) {
  const party = useParties(owner).find((p) => p.plan.partyId === partyId)
  if (!party) return <EmptyState icon="party">This browser does not know this party.</EmptyState>
  return (
    <>
      <Overview owner={owner} party={party} />
      {hostedByOwnNode(party, owner) && <PartyAssets owner={owner} partyId={partyId} />}
      <PartyTransactions owner={owner} partyId={partyId} />
    </>
  )
}

function Overview({ owner, party }: { owner: Owner; party: Proposal }) {
  const { plan } = party
  return (
    <Section title="Overview">
      <div className="card-head">
        <h3>
          <PartyId value={plan.partyId} />
        </h3>
        <HostingStatus party={party} owner={owner} />
      </div>
      <p className="hint">{TOPOLOGY_NOTE}</p>
      <div className="chips">
        <span className="chip">
          Signing {plan.signingThreshold} of {plan.owners.length} owners
        </span>
        <span className="chip">
          Namespace {plan.namespaceThreshold} of {plan.owners.length} owners
        </span>
        <span className="chip">
          Confirmation {plan.confirmationThreshold} of {plan.hosts.length} hosts
        </span>
        <span className="chip">Every owner signed {new Date(party.createdAt).toLocaleString()}</span>
      </div>
      <h3>Owners</h3>
      <table>
        <thead>
          <tr>
            <th>Owner</th>
            <th>Key fingerprint</th>
            <th>Node</th>
          </tr>
        </thead>
        <tbody>
          {plan.owners.map((o) => (
            <tr key={o.publicKey}>
              <td data-label="Owner">
                <Person name={partyHint(o.partyId)} title={o.partyId} />
              </td>
              <td data-label="Key fingerprint">
                <Hex value={o.namespace} />
              </td>
              <td data-label="Node">
                <Uid value={o.participant} />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <h3>Hosts</h3>
      <table>
        <thead>
          <tr>
            <th>Participant</th>
            <th>Role</th>
            <th>Hosting</th>
            <th>Hosting approval</th>
          </tr>
        </thead>
        <tbody>
          {plan.hosts.map((participant) => {
            const ownerHost = roleOf(plan, participant) === 'owner'
            const [kind, label] = HOST_STEP[hostStep(party, participant, owner)]
            return (
              <tr key={participant}>
                <td data-label="Participant">
                  <Uid value={participant} />
                </td>
                <td data-label="Role" className="short">{ownerHost ? 'Owner' : 'Covalidator'}</td>
                <td data-label="Hosting">
                  <Status kind={kind}>{label}</Status>
                </td>
                <td data-label="Hosting approval">
                  {ownerHost
                    ? "Its own consent, sent through an owner's wallet."
                    : "Sent by the dApp. This stands in for the covalidator's DecMan approval."}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </Section>
  )
}
