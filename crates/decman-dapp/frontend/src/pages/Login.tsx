import { useState } from 'react'

import lockup from '../assets/bitsafe-lockup-primary.svg'
import { logIn, type Owner } from '../session'
import { ErrorText, Section, useAction } from '../ui'
import { discoverWalletExtensions, type WalletExtension } from '../walletExtension'

/** Each tab logs in with a wallet extension and then acts as that wallet's account. */
export function Login({ onLoggedIn }: { onLoggedIn: (owner: Owner) => void }) {
  // The extensions that answered, shown for the user to pick one.
  const [extensions, setExtensions] = useState<WalletExtension[] | null>(null)
  const [waitingFor, setWaitingFor] = useState<string | null>(null)
  const [error, run] = useAction()

  const findExtensions = () =>
    run(async () => {
      setExtensions(null)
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
        onLoggedIn(await logIn(extension))
      } finally {
        setWaitingFor(null)
      }
    })

  return (
    <div className="login">
      <div className="login-main">
        <img className="lockup" src={lockup} alt="BitSafe" />
        <div>
          <h1>DecMan dApp</h1>
          <Section title="Log in with your wallet">
            <p className="hint">
              Your wallet holds your key and reaches your node. This tab acts only as the account you connect now.
              Use another tab to act as another owner. Other owners see you by that account's party id.
            </p>
            <div className="form">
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
              The wallet must support the canton-topology-transactions message type and pass the dApp's ledger API
              calls to its node.
            </p>
            <ErrorText error={error} />
          </Section>
        </div>
      </div>
      <div className="login-art">
        <ThresholdField />
      </div>
    </div>
  )
}

const PITCH = 20
const CELL = 18
const PILLAR_COLS = 5
const PILLAR_ROWS = 13
const PILLAR_GAP = 4
const ROOF_ROWS = 2
const GROUND_OVERHANG = 4 * PITCH
const MARGIN = PITCH
const COLS = 3 * PILLAR_COLS + 2 * PILLAR_GAP
const FIELD_X = GROUND_OVERHANG + MARGIN
const WIDTH = COLS * PITCH + 2 * FIELD_X
const GROUND_Y = MARGIN + (ROOF_ROWS + PILLAR_ROWS) * PITCH + 6
const HEIGHT = GROUND_Y + MARGIN + 10
/** Two of the three members are in, which is enough for the structure to form. */
const LIT_PILLARS = 2

const cells = [
  ...Array.from({ length: ROOF_ROWS * COLS }, (_, i) => ({
    col: i % COLS,
    row: Math.floor(i / COLS),
    lit: true,
  })),
  ...Array.from({ length: 3 * PILLAR_COLS * PILLAR_ROWS }, (_, i) => {
    const pillar = Math.floor(i / (PILLAR_COLS * PILLAR_ROWS))
    const cell = i % (PILLAR_COLS * PILLAR_ROWS)
    return {
      col: pillar * (PILLAR_COLS + PILLAR_GAP) + (cell % PILLAR_COLS),
      row: ROOF_ROWS + Math.floor(cell / PILLAR_COLS),
      lit: pillar < LIT_PILLARS,
    }
  }),
]

/**
 * The brand's threshold field, drawn for a green ground: three members, two of
 * them in place, holding up one structure. Its proportions are brand rules,
 * the same as in the DecMan frontend.
 */
function ThresholdField() {
  return (
    <svg className="threshold-field" viewBox={`0 0 ${WIDTH} ${HEIGHT}`} aria-hidden="true">
      {cells.map(({ col, row, lit }) => (
        <rect
          key={`${col}:${row}`}
          className={lit ? 'lit' : 'open'}
          // The outline sits inside the cell.
          x={FIELD_X + col * PITCH + (lit ? 0 : 0.75)}
          y={MARGIN + row * PITCH + (lit ? 0 : 0.75)}
          width={lit ? CELL : CELL - 1.5}
          height={lit ? CELL : CELL - 1.5}
        />
      ))}
      <line className="ground" x1={MARGIN} x2={WIDTH - MARGIN} y1={GROUND_Y} y2={GROUND_Y} />
      {[0, WIDTH - 10].map((x) =>
        [0, HEIGHT - 10].map((y) => <rect key={`${x}:${y}`} className="corner" x={x} y={y} width={10} height={10} />),
      )}
    </svg>
  )
}
