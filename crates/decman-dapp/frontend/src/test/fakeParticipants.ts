// Participants on one synchronizer for the tests. Each answers the JSON
// Ledger API calls that the dApp makes, as Canton does. A party becomes local
// on its hosts once every host has consented and an owner's participant has
// received the owners' signatures. The participants share one ledger of
// SigningRequest contracts, which keeps the template's rules.
import { toHex } from '../format'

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

const REQUEST_TEMPLATE = '#canton-signature-request:Signing.Request:SigningRequest'

// The template's types in the JSON Ledger API encoding: an Int is a string,
// None is null, and a variant is its tag and value.
type PublicKey = { fingerprint: string; format: string; keyData: string; keySpec: string }
type Signer = { key: PublicKey; party: string | null; participantId: string | null; name: string | null }
type Signature = { format: string; bytes: string; signedBy: string; signingAlgorithmSpec: string }
type SignatureEntry = { signature: Signature; addedBy: string }
type ThresholdRule = { threshold: string; requiredKeys: string[] }
type HostingParticipant = { participantId: string; permission: string; role: string }
type CreatePartyPayload = {
  partyHint: string
  namespaceThreshold: string
  signingThreshold: string
  participantThreshold: string
  hosting: HostingParticipant[]
  topologyTransactions: { transaction: string; hash: string }[]
  multiHash: string
}
type SubmitTransactionPayload = { preparedTransaction: string; preparedTransactionHash: string }

export type RequestArguments = {
  requester: string
  requestId: string
  signers: Signer[]
  supervisor: string | null
  partyId: string
  synchronizerId: string
  description: string | null
  payload: { tag: 'CreateParty'; value: CreatePartyPayload } | { tag: 'SubmitTransaction'; value: SubmitTransactionPayload }
  completionRule: ThresholdRule
  deadline: string
  signatures: SignatureEntry[]
  rejectedKeys: string[]
  completedBy: string | null
}

type ChoiceArgument = { actor?: string; newSignatures?: Signature[]; additionalSignatures?: Signature[] }

type Command = {
  CreateCommand?: { templateId: string; createArguments: RequestArguments }
  ExerciseCommand?: { templateId: string; contractId: string; choice: string; choiceArgument: ChoiceArgument }
}

function ensure(condition: unknown, message: string): asserts condition {
  if (!condition) throw new LedgerRefusal(400, { code: 'DAML_FAILURE', cause: message })
}

const unique = (values: string[]) => new Set(values).size === values.length
const inRange = (low: number, high: number, value: number) => value >= low && value <= high
const sorted = (values: string[]) => [...values].sort()
const equal = (a: string[], b: string[]) => a.length === b.length && a.every((value, i) => value === b[i])

/** The requester, the signers' parties and the supervisor: they see the request and act on it. */
function stakeholders(r: RequestArguments): string[] {
  return [r.requester, ...signerParties(r), ...(r.supervisor === null ? [] : [r.supervisor])]
}

const signerParties = (r: RequestArguments) => r.signers.flatMap((s) => (s.party === null ? [] : [s.party]))
const signedKeys = (r: RequestArguments) => r.signatures.map((e) => e.signature.signedBy)
const signerWithKey = (r: RequestArguments, key: string) => r.signers.find((s) => s.key.fingerprint === key)

function thresholdMet(rule: ThresholdRule, signed: string[]): boolean {
  return signed.length >= Number(rule.threshold) && rule.requiredKeys.every((k) => signed.includes(k))
}

function thresholdReachable(signers: Signer[], rule: ThresholdRule, rejected: string[]): boolean {
  const left = signers.filter((s) => !rejected.includes(s.key.fingerprint)).length
  return left >= Number(rule.threshold) && rule.requiredKeys.every((k) => !rejected.includes(k))
}

const validSignature = (s: Signature) => s.bytes !== '' && s.format !== '' && s.signingAlgorithmSpec !== ''

/** The ledger time is the test's clock. */
const ledgerTimeBefore = (deadline: string) => Date.now() < Date.parse(deadline)

/** The rules that a request breaks, as `invariantViolations` lists them. */
function invariantViolations(r: RequestArguments): string[] {
  const keys = r.signers.map((s) => s.key.fingerprint)
  const parties = signerParties(r)
  const n = r.signers.length
  const signed = signedKeys(r)
  const threshold = Number(r.completionRule.threshold)
  const { requiredKeys } = r.completionRule
  const thresholdInRange = inRange(1, n, threshold)
  const met = thresholdMet(r.completionRule, signed)
  const validSigner = (s: Signer) =>
    Object.values(s.key).every((field) => field !== '') && s.participantId !== '' && s.name !== ''
  const completionConsistent =
    r.completedBy === null ? !met : met && r.signatures.some((e) => e.addedBy === r.completedBy)
  const checks: [boolean, string][] = [
    [n >= 2, 'A request needs at least two signers.'],
    [unique(keys), 'Signer keys must be distinct.'],
    [unique(parties), 'Signer parties must be distinct.'],
    [r.signers.every(validSigner), 'Every signer needs a complete key, and optional fields must not be empty.'],
    [
      r.signers.every((s) => s.participantId === null || s.party !== null),
      'A signer with a participant needs a party, to see the signatures it is given.',
    ],
    [r.requestId !== '', 'The request id must not be empty.'],
    [r.partyId !== '', 'The party id must not be empty.'],
    [r.synchronizerId !== '', 'The synchronizer id must not be empty.'],
    [r.description !== '', 'A description must not be empty.'],
    [thresholdInRange, 'The threshold must be between 1 and the number of signers.'],
    [unique(requiredKeys) && requiredKeys.every((k) => keys.includes(k)), 'Required signers must be distinct signers.'],
    [requiredKeys.length <= threshold, 'The threshold must count every required signer.'],
    [signed.every((k) => keys.includes(k)), "Every signature must be made with a signer's key."],
    [unique(signed), 'A signer signs at most once.'],
    [r.signatures.every((e) => validSignature(e.signature)), 'Every signature needs its bytes, format and algorithm.'],
    [
      r.signatures.every((e) => stakeholders(r).includes(e.addedBy)),
      'Only the requester, a signer or the supervisor can add a signature.',
    ],
    [r.supervisor !== r.requester, 'The supervisor cannot be the requester.'],
    [parties.every((p) => r.supervisor !== p), 'The supervisor cannot be a signer.'],
    [r.rejectedKeys.every((k) => (signerWithKey(r, k)?.party ?? null) !== null), 'Only signers with a party can reject.'],
    [unique(r.rejectedKeys), 'A signer rejects at most once.'],
    [r.rejectedKeys.every((k) => !signed.includes(k)), 'A signer cannot both sign and reject.'],
    [
      !thresholdInRange || thresholdReachable(r.signers, r.completionRule, r.rejectedKeys),
      'The threshold must still be reachable.',
    ],
    [
      completionConsistent,
      'completedBy must be set exactly when the threshold is met, to a party that added a signature.',
    ],
    ...(r.payload.tag === 'CreateParty' ? createPartyChecks(r, r.payload.value) : []),
  ]
  return checks.filter(([ok]) => !ok).map(([, message]) => message)
}

function createPartyChecks(r: RequestArguments, p: CreatePartyPayload): [boolean, string][] {
  const n = r.signers.length
  const parts = r.partyId.split('::')
  const [hint, namespace] = parts
  const validPartyId =
    parts.length === 2 && hint === p.partyHint && hint !== '' && namespace !== '' && !namespace.includes(':')
  const ownerParticipants = sorted([...new Set(r.signers.flatMap((s) => (s.participantId === null ? [] : [s.participantId])))])
  const hostIds = p.hosting.map((h) => h.participantId)
  const ownerHosts = p.hosting.filter((h) => h.role === 'OwnerParticipant').map((h) => h.participantId)
  const confirming = p.hosting.filter((h) => h.permission === 'Confirmation').length
  return [
    [
      Number(r.completionRule.threshold) === n && r.completionRule.requiredKeys.length === 0,
      "Creating a party needs every owner's signature.",
    ],
    [
      validPartyId,
      'The party id must be the party hint, `::` and a namespace, with no other `::` and no `:` in the namespace.',
    ],
    [inRange(1, n, Number(p.namespaceThreshold)), 'The namespace threshold must be between 1 and the number of owners.'],
    [inRange(1, n, Number(p.signingThreshold)), 'The signing threshold must be between 1 and the number of owners.'],
    [
      inRange(1, confirming, Number(p.participantThreshold)),
      'The participant threshold must be between 1 and the number of confirming participants.',
    ],
    [hostIds.every((h) => h !== '') && unique(hostIds), 'Hosting participants must be distinct and not empty.'],
    [
      equal(sorted(ownerHosts), ownerParticipants),
      "Every owner's participant, and only those, must host as an owner participant.",
    ],
    [ownerHosts.length > 0, "At least one owner's participant must host the party, to receive the allocation."],
    [p.topologyTransactions.length > 0, 'The topology transactions must not be empty.'],
    [
      p.topologyTransactions.every((t) => t.transaction !== '' && t.hash !== ''),
      'Every topology transaction needs its bytes and hash.',
    ],
    [unique(p.topologyTransactions.map((t) => t.hash)), 'Topology transactions must be distinct.'],
    [p.multiHash !== '', 'The multi-hash must not be empty.'],
  ]
}

/** The rules for signatures about to be recorded, as `requireNewSignatures` checks them. */
function requireNewSignatures(r: RequestArguments, signatures: Signature[]): void {
  const keys = signatures.map((s) => s.signedBy)
  ensure(signatures.every(validSignature), 'Every signature needs its bytes, format and algorithm.')
  ensure(unique(keys), 'The signatures must be made with distinct keys.')
  ensure(
    keys.every((k) => signerWithKey(r, k)),
    "The signature was not made with a signer's key.",
  )
  ensure(keys.every((k) => !signedKeys(r).includes(k)), 'The signer has already signed.')
  ensure(keys.every((k) => !r.rejectedKeys.includes(k)), 'The signer has already rejected.')
}

/**
 * The SigningRequest contracts, with the template's rules. Every stakeholder
 * sees a contract. The ledger time is the test's clock.
 */
export class FakeLedger {
  offset = 0
  readonly contracts: { contractId: string; createdAt: string; argument: RequestArguments }[] = []
  private created = 0

  /** Runs one command as `party` and moves the ledger end. */
  submit(party: string, command: unknown): void {
    const { CreateCommand: create, ExerciseCommand: exercise } = command as Command
    if (create) {
      ensure(create.templateId === REQUEST_TEMPLATE, 'Unknown template.')
      ensure(create.createArguments.requester === party, 'The requester, the only signatory, must submit.')
      this.check(create.createArguments)
      this.add(create.createArguments)
    } else {
      ensure(exercise?.templateId === REQUEST_TEMPLATE, 'Unknown command.')
      const index = this.contracts.findIndex(
        (c) => c.contractId === exercise.contractId && stakeholders(c.argument).includes(party),
      )
      if (index < 0) throw new LedgerRefusal(404, { code: 'CONTRACT_NOT_FOUND', cause: 'Contract could not be found.' })
      const next = this.exercise(this.contracts[index].argument, exercise.choice, party, exercise.choiceArgument)
      // A successor that breaks the rules fails the whole transaction.
      if (next) this.check(next)
      this.contracts.splice(index, 1)
      if (next) this.add(next)
    }
    this.offset += 1
  }

  /** Gives a contract a new id, as when another signer's choice recreates it. */
  recreate(contractId: string): void {
    const index = this.contracts.findIndex((c) => c.contractId === contractId)
    this.add(this.contracts.splice(index, 1)[0].argument)
    this.offset += 1
  }

  /** The active-contracts answer for `party`, in the JSON Ledger API's shape. */
  activeContracts(party: string): unknown[] {
    return this.contracts
      .filter(({ argument }) => stakeholders(argument).includes(party))
      .map(({ contractId, createdAt, argument }) => ({
        workflowId: '',
        contractEntry: {
          JsActiveContract: {
            createdEvent: { contractId, createdAt, createArgument: structuredClone(argument) },
            synchronizerId: '',
            reassignmentCounter: 0,
          },
        },
      }))
  }

  /** The template's `ensure`. */
  private check(argument: RequestArguments): void {
    const violations = invariantViolations(argument)
    ensure(violations.length === 0, `The request breaks these rules:\n${violations.join('\n')}`)
  }

  private add(argument: RequestArguments): void {
    this.created += 1
    const contractId = `00${this.created.toString(16).padStart(8, '0')}`
    this.contracts.push({ contractId, createdAt: new Date().toISOString(), argument: structuredClone(argument) })
  }

  /** The request that the choice creates, or null when it only archives. */
  private exercise(
    r: RequestArguments,
    choice: string,
    party: string,
    { actor = '', newSignatures = [], additionalSignatures = [] }: ChoiceArgument,
  ): RequestArguments | null {
    ensure(party === actor, 'The submitter is not the controller.')
    const isStakeholder = stakeholders(r).includes(actor)
    if (choice === 'AddSignatures') {
      ensure(isStakeholder, 'Only the requester, a signer or the supervisor can add a signature.')
      ensure(r.completedBy === null, 'The request is already completed.')
      ensure(newSignatures.length > 0, 'There is no signature to add.')
      requireNewSignatures(r, newSignatures)
      ensure(ledgerTimeBefore(r.deadline), "The request's deadline has passed.")
      const signatures = [...r.signatures, ...newSignatures.map((signature) => ({ signature, addedBy: actor }))]
      const completes = thresholdMet(
        r.completionRule,
        signatures.map((e) => e.signature.signedBy),
      )
      return { ...r, signatures, completedBy: completes ? actor : null }
    }
    if (choice === 'Reject') {
      const signer = r.signers.find((s) => s.party === actor)
      ensure(signer, 'The party is not a signer of this request.')
      const key = signer.key.fingerprint
      ensure(r.completedBy === null, 'The request is already completed.')
      ensure(!signedKeys(r).includes(key), 'The signer has already signed.')
      ensure(!r.rejectedKeys.includes(key), 'The signer has already rejected.')
      ensure(ledgerTimeBefore(r.deadline), "The request's deadline has passed.")
      const rejectedKeys = [...r.rejectedKeys, key]
      return thresholdReachable(r.signers, r.completionRule, rejectedKeys) ? { ...r, rejectedKeys } : null
    }
    if (choice === 'Withdraw') {
      ensure(actor === r.requester, 'Only the requester can withdraw the request.')
      ensure(r.completedBy === null, 'A completed request cannot be withdrawn.')
      return null
    }
    if (choice === 'MarkExecuted') {
      ensure(isStakeholder, 'Only the requester, a signer or the supervisor can mark the request executed.')
      ensure(
        r.payload.tag === 'SubmitTransaction',
        'Only a SubmitTransaction request is executed; a CreateParty request is allocated.',
      )
      requireNewSignatures(r, additionalSignatures)
      const keys = [...signedKeys(r), ...additionalSignatures.map((s) => s.signedBy)]
      ensure(thresholdMet(r.completionRule, keys), 'The signatures do not meet the threshold rule.')
      return null
    }
    ensure(choice === 'Close', 'Unknown choice.')
    ensure(isStakeholder, 'Only the requester, a signer or the supervisor can close the request.')
    if (!ledgerTimeBefore(r.deadline)) return null
    ensure(
      r.completedBy === null || r.payload.tag !== 'SubmitTransaction',
      'Before its deadline, a completed SubmitTransaction request is ended with MarkExecuted.',
    )
    ensure(
      r.completedBy === null,
      'Before its deadline, a completed CreateParty request is the record of the party and cannot be closed.',
    )
    ensure(false, 'An incomplete request can only be closed from its deadline on.')
  }
}

export class FakeNetwork {
  readonly synchronizerId = `global-domain::1220${'ab'.repeat(32)}`
  readonly ledger = new FakeLedger()
  /** Each shared party's signing keys, raw, and how many must sign, as its topology lists them. */
  readonly signing = new Map<string, { keys: Uint8Array<ArrayBuffer>[]; threshold: number }>()
  /** The participants that host each shared party, as its topology lists them. */
  readonly hosting = new Map<string, string[]>()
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

  /** Whether `partyId`'s topology lists the key as one of its signing keys. */
  listsKey(partyId: string, publicKeyHex: string): boolean {
    return this.signing.get(partyId)?.keys.some((key) => toHex(key) === publicKeyHex) ?? false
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
    if (method === 'GET' && path === '/v2/state/ledger-end') return { offset: this.network.ledger.offset }
    if (method === 'POST' && path === '/v2/state/active-contracts') {
      const filters = (body as { eventFormat: { filtersByParty: object } }).eventFormat.filtersByParty
      return Object.keys(filters).flatMap((party) => this.network.ledger.activeContracts(party))
    }
    if (method === 'POST' && path === '/v2/updates') return []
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
