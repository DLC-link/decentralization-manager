// The DecMan dApp as the wallet of a party with several owners, toward other
// dApps over WalletConnect. The owner approves each connection. A read is
// answered at once, from the owner's node through the owner's wallet. A
// transaction waits for the owner's review, becomes a proposal that the
// owners sign, and its outcome goes back to the dApp.
import type { Route } from '../ledger'
import type { History, HistoryEntry, Reported } from './history'
import { readLedgerRequest } from './ledgerReads'
import {
  RPC_ERROR,
  RpcError,
  SESSION_ERROR,
  TX_CHANGED,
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
  proposer: TransactionProposer
  /** The owner's node, reached through the owner's wallet. */
  ownerNode: () => Promise<Route>
  history: History
  /** This dApp's origin, which canton_status reports. */
  origin: string
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))
const UNKNOWN_DAPP: PeerMetadata = { name: 'Unknown dApp', description: '', url: '', icons: [] }
const seconds = (value: number | undefined) => (value === undefined ? null : value * 1000)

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
  private state: WalletConnectState = {
    status: 'starting',
    error: null,
    notice: null,
    proposals: [],
    connections: [],
    transactions: [],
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
      kit.on('session_request_expire', this.onRequestExpire)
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
    // A transaction that this owner proposed before a reload.
    if (this.deps.history.proposed().some((e) => e.topic === topic && e.requestId === id)) return
    let transaction: TransactionRequest
    try {
      transaction = readTransactionRequest(call.params, account.party, { name: dapp.name, url: dapp.url })
    } catch (error) {
      await refuse(error instanceof RpcError ? error : new RpcError(RPC_ERROR.invalidParams, message(error)), true)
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

  private async ledgerRead(params: unknown, party: string): Promise<unknown> {
    const read = readLedgerRequest(params, party)
    try {
      const node = await this.deps.ownerNode()
      return await node(read.method, read.resource, read.body)
    } catch (error) {
      throw new RpcError(RPC_ERROR.internal, message(error))
    }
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
    const waiting = this.kit?.pendingRequests().some((r) => r.id === entry.requestId && r.topic === entry.topic)
    let reported: Reported = 'not reported'
    if (
      waiting &&
      entry.topic &&
      entry.requestId !== undefined &&
      (await this.respond(entry.topic, entry.requestId, answer))
    ) {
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
    })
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

  /** Drops expired requests, reads the connections again, and reads the outcome of each proposal. */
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
    for (const entry of this.deps.history.proposed()) {
      if (!entry.proposalId) continue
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
