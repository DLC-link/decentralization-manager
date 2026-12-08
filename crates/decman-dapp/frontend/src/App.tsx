import { useEffect, useState } from 'react'

import { partyHint, shortUid } from './format'
import { hostOwnParties, isComplete, proposalsOf, verifiedOwners } from './onboarding'
import { clearProposals, subscribeProposals, useProposals } from './proposalStore'
import { NewParty } from './pages/NewParty'
import { Login } from './pages/Login'
import { Parties, PartyDetail } from './pages/Parties'
import { Proposals } from './pages/Proposals'
import { Settings } from './pages/Settings'
import { SigningInfo } from './pages/SigningInfo'
import { loadOwner, logOut, type Owner } from './session'
import { clearCovalidators } from './settings'
import { Avatar, Icon, type IconName } from './ui'

// While the page is open, the tab checks this often whether its owner's node
// has a part to take, or a host has taken it.
const HOSTING_POLL_MS = 3_000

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
 * Runs the owner's part in every party that every owner has signed, now,
 * after each change to the proposals, and on a timer. Returns what keeps the
 * owner's node from its part.
 */
function useOwnHosting(owner: Owner | null): string | null {
  const [notice, setNotice] = useState<string | null>(null)
  useEffect(() => {
    if (!owner) return
    let stopped = false
    let running = false
    let again = false
    const run = async () => {
      if (running) {
        again = true
        return
      }
      running = true
      try {
        do {
          again = false
          const next = await hostOwnParties(owner)
          if (!stopped) setNotice(next)
        } while (again && !stopped)
      } catch (error) {
        if (!stopped) setNotice(error instanceof Error ? error.message : String(error))
      } finally {
        running = false
      }
    }
    const unsubscribe = subscribeProposals(() => void run())
    const timer = setInterval(() => void run(), HOSTING_POLL_MS)
    void run()
    return () => {
      stopped = true
      unsubscribe()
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
}

export function App() {
  const [owner, setOwner] = useState(loadOwner)
  const notice = useOwnHosting(owner)
  const proposals = useProposals()
  const [route, navigate] = useHashRoute()
  if (!owner) return <Login onLoggedIn={setOwner} />

  const mine = proposalsOf(proposals, owner)
  const openParty = (partyId: string) => navigate(`party/${partyId}`)
  const toSign = mine.filter((p) => {
    if (p.status !== 'open' || isComplete(p)) return false
    try {
      return !verifiedOwners(p.plan, p.onboarding, p.signatures).has(owner.publicKey)
    } catch {
      return false
    }
  }).length
  const parties = mine.filter((p) => p.status === 'open' && isComplete(p)).length
  const page = route.startsWith('party/') ? 'parties' : route

  const tabs: [string, string, IconName, number][] = [
    ['signing-info', 'Signing info', 'key', 0],
    ['new', 'New party', 'plus', 0],
    ['proposals', 'Proposals', 'signature', toSign],
    ['parties', 'Parties', 'party', parties],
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
              if (window.confirm('Delete every proposal and covalidator in this browser, for every tab?')) {
                clearProposals()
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
            This tab acts only as the owner you logged in as, through your wallet. Proposals and signatures stay in this
            browser and reach its other tabs only, until a coordination contract on the ledger carries them. The
            covalidator approval buttons stand in for each covalidator's DecMan.
          </p>
          {notice && <p className="warning">{notice}</p>}
          {route === 'signing-info' && <SigningInfo owner={owner} />}
          {route === 'new' && <NewParty owner={owner} onCreated={() => navigate('proposals')} />}
          {route === 'proposals' && <Proposals owner={owner} onOpenParty={openParty} />}
          {route === 'parties' && <Parties owner={owner} onOpenParty={openParty} />}
          {route.startsWith('party/') && <PartyDetail owner={owner} partyId={route.slice('party/'.length)} />}
          {route === 'settings' && <Settings />}
        </div>
      </div>
    </div>
  )
}
