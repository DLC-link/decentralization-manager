import { partyHint } from '../format'
import {
  NOT_CONFIRMED,
  NOT_CONFIRMED_NOTE,
  TOPOLOGY_NOTE,
  hostStep,
  isComplete,
  isUnconfirmed,
  partyHosted,
  proposalsOf,
  roleOf,
} from '../onboarding'
import { useProposals, type Proposal } from '../proposalStore'
import type { Owner } from '../session'
import { Avatar, Badge, EmptyState, Hex, PartyId, Person, Section, Uid } from '../ui'
import { HOST_STEP } from './Proposals'

/** The parties of `owner`: proposals that every owner signed, newest first. */
function useParties(owner: Owner): Proposal[] {
  return proposalsOf(useProposals(), owner).filter((p) => p.status === 'open' && isComplete(p))
}

function HostingBadge({ party }: { party: Proposal }) {
  if (!partyHosted(party)) {
    const hosted = party.plan.hosts.filter((h) => hostStep(party, h) === 'hosted').length
    return (
      <Badge tone="warn">
        {hosted} of {party.plan.hosts.length} hosts report it
      </Badge>
    )
  }
  return isUnconfirmed(party) ? <Badge tone="warn">{NOT_CONFIRMED}</Badge> : <Badge tone="ok">Every host reports it</Badge>
}

export function Parties({ owner, onOpenParty }: { owner: Owner; onOpenParty: (partyId: string) => void }) {
  const parties = useParties(owner)
  return (
    <Section title="Your parties">
      {parties.length === 0 && (
        <EmptyState icon="party">No parties yet. A party appears here once every owner has signed its proposal.</EmptyState>
      )}
      <div className="tiles">
        {parties.map((party) => (
          <button key={party.id} className="tile" onClick={() => onOpenParty(party.plan.partyId)}>
            <PartyId value={party.plan.partyId} />
            <HostingBadge party={party} />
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

export function PartyDetail({ owner, partyId }: { owner: Owner; partyId: string }) {
  const party = useParties(owner).find((p) => p.plan.partyId === partyId)
  if (!party) return <EmptyState icon="party">This browser does not know this party.</EmptyState>
  const { plan } = party

  return (
    <Section title="Overview">
      <div className="card-head">
        <h3>
          <PartyId value={plan.partyId} />
        </h3>
        <span className="badges">
          <HostingBadge party={party} />
        </span>
      </div>
      {isUnconfirmed(party) && <p className="warning">{NOT_CONFIRMED_NOTE}</p>}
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
        <span className="chip">Proposed {new Date(party.createdAt).toLocaleString()}</span>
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
              <td>
                <Person name={partyHint(o.partyId)} title={o.partyId} />
              </td>
              <td>
                <Hex value={o.namespace} />
              </td>
              <td>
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
            const [tone, label] = HOST_STEP[hostStep(party, participant)]
            return (
              <tr key={participant}>
                <td>
                  <Uid value={participant} />
                </td>
                <td>
                  <Badge tone={ownerHost ? 'accent' : 'muted'}>{ownerHost ? 'Owner' : 'Covalidator'}</Badge>
                </td>
                <td>
                  <Badge tone={tone}>{label}</Badge>
                </td>
                <td>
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
