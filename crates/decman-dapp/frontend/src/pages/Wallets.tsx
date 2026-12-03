import { useId, useState } from 'react'

import { LOCALNET_PARTICIPANTS, LOCALNET_TOKEN } from '../localnet'
import { setActingWallet } from '../mock/actions'
import { useAppState, type ParticipantLink } from '../mock/store'
import { addCovalidator, createExtensionWallet, createWallet, replaceToken } from '../onboarding'
import { Badge, EmptyState, ErrorText, Hex, Person, Section, SimulatedBadge, Uid, useAction } from '../ui'
import { discoverWalletExtensions, type WalletExtension } from '../walletExtension'

export function Wallets() {
  const state = useAppState()
  return (
    <>
      <Section title="Owner wallets">
        <p className="hint">
          Each owner has an Ed25519 key and a participant that hosts the party for them. The browser can keep an owner's
          key, so you can act as each owner in turn. That key stands in for a wallet. An owner can also keep their key in
          a wallet extension.
        </p>
        {state.wallets.length === 0 ? (
          <EmptyState icon="wallet">No wallets yet. Add at least two owners below.</EmptyState>
        ) : (
          <table>
            <thead>
              <tr>
                <th>Name</th>
                <th>Participant</th>
                <th>Namespace</th>
                <th>Key</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {state.wallets.map((wallet) => (
                <tr key={wallet.id}>
                  <td>
                    <Person name={wallet.name} />
                  </td>
                  <td>
                    <ParticipantCell link={wallet.participant} />
                  </td>
                  <td>
                    <Hex value={wallet.namespace} />
                  </td>
                  <td>{wallet.kind === 'extension' ? `In ${wallet.providerName}` : 'In this browser'}</td>
                  <td>
                    <div className="row">
                      {wallet.id === state.actingWalletId ? (
                        <Badge tone="accent">Acting</Badge>
                      ) : (
                        <button onClick={() => setActingWallet(wallet.id)}>Act as</button>
                      )}
                      {!wallet.participant.simulated && <ReplaceToken recordId={wallet.id} />}
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </Section>
      <ParticipantForm
        title="Add a wallet"
        namePlaceholder="Alice"
        button="Generate key and add"
        onAdd={createWallet}
        onConnectExtension={createExtensionWallet}
      />
      <Section title="Covalidators">
        <p className="hint">
          A covalidator hosts the party but holds no owner key. The dApp sends its hosting approval itself.
          That stands in for the covalidator's DecMan approval.
        </p>
        {state.covalidators.length === 0 ? (
          <p>No covalidators. They are optional.</p>
        ) : (
          <table>
            <thead>
              <tr>
                <th>Name</th>
                <th>Participant</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {state.covalidators.map((covalidator) => (
                <tr key={covalidator.id}>
                  <td>
                    <Person name={covalidator.name} />
                  </td>
                  <td>
                    <ParticipantCell link={covalidator.participant} />
                  </td>
                  <td>{!covalidator.participant.simulated && <ReplaceToken recordId={covalidator.id} />}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </Section>
      <ParticipantForm
        title="Add a covalidator"
        namePlaceholder="Covalidator 1"
        button="Add covalidator"
        onAdd={addCovalidator}
      />
    </>
  )
}

/** Swaps in a fresh token. Proposals read the record's token at each call. */
function ReplaceToken({ recordId }: { recordId: string }) {
  const [open, setOpen] = useState(false)
  if (!open) return <button onClick={() => setOpen(true)}>Replace token</button>
  // The editor mounts fresh on each open, so no old token or error comes back.
  return <TokenEditor recordId={recordId} onClose={() => setOpen(false)} />
}

function TokenEditor({ recordId, onClose }: { recordId: string; onClose: () => void }) {
  const [token, setToken] = useState('')
  const [saving, setSaving] = useState(false)
  const [error, run] = useAction()

  const save = async () => {
    setSaving(true)
    let saved = false
    await run(async () => {
      await replaceToken(recordId, token)
      saved = true
    })
    if (saved) onClose()
    else setSaving(false)
  }

  return (
    <div className="token-editor">
      <input
        type="password"
        value={token}
        onChange={(e) => setToken(e.target.value)}
        disabled={saving}
        autoComplete="off"
        placeholder="New token"
        aria-label="New token"
      />
      <button onClick={save} disabled={saving}>
        {saving ? 'Checking…' : 'Save'}
      </button>
      <button className="ghost" onClick={onClose} disabled={saving}>
        Cancel
      </button>
      <ErrorText error={error} />
    </div>
  )
}

function ParticipantCell({ link }: { link: ParticipantLink }) {
  return (
    <span title={link.apiUrl}>
      <Uid value={link.participantId} /> {link.simulated && <SimulatedBadge />}
    </span>
  )
}

/**
 * Name, JSON Ledger API URL and token. Adding reads the participant id. With
 * `onConnectExtension`, the key can come from a wallet extension instead.
 */
function ParticipantForm({
  title,
  namePlaceholder,
  button,
  onAdd,
  onConnectExtension,
}: {
  title: string
  namePlaceholder: string
  button: string
  onAdd: (name: string, apiUrl: string, token: string) => Promise<void>
  onConnectExtension?: (name: string, apiUrl: string, token: string, extension: WalletExtension) => Promise<void>
}) {
  const [name, setName] = useState('')
  const [apiUrl, setApiUrl] = useState(LOCALNET_PARTICIPANTS[0].apiUrl)
  const [token, setToken] = useState(LOCALNET_TOKEN)
  // The extensions that answered, shown for the user to pick one.
  const [extensions, setExtensions] = useState<WalletExtension[] | null>(null)
  const [waitingFor, setWaitingFor] = useState<string | null>(null)
  const [error, run] = useAction()
  const listId = useId()

  const add = () =>
    run(async () => {
      await onAdd(name, apiUrl, token)
      setName('')
    })

  const findExtensions = () =>
    run(async () => {
      setExtensions(null)
      if (!name.trim()) throw new Error('Enter a name.')
      const found = await discoverWalletExtensions()
      if (found.length === 0) {
        throw new Error('No wallet extension answered. Install a CIP-103 wallet extension, or turn it on, and try again.')
      }
      setExtensions(found)
    })

  const connect = (extension: WalletExtension) =>
    run(async () => {
      if (!onConnectExtension) return
      setWaitingFor(extension.name)
      try {
        await onConnectExtension(name, apiUrl, token, extension)
      } finally {
        setWaitingFor(null)
      }
      setExtensions(null)
      setName('')
    })

  return (
    <Section title={title}>
      <div className="form">
        <label>
          Name
          <input value={name} onChange={(e) => setName(e.target.value)} placeholder={namePlaceholder} />
        </label>
        <label>
          Participant JSON Ledger API URL
          <input value={apiUrl} onChange={(e) => setApiUrl(e.target.value)} list={`${listId}-participants`} />
          <datalist id={`${listId}-participants`}>
            {LOCALNET_PARTICIPANTS.map((p) => (
              <option key={p.apiUrl} value={p.apiUrl}>
                {p.name}
              </option>
            ))}
          </datalist>
        </label>
        <label>
          Token (the localnet token by default)
          <input type="password" value={token} onChange={(e) => setToken(e.target.value)} autoComplete="off" />
        </label>
        <button onClick={add} disabled={waitingFor !== null}>
          {button}
        </button>
        {onConnectExtension && (
          <button onClick={findExtensions} disabled={waitingFor !== null}>
            Connect a wallet extension
          </button>
        )}
      </div>
      {onConnectExtension && (
        <p className="hint">
          A wallet extension can hold several accounts, so whenever you act as this owner, select the account you
          connect here in the extension.
        </p>
      )}
      {extensions && (
        <div className="actions">
          {waitingFor ? (
            <span className="muted">Waiting for {waitingFor}. Approve the connection there.</span>
          ) : (
            <>
              <span className="muted">Connect with</span>
              {extensions.map((extension) => (
                <button key={extension.id} onClick={() => connect(extension)}>
                  {extension.name}
                </button>
              ))}
              <button className="ghost" onClick={() => setExtensions(null)}>
                Cancel
              </button>
            </>
          )}
        </div>
      )}
      <p className="hint">
        The dApp reads the participant id from the participant when you add it. If a token expires, use Replace token in
        the list above. It changes the token of every wallet and covalidator with the same URL.
      </p>
      <ErrorText error={error} />
    </Section>
  )
}
