// The DecMan dApp as the wallet of a party with several owners, toward other
// dApps over WalletConnect. The owner approves each connection. A read is
// answered at once, from the owner's node through the owner's wallet.
// Transactions are refused.
import type { Route } from '../ledger'
import type { History } from './history'
import { readLedgerRequest } from './ledgerReads'
import {
  RPC_ERROR,
  RpcError,
  SESSION_ERROR,
  checkAnswerSize,
  defaultChain,
  localAnswer,
  methodKind,
  readConnectionAsk,
  sessionAccount,
  sessionNamespaces,
  unsupportedReason,
  type ConnectionAsk,
} from './protocol'
import type {
  JsonRpcAnswer,
  PeerMetadata,
  Session,
  SessionProposal,
  SessionRequest,
  VerifyContext,
  WalletKitPort,
} from './walletKit'

/** How often, while the tab is visible, the dApp drops expired requests and reads the connections again. */
export const CHECK_MS = 5_000

export type ConnectionProposal = {
  id: number
  dapp: PeerMetadata
  verified: VerifyContext['verified'] | null
  ask: ConnectionAsk
  defaultChain: string
  /** In milliseconds. */
  expiresAt: number
}

export type Connection = {
  topic: string
  dapp: PeerMetadata
  party: string | null
  chain: string | null
  methods: string[]
  /** In milliseconds. */
  expiresAt: number
}

export type WalletConnectState = {
  status: 'starting' | 'ready' | 'other tab' | 'failed' | 'stopped'
  error: string | null
  /** What the owner should know about a connection that the DecMan dApp refused by itself. */
  notice: string | null
  proposals: ConnectionProposal[]
  connections: Connection[]
}

export type Dependencies = {
  startWalletKit: () => Promise<WalletKitPort>
  /** Makes this tab the only one that answers for the owner. Null when another tab already does. */
  lockTab: () => Promise<(() => void) | null>
  /** The owner's node, reached through the owner's wallet. */
  ownerNode: () => Promise<Route>
  history: History
  /** This dApp's origin, which canton_status reports. */
  origin: string
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))
const UNKNOWN_DAPP: PeerMetadata = { name: 'Unknown dApp', description: '', url: '', icons: [] }

function connectionOf(session: Session): Connection {
  const account = sessionAccount(session.namespaces)
  return {
    topic: session.topic,
    dapp: session.peer.metadata,
    party: account?.party ?? null,
    chain: account?.chain ?? null,
    methods: session.namespaces.canton?.methods ?? [],
    expiresAt: session.expiry * 1000,
  }
}

export class WalletConnectController {
  private readonly deps: Dependencies
  private kit: WalletKitPort | null = null
  private release: (() => void) | null = null
  private timer: ReturnType<typeof setInterval> | null = null
  private checking: Promise<void> | null = null
  private stopped = false
  /** WalletConnect may deliver a request twice. Each is handled once. */
  private readonly handled = new Set<string>()
  private state: WalletConnectState = {
    status: 'starting',
    error: null,
    notice: null,
    proposals: [],
    connections: [],
  }
  private readonly listeners = new Set<() => void>()

  constructor(deps: Dependencies) {
    this.deps = deps
  }

  readonly getState = (): WalletConnectState => this.state

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  private set(change: Partial<WalletConnectState>): void {
    this.state = { ...this.state, ...change }
    this.listeners.forEach((listener) => listener())
  }

  private requireKit(): WalletKitPort {
    if (!this.kit) throw new Error('WalletConnect is not running in this tab.')
    return this.kit
  }

  async start(): Promise<void> {
    const release = await this.deps.lockTab()
    if (!release) {
      this.set({ status: 'other tab' })
      return
    }
    if (this.stopped) return release()
    this.release = release
    try {
      const kit = await this.deps.startWalletKit()
      if (this.stopped) {
        await kit.close()
        return release()
      }
      this.kit = kit
      kit.on('session_proposal', this.onProposal)
      kit.on('session_request', this.onRequest)
      kit.on('proposal_expire', this.onProposalExpire)
      kit.on('session_delete', this.onSessionDelete)
      this.set({ status: 'ready' })
      // After a reload, WalletKit still holds what arrived before.
      for (const params of kit.pendingProposals()) await this.onProposal({ id: params.id, params })
      for (const request of kit.pendingRequests()) await this.onRequest(request)
      this.refreshConnections()
      this.timer = setInterval(() => {
        if (typeof document === 'undefined' || document.visibilityState === 'visible') void this.tick()
      }, CHECK_MS)
      void this.tick()
    } catch (error) {
      this.release = null
      release()
      this.set({ status: 'failed', error: message(error) })
    }
  }

  async stop(): Promise<void> {
    this.stopped = true
    if (this.timer) clearInterval(this.timer)
    const kit = this.kit
    this.kit = null
    this.set({ status: 'stopped' })
    if (kit) {
      kit.off('session_proposal', this.onProposal)
      kit.off('session_request', this.onRequest)
      kit.off('proposal_expire', this.onProposalExpire)
      kit.off('session_delete', this.onSessionDelete)
      await kit.close().catch(() => {})
    }
    this.release?.()
    this.release = null
  }

  private refreshConnections(): void {
    const connections = (this.kit?.sessions() ?? []).map(connectionOf)
    if (JSON.stringify(connections) !== JSON.stringify(this.state.connections)) this.set({ connections })
  }

  // ---- Connections -----------------------------------------------------------

  /** Pairs with a dApp by its `wc:` URI. Its connection request then arrives by itself. */
  async pair(uri: string): Promise<void> {
    const trimmed = uri.trim()
    if (!trimmed.startsWith('wc:')) throw new Error('A WalletConnect URI starts with wc:. Copy it from the dApp again.')
    this.set({ notice: null })
    await this.requireKit().pair(trimmed)
  }

  private readonly onProposal = async ({ id, verifyContext, params }: SessionProposal): Promise<void> => {
    if (this.state.proposals.some((p) => p.id === id)) return
    const dapp = params.proposer.metadata
    const ask = readConnectionAsk(params.requiredNamespaces, params.optionalNamespaces)
    if (ask.refusal) {
      await this.kit?.rejectSession(id, SESSION_ERROR.unsupportedNamespace).catch(() => {})
      this.deps.history.add({
        dapp,
        party: null,
        summary: 'Connection',
        status: 'connection refused',
        detail: ask.refusal,
      })
      this.set({ notice: `The DecMan dApp refused ${dapp.name}. ${ask.refusal}` })
      return
    }
    const proposal: ConnectionProposal = {
      id,
      dapp,
      verified: verifyContext?.verified ?? null,
      ask,
      defaultChain: defaultChain(ask, params.requiredNamespaces),
      expiresAt: params.expiryTimestamp * 1000,
    }
    this.set({ proposals: [...this.state.proposals, proposal] })
  }

  private readonly onProposalExpire = ({ id }: { id: number }): void => {
    this.set({ proposals: this.state.proposals.filter((p) => p.id !== id) })
  }

  private takeProposal(id: number): ConnectionProposal {
    const proposal = this.state.proposals.find((p) => p.id === id)
    if (!proposal) throw new Error('This connection request is gone. Pair again from the dApp.')
    this.set({ proposals: this.state.proposals.filter((p) => p.id !== id) })
    return proposal
  }

  /** Offers `party` on `chain` to the dApp. */
  async approveConnection(id: number, party: string, chain: string): Promise<void> {
    const kit = this.requireKit()
    const proposal = this.state.proposals.find((p) => p.id === id)
    if (proposal && Date.now() >= proposal.expiresAt) {
      this.takeProposal(id)
      throw new Error('This connection request expired. Pair again from the dApp.')
    }
    const namespaces = sessionNamespaces(this.takeProposal(id).ask, chain, party)
    const session = await kit.approveSession(id, namespaces)
    this.deps.history.add({
      dapp: session.peer.metadata,
      party,
      summary: `Connected on ${chain}`,
      status: 'connected',
      topic: session.topic,
    })
    this.refreshConnections()
  }

  async rejectConnection(id: number): Promise<void> {
    const kit = this.requireKit()
    const { dapp } = this.takeProposal(id)
    await kit.rejectSession(id, SESSION_ERROR.userRejected)
    this.deps.history.add({ dapp, party: null, summary: 'Connection', status: 'connection rejected' })
  }

  async disconnect(topic: string): Promise<void> {
    const kit = this.requireKit()
    const connection = this.state.connections.find((c) => c.topic === topic)
    await kit.disconnect(topic, SESSION_ERROR.userDisconnected)
    this.ended(connection, 'You ended the connection.')
  }

  private readonly onSessionDelete = ({ topic }: { topic: string }): void => {
    this.ended(
      this.state.connections.find((c) => c.topic === topic),
      'The dApp ended the connection.',
    )
  }

  /** Records an ended connection. */
  private ended(connection: Connection | undefined, detail: string): void {
    const dapp = connection?.dapp ?? UNKNOWN_DAPP
    this.deps.history.add({
      dapp,
      party: connection?.party ?? null,
      summary: 'Connection',
      status: 'disconnected',
      detail,
    })
    this.refreshConnections()
  }

  // ---- Requests --------------------------------------------------------------

  private async respond(
    topic: string,
    id: number,
    answer: { result: unknown } | { error: RpcError },
  ): Promise<boolean> {
    const response: JsonRpcAnswer =
      'result' in answer
        ? { id, jsonrpc: '2.0', result: answer.result }
        : { id, jsonrpc: '2.0', error: { code: answer.error.code, message: answer.error.message } }
    try {
      await this.requireKit().respond(topic, response)
      return true
    } catch {
      // The session or the request is gone. The dApp stopped waiting.
      return false
    }
  }

  private readonly onRequest = async (request: SessionRequest): Promise<void> => {
    const { id, topic } = request
    if (this.handled.has(`${topic} ${id}`)) return
    this.handled.add(`${topic} ${id}`)
    const { chainId, request: call } = request.params
    const session = this.kit?.sessions().find((s) => s.topic === topic)
    const account = session ? sessionAccount(session.namespaces) : null
    const dapp = session?.peer.metadata ?? UNKNOWN_DAPP
    const refuse = (error: RpcError, record: boolean) => {
      if (record) {
        const entry = { dapp, party: account?.party ?? null, method: call.method, summary: call.method }
        this.deps.history.add({ ...entry, status: 'refused', detail: error.message })
      }
      return this.respond(topic, id, { error })
    }
    if (!account) {
      await refuse(new RpcError(RPC_ERROR.unauthorized, 'This connection offers no party.'), true)
      return
    }
    if (chainId !== account.chain) {
      await refuse(
        new RpcError(RPC_ERROR.unauthorized, `This connection is on ${account.chain}, not ${chainId}.`),
        true,
      )
      return
    }
    const kind = methodKind(call.method)
    if (kind === 'unsupported') {
      await refuse(new RpcError(RPC_ERROR.unsupported, unsupportedReason(call.method)), true)
      return
    }
    if (kind === 'read') {
      try {
        const answer =
          localAnswer(call.method, account.party, account.chain, this.deps.origin) ??
          (await this.ledgerRead(call.params, account.party))
        checkAnswerSize(answer)
        await this.respond(topic, id, { result: answer })
      } catch (error) {
        await refuse(error instanceof RpcError ? error : new RpcError(RPC_ERROR.internal, message(error)), false)
      }
      return
    }
    await refuse(new RpcError(RPC_ERROR.unsupported, 'The DecMan dApp does not take transactions yet.'), true)
  }

  private async ledgerRead(params: unknown, party: string): Promise<unknown> {
    const read = readLedgerRequest(params, party)
    try {
      const node = await this.deps.ownerNode()
      return await node(read.method, read.resource, read.body)
    } catch (error) {
      throw new RpcError(RPC_ERROR.internal, message(error))
    }
  }

  /** One check at a time. A check that is running is the answer to a second call. */
  private tick(): Promise<void> {
    this.checking ??= this.check()
      .catch((error: unknown) => this.set({ notice: `Checking WalletConnect failed: ${message(error)}` }))
      .finally(() => {
        this.checking = null
      })
    return this.checking
  }

  /** Drops expired connection requests and reads the connections again. */
  private async check(): Promise<void> {
    if (!this.kit) return
    const now = Date.now()
    const proposals = this.state.proposals.filter((p) => now < p.expiresAt)
    if (proposals.length !== this.state.proposals.length) this.set({ proposals })
    this.refreshConnections()
  }

  /** Checks now, after any check that is running. */
  async poll(): Promise<void> {
    await this.checking
    await this.tick()
  }
}
