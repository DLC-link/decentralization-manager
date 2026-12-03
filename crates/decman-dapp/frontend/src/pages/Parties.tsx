import { useAppState } from '../mock/store'
import { NOT_CONFIRMED, NOT_CONFIRMED_NOTE, TOPOLOGY_NOTE } from '../onboarding'
import { Avatar, Badge, EmptyState, Hex, PartyId, Person, Section, SimulatedBadge, Uid } from '../ui'

export function Parties({ onOpenParty }: { onOpenParty: (partyId: string) => void }) {
  const state = useAppState()
  const nameOf = (publicKey: string) => state.wallets.find((w) => w.publicKey === publicKey)?.name ?? '?'
  return (
    <Section title="Your parties">
      {state.parties.length === 0 && (
        <EmptyState icon="party">No parties yet. A party appears here once its owners create it.</EmptyState>
      )}
      <div className="tiles">
        {state.parties.map((party) => (
          <button key={party.partyId} className="tile" onClick={() => onOpenParty(party.partyId)}>
            <PartyId value={party.partyId} />
            {party.simulated && <SimulatedBadge />}
            {party.unconfirmed && <Badge tone="warn">{NOT_CONFIRMED}</Badge>}
            <span className="avatars">
              {party.owners.map((owner) => (
                <Avatar key={owner.publicKey} name={nameOf(owner.publicKey)} />
              ))}
            </span>
            <span className="muted">
              {party.owners.length} owners · {party.hosts.length} hosts · signing {party.signingThreshold} of{' '}
              {party.owners.length}
            </span>
          </button>
        ))}
      </div>
    </Section>
  )
}

export function PartyDetail({ partyId }: { partyId: string }) {
  const state = useAppState()
  const party = state.parties.find((p) => p.partyId === partyId)
  if (!party) return <EmptyState icon="party">This browser does not know this party.</EmptyState>
  const nameOf = (publicKey: string) => state.wallets.find((w) => w.publicKey === publicKey)?.name ?? '—'

  return (
    <>
      <Section title="Overview">
        <div className="card-head">
          <h3>
            <PartyId value={party.partyId} />
          </h3>
          <span className="badges">
            {party.simulated && <SimulatedBadge />}
            {party.unconfirmed ? (
              <Badge tone="warn">{NOT_CONFIRMED}</Badge>
            ) : (
              <Badge tone="ok">Every host reported it</Badge>
            )}
          </span>
        </div>
        {party.unconfirmed && <p className="warning">{NOT_CONFIRMED_NOTE}</p>}
        <p className="hint">{TOPOLOGY_NOTE}</p>
        <div className="chips">
          <span className="chip">
            Signing {party.signingThreshold} of {party.owners.length} owners
          </span>
          <span className="chip">
            Namespace {party.namespaceThreshold} of {party.owners.length} owners
          </span>
          <span className="chip">
            Confirmation {party.confirmationThreshold} of {party.hosts.length} hosts
          </span>
          <span className="chip">Created {new Date(party.createdAt).toLocaleString()}</span>
        </div>
        <h3>Owners</h3>
        <table>
          <thead>
            <tr>
              <th>Owner</th>
              <th>Namespace</th>
              <th>Participant</th>
            </tr>
          </thead>
          <tbody>
            {party.owners.map((owner) => (
              <tr key={owner.publicKey}>
                <td>
                  <Person name={nameOf(owner.publicKey)} />
                </td>
                <td>
                  <Hex value={owner.namespace} />
                </td>
                <td>
                  <Uid value={owner.participant} />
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
              <th>Hosting approval</th>
            </tr>
          </thead>
          <tbody>
            {party.hosts.map((host) => (
              <tr key={host.participant}>
                <td>
                  <Uid value={host.participant} />
                </td>
                <td>
                  <Badge tone={host.role === 'owner' ? 'accent' : 'muted'}>
                    {host.role === 'owner' ? 'Owner' : 'Covalidator'}
                  </Badge>
                </td>
                <td>{host.approval}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </Section>
    </>
  )
}
