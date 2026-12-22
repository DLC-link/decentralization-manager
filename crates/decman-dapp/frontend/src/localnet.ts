// The Splice localnet's participants, as the Vite dev server proxies them.
// vite.config.ts maps each path to that participant's JSON Ledger API.

const LOCALNET_PARTICIPANTS = [
  { name: 'App provider', apiUrl: '/participants/app-provider' },
  { name: 'App user', apiUrl: '/participants/app-user' },
  { name: 'SV', apiUrl: '/participants/sv' },
]

// The localnet's `ledger-api-user` token: HS256 with the secret "unsafe". It
// is already public in integration-tests/env.sh and works only on a localnet.
const LOCALNET_TOKEN =
  'eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJodHRwczovL2NhbnRvbi5uZXR3b3JrLmdsb2JhbCIsImlhdCI6MTc2Mzc0ODcwMiwic3ViIjoibGVkZ2VyLWFwaS11c2VyIn0.vpkfH4SoM9AZqbE38W4hrvl3xxy69jYs4u8gveskw9k'

// Canton Coin's registry, as the Vite dev server proxies it. It takes the token above.
const LOCALNET_REGISTRY_URL = '/registries/localnet'

export type LocalnetDefaults = {
  participants: { name: string; apiUrl: string }[]
  /** The covalidator that the Settings page offers first. */
  covalidatorUrl: string
  token: string
  registryUrl: string
}

/**
 * What the Settings page prefills. Only a dev build, which runs against the
 * localnet, gets the localnet's values. A production build starts with empty
 * fields: Vite replaces `import.meta.env.DEV` with false, so the bundle
 * drops the values above, the token too.
 */
export function localnetDefaults(): LocalnetDefaults {
  if (!import.meta.env.DEV) return { participants: [], covalidatorUrl: '', token: '', registryUrl: '' }
  return {
    participants: LOCALNET_PARTICIPANTS,
    covalidatorUrl: LOCALNET_PARTICIPANTS[2].apiUrl,
    token: LOCALNET_TOKEN,
    registryUrl: LOCALNET_REGISTRY_URL,
  }
}
