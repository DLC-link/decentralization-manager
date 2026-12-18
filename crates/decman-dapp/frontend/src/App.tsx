import { useEffect, useState } from 'react'

import { partyHint, shortUid } from './format'
import { hasSigned, isComplete, isExpired, pollLedger, proposalsOf } from './onboarding'
import { useSnapshot } from './proposalStore'
import { ConnectedDapps } from './pages/ConnectedDapps'
import { DappHistory } from './pages/DappHistory'
import { DappRequests } from './pages/DappRequests'
import { NewParty } from './pages/NewParty'
import { Login } from './pages/Login'
import { Parties, PartyDetail } from './pages/Parties'
import { Proposals } from './pages/Proposals'
import { Settings } from './pages/Settings'
import { SigningInfo } from './pages/SigningInfo'
import { loadOwner, logOut, type Owner } from './session'
import { clearCovalidators } from './settings'
import { Avatar, Icon, type IconName } from './ui'
import { useWalletConnect, useWalletConnectState } from './walletconnect/useWalletConnect'

// While the tab is visible, it checks this often whether the ledger moved,
// whether its owner's node has a part to take, and whether a host took it.
const HOSTING_POLL_MS = 5_000

// The page lives in the URL hash, so a reload keeps it: #/signing-info,
// #/new, #/proposals, #/parties, #/party/<party id> or #/settings.
function useHashRoute(): [string, (route: string) => void] {
  const read = () => decodeURIComponent(window.location.hash.replace(/^#\/?/, '')) || 'signing-info'
  const [route, setRoute] = useState(read)
  useEffect(() => {
    const onChange = () => setRoute(read())
    window.addEventListener('hashchange', onChange)
    return () => window.removeEventListener('hashchange', onChange)
  }, [])
  const navigate = (next: string) => {
    window.location.hash = `/${encodeURIComponent(next).replace(/%2F/g, '/')}`
  }
  return [route, navigate]
}

/**
 * Reads the owner's proposals and runs the owner's part in every complete
 * party, now and on a timer, while the tab is visible. Returns what keeps
 * the tab from that.
 */
function useOwnHosting(owner: Owner | null): string | null {
  const [notice, setNotice] = useState<string | null>(null)
  useEffect(() => {
    if (!owner) return
    let stopped = false
    let running = false
    let again = false
    const run = async () => {
      if (document.visibilityState !== 'visible') return
      if (running) {
        again = true
        return
      }
      running = true
      try {
        do {
          again = false
          const next = await pollLedger(owner)
          if (!stopped) setNotice(next)
        } while (again && !stopped)
      } catch (error) {
        if (!stopped) setNotice(error instanceof Error ? error.message : String(error))
      } finally {
        running = false
      }
    }
    const onVisible = () => void run()
    document.addEventListener('visibilitychange', onVisible)
    const timer = setInterval(() => void run(), HOSTING_POLL_MS)
    void run()
    return () => {
      stopped = true
      document.removeEventListener('visibilitychange', onVisible)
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
  if (!owner) return <Login onLoggedIn={setOwner} />

  const mine = proposalsOf(proposals, owner)
  const openParty = (partyId: string) => navigate(`party/${partyId}`)
  const toSign = mine.filter((p) => p.completedBy === null && !isExpired(p) && !hasSigned(p, owner)).length
  const parties = mine.filter(isComplete).length
  const page = route.startsWith('party/') ? 'parties' : route

  const tabs: [string, string, IconName, number][] = [
    ['signing-info', 'Signing info', 'key', 0],
    ['new', 'New party', 'plus', 0],
    ['proposals', 'Proposals', 'signature', toSign],
    ['parties', 'Parties', 'party', parties],
    ['dapps', 'Connected dApps', 'wallet', wcState.proposals.length],
    ['requests', 'dApp requests', 'check', wcState.transactions.length],
    ['history', 'dApp history', 'clock', 0],
    ['settings', 'Settings', 'gear', 0],
  ]

  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          <span className="logo">
            <Icon name="party" />
          </span>
          <span>
            DecMan <span className="muted">dApp</span>
          </span>
        </div>
        <nav>
          {tabs.map(([key, label, icon, count]) => (
            <button key={key} className={page === key ? 'active' : ''} onClick={() => navigate(key)}>
              <Icon name={icon} />
              <span>{label}</span>
              {count > 0 && <span className="count">{count}</span>}
            </button>
          ))}
        </nav>
        <div className="sidebar-foot">
          <button
            className="ghost"
            onClick={() => {
              if (
                window.confirm(
                  'Delete the covalidators saved in this browser, for every tab? The proposals are on the ledger and stay.',
                )
              ) {
                clearCovalidators()
              }
            }}
          >
            Reset browser data
          </button>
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
          {notice && <p className="warning">{notice}</p>}
          {possiblyTruncated && (
            <p className="warning">
              Your node returned the most proposals that it returns at once. Some proposals may be missing. Close the
              expired ones to make room.
            </p>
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
