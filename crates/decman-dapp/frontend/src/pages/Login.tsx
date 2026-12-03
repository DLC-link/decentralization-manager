import { useState } from 'react'

import { logIn, type Owner } from '../session'
import { ErrorText, Icon, Section, useAction } from '../ui'
import { discoverWalletExtensions, type WalletExtension } from '../walletExtension'

/** Each tab logs in with a wallet extension and then acts as that wallet's account. */
export function Login({ onLoggedIn }: { onLoggedIn: (owner: Owner) => void }) {
  const [name, setName] = useState('')
  // The extensions that answered, shown for the user to pick one.
  const [extensions, setExtensions] = useState<WalletExtension[] | null>(null)
  const [waitingFor, setWaitingFor] = useState<string | null>(null)
  const [error, run] = useAction()

  const findExtensions = () =>
    run(async () => {
      setExtensions(null)
      if (!name.trim()) throw new Error('Enter your name.')
      const found = await discoverWalletExtensions()
      if (found.length === 0) {
        throw new Error('No wallet extension answered. Install a CIP-103 wallet extension, or turn it on, and try again.')
      }
      setExtensions(found)
    })

  const connect = (extension: WalletExtension) =>
    run(async () => {
      setWaitingFor(extension.name)
      try {
        onLoggedIn(await logIn(name, extension))
      } finally {
        setWaitingFor(null)
      }
    })

  return (
    <div className="login">
      <div className="brand">
        <span className="logo">
          <Icon name="party" />
        </span>
        <span>
          DecMan <span className="muted">dApp</span>
        </span>
      </div>
      <Section title="Log in with your wallet">
        <p className="hint">
          Your wallet holds your key and reaches your node. This tab acts only as the account you connect now. Use
          another tab to act as another owner.
        </p>
        <div className="form">
          <label>
            Your name, as other owners see it
            <input value={name} onChange={(e) => setName(e.target.value)} placeholder="Alice" />
          </label>
          <button onClick={findExtensions} disabled={waitingFor !== null}>
            Connect a wallet extension
          </button>
        </div>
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
          The wallet must support the canton-topology-transactions message type and pass the dApp's ledger API calls to
          its node.
        </p>
        <ErrorText error={error} />
      </Section>
    </div>
  )
}
