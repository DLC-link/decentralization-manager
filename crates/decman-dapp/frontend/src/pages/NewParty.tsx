import { useState } from 'react'

import { publicKeyNamespace, tryPlanParty, type PartyProposal } from '../checks'
import { partyHint, shortUid } from '../format'
import { createProposal } from '../onboarding'
import type { Owner } from '../session'
import { useCovalidators } from '../settings'
import { checkOtherOwner, parseSigningInfo, type SigningInfo } from '../signingInfo'
import { ErrorText, Hex, Notice, PartyId, Person, Section, Uid, useAction } from '../ui'

// The Rust side reads thresholds as u32. A whole number in that range always
// parses, so the form shows the Rust range check rather than a parse error.
const MAX_U32 = 4_294_967_295

function threshold(value: number): number {
  return Number.isFinite(value) ? Math.min(MAX_U32, Math.max(1, Math.round(value))) : 1
}

export function NewParty({ owner, onCreated }: { owner: Owner; onCreated: () => void }) {
  const covalidatorList = useCovalidators()
  const [hint, setHint] = useState('')
  const [others, setOthers] = useState<SigningInfo[]>([])
  const [pasted, setPasted] = useState('')
  const [covalidatorIds, setCovalidatorIds] = useState<string[]>([])
  const [signingThreshold, setSigningThreshold] = useState(2)
  // Null follows the signing threshold. A typed value replaces it.
  const [chosenNamespace, setChosenNamespace] = useState<number | null>(null)
  // Null follows the default of one host fewer than the hosts, so that one
  // host can be offline. A typed value replaces it.
  const [chosenConfirmation, setChosenConfirmation] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [pasteError, runPaste] = useAction()
  const [error, run] = useAction()

  const covalidators = covalidatorList
    .filter((c) => covalidatorIds.includes(c.id))
    .map((c) => c.participantId)
  const owners = [owner, ...others].map((o) => ({
    partyId: o.partyId,
    publicKey: o.publicKey,
    participant: o.participantId,
  }))
  const hostCount = new Set([...owners.map((o) => o.participant), ...covalidators]).size
  const namespaceThreshold = chosenNamespace ?? signingThreshold
  const confirmationThreshold = chosenConfirmation ?? Math.max(1, hostCount - 1)
  const proposal: PartyProposal = {
    partyHint: hint,
    owners,
    signingThreshold: threshold(signingThreshold),
    namespaceThreshold: threshold(namespaceThreshold),
    confirmationThreshold: threshold(confirmationThreshold),
    covalidators,
  }
  const check = tryPlanParty(proposal)
  const nameOf = (partyId: string) => (partyId === owner.partyId ? `${partyHint(partyId)} (you)` : partyHint(partyId))

  const toggle = (ids: string[], id: string) => (ids.includes(id) ? ids.filter((x) => x !== id) : [...ids, id])

  const addOwner = () =>
    runPaste(() => {
      const info = parseSigningInfo(pasted)
      checkOtherOwner(owner, others, info)
      setOthers([...others, info])
      setPasted('')
    })

  const create = () =>
    run(async () => {
      setBusy(true)
      try {
        await createProposal(owner, proposal)
      } finally {
        setBusy(false)
      }
      onCreated()
    })

  return (
    <>
      <Section title="New multi-owner party">
        <div className="form">
          <label>
            Party name
            <input value={hint} onChange={(e) => setHint(e.target.value)} placeholder="treasury" />
          </label>
          <fieldset>
            <legend>Owners</legend>
            <table>
              <tbody>
                <tr>
                  <td>
                    <Person name={nameOf(owner.partyId)} title={owner.partyId} />
                  </td>
                  <td>
                    <Hex value={owner.namespace} />
                  </td>
                  <td>
                    <Uid value={owner.participantId} />
                  </td>
                  <td />
                </tr>
                {others.map((other) => (
                  <tr key={other.publicKey}>
                    <td>
                      <Person name={nameOf(other.partyId)} title={other.partyId} />
                    </td>
                    <td>
                      <Hex value={publicKeyNamespace(other.publicKey)} />
                    </td>
                    <td>
                      <Uid value={other.participantId} />
                    </td>
                    <td>
                      <button
                        className="ghost"
                        onClick={() => setOthers(others.filter((o) => o.publicKey !== other.publicKey))}
                      >
                        Remove
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
            <label>
              Paste another owner's signing info
              <textarea
                className="signing-info"
                value={pasted}
                onChange={(e) => setPasted(e.target.value)}
                rows={3}
                placeholder='{"partyId":"bob::1220…","publicKey":"…","participantId":"…"}'
              />
            </label>
            <div className="actions">
              <button onClick={addOwner} disabled={!pasted.trim()}>
                Add owner
              </button>
            </div>
            <ErrorText error={pasteError} />
            <span className="hint">Each owner copies their signing info on the Signing info page.</span>
          </fieldset>
          <fieldset>
            <legend>Covalidators (optional)</legend>
            {covalidatorList.length === 0 && <p>Add covalidators on the Settings page.</p>}
            {covalidatorList.map((covalidator) => (
              <label key={covalidator.id} className="inline">
                <input
                  type="checkbox"
                  checked={covalidatorIds.includes(covalidator.id)}
                  onChange={() => setCovalidatorIds((ids) => toggle(ids, covalidator.id))}
                />
                {covalidator.name} ({shortUid(covalidator.participantId)})
              </label>
            ))}
          </fieldset>
          <label>
            Signing threshold: owner signatures that later actions need
            <input
              type="number"
              min={1}
              value={signingThreshold}
              onChange={(e) => setSigningThreshold(Number(e.target.value))}
              onBlur={() => setSigningThreshold(threshold(signingThreshold))}
            />
            {owners.length > 1 && proposal.signingThreshold === owners.length && (
              <Notice kind="warning" inline>
                Every owner must sign each transaction, so one unavailable owner blocks them all.
              </Notice>
            )}
          </label>
          <label>
            Namespace threshold: owners needed to change the party's topology
            <input
              type="number"
              min={1}
              value={namespaceThreshold}
              onChange={(e) => setChosenNamespace(Number(e.target.value))}
              onBlur={() => chosenNamespace !== null && setChosenNamespace(threshold(chosenNamespace))}
            />
            <span className="hint">
              Every party with the same owners shares one namespace, so this threshold applies to all of them. It
              follows the signing threshold until you change it.
            </span>
            {owners.length > 1 && proposal.namespaceThreshold === 1 && (
              <Notice kind="warning" inline>Any single owner can change the owners and the party's keys.</Notice>
            )}
            {owners.length > 1 && proposal.namespaceThreshold === owners.length && (
              <Notice kind="warning" inline>One lost owner key blocks replacing an owner.</Notice>
            )}
            {proposal.namespaceThreshold < proposal.signingThreshold && (
              <Notice kind="warning" inline>
                Owners at the namespace threshold can rewrite the signing keys, so the signing threshold protects no
                more than this one.
              </Notice>
            )}
          </label>
          <label>
            Confirmation threshold: hosts that must confirm each transaction
            <input
              type="number"
              min={1}
              value={confirmationThreshold}
              onChange={(e) => setChosenConfirmation(Number(e.target.value))}
              onBlur={() => chosenConfirmation !== null && setChosenConfirmation(threshold(chosenConfirmation))}
            />
            {hostCount > 1 && (
              <span className="hint">
                The default is one fewer than the {hostCount} hosts, so one host can be offline.
              </span>
            )}
            {hostCount > 1 && proposal.confirmationThreshold === hostCount && (
              <Notice kind="warning" inline>
                Every host must confirm each transaction, so one offline host blocks them all.
              </Notice>
            )}
          </label>
        </div>
      </Section>
      <Section title="Check">
        <p className="hint">The Rust checks run in the browser on every change.</p>
        {'error' in check ? (
          <Notice kind="failed">{check.error}</Notice>
        ) : (
          <dl>
            <dt>Party id</dt>
            <dd>
              <PartyId value={check.plan.partyId} />
            </dd>
            <dt>Owners</dt>
            <dd>
              {check.plan.owners.map((o) => (
                <div key={o.namespace}>
                  <span title={o.partyId}>{nameOf(o.partyId)}</span> <Hex value={o.namespace} />
                </div>
              ))}
            </dd>
            <dt>Thresholds</dt>
            <dd>
              <div>
                Signing {check.plan.signingThreshold} of {check.plan.owners.length} owners
              </div>
              <div>
                Namespace {check.plan.namespaceThreshold} of {check.plan.owners.length} owners
              </div>
              <div>
                Confirmation {check.plan.confirmationThreshold} of {check.plan.hosts.length} hosts
              </div>
            </dd>
            <dt>Hosts</dt>
            <dd>
              {check.plan.hosts.map((host) => (
                <div key={host}>
                  <Uid value={host} />
                </div>
              ))}
            </dd>
          </dl>
        )}
        <p className="hint">
          Proposing asks your node, through your wallet, for its synchronizer and topology format. You then sign the
          real topology transactions in your wallet, and the other owners sign after.
        </p>
        <button disabled={'error' in check || busy} onClick={create}>
          {busy ? `Asking your node, then ${owner.providerName}…` : 'Propose and sign'}
        </button>
        <ErrorText error={error} />
      </Section>
    </>
  )
}
