// Participants on one synchronizer for the tests. Each answers the JSON
// Ledger API calls that the dApp makes, as Canton does. A party becomes local
// on its hosts once every host has consented and an owner's participant has
// received the owners' signatures.

/** A participant's error answer: the HTTP status and the JSON body. */
export class LedgerRefusal extends Error {
  readonly status: number
  readonly answer: unknown

  constructor(status: number, answer: unknown) {
    super(`The participant answered ${status}.`)
    this.status = status
    this.answer = answer
  }
}

/** A versioned envelope that holds only the format number, which is all the dApp reads. */
const envelopeWithFormat = (format: number) => btoa(String.fromCharCode(0x10, format))

const hasSignatures = (body: unknown) => {
  const signatures = (body as { multiHashSignatures?: unknown[] } | undefined)?.multiHashSignatures
  return Array.isArray(signatures) && signatures.length > 0
}

export class FakeNetwork {
  readonly synchronizerId = `global-domain::1220${'ab'.repeat(32)}`
  topologyFormat = 31
  private party: { partyId: string; hosts: string[] } | null = null
  private readonly consents = new Set<string>()
  private signed = false

  /** The party that the next allocations create, and its hosts. Canton reads both from the transactions. */
  expect(partyId: string, hosts: string[]): void {
    this.party = { partyId, hosts }
    this.consents.clear()
    this.signed = false
  }

  get partyId(): string {
    return this.party?.partyId ?? ''
  }

  consent(participantId: string, signed: boolean): void {
    this.consents.add(participantId)
    if (signed) this.signed = true
  }

  isLocal(participantId: string, partyId: string): boolean {
    const { party } = this
    return (
      !!party &&
      party.partyId === partyId &&
      this.signed &&
      party.hosts.every((host) => this.consents.has(host)) &&
      this.consents.has(participantId)
    )
  }
}

export class FakeParticipant {
  readonly network: FakeNetwork
  readonly participantId: string
  /** Every call, in the order the participant received them. */
  readonly requests: { method: string; path: string; body?: unknown }[] = []
  /** Error answers for the next allocations, used up in order. */
  readonly allocateRefusals: LedgerRefusal[] = []
  ledgerEnd = 0
  /** The answer to every active-contracts read. */
  activeContracts: unknown[] = []

  constructor(network: FakeNetwork, participantId: string) {
    this.network = network
    this.participantId = participantId
  }

  handle(method: string, path: string, body?: unknown): unknown {
    this.requests.push(body === undefined ? { method, path } : { method, path, body })
    if (method === 'GET' && path === '/v2/parties/participant-id') return { participantId: this.participantId }
    if (method === 'GET' && path === '/v2/state/connected-synchronizers') {
      return { connectedSynchronizers: [{ synchronizerAlias: 'global', synchronizerId: this.network.synchronizerId }] }
    }
    if (method === 'POST' && path === '/v2/parties/external/generate-topology') {
      return { topologyTransactions: [envelopeWithFormat(this.network.topologyFormat)] }
    }
    if (method === 'POST' && path === '/v2/parties/external/allocate') {
      const refusal = this.allocateRefusals.shift()
      if (refusal) throw refusal
      this.network.consent(this.participantId, hasSignatures(body))
      return { partyId: this.network.partyId }
    }
    if (method === 'GET' && path === '/v2/state/ledger-end') return { offset: this.ledgerEnd }
    if (method === 'POST' && path === '/v2/state/active-contracts') return this.activeContracts
    if (method === 'GET' && path.startsWith('/v2/parties/')) {
      const party = decodeURIComponent(path.slice('/v2/parties/'.length))
      return { partyDetails: this.network.isLocal(this.participantId, party) ? [{ party, isLocal: true }] : [] }
    }
    throw new LedgerRefusal(404, { code: 'NOT_FOUND', cause: `No route for ${method} ${path}.` })
  }
}

/** A fetch that sends each request to the participant whose URL starts it. */
export function fakeFetch(participants: Record<string, FakeParticipant>): typeof fetch {
  return (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input)
    const base = Object.keys(participants).find((prefix) => url.startsWith(prefix))
    if (!base) throw new TypeError(`fetch failed: nothing answers at ${url}`)
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined
    try {
      const answer = participants[base].handle(init?.method ?? 'GET', url.slice(base.length), body)
      return new Response(JSON.stringify(answer), { status: 200 })
    } catch (e) {
      if (!(e instanceof LedgerRefusal)) throw e
      return new Response(JSON.stringify(e.answer), { status: e.status })
    }
  }) as typeof fetch
}
