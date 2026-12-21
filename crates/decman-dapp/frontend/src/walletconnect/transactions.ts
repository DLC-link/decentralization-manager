// A transaction that a connected dApp asks the party to submit. The owners
// review it, the transaction path turns it into a proposal that they sign,
// and its outcome goes back to the dApp. `TransactionProposer` is the one
// place where this module meets the transaction path.
import { RPC_ERROR, RpcError, echo } from './protocol'

/** A transaction that a connected dApp asks the party to submit, as the owners review it. */
export type TransactionRequest = {
  /** The party with several owners that acts. */
  party: string
  /** The dApp's command id. The outcome names it. */
  commandId: string
  /** CIP-103 commands, each in the JSON Ledger API's shape. */
  commands: Record<string, unknown>[]
  disclosedContracts: Record<string, unknown>[]
  synchronizerId?: string
  packageIdSelectionPreference: string[]
  /** The dApp that asks, as WalletConnect names it. */
  dapp: { name: string; url: string }
}

/** How a proposal ended. Every outcome but `executed` means the ledger did not run the transaction. */
export type TransactionOutcome =
  | { status: 'executed'; updateId: string; completionOffset: number }
  | { status: 'rejected' | 'withdrawn' | 'expired'; detail?: string }
  | { status: 'failed'; detail: string }

/**
 * Turns a dApp's transaction into a proposal that the owners sign. The
 * transaction path implements it for one owner.
 */
export interface TransactionProposer {
  /** Why this proposer creates no proposals, or undefined when it creates them. The pages show it. */
  readonly unavailable?: string
  /** Creates the proposal. Resolves with its request id once the proposal is on the ledger. */
  propose(request: TransactionRequest): Promise<string>
  /** The proposal's outcome, or null while the owners have not finished. */
  outcome(requestId: string): Promise<TransactionOutcome | null>
}

const NOT_WIRED_REASON = 'This build of the DecMan dApp cannot propose dApp transactions yet.'

/** Stands in until the transaction path is wired in. It proposes nothing. */
export const NOT_WIRED: TransactionProposer = {
  unavailable: NOT_WIRED_REASON,
  propose: () => Promise.reject(new Error(NOT_WIRED_REASON)),
  outcome: () => Promise.resolve(null),
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const COMMAND_KINDS = ['CreateCommand', 'ExerciseCommand', 'CreateAndExerciseCommand', 'ExerciseByKeyCommand'] as const

const invalid = (message: string) => new RpcError(RPC_ERROR.invalidParams, message)

function strings(value: unknown, field: string): string[] {
  if (value === undefined) return []
  if (!Array.isArray(value) || !value.every((v) => typeof v === 'string'))
    throw invalid(`${field} must be a list of strings.`)
  return value
}

/** Throws unless each party is `party`. A connected dApp acts and reads only as the connected party. */
function onlyParty(parties: string[], party: string, field: string): void {
  const others = parties.filter((p) => p !== party)
  if (others.length > 0) {
    throw new RpcError(RPC_ERROR.unauthorized, `${field} may name only the connected party, not ${echo(others.join(', '))}.`)
  }
}

/**
 * Checks the params of a transaction request from a dApp connected as
 * `party`: a CIP-103 prepare request. Throws the dApp's error. A request
 * without a command id gets `defaultCommandId`. The caller derives it from
 * the request, so a request that arrives again gets the same id.
 */
export function readTransactionRequest(
  params: unknown,
  party: string,
  dapp: TransactionRequest['dapp'],
  defaultCommandId: string,
): TransactionRequest {
  if (!isRecord(params)) throw invalid('The transaction request needs an object of params.')
  const { commandId, commands, actAs, readAs, disclosedContracts, synchronizerId, packageIdSelectionPreference } =
    params
  if (!Array.isArray(commands) || commands.length === 0)
    throw invalid('The transaction request needs at least one command.')
  for (const command of commands) {
    const kinds = isRecord(command) ? Object.keys(command) : []
    if (kinds.length !== 1 || !COMMAND_KINDS.some((kind) => kind === kinds[0]) || !isRecord(command[kinds[0]])) {
      throw invalid(`Each command must be exactly one of ${COMMAND_KINDS.join(', ')}.`)
    }
  }
  onlyParty(strings(actAs, 'actAs'), party, 'actAs')
  // readAs widens what the node reads with the owner's rights. The party alone needs none.
  onlyParty(strings(readAs, 'readAs'), party, 'readAs')
  if (disclosedContracts !== undefined && !(Array.isArray(disclosedContracts) && disclosedContracts.every(isRecord))) {
    throw invalid('disclosedContracts must be a list of objects.')
  }
  if (commandId !== undefined && (typeof commandId !== 'string' || commandId.length === 0)) {
    throw invalid('commandId must be a non-empty string.')
  }
  if (synchronizerId !== undefined && typeof synchronizerId !== 'string')
    throw invalid('synchronizerId must be a string.')
  return {
    party,
    commandId: commandId ?? defaultCommandId,
    commands: commands as Record<string, unknown>[],
    disclosedContracts: (disclosedContracts as Record<string, unknown>[] | undefined) ?? [],
    ...(synchronizerId === undefined ? {} : { synchronizerId }),
    packageIdSelectionPreference: strings(packageIdSelectionPreference, 'packageIdSelectionPreference'),
    dapp,
  }
}

/** One command, as the owners review it. */
export type CommandSummary = {
  kind: 'Create' | 'Exercise' | 'Create and exercise' | 'Exercise by key'
  templateId: string
  choice?: string
  contractId?: string
  /** The create arguments, the choice argument or both, as the dApp sent them. */
  arguments: Record<string, unknown>
}

const KIND_NAMES = {
  CreateCommand: 'Create',
  ExerciseCommand: 'Exercise',
  CreateAndExerciseCommand: 'Create and exercise',
  ExerciseByKeyCommand: 'Exercise by key',
} as const

const text = (value: unknown) => (typeof value === 'string' ? value : undefined)

export function summarizeCommand(command: Record<string, unknown>): CommandSummary {
  const [key, body] = Object.entries(command)[0] as [keyof typeof KIND_NAMES, Record<string, unknown>]
  const { templateId, choice, contractId, ...rest } = body
  return {
    kind: KIND_NAMES[key],
    templateId: text(templateId) ?? '(no template id)',
    ...(text(choice) === undefined ? {} : { choice: text(choice) }),
    ...(text(contractId) === undefined ? {} : { contractId: text(contractId) }),
    arguments: rest,
  }
}

/** One line for the request lists and the history, such as `Exercise Transfer on Splice.Amulet:Amulet`. */
export function commandsLine(commands: Record<string, unknown>[]): string {
  const first = summarizeCommand(commands[0])
  const template = first.templateId.split(':').slice(-2).join(':')
  const line = first.choice ? `${first.kind} ${first.choice} on ${template}` : `${first.kind} ${template}`
  return commands.length > 1 ? `${line} and ${commands.length - 1} more` : line
}
