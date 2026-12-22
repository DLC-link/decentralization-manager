// A shared party's Token Standard holdings and transfers. The owner's wallet
// reads the party's holdings and transfer offers. A send or an accept is a
// transaction request: the owner's node prepares the registry's choice as
// the party, and the owners sign it as any other request of the party.
// Canton Coin and other tokens differ only in their registry.
import type { LedgerCommand, RequestBody } from './checks'
import { shortUid } from './format'
import * as ledger from './ledger'
import { ownerWallet } from './onboarding'
import { acceptContext, transferFactory, type ChoiceContext } from './registry'
import type { Owner } from './session'
import { registryOf } from './settings'
import { TRANSACTION_LIFETIME_MS, partyOf, prepareAsParty, proposeTransaction } from './transactions'

export const HOLDING_INTERFACE_ID = '#splice-api-token-holding-v1:Splice.Api.Token.HoldingV1:Holding'
export const TRANSFER_INSTRUCTION_INTERFACE_ID =
  '#splice-api-token-transfer-instruction-v1:Splice.Api.Token.TransferInstructionV1:TransferInstruction'
export const TRANSFER_FACTORY_INTERFACE_ID =
  '#splice-api-token-transfer-instruction-v1:Splice.Api.Token.TransferInstructionV1:TransferFactory'

/** The application that the requests name. */
const APPLICATION = { name: 'DecMan dApp', url: null }

/**
 * How far the browser's clock may run ahead of the ledger's. Canton Coin's
 * factory refuses a request time that is not in the past, and it unlocks a
 * holding only once the ledger time reaches the lock's expiry.
 */
const CLOCK_SKEW_MS = 60_000

/** The most holdings that one transfer spends. */
const MAX_INPUT_HOLDINGS = 100

/** How long the receiver has to accept an offer after the owners' deadline. */
const OFFER_VALIDITY_MS = 24 * 60 * 60 * 1000

export type InstrumentId = { admin: string; id: string }

/**
 * One holding that the party owns. Amounts are decimal strings, never
 * numbers. `locked` is true while the holding's lock holds. `expiredLock`
 * is true for a holding whose lock has expired.
 */
export type Holding = {
  contractId: string
  instrumentId: InstrumentId
  amount: string
  locked: boolean
  expiredLock: boolean
}

/** A transfer that waits for its receiver to accept it. */
export type TransferOffer = {
  contractId: string
  sender: string
  receiver: string
  amount: string
  instrumentId: InstrumentId
  executeBefore: string
}

/** The party's total of one instrument. */
export type Balance = { instrumentId: InstrumentId; unlocked: string; locked: string; holdings: number }

/** What one read of the party's contracts may leave out. */
export type ReadGaps = {
  /** The read returned the gateway's limit, so some contracts may be missing. */
  possiblyTruncated: boolean
  /** The contracts whose view the node could not compute. The lists leave them out. */
  failedViews: number
  /** The contracts that move between synchronizers. The lists leave them out until they arrive. */
  moving: number
}

export type PartyAssets = {
  holdings: Holding[]
  balances: Balance[]
  /** Offers to the party that it can still accept. */
  incoming: TransferOffer[]
  /** Offers from the party. An expired one stays, because its sender can still withdraw it. */
  outgoing: OutgoingOffer[]
  /** What the read of the holdings may leave out. A send depends on this read alone. */
  holdingsRead: ReadGaps
  /** What the read of the transfer offers may leave out. */
  offersRead: ReadGaps
}

/** A send. `description` is the proposer's note, which the request shows after the dApp's summary. */
export type SendRequest = { instrumentId: InstrumentId; receiver: string; amount: string; description?: string }

// Daml's Decimal has 10 digits after the point. Amounts stay exact as integers of that unit.
const DECIMALS = 10
const AMOUNT = /^(\d{1,28})(?:\.(\d{1,10}))?$/u

/** An amount in units of 10^-10, or null for text that is not a non-negative decimal. */
export function parseAmount(text: string): bigint | null {
  const match = AMOUNT.exec(text)
  if (!match) return null
  return BigInt(match[1] + (match[2] ?? '').padEnd(DECIMALS, '0'))
}

/** An amount as Daml writes a decimal, without trailing zeros, for example 10.0 or 0.25. */
export function formatAmount(units: bigint): string {
  const text = units.toString().padStart(DECIMALS + 1, '0')
  const fraction = text.slice(-DECIMALS).replace(/0+$/u, '')
  return `${text.slice(0, -DECIMALS)}.${fraction || '0'}`
}

/** `text` as `formatAmount` writes it, or the text itself if it is not an amount. */
export const showAmount = (text: string) => {
  const units = parseAmount(text)
  return units === null ? text : formatAmount(units)
}

const PARTY_ID = /^\S+::1220[0-9a-f]{64}$/u

const sameInstrument = (a: InstrumentId, b: InstrumentId) => a.admin === b.admin && a.id === b.id

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null
const text = (value: unknown) => (typeof value === 'string' ? value : null)

function instrumentOf(value: unknown): InstrumentId | null {
  if (!isRecord(value)) return null
  const admin = text(value.admin)
  const id = text(value.id)
  return admin && id ? { admin, id } : null
}

const interfaceFilter = (interfaceId: string) => ({
  identifierFilter: {
    InterfaceFilter: { value: { interfaceId, includeInterfaceView: true, includeCreatedEventBlob: false } },
  },
})

/** `Module:Entity` of an interface id. The node names the interface after its package id, not its name. */
const qualifiedName = (interfaceId: string) => interfaceId.split(':').slice(-2).join(':')

type ContractView = { contractId: string; view: Record<string, unknown> }

type View = { interfaceId?: unknown; viewStatus?: { code?: unknown }; viewValue?: unknown }
type Event = { contractId?: unknown; interfaceViews?: View[] }
type Entry = {
  contractEntry?: {
    JsActiveContract?: { createdEvent?: Event }
    JsIncompleteAssigned?: { assignedEvent?: { createdEvent?: Event } }
    JsIncompleteUnassigned?: { createdEvent?: Event }
  }
} | null

/**
 * The views of `interfaceId` in an active-contracts answer, with their
 * contract ids. `failed` counts the views of the interface that the node
 * could not compute. `moving` counts the contracts of the interface that
 * are between an unassignment and its assignment, which the node cannot
 * use yet.
 */
function viewsOf(contracts: unknown[], interfaceId: string): { views: ContractView[]; failed: number; moving: number } {
  const name = qualifiedName(interfaceId)
  const ofInterface = (event: Event | undefined) =>
    Array.isArray(event?.interfaceViews)
      ? event.interfaceViews.filter((v) => typeof v.interfaceId === 'string' && qualifiedName(v.interfaceId) === name)
      : []
  const views: ContractView[] = []
  let failed = 0
  let moving = 0
  for (const entry of contracts) {
    const contractEntry = (entry as Entry)?.contractEntry
    const incomplete =
      contractEntry?.JsIncompleteAssigned?.assignedEvent?.createdEvent ??
      contractEntry?.JsIncompleteUnassigned?.createdEvent
    if (ofInterface(incomplete).length > 0) moving += 1
    const event = contractEntry?.JsActiveContract?.createdEvent
    const contractId = text(event?.contractId)
    if (!contractId) continue
    for (const v of ofInterface(event)) {
      if ((v.viewStatus?.code ?? 0) === 0 && isRecord(v.viewValue)) views.push({ contractId, view: v.viewValue })
      else failed += 1
    }
  }
  return { views, failed, moving }
}

/**
 * Whether a holding's lock still holds at `now`. The token standard's lock
 * expires at its `expiresAt`, inclusive. A lock without one holds: the dApp
 * does not read `expiresAfter`, which counts from the holding's creation.
 */
function isLocked(lock: unknown, now: Date): boolean {
  if (lock === null || lock === undefined) return false
  const expiresAt = Date.parse(text(isRecord(lock) ? lock.expiresAt : null) ?? '')
  return !(expiresAt <= now.getTime() - CLOCK_SKEW_MS)
}

function holdingOf(partyId: string, { contractId, view }: ContractView, now: Date) {
  const instrumentId = instrumentOf(view.instrumentId)
  const amount = text(view.amount)
  if (view.owner !== partyId || !instrumentId || !amount || parseAmount(amount) === null) return []
  const hasLock = view.lock !== null && view.lock !== undefined
  const locked = isLocked(view.lock, now)
  return [{ contractId, instrumentId, amount, locked, expiredLock: hasLock && !locked }]
}

function offerOf({ contractId, view }: ContractView): TransferOffer[] {
  const transfer = isRecord(view.transfer) ? view.transfer : {}
  const status = isRecord(view.status) ? view.status.tag : null
  const [sender, receiver, amount, executeBefore] = ['sender', 'receiver', 'amount', 'executeBefore'].map((key) =>
    text(transfer[key]),
  )
  const instrumentId = instrumentOf(transfer.instrumentId)
  if (status !== 'TransferPendingReceiverAcceptance' || !sender || !receiver || !amount || !executeBefore) return []
  return instrumentId ? [{ contractId, sender, receiver, amount, instrumentId, executeBefore }] : []
}

/** An offer from the party. `expired` is true once its receiver can no longer accept it. */
export type OutgoingOffer = TransferOffer & { expired: boolean }

/** Whether the ledger still runs the offer's transfer at `now`. It refuses one from `executeBefore` on. */
const isOpen = (offer: TransferOffer, now: Date) => Date.parse(offer.executeBefore) > now.getTime()

function balancesOf(holdings: Holding[]): Balance[] {
  const totals: { instrumentId: InstrumentId; unlocked: bigint; locked: bigint; holdings: number }[] = []
  for (const h of holdings) {
    let total = totals.find((t) => sameInstrument(t.instrumentId, h.instrumentId))
    if (!total) {
      total = { instrumentId: h.instrumentId, unlocked: 0n, locked: 0n, holdings: 0 }
      totals.push(total)
    }
    const units = parseAmount(h.amount) ?? 0n
    if (h.locked) total.locked += units
    else total.unlocked += units
    total.holdings += 1
  }
  return totals.map((t) => ({ ...t, unlocked: formatAmount(t.unlocked), locked: formatAmount(t.locked) }))
}

/** The views of `interfaceId` that `partyId` sees at `offset`, and what the read may leave out. */
async function readViews(
  route: ledger.Route,
  partyId: string,
  offset: number,
  interfaceId: string,
): Promise<{ views: ContractView[]; gaps: ReadGaps }> {
  const { contracts, possiblyTruncated } = await ledger.activeContracts(route, {
    activeAtOffset: offset,
    eventFormat: { filtersByParty: { [partyId]: { cumulative: [interfaceFilter(interfaceId)] } }, verbose: false },
  })
  const { views, failed, moving } = viewsOf(contracts, interfaceId)
  return { views, gaps: { possiblyTruncated, failedViews: failed, moving } }
}

/**
 * The holdings and transfer offers of `partyId`, read through the owner's
 * wallet. Each list has its own read at the same offset, so that the
 * gateway's limit on one read cannot let offers hide holdings.
 */
export async function assetsOf(owner: Owner, partyId: string, now = new Date()): Promise<PartyAssets> {
  partyOf(owner, partyId)
  const { extension } = await ownerWallet(owner, { connect: false })
  const route = ledger.throughWallet(extension)
  const offset = await ledger.ledgerEnd(route)
  const holdingsRead = await readViews(route, partyId, offset, HOLDING_INTERFACE_ID)
  const offersRead = await readViews(route, partyId, offset, TRANSFER_INSTRUCTION_INTERFACE_ID)
  const holdings = holdingsRead.views.flatMap((v) => holdingOf(partyId, v, now))
  const offers = offersRead.views.flatMap(offerOf)
  return {
    holdings,
    balances: balancesOf(holdings),
    // An expired offer cannot be accepted, so the party is not offered it.
    incoming: offers.filter((o) => o.receiver === partyId && isOpen(o, now)),
    outgoing: offers.filter((o) => o.sender === partyId).map((o) => ({ ...o, expired: !isOpen(o, now) })),
    holdingsRead: holdingsRead.gaps,
    offersRead: offersRead.gaps,
  }
}

/** What a read of the party's `list` leaves out, one sentence for each gap. */
function gapsOf(gaps: ReadGaps, list: string): string[] {
  const sentences: string[] = []
  if (gaps.possiblyTruncated) {
    sentences.push(
      `Your wallet returned the most contracts that one read allows, so some of the party's ${list} may be missing.`,
    )
  }
  if (gaps.failedViews === 1) sentences.push(`Your node could not read one of the party's ${list}, so it is missing.`)
  if (gaps.failedViews > 1) {
    sentences.push(`Your node could not read ${gaps.failedViews} of the party's ${list}, so they are missing.`)
  }
  if (gaps.moving === 1) {
    sentences.push(`One of the party's ${list} is moving between synchronizers, so it is missing.`)
  }
  if (gaps.moving > 1) {
    sentences.push(`${gaps.moving} of the party's ${list} are moving between synchronizers, so they are missing.`)
  }
  return sentences
}

/** Why a read may leave out some of the party's holdings or offers, or null if it has them all. */
export function incompleteRead({ holdingsRead, offersRead }: PartyAssets): string | null {
  const sentences = [...gapsOf(holdingsRead, 'holdings'), ...gapsOf(offersRead, 'transfer offers')]
  return sentences.length > 0 ? sentences.join(' ') : null
}

/** The registry's context as a choice's `extraArgs`. Both maps are Daml TextMaps, so never null. */
function extraArgs(choiceContextData: unknown) {
  const values = isRecord(choiceContextData) && isRecord(choiceContextData.values) ? choiceContextData.values : {}
  return { context: { values }, meta: { values: {} } }
}

/** The registry's contracts, in the prepare's shape. A contract without a synchronizer gets the party's. */
function disclosed({ disclosedContracts }: ChoiceContext, synchronizerId: string): RequestBody[] {
  return disclosedContracts.map((c) => ({
    ...(c.templateId ? { templateId: c.templateId } : {}),
    contractId: c.contractId,
    createdEventBlob: c.createdEventBlob,
    synchronizerId: c.synchronizerId || synchronizerId,
  }))
}

/**
 * An instrument in a request's description: its quoted id and its admin.
 * Any admin can name an instrument "Amulet", and any party can take the
 * hint "bob", so a description names both parties and admins with their
 * namespace. The quotes keep an id such as `Amulet of DSO::…` from passing
 * for another admin's instrument.
 */
const instrumentName = ({ id, admin }: InstrumentId) => `${JSON.stringify(id)} of ${shortUid(admin)}`

function registryFor(instrumentId: InstrumentId) {
  const registry = registryOf(instrumentId.admin)
  if (!registry) {
    throw new Error(`The dApp knows no registry for ${instrumentId.id} of ${instrumentId.admin}. Add one in Settings.`)
  }
  return registry
}

/**
 * Proposes a transfer from `partyId` to the party's owners. The registry
 * picks the factory. The transfer spends the party's largest unlocked
 * holdings of the instrument, up to `MAX_INPUT_HOLDINGS`. It spends a
 * holding whose lock has expired only when the holdings without a lock do
 * not cover the amount, because only Canton Coin is known to unlock such
 * an input. If the holdings do not cover the amount, nothing is proposed.
 * Returns the request id.
 */
export async function sendFromParty(
  owner: Owner,
  partyId: string,
  send: SendRequest,
  now = new Date(),
): Promise<string> {
  const party = partyOf(owner, partyId)
  const units = parseAmount(send.amount.trim())
  if (units === null || units === 0n) throw new Error('Enter an amount above zero, with at most 10 decimals.')
  const receiver = send.receiver.trim()
  if (!PARTY_ID.test(receiver)) throw new Error("Enter the receiver's full party id: a name, :: and the namespace.")
  if (receiver === partyId) throw new Error('The party cannot send to itself.')
  const registry = registryFor(send.instrumentId)
  const assets = await assetsOf(owner, partyId, now)
  const size = (h: Holding) => parseAmount(h.amount) ?? 0n
  const largest = (holdings: Holding[]) =>
    [...holdings].sort((a, b) => (size(b) > size(a) ? 1 : size(b) < size(a) ? -1 : 0)).slice(0, MAX_INPUT_HOLDINGS)
  const sum = (holdings: Holding[]) => holdings.reduce((total, h) => total + size(h), 0n)
  const unlocked = assets.holdings.filter((h) => !h.locked && sameInstrument(h.instrumentId, send.instrumentId))
  const neverLocked = largest(unlocked.filter((h) => !h.expiredLock))
  const inputs = sum(neverLocked) >= units ? neverLocked : largest(unlocked)
  const total = sum(inputs)
  if (total < units) {
    const { id } = send.instrumentId
    // Only a complete read of the holdings shows that the party lacks the amount.
    const incomplete = gapsOf(assets.holdingsRead, 'holdings')
    if (incomplete.length > 0) {
      throw new Error(
        `${incomplete.join(' ')} The dApp cannot tell whether the party holds ${formatAmount(units)} unlocked ${id}.`,
      )
    }
    if (inputs.length === 0) throw new Error(`The party holds no unlocked ${id}.`)
    throw new Error(
      `The unlocked ${id} that one transfer can spend adds up to ${formatAmount(total)}, less than ${formatAmount(units)}.`,
    )
  }
  const inputHoldingCids = inputs.map((h) => h.contractId)
  const transfer = {
    sender: partyId,
    receiver,
    amount: formatAmount(units),
    instrumentId: send.instrumentId,
    requestedAt: new Date(now.getTime() - CLOCK_SKEW_MS).toISOString(),
    executeBefore: new Date(now.getTime() + TRANSACTION_LIFETIME_MS + OFFER_VALIDITY_MS).toISOString(),
    inputHoldingCids,
    meta: { values: {} },
  }
  const choiceArgument = (context: unknown) => ({
    expectedAdmin: send.instrumentId.admin,
    transfer,
    extraArgs: extraArgs(context),
  })
  const factory = await transferFactory(registry, choiceArgument(null))
  const command: LedgerCommand = {
    ExerciseCommand: {
      templateId: TRANSFER_FACTORY_INTERFACE_ID,
      contractId: factory.factoryId,
      choice: 'TransferFactory_Transfer',
      choiceArgument: choiceArgument(factory.choiceContext.choiceContextData),
    },
  }
  const prepared = await prepareAsParty(
    owner,
    partyId,
    [command],
    disclosed(factory.choiceContext, party.synchronizerId),
    now,
  )
  const description = `Send ${transfer.amount} ${instrumentName(send.instrumentId)} to ${shortUid(receiver)}`
  return proposeTransaction(owner, partyId, prepared, { description, note: send.description, application: APPLICATION })
}

/** Proposes that `partyId` accepts `offer`. Returns the request id. */
export async function acceptOffer(
  owner: Owner,
  partyId: string,
  offer: TransferOffer,
  now = new Date(),
): Promise<string> {
  const party = partyOf(owner, partyId)
  if (offer.receiver !== partyId) throw new Error('This offer is not to the party.')
  if (!isOpen(offer, now)) throw new Error('This offer is past its deadline, so the ledger would refuse the accept.')
  const context = await acceptContext(registryFor(offer.instrumentId), offer.contractId)
  const command: LedgerCommand = {
    ExerciseCommand: {
      templateId: TRANSFER_INSTRUCTION_INTERFACE_ID,
      contractId: offer.contractId,
      choice: 'TransferInstruction_Accept',
      choiceArgument: { extraArgs: extraArgs(context.choiceContextData) },
    },
  }
  // The owners must run the accept before the offer expires, so the request closes then.
  const disclosedContracts = disclosed(context, party.synchronizerId)
  const runBefore = new Date(offer.executeBefore)
  const prepared = await prepareAsParty(owner, partyId, [command], disclosedContracts, now, runBefore)
  const description = `Accept ${showAmount(offer.amount)} ${instrumentName(offer.instrumentId)} from ${shortUid(offer.sender)}`
  return proposeTransaction(owner, partyId, prepared, { description, application: APPLICATION })
}
