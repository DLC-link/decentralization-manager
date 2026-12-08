import { useState } from 'react'

import type { Owner } from '../session'
import { signingInfoText } from '../signingInfo'
import { ErrorText, Hex, PartyId, Section, Uid, useAction } from '../ui'

export function SigningInfo({ owner }: { owner: Owner }) {
  const text = signingInfoText(owner)
  const [copied, setCopied] = useState(false)
  const [error, run] = useAction()

  const copy = () =>
    run(async () => {
      setCopied(false)
      try {
        await navigator.clipboard.writeText(text)
      } catch {
        throw new Error('The browser did not allow copying. Select the text and copy it yourself.')
      }
      setCopied(true)
    })

  return (
    <Section title="Your signing info">
      <p className="hint">
        The owner who proposes a party needs this from every other owner. Copy it and send it to them. They paste it on
        New party. It holds no secret.
      </p>
      <dl>
        <dt>Party</dt>
        <dd>
          <PartyId value={owner.partyId} />
        </dd>
        <dt>Key fingerprint</dt>
        <dd>
          <Hex value={owner.namespace} />
        </dd>
        <dt>Your node</dt>
        <dd>
          <Uid value={owner.participantId} />
        </dd>
        <dt>Wallet</dt>
        <dd>{owner.providerName}</dd>
      </dl>
      <textarea className="signing-info" readOnly value={text} rows={4} onFocus={(e) => e.target.select()} />
      <div className="actions">
        <button onClick={copy}>Copy signing info</button>
        {copied && <span className="muted">Copied.</span>}
      </div>
      <ErrorText error={error} />
    </Section>
  )
}
