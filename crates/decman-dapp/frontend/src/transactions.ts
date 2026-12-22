// Transactions of a shared party. An owner's node prepares the transaction
// with the party as its only acting party. Each owner signs it in their own
// wallet, which decodes the transaction and computes its hash. The
// signatures collect on a SigningRequest contract. Once the party's signing
// threshold is met, an owner's node runs the transaction with them, and that
// owner marks the request executed.
//
// `prepareAsParty`, `proposeTransaction` and `transactionOutcome` are the
// entry points for other code that asks the party to act.
import {
  createTransactionProposalCommand,
  executeTransactionRequest,
  isValidSignature,
  prepareTransactionRequest,
  proposalChoiceCommand,
  type Application,
  type LedgerCommand,
  type PreparedTransaction,
  type RequestBody,
} from './checks'
import * as ledger from './ledger'
import { isComplete, ownerWallet, proposalsOf, refusedIn, selectAccountText, send } from './onboarding'
import {
  currentLogin,
  getSnapshot,
  setExecution,
  type Login,
  type Proposal,
  type TransactionRequest,
} from './proposalStore'
import { walletFailure, type Owner } from './session'
import {
  PREPARED_TRANSACTION_MESSAGE_TYPE,
  WALLET_ERROR,
  WalletExtensionError,
  signPreparedTransaction,
} from './walletExtension'

/**
 * How long the owners have to sign and run a transaction. The node prepares
 * it with this max record time, and the request's deadline is that time. A
 * Canton Coin transfer also needs its mining round to stay open, which on
 * most networks is shorter.
 */
export const TRANSACTION_LIFETIME_MS = 60 * 60 * 1000

/** What became of a transaction request, as far as this tab knows. */
export type TransactionOutcome =
  /** Owners are signing. `signed` counts the signatures that verify. */
  | { state: 'signing'; signed: number; threshold: number }
  /** Enough owners signed. An owner can run the transaction. */
  | { state: 'ready' }
  /** This tab ran the transaction. `marked` says whether the request records it. */
  | { state: 'executed'; updateId: string; marked: boolean }
  /** The deadline passed before the transaction ran. Only Close is left, even if enough owners signed. */
  | { state: 'expired' }
  /**
   * The request is not on the ledger for this tab. Another owner ran,
   * withdrew, rejected or closed it, or the id is unknown.
   */
  | { state: 'gone' }

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

/** The complete creation proposal of `partyId`, of which `owner` is an owner. */
export function partyOf(owner: Owner, partyId: string): Proposal {
  const party = proposalsOf(getSnapshot().proposals, owner).find((p) => p.plan.partyId === partyId && isComplete(p))
  if (!party) throw new Error(`You own no party ${partyId} that the dApp knows.`)
  return party
}

/** The parties that `owner` owns: the complete creation proposals. */
export function partiesOf(owner: Owner): Proposal[] {
  return proposalsOf(getSnapshot().proposals, owner).filter(isComplete)
}

/** The transaction requests of the parties that `owner` owns. */
export function transactionsOf(owner: Owner): TransactionRequest[] {
  return getSnapshot().transactions.filter((t) => t.party.plan.owners.some((o) => o.publicKey === owner.publicKey))
}

/** The public keys of the owners whose signature on the hash verifies. */
export function verifiedSigners(request: TransactionRequest): Set<string> {
  const owners = request.party.plan.owners.map((o) => o.publicKey)
  return new Set(
    request.signatures
      .filter((s) => owners.includes(s.publicKey))
      .filter((s) => isValidSignature(s.publicKey, request.hash, s.signature))
      .map((s) => s.publicKey),
  )
}

/** Enough owner signatures verify to run the transaction. */
export function isReady(request: TransactionRequest): boolean {
  return verifiedSigners(request).size >= request.signingThreshold
}

export function isPastDeadline(request: TransactionRequest): boolean {
  return Date.parse(request.deadline) <= Date.now()
}

export function hasSignedTransaction(request: TransactionRequest, owner: Owner): boolean {
  return request.signatures.some((s) => s.signer === owner.partyId)
}

/** What became of the request with `requestId`, as far as this tab knows. */
export function transactionOutcome(requestId: string): TransactionOutcome {
  const { executions, transactions } = getSnapshot()
  const execution = executions[requestId]
  if (execution) return { state: 'executed', updateId: execution.updateId, marked: execution.marked }
  const request = transactions.find((t) => t.requestId === requestId)
  if (!request) return { state: 'gone' }
  // The deadline is the transaction's max record time, so the node refuses it after that.
  if (isPastDeadline(request)) return { state: 'expired' }
  if (isReady(request)) return { state: 'ready' }
  return { state: 'signing', signed: verifiedSigners(request).size, threshold: request.signingThreshold }
}

/**
 * Asks the owner's node to prepare `commands` as the party alone, with
 * scheme V3 and a max record time `TRANSACTION_LIFETIME_MS` from now.
 * `runBefore` brings the max record time forward, for a transaction that
 * the ledger refuses after that time. The request's deadline is the max
 * record time. `disclosedContracts` are contracts that the party cannot
 * see, such as a registry's, in the JSON Ledger API's shape.
 */
export async function prepareAsParty(
  owner: Owner,
  partyId: string,
  commands: LedgerCommand[],
  disclosedContracts: RequestBody[] = [],
  now = new Date(),
  runBefore?: Date,
): Promise<PreparedTransaction> {
  partyOf(owner, partyId)
  const { extension } = await ownerWallet(owner, { connect: true })
  const lifetimeEnd = now.getTime() + TRANSACTION_LIFETIME_MS
  const request = prepareTransactionRequest({
    partyId,
    commandId: `decman-dapp-${crypto.randomUUID()}`,
    commands,
    disclosedContracts,
    maxRecordTime: new Date(Math.min(lifetimeEnd, runBefore?.getTime() ?? lifetimeEnd)).toISOString(),
  })
  const answer = (await ledger.prepareSubmission(
    ledger.throughWallet(extension),
    request,
  )) as Partial<PreparedTransaction>
  const { preparedTransaction, preparedTransactionHash, hashingSchemeVersion } = answer
  if (
    typeof preparedTransaction !== 'string' ||
    typeof preparedTransactionHash !== 'string' ||
    typeof hashingSchemeVersion !== 'string'
  ) {
    throw new Error('The node did not return a prepared transaction.')
  }
  return { preparedTransaction, preparedTransactionHash, hashingSchemeVersion }
}

/**
 * The owner's signature on the transaction's hash, as hex. The wallet
 * computes the hash from the bytes. A signature that does not verify
 * against the node's hash means that the two disagree, and nobody can use it.
 */
async function transactionSignature(owner: Owner, prepared: PreparedTransaction, hashHex: string): Promise<string> {
  const { providerName } = owner
  const unsupported = `${providerName} cannot sign a shared party's transaction. It must support the ${PREPARED_TRANSACTION_MESSAGE_TYPE} message type.`
  const { extension, supportedMessageTypes } = await ownerWallet(owner, { connect: true })
  if (!supportedMessageTypes.includes(PREPARED_TRANSACTION_MESSAGE_TYPE)) throw new Error(unsupported)
  let signature: string
  try {
    signature = await signPreparedTransaction(extension, prepared.preparedTransaction, prepared.hashingSchemeVersion)
  } catch (error) {
    if (error instanceof WalletExtensionError && error.code === WALLET_ERROR.unsupported) throw new Error(unsupported)
    throw new Error(walletFailure(error, providerName, `You refused to sign in ${providerName}.`))
  }
  if (!isValidSignature(owner.publicKey, hashHex, signature)) {
    throw new Error(
      `The signature from ${providerName} does not match the node's hash of this transaction. Either the wallet used another key, or the node sent a wrong hash. ${selectAccountText(owner)}`,
    )
  }
  return signature
}

const hexOfBase64 = (text: string) =>
  Array.from(atob(text), (c) => c.charCodeAt(0).toString(16).padStart(2, '0')).join('')

/**
 * A request's summary and the proposer's note. The request keeps both in
 * its one description: the summary on the first line, and the note after
 * it.
 */
export type RequestText = { summary: string | null; note: string | null }

/** The description that keeps `summary` on one line, and `note` after it. */
function descriptionOf(summary: string | undefined, note: string | undefined): string | undefined {
  const line = summary?.replace(/\s+/g, ' ').trim()
  const text = note?.trim()
  if (!text) return line
  if (!line) throw new Error('A note needs a summary of the transaction to follow.')
  return `${line}\n${text}`
}

/** The summary and the note of a request's description. */
export function requestText(description: string | null): RequestText {
  if (description === null) return { summary: null, note: null }
  const end = description.indexOf('\n')
  if (end < 0) return { summary: description, note: null }
  return { summary: description.slice(0, end).trim(), note: description.slice(end + 1).trim() || null }
}

/**
 * Signs a prepared transaction of `partyId` as `owner` and creates the
 * request for the other owners. Returns the request id. The request shows
 * `description` as its summary, and the proposer's `note` after it, so a
 * note never takes the summary's place.
 */
export async function proposeTransaction(
  owner: Owner,
  partyId: string,
  prepared: PreparedTransaction,
  { description, note, application }: { description?: string; note?: string; application?: Application } = {},
): Promise<string> {
  const details = { description: descriptionOf(description, note), application }
  const party = partyOf(owner, partyId)
  const signature = await transactionSignature(owner, prepared, hexOfBase64(prepared.preparedTransactionHash))
  const command = createTransactionProposalCommand({
    party: party.proposal,
    requester: owner.partyId,
    prepared,
    signature,
    ...details,
  })
  try {
    await send(owner, command)
  } catch (error) {
    throw new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
  }
  const { requestId } = (command.CreateCommand as { createArguments: { requestId: string } }).createArguments
  return requestId
}

/** Refuses a choice that the owner cannot make on the request any more. */
function checkOpen(request: TransactionRequest, owner: Owner): void {
  if (!request.party.plan.owners.some((o) => o.publicKey === owner.publicKey)) {
    throw new Error('You are not an owner of this party.')
  }
  if (request.completedBy !== null) throw new Error('Enough owners have signed, so the request is no longer open.')
  if (isPastDeadline(request)) throw new Error('The deadline has passed. Only Close is left.')
  if (hasSignedTransaction(request, owner)) throw new Error('You have already signed.')
}

async function exercise(owner: Owner, contractId: string, choice: Parameters<typeof proposalChoiceCommand>[1]) {
  try {
    await send(owner, proposalChoiceCommand(contractId, choice))
  } catch (error) {
    throw new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
  }
}

/**
 * Signs the transaction in the owner's wallet and adds the signature to the
 * request. If another owner's signature recreated the contract first, the
 * same signature goes to the new contract, once, without a second prompt.
 */
export async function signTransaction(request: TransactionRequest, owner: Owner): Promise<void> {
  checkOpen(request, owner)
  const signature = await transactionSignature(owner, request.prepared, request.hash)
  const choice = { choice: 'sign', signer: owner.partyId, publicKey: owner.publicKey, signature } as const
  try {
    await send(owner, proposalChoiceCommand(request.contractId, choice))
  } catch (error) {
    const fail = () => new Error(walletFailure(error, owner.providerName, refusedIn(owner)))
    if (error instanceof WalletExtensionError && error.code === WALLET_ERROR.userRejected) throw fail()
    const now = getSnapshot().transactions.find((t) => t.requestId === request.requestId)
    if (!now || now.contractId === request.contractId) throw fail()
    if (hasSignedTransaction(now, owner)) return
    checkOpen(now, owner)
    await exercise(owner, now.contractId, choice)
  }
}

/** An owner who has not signed declines. The request ends once the threshold is out of reach. */
export async function rejectTransaction(request: TransactionRequest, owner: Owner): Promise<void> {
  checkOpen(request, owner)
  await exercise(owner, request.contractId, { choice: 'reject', signer: owner.partyId })
}

/** The requester ends the request before enough owners have signed. */
export async function withdrawTransaction(request: TransactionRequest, owner: Owner): Promise<void> {
  if (request.requester !== owner.partyId) throw new Error('Only the owner who proposed it can withdraw it.')
  if (request.completedBy !== null) throw new Error('Enough owners have signed, so it can no longer be withdrawn.')
  await exercise(owner, request.contractId, { choice: 'withdraw', actor: owner.partyId })
}

/** Any owner ends a request whose deadline passed. */
export async function closeTransaction(request: TransactionRequest, owner: Owner): Promise<void> {
  if (!isPastDeadline(request)) throw new Error('Only a request past its deadline can be closed.')
  await exercise(owner, request.contractId, { choice: 'close', signer: owner.partyId })
}

const ranAs = ({ partyId, description }: TransactionRequest) => ({ partyId, description })

/**
 * Records on the request that its transaction ran, which archives the
 * request. The tab keeps the run only while the login `from` lasts.
 */
export async function markExecuted(
  request: TransactionRequest,
  owner: Owner,
  updateId: string,
  from: Login = currentLogin(),
): Promise<void> {
  await exercise(owner, request.contractId, { choice: 'markExecuted', actor: owner.partyId, updateId })
  setExecution(request.requestId, { ...ranAs(request), updateId, marked: true }, from)
}

// Requests that this tab runs now, so that two clicks do not run one twice.
const executing = new Set<string>()

/**
 * Why a run failed. Only a refusal by the node, or by the wallet in front of
 * it, shows that the transaction did not run. Any other failure can come
 * after the node committed it, such as a lost answer or one without an
 * update id.
 */
function executeFailure(error: unknown): Error {
  if (error instanceof ledger.LedgerError && error.isRefusal) {
    return new Error(`Your node refused to run the transaction. ${message(error)}`)
  }
  return new Error(
    `Your node did not confirm the transaction, so it may have run. Check the party's holdings and its ledger history on your node before you run or propose it again. ${message(error)}`,
  )
}

/**
 * Runs the transaction on the owner's node with every owner signature that
 * verifies, then asks the owner to mark the request executed. Returns the
 * update id. If the owner refuses the mark, the transaction has still run,
 * and `markExecuted` can record it later.
 */
export async function executeTransaction(request: TransactionRequest, owner: Owner): Promise<string> {
  const known = getSnapshot().executions[request.requestId]
  if (known) return known.updateId
  if (isPastDeadline(request)) {
    throw new Error('The deadline has passed, so the node would refuse it. Only Close is left.')
  }
  if (!isReady(request)) throw new Error('Not enough owners have signed yet.')
  if (executing.has(request.requestId)) throw new Error('This tab is running the transaction already.')
  executing.add(request.requestId)
  const from = currentLogin()
  let updateId: string
  try {
    const body = executeTransactionRequest(request.createArgument, request.party.proposal, crypto.randomUUID())
    const { extension } = await ownerWallet(owner, { connect: true })
    try {
      ;({ updateId } = await ledger.executeAndWait(ledger.throughWallet(extension), body))
    } catch (error) {
      throw executeFailure(error)
    }
    setExecution(request.requestId, { ...ranAs(request), updateId, marked: false }, from)
  } finally {
    executing.delete(request.requestId)
  }
  try {
    await markExecuted(request, owner, updateId, from)
  } catch (error) {
    throw new Error(
      `The transaction ran, with update id ${updateId}. Recording it on the request failed: ${message(error)}`,
    )
  }
  return updateId
}
