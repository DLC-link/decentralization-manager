import { useId, useState } from 'react'

import { LOCALNET_PARTICIPANTS, LOCALNET_TOKEN } from '../localnet'
import { addCovalidator, replaceToken, useCovalidators } from '../settings'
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
    </>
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
  const [apiUrl, setApiUrl] = useState(LOCALNET_PARTICIPANTS[2].apiUrl)
  const [token, setToken] = useState(LOCALNET_TOKEN)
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
