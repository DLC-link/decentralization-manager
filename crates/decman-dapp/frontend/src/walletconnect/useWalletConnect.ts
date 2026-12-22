// Runs WalletConnect for the logged-in owner, if the dApp has a WalletConnect
// project id. One controller lives per owner, across renders. Logging out
// stops it.
import { useEffect, useSyncExternalStore } from 'react'

import { throughWallet } from '../ledger'
import { ownerWallet } from '../onboarding'
import type { Owner } from '../session'
import { activeNetwork } from '../walletExtension'
import { WalletConnectController, type WalletConnectState } from './controller'
import { History } from './history'
import { proposerFor } from './proposerAdapter'
import { holdTabLock, startWalletKit } from './walletKit'

/** The WalletConnect project id, from the build's environment. */
const PROJECT_ID: string = import.meta.env.VITE_WALLETCONNECT_PROJECT_ID ?? ''

export type WalletConnect = { controller: WalletConnectController; history: History }

let current: (WalletConnect & { owner: string }) | null = null

function walletConnectFor(owner: Owner): WalletConnect {
  if (current?.owner === owner.partyId) return current
  void current?.controller.stop()
  const history = new History(owner.partyId)
  // WalletKit keys its storage by this prefix, and the lock by the same name.
  const prefix = `decman-dapp-wc-${owner.namespace}`
  const controller = new WalletConnectController({
    startWalletKit: () => startWalletKit(PROJECT_ID, prefix),
    lockTab: () => holdTabLock(prefix),
    proposer: proposerFor(owner),
    ownerNode: async () => throughWallet((await ownerWallet(owner, { connect: false })).extension),
    walletNetwork: async () => activeNetwork((await ownerWallet(owner, { connect: false })).extension),
    history,
    origin: window.location.origin,
  })
  current = { owner: owner.partyId, controller, history }
  void controller.start()
  return current
}

/** The owner's WalletConnect, or null without an owner or without a project id. */
export function useWalletConnect(owner: Owner | null): WalletConnect | null {
  const wc = owner && PROJECT_ID ? walletConnectFor(owner) : null
  useEffect(() => {
    if (owner || !current) return
    void current.controller.stop()
    current = null
  }, [owner])
  return wc
}

const STOPPED: WalletConnectState = {
  status: 'stopped',
  error: null,
  notice: null,
  proposals: [],
  connections: [],
  transactions: [],
}
const noSubscription = () => () => {}

export function useWalletConnectState(wc: WalletConnect | null): WalletConnectState {
  return useSyncExternalStore(wc?.controller.subscribe ?? noSubscription, wc?.controller.getState ?? (() => STOPPED))
}
