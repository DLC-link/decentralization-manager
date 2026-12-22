// The page lives in the URL hash, so a reload keeps it: #/signing-info,
// #/new, #/proposals, #/parties, #/party/<party id> or #/settings.
import { useEffect, useState } from 'react'

const FIRST_PAGE = 'signing-info'

/** The route in `hash`. A hash that does not decode, such as #/%, opens the first page. */
export function routeOf(hash: string): string {
  try {
    return decodeURIComponent(hash.replace(/^#\/?/, '')) || FIRST_PAGE
  } catch {
    return FIRST_PAGE
  }
}

export function useHashRoute(): [string, (route: string) => void] {
  const read = () => routeOf(window.location.hash)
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
