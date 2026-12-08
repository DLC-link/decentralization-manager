// Typed wrappers around the Rust in `decman-dapp`, compiled to WebAssembly.
// Every party id, topology transaction, hash, signature check and Ledger API
// body in the app comes from here, so it matches what the server and Canton
// compute.
import init, {
  activeProposalsRequest as activeProposalsRequestJson,
  allocateRefusal as allocateRefusalJson,
  allocationRequests as allocationRequestsJson,
  createProposalCommand as createProposalCommandJson,
  generateTopologyRequest as generateTopologyRequestJson,
  isPartyId,
  onboardingTransactions as onboardingTransactionsJson,
  parseProposalContract as parseProposalContractJson,
  partyHostedLocally as partyHostedLocallyJson,
  planParty as planPartyJson,
  proposalChoiceCommand as proposalChoiceCommandJson,
  publicKeyNamespace,
  topologyVersionOfGenerated as topologyVersionOfGeneratedJson,
  verifySignature,
} from './wasm/decman_dapp'

export { isPartyId, publicKeyNamespace }

export async function loadChecks(): Promise<void> {
  await init()
}

export type ProposedOwner = { partyId: string; publicKey: string; participant: string }

export type PartyProposal = {
  partyHint: string
  owners: ProposedOwner[]
  signingThreshold: number
  namespaceThreshold: number
  confirmationThreshold: number
  covalidators: string[]
}

export type PlannedOwner = { partyId: string; namespace: string; publicKey: string; participant: string }

export type PartyPlan = {
  partyId: string
  namespace: string
  owners: PlannedOwner[]
  hosts: string[]
  signingThreshold: number
  namespaceThreshold: number
  confirmationThreshold: number
}

export type OnboardingTransaction = { mapping: string; hash: string; transaction: string }

export type Onboarding = { transactions: OnboardingTransaction[]; combinedHash: string }

export type OwnerSignature = { publicKey: string; signature: string }

/** A JSON Ledger API request body. */
export type RequestBody = Record<string, unknown>

/** The two `POST /v2/parties/external/allocate` bodies. */
export type AllocationRequests = { hostingApproval: RequestBody; allocate: RequestBody }

/** Why a participant refused an allocate body. */
export type AllocateRefusal = 'partyExists' | 'namespaceConflict' | 'other'

/** A JSON Ledger API v2 command, as the wallet's prepareExecute takes it. */
export type LedgerCommand = Record<string, unknown>

/** A party proposal that its initiator creates on the ledger, signed by the initiator. */
export type NewProposal = {
  proposal: PartyProposal
  topologyVersion: number
  synchronizerId: string
  initiator: string
  signature: string
}

/**
 * A choice on a proposal contract. Each signer is an owner's party, and the
 * actor of a withdrawal is the proposer's. A signature comes with the
 * signer's public key, whose fingerprint the contract names it by.
 */
export type ProposalChoice =
  | { choice: 'sign'; signer: string; publicKey: string; signature: string }
  | { choice: 'reject'; signer: string }
  | { choice: 'withdraw'; actor: string }
  | { choice: 'close'; signer: string }

/** One owner's signature on the combined hash, as the browser reads it from the contract. */
export type ProposalSignature = { signer: string; publicKey: string; signature: string }

/** A proposal contract that the browser rebuilt from its parameters. The owners come in signer order. */
export type ProposalContract = {
  initiator: string
  proposal: PartyProposal
  synchronizerId: string
  topologyVersion: number
  deadline: string
  signatures: ProposalSignature[]
  rejections: string[]
  completedBy: string | null
}

/** How long a proposal stays open on the ledger. */
const PROPOSAL_LIFETIME_MS = 7 * 24 * 60 * 60 * 1000

/** Checks the proposal. Throws an Error with a message for the form. */
export function planParty(proposal: PartyProposal): PartyPlan {
  return JSON.parse(planPartyJson(JSON.stringify(proposal))) as PartyPlan
}

export function tryPlanParty(proposal: PartyProposal): { plan: PartyPlan } | { error: string } {
  try {
    return { plan: planParty(proposal) }
  } catch (error) {
    return { error: error instanceof Error ? error.message : String(error) }
  }
}

/** The transactions that create the party, in topology format 30 or 31. */
export function onboardingTransactions(proposal: PartyProposal, topologyVersion: number): Onboarding {
  return JSON.parse(onboardingTransactionsJson(JSON.stringify(proposal), topologyVersion)) as Onboarding
}

/** Throws unless every owner signed the combined hash. */
export function allocationRequests(
  proposal: PartyProposal,
  topologyVersion: number,
  synchronizerId: string,
  signatures: OwnerSignature[],
): AllocationRequests {
  return JSON.parse(
    allocationRequestsJson(JSON.stringify(proposal), topologyVersion, synchronizerId, JSON.stringify(signatures)),
  ) as AllocationRequests
}

export function generateTopologyRequest(synchronizerId: string, publicKey: string): RequestBody {
  return JSON.parse(generateTopologyRequestJson(synchronizerId, publicKey)) as RequestBody
}

/** The topology format, 30 or 31, of a generate-topology answer. */
export function topologyVersionOfGenerated(response: unknown): number {
  return topologyVersionOfGeneratedJson(JSON.stringify(response))
}

export function allocateRefusal(answer: unknown, partyId: string): AllocateRefusal {
  return allocateRefusalJson(JSON.stringify(answer ?? null), partyId) as AllocateRefusal
}

export function partyHostedLocally(response: unknown, partyId: string): boolean {
  return partyHostedLocallyJson(JSON.stringify(response), partyId)
}

/** The command that creates the proposal contract. It closes 7 days after `now`. */
export function createProposalCommand(proposal: NewProposal, now = new Date()): LedgerCommand {
  const deadline = new Date(now.getTime() + PROPOSAL_LIFETIME_MS).toISOString()
  return JSON.parse(createProposalCommandJson(JSON.stringify({ ...proposal, deadline }))) as LedgerCommand
}

export function proposalChoiceCommand(contractId: string, choice: ProposalChoice): LedgerCommand {
  return JSON.parse(proposalChoiceCommandJson(contractId, JSON.stringify(choice))) as LedgerCommand
}

/** The active-contracts body that lists the proposals `party`, the wallet's own party, sees at `offset`. */
export function activeProposalsRequest(party: string, offset: number): RequestBody {
  return JSON.parse(activeProposalsRequestJson(party, BigInt(offset))) as RequestBody
}

/** Throws unless the contract's payload is the transactions that its parameters build. */
export function parseProposalContract(createArgument: unknown): ProposalContract {
  return JSON.parse(parseProposalContractJson(JSON.stringify(createArgument))) as ProposalContract
}

/** Malformed input counts as an invalid signature. */
export function isValidSignature(publicKey: string, digest: string, signature: string): boolean {
  try {
    return verifySignature(publicKey, digest, signature)
  } catch {
    return false
  }
}
