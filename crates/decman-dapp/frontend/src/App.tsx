import { useEffect, useState } from 'react'

import lockup from './assets/bitsafe-lockup-primary.svg'
import { partyHint, shortUid } from './format'
import { useHashRoute } from './hashRoute'
import { backgroundPolls, hasSigned, isComplete, isExpired, proposalsOf } from './onboarding'
import { clearProposals, useSnapshot } from './proposalStore'
import { ConnectedDapps } from './pages/ConnectedDapps'
import { DappHistory } from './pages/DappHistory'
import { DappRequests } from './pages/DappRequests'
import { NewParty } from './pages/NewParty'
import { Login } from './pages/Login'
import { Parties, PartyDetail } from './pages/Parties'
import { Proposals } from './pages/Proposals'
import { Settings } from './pages/Settings'
import { SigningInfo } from './pages/SigningInfo'
import { ThirdPartyNotices } from './notices'
import { loadOwner, logOut, type Owner } from './session'
import { clearBrowserData } from './settings'
import { Avatar, Icon, Notice, type IconName } from './ui'
import { useWalletConnect, useWalletConnectState } from './walletconnect/useWalletConnect'

// While the tab is visible, it checks this often whether the ledger moved,
// whether its owner's node has a part to take, and whether a host took it.
const HOSTING_POLL_MS = 5_000

/**
 * Reads the owner's proposals and runs the owner's part in every complete
 * party, now and on a timer, while the tab is visible. Returns what keeps
 * the tab from that.
 */
function useOwnHosting(owner: Owner | null): string | null {
  const [notice, setNotice] = useState<string | null>(null)
  useEffect(() => {
    if (!owner) return
    const polls = backgroundPolls(owner, setNotice)
    const run = () => {
      if (document.visibilityState === 'visible') polls.run()
    }
    document.addEventListener('visibilitychange', run)
    const timer = setInterval(run, HOSTING_POLL_MS)
    run()
    return () => {
      polls.stop()
      document.removeEventListener('visibilitychange', run)
      clearInterval(timer)
      setNotice(null)
    }
  }, [owner])
  return notice
}

const TITLES: Record<string, string> = {
  'signing-info': 'Your signing info',
  new: 'New party',
  proposals: 'Proposals',
  parties: 'Parties',
  settings: 'Settings',
  dapps: 'Connected dApps',
  requests: 'dApp requests',
  history: 'dApp history',
}

export function App() {
  const [owner, setOwner] = useState(loadOwner)
  const notice = useOwnHosting(owner)
  const { proposals, possiblyTruncated } = useSnapshot()
  const [route, navigate] = useHashRoute()
  const wc = useWalletConnect(owner)
  const wcState = useWalletConnectState(wc)
  if (!owner) {
    return (
      <Login
        onLoggedIn={(next) => {
          // The new login starts with no proposals, and drops any late read of the previous one.
          clearProposals()
          setOwner(next)
        }}
      />
    )
  }

  const mine = proposalsOf(proposals, owner)
  const openParty = (partyId: string) => navigate(`party/${partyId}`)
  const toSign = mine.filter((p) => p.completedBy === null && !isExpired(p) && !hasSigned(p, owner)).length
  const parties = mine.filter(isComplete).length
  const page = route.startsWith('party/') ? 'parties' : route

  // The last field says whether the count is work that waits for the owner,
  // rather than how long a list is.
  const tabs: [string, string, IconName, number, boolean][] = [
    ['signing-info', 'Signing info', 'key', 0, false],
    ['new', 'New party', 'plus', 0, false],
    ['proposals', 'Proposals', 'signature', toSign, true],
    ['parties', 'Parties', 'party', parties, false],
    ['dapps', 'Connected dApps', 'wallet', wcState.proposals.length, true],
    ['requests', 'dApp requests', 'request', wcState.transactions.length, true],
    ['history', 'dApp history', 'clock', 0, false],
    ['settings', 'Settings', 'gear', 0, false],
  ]

  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          <img className="lockup" src={lockup} alt="BitSafe" />
          <span>DecMan dApp</span>
        </div>
        <nav>
          {tabs.map(([key, label, icon, count, waiting]) => (
            <button key={key} className={page === key ? 'active' : ''} onClick={() => navigate(key)}>
              <Icon name={icon} />
              <span>{label}</span>
              {count > 0 && <span className={waiting ? 'count waiting' : 'count'}>{count}</span>}
            </button>
          ))}
        </nav>
        <div className="sidebar-foot">
          <button
            className="ghost"
            onClick={() => {
              if (
                window.confirm(
                  'Delete the covalidators and registries saved in this browser, for every tab? The proposals are on the ledger and stay.',
                )
              ) {
                clearBrowserData()
              }
            }}
          >
            Reset browser data
          </button>
          <ThirdPartyNotices />
        </div>
      </aside>
      <div className="content">
        <header className="topbar">
          <h1>{route.startsWith('party/') ? 'Party' : (TITLES[route] ?? 'DecMan dApp')}</h1>
          <div className="owner">
            <Avatar name={partyHint(owner.partyId)} />
            <span title={owner.partyId}>
              {partyHint(owner.partyId)} <span className="muted">in {owner.providerName} on {shortUid(owner.participantId)}</span>
            </span>
            <button
              className="ghost"
              onClick={() => {
                logOut()
                clearProposals()
                setOwner(null)
              }}
            >
              Log out
            </button>
          </div>
        </header>
        <div className="page">
          <p className="banner">
            This tab acts only as the owner you logged in as, through your wallet. Proposals and signatures are
            contracts on the ledger, so every owner sees them. What each host did stays in this tab. The covalidator
            approval buttons stand in for each covalidator's DecMan.
          </p>
          {notice && <Notice kind="warning">{notice}</Notice>}
          {possiblyTruncated && (
            <Notice kind="warning">
              Your node returned the most proposals that it returns at once. Some proposals may be missing. Close the
              expired ones to make room.
            </Notice>
          )}
          {route === 'signing-info' && <SigningInfo owner={owner} />}
          {route === 'new' && <NewParty owner={owner} onCreated={() => navigate('proposals')} />}
          {route === 'proposals' && <Proposals owner={owner} onOpenParty={openParty} />}
          {route === 'parties' && <Parties owner={owner} onOpenParty={openParty} />}
          {route.startsWith('party/') && <PartyDetail owner={owner} partyId={route.slice('party/'.length)} />}
          {route === 'settings' && <Settings />}
          {route === 'dapps' && <ConnectedDapps owner={owner} wc={wc} />}
          {route === 'requests' && <DappRequests wc={wc} />}
          {route === 'history' && <DappHistory wc={wc} />}
        </div>
      </div>
    </div>
  )
}
