// The DecMan dApp as the wallet of a party with several owners, toward other
// dApps over WalletConnect. The owner approves each connection. A read is
// answered at once, from the owner's node through the owner's wallet. A
// transaction waits for the owner's review, becomes a proposal that the
// owners sign, and its outcome goes back to the dApp.
import { LedgerError, type Route } from '../ledger'
import type { History, HistoryEntry, Reported } from './history'
import { readLedgerRequest } from './ledgerReads'
import {
  RPC_ERROR,
  RpcError,
  echo,
  METHOD,
  SESSION_ERROR,
  TX_CHANGED,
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
import {
  commandsLine,
  readTransactionRequest,
  type TransactionOutcome,
  type TransactionProposer,
  type TransactionRequest,
} from './transactions'
import type {
  JsonRpcAnswer,
  PeerMetadata,
  Session,
  SessionProposal,
  SessionRequest,
  VerifyContext,
  WalletKitPort,
} from './walletKit'

/**
 * How often, while the tab is visible, the dApp drops expired requests, reads
 * the connections again and checks the proposals of dApp transactions.
 */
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

/** A transaction that waits for the owner's review. */
export type PendingTransaction = {
  id: number
  topic: string
  chain: string
  method: string
  request: TransactionRequest
  /** In milliseconds, or null when the dApp set no expiry. */
  expiresAt: number | null
  proposing: boolean
}

export type WalletConnectState = {
  status: 'starting' | 'ready' | 'other tab' | 'failed' | 'stopped'
  error: string | null
  /** What the owner should know about a connection that the DecMan dApp refused by itself. */
  notice: string | null
  proposals: ConnectionProposal[]
  connections: Connection[]
  transactions: PendingTransaction[]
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
  proposer: TransactionProposer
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
const seconds = (value: number | undefined) => (value === undefined ? null : value * 1000)

/**
 * The command id of a transaction request that names none. It comes from the
 * request, so a request that arrives again gets the same id. It holds only a
 * short part of the session topic.
 */
const commandIdOf = (topic: string, requestId: number) => `decman-dapp-wc-${topic.slice(0, 8)}-${requestId}`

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

const NOT_EXECUTED = {
  rejected: 'An owner rejected the transaction.',
  withdrawn: 'The owner who proposed the transaction withdrew it.',
  expired: 'The owners did not sign the transaction before its deadline.',
} as const

/** The answer that tells the dApp a proposal's outcome. */
export function outcomeAnswer(
  commandId: string,
  outcome: TransactionOutcome,
): { result: unknown } | { error: RpcError } {
  switch (outcome.status) {
    case 'executed': {
      const { updateId, completionOffset } = outcome
      return { result: { status: 'executed', commandId, payload: { updateId, completionOffset } } }
    }
    case 'failed':
      return {
        error: new RpcError(RPC_ERROR.internal, `The ledger did not execute the transaction: ${outcome.detail}`),
      }
    default: {
      const text = [NOT_EXECUTED[outcome.status], outcome.detail].filter(Boolean).join(' ')
      return { error: new RpcError(RPC_ERROR.userRejected, text) }
    }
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
    transactions: [],
  }
  private readonly listeners = new Set<() => void>()
  /** Why this dApp cannot propose dApp transactions, or null when it can. */
  readonly cannotPropose: string | null

  constructor(deps: Dependencies) {
    this.deps = deps
    this.cannotPropose = deps.proposer.unavailable ?? null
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
      kit.on('session_request_expire', this.onRequestExpire)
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
      kit.off('session_request_expire', this.onRequestExpire)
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
    this.ended(topic, connection, 'You ended the connection.')
  }

  private readonly onSessionDelete = ({ topic }: { topic: string }): void => {
    this.ended(
      topic,
      this.state.connections.find((c) => c.topic === topic),
      'The dApp ended the connection.',
    )
  }

  /** Records an ended connection. Its transactions that wait for review end with it. */
  private ended(topic: string, connection: Connection | undefined, detail: string): void {
    for (const tx of this.state.transactions.filter((t) => t.topic === topic)) {
      this.dropTransaction(tx, 'The connection ended before your review.')
    }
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
    // A transaction that this owner proposed, for example before a reload.
    // It waits for the owners, or the dApp has not received its outcome.
    // It is never offered for review again.
    const proposed = this.deps.history.forRequest(topic, id)
    if (proposed) {
      if (proposed.status !== 'proposed') await this.deliver(proposed)
      return
    }
    let transaction: TransactionRequest
    try {
      const { name, url } = dapp
      transaction = readTransactionRequest(call.params, account.party, { name, url }, commandIdOf(topic, id))
    } catch (error) {
      await refuse(error instanceof RpcError ? error : new RpcError(RPC_ERROR.invalidParams, message(error)), true)
      return
    }
    // A wallet that cannot say its network now is asked again at the approval.
    const network = await this.deps.walletNetwork().catch(() => null)
    if (network !== null && network !== account.chain) {
      await refuse(this.wrongNetwork(account.chain, network), true)
      return
    }
    const pending: PendingTransaction = {
      id,
      topic,
      chain: account.chain,
      method: call.method,
      request: transaction,
      expiresAt: seconds(call.expiryTimestamp),
      proposing: false,
    }
    this.set({ transactions: [...this.state.transactions, pending] })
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
    if (network !== chain) throw this.wrongNetwork(chain, network)
  }

  /** Tells the owner that a request came on a network that the wallet left, and returns the dApp's answer. */
  private wrongNetwork(chain: string, network: string): RpcError {
    this.set({
      notice: `A connected dApp on ${chain} sent a request, but your wallet is on ${echo(network)}. The DecMan dApp refused it. Switch your wallet back to ${chain}, or connect the dApp again.`,
    })
    return new RpcError(RPC_ERROR.chainDisconnected, "The owner's wallet is on another network now. Try again later.")
  }

  private readonly onRequestExpire = ({ id }: { id: number }): void => {
    const tx = this.state.transactions.find((t) => t.id === id)
    if (tx && !tx.proposing) this.dropTransaction(tx, 'The request expired before your review.')
  }

  private dropTransaction(tx: PendingTransaction, detail: string): void {
    this.set({ transactions: this.state.transactions.filter((t) => t.id !== tx.id) })
    const { request } = tx
    this.deps.history.add({
      dapp: request.dapp,
      party: request.party,
      method: tx.method,
      summary: commandsLine(request.commands),
      status: 'expired',
      detail,
      commandId: request.commandId,
    })
  }

  private markProposing(id: number, proposing: boolean): void {
    this.set({ transactions: this.state.transactions.map((t) => (t.id === id ? { ...t, proposing } : t)) })
  }

  /** Turns a reviewed transaction into a proposal for the owners. */
  async approveTransaction(id: number): Promise<void> {
    const tx = this.state.transactions.find((t) => t.id === id)
    if (!tx || tx.proposing) return
    if (tx.expiresAt !== null && Date.now() >= tx.expiresAt) {
      this.dropTransaction(tx, 'The request expired before your review.')
      throw new Error('This request expired. The dApp no longer waits for it, so nothing was proposed.')
    }
    this.markProposing(id, true)
    let network: string
    try {
      network = await this.deps.walletNetwork()
    } catch (error) {
      this.markProposing(id, false)
      throw new Error(`The DecMan dApp could not read the network of your wallet. ${message(error)}`)
    }
    // The connection can end, or the request expire, while the wallet answers.
    if (!this.state.transactions.some((t) => t.id === id)) {
      throw new Error('The connection ended during your review. Nothing was proposed.')
    }
    const waits = this.kit?.pendingRequests().some((r) => r.id === id && r.topic === tx.topic) ?? false
    if (!waits || (tx.expiresAt !== null && Date.now() >= tx.expiresAt)) {
      this.dropTransaction(tx, 'The request expired during your review.')
      throw new Error('This request expired. The dApp no longer waits for it, so nothing was proposed.')
    }
    if (network !== tx.chain) {
      // The proposal would go to the node of another network.
      this.set({ transactions: this.state.transactions.filter((t) => t.id !== id) })
      const refusal = this.wrongNetwork(tx.chain, network)
      await this.respond(tx.topic, tx.id, { error: refusal })
      this.deps.history.add({
        dapp: tx.request.dapp,
        party: tx.request.party,
        method: tx.method,
        summary: commandsLine(tx.request.commands),
        status: 'refused',
        detail: refusal.message,
        commandId: tx.request.commandId,
      })
      throw new Error(
        `Your wallet is on ${echo(network)}, but this connection is on ${tx.chain}. Nothing was proposed, and the dApp got a refusal.`,
      )
    }
    let proposalId: string
    try {
      proposalId = await this.deps.proposer.propose(tx.request)
    } catch (error) {
      this.markProposing(id, false)
      throw error
    }
    this.set({ transactions: this.state.transactions.filter((t) => t.id !== id) })
    const { request } = tx
    const entry = this.deps.history.add({
      dapp: request.dapp,
      party: request.party,
      method: tx.method,
      summary: commandsLine(request.commands),
      status: 'proposed',
      topic: tx.topic,
      chain: tx.chain,
      requestId: tx.id,
      commandId: request.commandId,
      proposalId,
    })
    await this.emitTx(entry, { status: 'pending', commandId: request.commandId })
  }

  async rejectTransaction(id: number): Promise<void> {
    const tx = this.state.transactions.find((t) => t.id === id)
    if (!tx) return
    if (tx.proposing) {
      throw new Error('This transaction is being proposed to the owners, so you can no longer reject it here.')
    }
    this.set({ transactions: this.state.transactions.filter((t) => t.id !== id) })
    await this.respond(tx.topic, tx.id, {
      error: new RpcError(RPC_ERROR.userRejected, 'The owner rejected the transaction.'),
    })
    const { request } = tx
    this.deps.history.add({
      dapp: request.dapp,
      party: request.party,
      method: tx.method,
      summary: commandsLine(request.commands),
      status: 'rejected',
      detail: 'You rejected it.',
      commandId: request.commandId,
    })
  }

  // ---- Outcomes --------------------------------------------------------------

  /** Sends a txChanged event, if the connection still exists. */
  private async emitTx(entry: HistoryEntry, data: object): Promise<boolean> {
    const kit = this.kit
    if (!kit || !entry.topic || !entry.chain || !kit.sessions().some((s) => s.topic === entry.topic)) return false
    try {
      await kit.emitEvent(entry.topic, entry.chain, TX_CHANGED, data)
      return true
    } catch {
      return false
    }
  }

  /**
   * Reports a proposal's outcome. The dApp gets the answer to its request if
   * it still waits. WalletConnect requests expire after minutes, and owners
   * may sign over days. A dApp that stopped waiting gets a txChanged event.
   */
  private async finish(entry: HistoryEntry, outcome: TransactionOutcome): Promise<void> {
    const commandId = entry.commandId ?? ''
    const answer = outcomeAnswer(commandId, outcome)
    const { topic, requestId } = entry
    const waiting = this.isWaiting(entry)
    let reported: Reported = 'not reported'
    if (waiting && topic !== undefined && requestId !== undefined && (await this.respond(topic, requestId, answer))) {
      reported = 'answer'
    } else if (
      await this.emitTx(entry, 'result' in answer ? (answer.result as object) : { status: 'failed', commandId })
    ) {
      reported = 'event'
    }
    const executed = outcome.status === 'executed'
    this.deps.history.update(entry.id, {
      status: executed ? 'executed' : outcome.status === 'failed' ? 'failed' : 'not executed',
      ...(executed ? { updateId: outcome.updateId } : { detail: 'error' in answer ? answer.error.message : undefined }),
      reported,
      outcome,
      // WalletKit still holds the request. A later check or a reload answers it.
      answerDue: waiting && reported !== 'answer',
    })
  }

  /** Whether WalletKit still holds the request of a proposed transaction. */
  private isWaiting(entry: HistoryEntry): boolean {
    return !!this.kit?.pendingRequests().some((r) => r.id === entry.requestId && r.topic === entry.topic)
  }

  /**
   * Answers a settled transaction's request again, while WalletKit holds it.
   * Once WalletKit no longer holds it, the answer is no longer due.
   */
  private async deliver(entry: HistoryEntry): Promise<void> {
    const { topic, requestId, outcome } = entry
    if (topic === undefined || requestId === undefined || !outcome) return
    if (!this.isWaiting(entry)) {
      if (entry.answerDue) this.deps.history.update(entry.id, { answerDue: false })
      return
    }
    if (await this.respond(topic, requestId, outcomeAnswer(entry.commandId ?? '', outcome))) {
      this.deps.history.update(entry.id, { reported: 'answer', answerDue: false })
    } else if (!entry.answerDue) {
      this.deps.history.update(entry.id, { answerDue: true })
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

  /**
   * Drops expired requests, reads the connections again, answers requests
   * whose answer is due, and reads the outcome of each proposal.
   */
  private async check(): Promise<void> {
    if (!this.kit) return
    const now = Date.now()
    for (const tx of this.state.transactions) {
      if (!tx.proposing && tx.expiresAt !== null && now >= tx.expiresAt)
        this.dropTransaction(tx, 'The request expired before your review.')
    }
    const proposals = this.state.proposals.filter((p) => now < p.expiresAt)
    if (proposals.length !== this.state.proposals.length) this.set({ proposals })
    this.refreshConnections()
    for (const entry of this.deps.history.answersDue()) await this.deliver(entry)
    const proposed = this.deps.history.proposed()
    // An outcome comes from the node of the owner's wallet, which serves only the wallet's network.
    const network = proposed.length > 0 ? await this.deps.walletNetwork().catch(() => null) : null
    for (const entry of proposed) {
      if (!entry.proposalId || entry.chain !== network) continue
      // A failed read gets another try at the next check.
      const outcome = await this.deps.proposer.outcome(entry.proposalId).catch(() => null)
      if (outcome) await this.finish(entry, outcome)
    }
  }

  /** Checks now, after any check that is running. */
  async poll(): Promise<void> {
    await this.checking
    await this.tick()
  }
}
