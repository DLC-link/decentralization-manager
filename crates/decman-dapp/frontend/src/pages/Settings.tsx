import { useId, useState } from 'react'

import { partyHint } from '../format'
import { localnetDefaults } from '../localnet'
import { addCovalidator, addRegistry, removeRegistry, replaceToken, useCovalidators, useRegistries } from '../settings'
import { ErrorText, Person, Section, Uid, useAction } from '../ui'

export function Settings() {
  const covalidators = useCovalidators()
  return (
    <>
      <Section title="Covalidators">
        <p className="hint">
          A covalidator hosts a party but holds no owner key. The dApp sends its hosting approval itself, with the URL
          and token below. That stands in for the covalidator's DecMan, which approves by itself in real life. Every tab
          in this browser shares this list.
        </p>
        {covalidators.length === 0 ? (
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
              {covalidators.map((covalidator) => (
                <tr key={covalidator.id}>
                  <td>
                    <Person name={covalidator.name} />
                  </td>
                  <td title={covalidator.apiUrl}>
                    <Uid value={covalidator.participantId} />
                  </td>
                  <td>
                    <ReplaceToken id={covalidator.id} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </Section>
      <AddCovalidator />
      <Registries />
    </>
  )
}

function Registries() {
  const registries = useRegistries()
  const [defaults] = useState(localnetDefaults)
  const [url, setUrl] = useState(defaults.registryUrl)
  const [token, setToken] = useState(defaults.token)
  const [error, run] = useAction()
  return (
    <Section title="Token registries">
      <p className="hint">
        A registry serves the contracts that a transfer of its tokens reads. The dApp asks it for them when a shared
        party sends or accepts tokens. The browser keeps one registry for each instrument admin. Canton Coin's registry
        is a Splice scan.
        {defaults.registryUrl && " On the localnet, the default URL reaches it through the app provider's validator."}
      </p>
      {registries.length > 0 && (
        <table>
          <thead>
            <tr>
              <th>Instrument admin</th>
              <th>URL</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {registries.map((registry) => (
              <tr key={registry.id}>
                <td title={registry.adminId}>{partyHint(registry.adminId)}</td>
                <td>{registry.url}</td>
                <td>
                  <button className="ghost" onClick={() => removeRegistry(registry.id)}>
                    Remove
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <div className="form">
        <label>
          Registry URL, which ends before /registry/
          <input value={url} onChange={(e) => setUrl(e.target.value)} />
        </label>
        <label>
          Token, for test networks only (optional{defaults.token && ', the localnet token by default'})
          <input type="password" value={token} onChange={(e) => setToken(e.target.value)} autoComplete="off" />
        </label>
        <button onClick={() => run(() => addRegistry(url, token))}>Add registry</button>
      </div>
      <p className="hint">
        The dApp reads the instrument admin from the registry when you add it. A registry's server must allow calls from
        this site, unless it is on the same site. The token is for test networks, where a validator's scan proxy serves
        the registry. The browser stores the token as plain text. Never paste a validator's credential on a real
        network.
      </p>
      <ErrorText error={error} />
    </Section>
  )
}

/** Swaps in a fresh token. Each call reads the covalidator's current token. */
function ReplaceToken({ id }: { id: string }) {
  const [open, setOpen] = useState(false)
  if (!open) return <button onClick={() => setOpen(true)}>Replace token</button>
  // The editor mounts fresh on each open, so no old token or error comes back.
  return <TokenEditor id={id} onClose={() => setOpen(false)} />
}

function TokenEditor({ id, onClose }: { id: string; onClose: () => void }) {
  const [token, setToken] = useState('')
  const [saving, setSaving] = useState(false)
  const [error, run] = useAction()

  const save = async () => {
    setSaving(true)
    let saved = false
    await run(async () => {
      await replaceToken(id, token)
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

function AddCovalidator() {
  const [name, setName] = useState('')
  const [defaults] = useState(localnetDefaults)
  const [apiUrl, setApiUrl] = useState(defaults.covalidatorUrl)
  const [token, setToken] = useState(defaults.token)
  const [error, run] = useAction()
  const listId = useId()

  const add = () =>
    run(async () => {
      await addCovalidator(name, apiUrl, token)
      setName('')
    })

  return (
    <Section title="Add a covalidator">
      <div className="form">
        <label>
          Name
          <input value={name} onChange={(e) => setName(e.target.value)} placeholder="Covalidator 1" />
        </label>
        <label>
          Participant JSON Ledger API URL
          <input value={apiUrl} onChange={(e) => setApiUrl(e.target.value)} list={`${listId}-participants`} />
          <datalist id={`${listId}-participants`}>
            {defaults.participants.map((p) => (
              <option key={p.apiUrl} value={p.apiUrl}>
                {p.name}
              </option>
            ))}
          </datalist>
        </label>
        <label>
          Token{defaults.token && ' (the localnet token by default)'}
          <input type="password" value={token} onChange={(e) => setToken(e.target.value)} autoComplete="off" />
        </label>
        <button onClick={add}>Add covalidator</button>
      </div>
      <p className="hint">
        The dApp reads the participant id from the participant when you add it. The token needs participant-admin
        rights, and the browser stores it as plain text, so never use a production token. If a token expires, use
        Replace token in the list above.
      </p>
      <ErrorText error={error} />
    </Section>
  )
}
