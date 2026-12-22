// The DecMan dApp as the wallet of a party with several owners, toward other
// dApps over WalletConnect. The owner approves each connection. A read is
// answered at once, from the owner's node through the owner's wallet.
// Transactions are refused.
import { LedgerError, type Route } from '../ledger'
import type { History } from './history'
import { readLedgerRequest } from './ledgerReads'
import {
  RPC_ERROR,
  RpcError,
  echo,
  METHOD,
  SESSION_ERROR,
  UNKNOWN_DAPP,
  checkAnswerSize,
  localAnswer,
  methodKind,
  peerMetadata,
  readConnectionAsk,
  sessionAccount,
  sessionNamespaces,
  unsupportedReason,
  type ConnectionAsk,
  type Refusal,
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

/** The most ledger reads that one connection may have on the owner's node at once. */
export const MAX_READS_IN_FLIGHT = 4

/** How long a ledger read waits for the owner's wallet, in milliseconds. */
export const READ_TIMEOUT_MS = 30_000

export type ConnectionProposal = {
  id: number
  dapp: PeerMetadata
  verified: VerifyContext['verified'] | null
  /** What the dApp asks for. `ask.chain` is the network that the session offers the party on. */
  ask: ConnectionAsk
  /** In milliseconds. */
  expiresAt: number
  /** Whether the owner's approval or rejection is on its way to WalletKit. */
  answering: boolean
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
  /**
   * The network of the owner's wallet, as a CAIP-2 chain id. The owner's
   * node hosts the parties there, so a session offers a party only there.
   */
  walletNetwork: () => Promise<string>
  /** The owner's node, reached through the owner's wallet. */
  ownerNode: () => Promise<Route>
  history: History
  /** This dApp's origin, which canton_status reports. */
  origin: string
  /** How long a ledger read may wait for the owner's wallet. READ_TIMEOUT_MS when absent. */
  readTimeoutMs?: number
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

// The wallet's codes for a read that it or the node refused for certain. The
// dApp gets them as they are. Any other failure becomes -32603.
const READ_REFUSALS: Readonly<Record<number, string>> = {
  [RPC_ERROR.unauthorized]: "The owner's wallet refused the read.",
  [RPC_ERROR.unsupported]: "The owner's wallet does not support the read.",
  [RPC_ERROR.invalidParams]: "The owner's node refused the read.",
}

/**
 * The dApp's answer to a read that failed in the owner's wallet or node. The
 * wallet's message and data can name the wallet and the owner's key. No
 * wallet marks which data is the node's own answer, so the dApp gets only
 * the wallet's refusal code and a fixed text.
 */
function readFailure(error: unknown): RpcError {
  const wallet = error instanceof LedgerError ? error.wallet : undefined
  const code = wallet && Object.hasOwn(READ_REFUSALS, wallet.code) ? wallet.code : RPC_ERROR.internal
  return new RpcError(code, READ_REFUSALS[code] ?? "The owner's wallet could not read the ledger. Try again later.")
}

function connectionOf(session: Session): Connection {
  const account = sessionAccount(session.namespaces)
  return {
    topic: session.topic,
    dapp: peerMetadata(session.peer?.metadata),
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
  /** The ledger reads that each connection, by topic, has running. */
  private readonly reading = new Map<string, number>()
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

  /**
   * Takes the tab lock, starts WalletKit and handles what WalletKit kept from
   * before a reload. A stop() during any step ends the start after that step.
   */
  async start(): Promise<void> {
    try {
      const release = await this.deps.lockTab()
      if (!release) {
        if (!this.stopped) this.set({ status: 'other tab' })
        return
      }
      this.release = release
      if (this.stopped) return await this.shutdown()
      const kit = await this.deps.startWalletKit()
      this.kit = kit
      if (this.stopped) return await this.shutdown()
      kit.on('session_proposal', this.onProposal)
      kit.on('session_request', this.onRequest)
      kit.on('proposal_expire', this.onProposalExpire)
      kit.on('session_delete', this.onSessionDelete)
      this.set({ status: 'ready' })
      // After a reload, WalletKit still holds what arrived before. stop()
      // has already cleaned up when it comes during one of these steps.
      for (const params of kit.pendingProposals()) {
        await this.onProposal({ id: params.id, params })
        if (this.stopped) return
      }
      for (const request of kit.pendingRequests()) {
        await this.onRequest(request)
        if (this.stopped) return
      }
      this.refreshConnections()
      this.timer = setInterval(() => {
        if (typeof document === 'undefined' || document.visibilityState === 'visible') void this.tick()
      }, CHECK_MS)
      void this.tick()
    } catch (error) {
      await this.shutdown()
      if (!this.stopped) this.set({ status: 'failed', error: message(error) })
    }
  }

  async stop(): Promise<void> {
    this.stopped = true
    this.set({ status: 'stopped' })
    await this.shutdown()
  }

  /**
   * Stops the checks, detaches from WalletKit, closes it and then releases
   * the tab lock, so another tab can take over. start() and stop() share it.
   */
  private async shutdown(): Promise<void> {
    if (this.timer) clearInterval(this.timer)
    this.timer = null
    const kit = this.kit
    this.kit = null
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
    const dapp = peerMetadata((params.proposer as { metadata?: unknown } | undefined)?.metadata)
    let network: string
    try {
      network = await this.deps.walletNetwork()
    } catch (error) {
      return await this.refuseProposal(id, dapp, {
        reason: `The DecMan dApp could not read the network of the owner's wallet. ${message(error)}`,
        error: SESSION_ERROR.unsupportedChains,
      })
    }
    if (this.stopped || this.state.proposals.some((p) => p.id === id)) return
    const ask = readConnectionAsk(params.requiredNamespaces, params.optionalNamespaces, network)
    if (ask.refusal) return await this.refuseProposal(id, dapp, ask.refusal)
    const proposal: ConnectionProposal = {
      id,
      dapp,
      verified: verifyContext?.verified ?? null,
      ask,
      expiresAt: params.expiryTimestamp * 1000,
      answering: false,
    }
    this.set({ proposals: [...this.state.proposals, proposal] })
  }

  private async refuseProposal(id: number, dapp: PeerMetadata, refusal: Refusal): Promise<void> {
    await this.kit?.rejectSession(id, refusal.error).catch(() => {})
    this.deps.history.add({
      dapp,
      party: null,
      summary: 'Connection',
      status: 'connection refused',
      detail: refusal.reason,
    })
    this.set({ notice: `The DecMan dApp refused ${dapp.name}. ${refusal.reason}` })
  }

  private readonly onProposalExpire = ({ id }: { id: number }): void => {
    this.set({ proposals: this.state.proposals.filter((p) => p.id !== id) })
  }

  private dropProposal(id: number): void {
    this.set({ proposals: this.state.proposals.filter((p) => p.id !== id) })
  }

  private markAnswering(id: number, answering: boolean): void {
    this.set({ proposals: this.state.proposals.map((p) => (p.id === id ? { ...p, answering } : p)) })
  }

  /**
   * Starts the owner's answer to connection request `id`. Throws when the
   * request is gone, expired or already being answered.
   */
  private beginAnswer(id: number): ConnectionProposal {
    const proposal = this.state.proposals.find((p) => p.id === id)
    if (!proposal) throw new Error('This connection request is gone. Pair again from the dApp.')
    if (proposal.answering) throw new Error('This connection request is being answered.')
    if (Date.now() >= proposal.expiresAt) {
      this.dropProposal(id)
      throw new Error('This connection request expired. Pair again from the dApp.')
    }
    return proposal
  }

  /**
   * Ends an answer that WalletKit did not take. The request stays while
   * WalletKit still lists it, so the owner can answer again.
   */
  private answerFailed(id: number): void {
    if (this.kit?.pendingProposals().some((p) => p.id === id)) this.markAnswering(id, false)
    else this.dropProposal(id)
  }

  /**
   * Offers `party` to the dApp, on the network of the owner's wallet. The
   * wallet may have moved to another network since the request arrived.
   * Then the request is refused with 5100, because the owner's node no
   * longer serves the network that the request offers.
   */
  async approveConnection(id: number, party: string): Promise<void> {
    const kit = this.requireKit()
    const { ask, dapp } = this.beginAnswer(id)
    const namespaces = sessionNamespaces(ask, party)
    this.markAnswering(id, true)
    let network: string
    try {
      network = await this.deps.walletNetwork()
    } catch (error) {
      this.markAnswering(id, false)
      throw new Error(`The DecMan dApp could not read the network of the owner's wallet. ${message(error)}`)
    }
    if (network !== ask.chain) {
      const reason = `The owner's wallet moved from ${ask.chain} to ${echo(network)} after the request arrived. Pair again from the dApp.`
      this.dropProposal(id)
      await this.refuseProposal(id, dapp, { reason, error: SESSION_ERROR.unsupportedChains })
      throw new Error(reason)
    }
    let session: Session
    try {
      session = await kit.approveSession(id, namespaces)
    } catch (error) {
      this.answerFailed(id)
      throw error
    }
    this.dropProposal(id)
    this.deps.history.add({
      dapp: peerMetadata(session.peer?.metadata),
      party,
      summary: `Connected on ${ask.chain}`,
      status: 'connected',
      topic: session.topic,
    })
    this.refreshConnections()
  }

  async rejectConnection(id: number): Promise<void> {
    const kit = this.requireKit()
    const { dapp } = this.beginAnswer(id)
    this.markAnswering(id, true)
    try {
      await kit.rejectSession(id, SESSION_ERROR.userRejected)
    } catch (error) {
      this.answerFailed(id)
      throw error
    }
    this.dropProposal(id)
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
    const dapp = session ? peerMetadata(session.peer?.metadata) : UNKNOWN_DAPP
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
        // The status says whether the owner's wallet is still on the connection's network.
        const onNetwork =
          call.method !== METHOD.status || (await this.deps.walletNetwork().catch(() => null)) === account.chain
        const answer =
          localAnswer(call.method, account.party, account.chain, this.deps.origin, onNetwork) ??
          (await this.limitedRead(topic, call.params, account.party, account.chain))
        checkAnswerSize(answer)
        await this.respond(topic, id, { result: answer })
      } catch (error) {
        const answer = error instanceof RpcError ? error : new RpcError(RPC_ERROR.internal, message(error))
        // The history records every read answered with 4100: a read that the
        // gate refused, and a read that the owner's wallet refused, which a
        // dApp that behaves can also get.
        await refuse(answer, answer.code === RPC_ERROR.unauthorized)
      }
      return
    }
    await refuse(new RpcError(RPC_ERROR.unsupported, 'The DecMan dApp does not take transactions yet.'), true)
  }

  /** A ledger read, unless the connection already has MAX_READS_IN_FLIGHT running. */
  private async limitedRead(topic: string, params: unknown, party: string, chain: string): Promise<unknown> {
    const running = this.reading.get(topic) ?? 0
    if (running >= MAX_READS_IN_FLIGHT) {
      throw new RpcError(
        RPC_ERROR.internal,
        `The connection has ${MAX_READS_IN_FLIGHT} reads running. Wait for an answer, then try again.`,
      )
    }
    this.reading.set(topic, running + 1)
    let timer: ReturnType<typeof setTimeout> | undefined
    // A wallet that never answers would hold the read's place for good.
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        this.set({ notice: "A connected dApp's read got no answer from your wallet in time." })
        reject(new RpcError(RPC_ERROR.internal, "The owner's wallet did not answer in time. Try again later."))
      }, this.deps.readTimeoutMs ?? READ_TIMEOUT_MS)
    })
    try {
      return await Promise.race([this.ledgerRead(params, party, chain), timeout])
    } finally {
      clearTimeout(timer)
      const left = (this.reading.get(topic) ?? 1) - 1
      if (left > 0) this.reading.set(topic, left)
      else this.reading.delete(topic)
    }
  }

  private async ledgerRead(params: unknown, party: string, chain: string): Promise<unknown> {
    const read = readLedgerRequest(params, party)
    await this.requireWalletNetwork(chain)
    let node: Route
    try {
      node = await this.deps.ownerNode()
    } catch (error) {
      this.set({ notice: `A connected dApp could not read the ledger. ${message(error)}` })
      throw new RpcError(RPC_ERROR.internal, "The owner's wallet cannot read the ledger now. Try again later.")
    }
    let answer: unknown
    try {
      answer = await node(read.method, read.resource, read.body)
    } catch (error) {
      // The node's refusal of a read is the dApp's matter. Any other failure is the owner's.
      const refusedByNode = error instanceof LedgerError && error.wallet?.code === RPC_ERROR.invalidParams
      if (!refusedByNode) this.set({ notice: `A connected dApp's read failed in the owner's wallet. ${message(error)}` })
      throw readFailure(error)
    }
    // The dApp asked for at most `limit` items. The wallet got no limit, because it refuses a query.
    return read.limit !== undefined && Array.isArray(answer) ? answer.slice(0, read.limit) : answer
  }

  /**
   * Refuses a request on a connection whose network is no longer the network
   * of the owner's wallet. The wallet's node serves only the wallet's
   * current network, so the request would reach the wrong ledger. The
   * connection stays: the owner may switch the wallet back.
   */
  private async requireWalletNetwork(chain: string): Promise<void> {
    let network: string
    try {
      network = await this.deps.walletNetwork()
    } catch (error) {
      this.set({ notice: `The DecMan dApp could not read the network of the owner's wallet. ${message(error)}` })
      throw new RpcError(RPC_ERROR.internal, "The owner's wallet cannot read the ledger now. Try again later.")
    }
    if (network === chain) return
    this.set({
      notice: `A connected dApp on ${chain} sent a request, but your wallet is on ${echo(network)}. The DecMan dApp refused it. Switch your wallet back to ${chain}, or connect the dApp again.`,
    })
    throw new RpcError(RPC_ERROR.chainDisconnected, "The owner's wallet is on another network now. Try again later.")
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
