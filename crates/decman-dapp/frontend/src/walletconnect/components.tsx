// Small pieces that the WalletConnect pages share.
import type { ReactNode } from 'react'

import { EmptyState, Notice } from '../ui'
import type { WalletConnectState } from './controller'
import type { WalletConnect } from './useWalletConnect'

/** Shows why WalletConnect does not run, or the children once it does. */
export function WalletConnectGate({
  wc,
  state,
  children,
}: {
  wc: WalletConnect | null
  state: WalletConnectState
  children: ReactNode
}) {
  if (!wc) {
    return (
      <EmptyState icon="wallet">
        WalletConnect is not configured. Set VITE_WALLETCONNECT_PROJECT_ID to a WalletConnect project id when you build
        or run the dApp. The README explains how. Everything else works without it.
      </EmptyState>
    )
  }
  switch (state.status) {
    case 'starting':
      return <p className="hint">Starting WalletConnect…</p>
    case 'other tab':
      return (
        <Notice kind="warning">
          WalletConnect runs in another tab of this browser for this owner, so dApps reach you there. Use that tab, or
          close it and reload this one.
        </Notice>
      )
    case 'failed':
      return <Notice kind="failed">WalletConnect did not start: {state.error}</Notice>
    case 'stopped':
      return <Notice kind="stopped">WalletConnect stopped. Reload the page to start it again.</Notice>
    case 'ready':
      return <>{children}</>
  }
}

/** A dApp's icon, if it has one over HTTPS. The request sends no referrer. An icon that fails to load hides. */
function DappIcon({ icons }: { icons: string[] }) {
  const icon = icons.find((url) => url.startsWith('https://'))
  if (!icon) return null
  return (
    <img
      className="dapp-icon"
      src={icon}
      alt=""
      referrerPolicy="no-referrer"
      width={20}
      height={20}
      onError={(e) => {
        e.currentTarget.hidden = true
      }}
    />
  )
}

/** A dApp's name and icon, with its URL below. The dApp names itself, so the URL is what to check. */
export function DappName({ dapp }: { dapp: { name: string; url: string; icons?: string[] } }) {
  return (
    <span className="dapp">
      <DappIcon icons={dapp.icons ?? []} />
      <span>
        <strong>{dapp.name || 'Unnamed dApp'}</strong>
        <br />
        <span className="muted">{dapp.url || 'no URL'}</span>
      </span>
    </span>
  )
}

/** The notice that the license of Reown's WalletKit asks for. */
export function WalletKitNotice() {
  return (
    <p className="hint">
      WalletConnect support uses Reown WalletKit. Portions © 2025 Reown, Inc. All Rights Reserved.
    </p>
  )
}
