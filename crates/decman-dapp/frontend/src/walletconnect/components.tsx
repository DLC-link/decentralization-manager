// Small pieces that the WalletConnect pages share.
import { useState, type ReactNode } from 'react'

import { Avatar, EmptyState, Notice } from '../ui'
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

/**
 * A dApp's icon, if it has one over HTTPS. The request sends no referrer. Without an icon, or when the icon fails
 * to load, the first letter of the dApp's name stands in.
 */
function DappIcon({ name, icons }: { name: string; icons: string[] }) {
  const icon = icons.find((url) => url.startsWith('https://'))
  const [failed, setFailed] = useState<string | null>(null)
  if (!icon || failed === icon) return <Avatar name={name} />
  return (
    <img
      className="dapp-icon"
      src={icon}
      alt=""
      referrerPolicy="no-referrer"
      width={24}
      height={24}
      onError={() => setFailed(icon)}
    />
  )
}

/** A dApp's name and icon, with its URL below. The dApp names itself, so the URL is what to check. */
export function DappName({ dapp }: { dapp: { name: string; url: string; icons?: string[] } }) {
  const name = dapp.name || 'Unnamed dApp'
  return (
    <span className="dapp">
      <DappIcon name={name} icons={dapp.icons ?? []} />
      <span>
        <strong>{name}</strong>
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
