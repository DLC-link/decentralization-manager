// WalletKit and a dApp at the other end of the relay, for the tests. The
// fake keeps sessions and pending requests the way WalletKit does: an
// answer to a request that is no longer pending fails, and an event needs a
// session that lists it.
import type {
  JsonRpcAnswer,
  Namespaces,
  PeerMetadata,
  ProposalParams,
  Reason,
  Session,
  SessionRequest,
  VerifyContext,
  WalletKitEvents,
  WalletKitPort,
} from '../walletconnect/walletKit'
import { DAPP } from './dappSdk'

type Listener = (args: never) => unknown

export class FakeWalletKit implements WalletKitPort {
  readonly paired: string[] = []
  readonly rejectedProposals: { id: number; reason: Reason }[] = []
  readonly approved: { id: number; namespaces: Namespaces }[] = []
  readonly answers: { topic: string; response: JsonRpcAnswer }[] = []
  readonly events: { topic: string; chainId: string; name: string; data: unknown }[] = []
  readonly disconnects: { topic: string; reason: Reason }[] = []
  closed = false
  private readonly proposals = new Map<number, ProposalParams>()
  private readonly sessionsByTopic = new Map<string, Session>()
  private pending: SessionRequest[] = []
  private readonly listeners = new Map<string, Set<Listener>>()
  private nextId = 1

  async pair(uri: string): Promise<void> {
    this.paired.push(uri)
  }

  async approveSession(id: number, namespaces: Namespaces): Promise<Session> {
    const proposal = this.proposals.get(id)
    if (!proposal) throw new Error(`No proposal ${id}.`)
    this.proposals.delete(id)
    this.approved.push({ id, namespaces })
    const session = {
      topic: `topic-${id}`,
      expiry: Math.floor(Date.now() / 1000) + 7 * 24 * 3600,
      namespaces,
      peer: { metadata: proposal.proposer.metadata },
    }
    this.sessionsByTopic.set(session.topic, session)
    return session
  }

  async rejectSession(id: number, reason: Reason): Promise<void> {
    this.proposals.delete(id)
    this.rejectedProposals.push({ id, reason })
  }

  async respond(topic: string, response: JsonRpcAnswer): Promise<void> {
    const index = this.pending.findIndex((r) => r.id === response.id && r.topic === topic)
    if (index < 0) throw new Error(`No pending request ${response.id}.`)
    this.pending.splice(index, 1)
    this.answers.push({ topic, response })
  }

  async emitEvent(topic: string, chainId: string, name: string, data: unknown): Promise<void> {
    const session = this.sessionsByTopic.get(topic)
    if (!session?.namespaces.canton.events.includes(name)) throw new Error(`The session does not list ${name}.`)
    this.events.push({ topic, chainId, name, data })
  }

  async disconnect(topic: string, reason: Reason): Promise<void> {
    this.sessionsByTopic.delete(topic)
    this.pending = this.pending.filter((r) => r.topic !== topic)
    this.disconnects.push({ topic, reason })
  }

  sessions(): Session[] {
    return [...this.sessionsByTopic.values()]
  }

  pendingProposals(): ProposalParams[] {
    return [...this.proposals.values()]
  }

  pendingRequests(): SessionRequest[] {
    return [...this.pending]
  }

  on<E extends keyof WalletKitEvents>(event: E, listener: (args: WalletKitEvents[E]) => void): void {
    const set = this.listeners.get(event) ?? new Set()
    set.add(listener as Listener)
    this.listeners.set(event, set)
  }

  off<E extends keyof WalletKitEvents>(event: E, listener: (args: WalletKitEvents[E]) => void): void {
    this.listeners.get(event)?.delete(listener as Listener)
  }

  async close(): Promise<void> {
    this.closed = true
  }

  /** Sends an event to the listeners, and waits for their work. */
  private async fire<E extends keyof WalletKitEvents>(event: E, args: WalletKitEvents[E]): Promise<void> {
    await Promise.all([...(this.listeners.get(event) ?? [])].map((listener) => listener(args as never)))
  }

  // ---- What the dApp at the other end does --------------------------------

  /** The dApp proposes a session. Returns the proposal id. */
  async propose(
    requiredNamespaces: ProposalParams['requiredNamespaces'],
    {
      optionalNamespaces,
      verifyContext,
      metadata = DAPP,
    }: {
      optionalNamespaces?: ProposalParams['optionalNamespaces']
      verifyContext?: VerifyContext
      metadata?: PeerMetadata
    } = {},
  ): Promise<number> {
    const id = this.nextId++
    const params = {
      id,
      expiryTimestamp: Math.floor(Date.now() / 1000) + 300,
      proposer: { metadata },
      requiredNamespaces,
      ...(optionalNamespaces ? { optionalNamespaces } : {}),
    }
    this.proposals.set(id, params)
    await this.fire('session_proposal', { id, params, ...(verifyContext ? { verifyContext } : {}) })
    return id
  }

  /** The dApp sends a request on a session. Returns the request id. */
  async request(
    topic: string,
    method: string,
    params: unknown,
    { chainId = 'canton:devnet', expirySeconds = 300 }: { chainId?: string; expirySeconds?: number } = {},
  ): Promise<number> {
    const id = this.nextId++
    const request = {
      id,
      topic,
      params: { chainId, request: { method, params, expiryTimestamp: Math.floor(Date.now() / 1000) + expirySeconds } },
    }
    this.pending.push(request)
    await this.fire('session_request', request)
    return id
  }

  /** The relay delivers request `id` again, as it may. */
  async redeliver(id: number): Promise<void> {
    const request = this.pending.find((r) => r.id === id)
    if (request) await this.fire('session_request', request)
  }

  /** The request's time runs out, as WalletKit's expirer finds. */
  async expireRequest(id: number): Promise<void> {
    this.pending = this.pending.filter((r) => r.id !== id)
    await this.fire('session_request_expire', { id })
  }

  /** The dApp ends the session. */
  async dappDisconnects(topic: string): Promise<void> {
    this.sessionsByTopic.delete(topic)
    this.pending = this.pending.filter((r) => r.topic !== topic)
    await this.fire('session_delete', { id: 0, topic })
  }

  /** The answer to request `id`. */
  answerTo(id: number): JsonRpcAnswer | undefined {
    return this.answers.find((a) => a.response.id === id)?.response
  }
}
