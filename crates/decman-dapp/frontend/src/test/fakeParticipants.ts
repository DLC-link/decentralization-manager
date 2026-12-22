// Participants on one synchronizer for the tests. Each answers the JSON
// Ledger API calls that the dApp makes, as Canton does. A party becomes local
// on its hosts once every host has consented and an owner's participant has
// received the owners' signatures. The participants share one ledger of
// SigningRequest contracts, which keeps the template's rules. A shared party
// runs a prepared transaction once enough of its keys have signed.
import { publicKeyNamespace } from '../checks'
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
type SubmitTransactionPayload = {
  preparedTransaction: string
  preparedTransactionHash: string
  hashingSchemeVersion: string
  preparationTime: string
  maxRecordTime: string | null
  application: { name: string; url: string | null } | null
}

export type RequestArguments = {
  requester: string
  requestId: string
  signers: Signer[]
  supervisor: string | null
  partyId: string
  synchronizerId: string
  description: string | null
  payload:
    { tag: 'CreateParty'; value: CreatePartyPayload } | { tag: 'SubmitTransaction'; value: SubmitTransactionPayload }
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
    [
      r.rejectedKeys.every((k) => (signerWithKey(r, k)?.party ?? null) !== null),
      'Only signers with a party can reject.',
    ],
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
    ...(r.payload.tag === 'CreateParty'
      ? createPartyChecks(r, r.payload.value)
      : submitTransactionChecks(r, r.payload.value)),
  ]
  return checks.filter(([ok]) => !ok).map(([, message]) => message)
}

function createPartyChecks(r: RequestArguments, p: CreatePartyPayload): [boolean, string][] {
  const n = r.signers.length
  const parts = r.partyId.split('::')
  const [hint, namespace] = parts
  const validPartyId =
    parts.length === 2 && hint === p.partyHint && hint !== '' && namespace !== '' && !namespace.includes(':')
  const ownerParticipants = sorted([
    ...new Set(r.signers.flatMap((s) => (s.participantId === null ? [] : [s.participantId]))),
  ])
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
    [
      inRange(1, n, Number(p.namespaceThreshold)),
      'The namespace threshold must be between 1 and the number of owners.',
    ],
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

function submitTransactionChecks(r: RequestArguments, p: SubmitTransactionPayload): [boolean, string][] {
  const deadline = Date.parse(r.deadline)
  return [
    [p.preparedTransaction !== '', 'The prepared transaction must not be empty.'],
    [p.preparedTransactionHash !== '', 'The prepared transaction hash must not be empty.'],
    [p.hashingSchemeVersion !== '', 'The hashing scheme version must not be empty.'],
    [deadline > Date.parse(p.preparationTime), 'The deadline must be after the preparation time.'],
    [
      p.maxRecordTime === null || deadline <= Date.parse(p.maxRecordTime),
      'The deadline must not be after the maximum record time.',
    ],
    [
      p.application === null || (p.application.name !== '' && p.application.url !== ''),
      'The requesting application needs a name, and a URL, if given, must not be empty.',
    ],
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
  ensure(
    keys.every((k) => !signedKeys(r).includes(k)),
    'The signer has already signed.',
  )
  ensure(
    keys.every((k) => !r.rejectedKeys.includes(k)),
    'The signer has already rejected.',
  )
}

/**
 * The SigningRequest contracts, with the template's rules. Every stakeholder
 * sees a contract. The ledger time is the test's clock.
 */
export class FakeLedger {
  offset = 0
  readonly contracts: { contractId: string; createdAt: string; argument: RequestArguments }[] = []
  /** Holdings and transfer offers. Only interface filters select them. */
  readonly tokens: TokenContract[] = []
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

const toBase64 = (bytes: Uint8Array) => btoa(String.fromCharCode(...bytes))
const fromBase64 = (text: string) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0))

function varint(value: bigint): number[] {
  const bytes: number[] = []
  let rest = value
  while (rest >= 0x80n) {
    bytes.push(Number(rest & 0x7fn) | 0x80)
    rest >>= 7n
  }
  return [...bytes, Number(rest)]
}

const fieldOf = (number: number, bytes: ArrayLike<number>) => [
  ...varint(BigInt((number << 3) | 2)),
  ...varint(BigInt(bytes.length)),
  ...Array.from(bytes),
]
const varintField = (number: number, value: bigint) => [...varint(BigInt(number << 3)), ...varint(value)]
const utf8 = (text: string) => new TextEncoder().encode(text)
const micros = (time: Date) => BigInt(time.getTime()) * 1000n

/** A `PreparedTransaction` protobuf with only the metadata that the dApp reads. */
export function preparedTransactionBytes(m: {
  actAs: string[]
  commandId: string
  synchronizerId: string
  preparationTime: Date
  maxRecordTime?: Date
}): Uint8Array<ArrayBuffer> {
  const submitter = [...m.actAs.flatMap((party) => fieldOf(1, utf8(party))), ...fieldOf(2, utf8(m.commandId))]
  const metadata = [
    ...fieldOf(2, submitter),
    ...fieldOf(3, utf8(m.synchronizerId)),
    ...varintField(6, micros(m.preparationTime)),
    ...(m.maxRecordTime ? varintField(11, micros(m.maxRecordTime)) : []),
  ]
  return Uint8Array.from(fieldOf(2, metadata))
}

/** Stands in for Canton's transaction hash. The fake wallet computes the same from the bytes. */
export async function standInHash(bytes: Uint8Array<ArrayBuffer>): Promise<Uint8Array<ArrayBuffer>> {
  return new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))
}

async function verifies(publicKey: Uint8Array<ArrayBuffer>, message: Uint8Array<ArrayBuffer>, signature: string) {
  const key = await crypto.subtle.importKey('raw', publicKey, { name: 'Ed25519' }, false, ['verify'])
  return crypto.subtle.verify({ name: 'Ed25519' }, key, fromBase64(signature), message)
}

/** A transaction that a participant prepared, by its base64 bytes. */
type Prepared = { party: string; hash: Uint8Array<ArrayBuffer>; commands: unknown[]; disclosedContracts: unknown[] }

/**
 * A contract that implements a Token Standard interface, as a registry
 * creates it. The node names the interface after its package id.
 */
export type TokenContract = {
  contractId: string
  interfaceId: string
  view: unknown
  stakeholders: string[]
  /** Why the node cannot compute the view, if it cannot. */
  viewError?: string
  /** The step of a move between synchronizers that the contract waits in, if it moves. */
  moving?: 'unassigned' | 'assigned'
}

export class FakeNetwork {
  readonly synchronizerId = `global-domain::1220${'ab'.repeat(32)}`
  readonly ledger = new FakeLedger()
  /** Each shared party's signing keys, raw, and how many must sign, as its topology lists them. */
  readonly signing = new Map<string, { keys: Uint8Array<ArrayBuffer>[]; threshold: number }>()
  /** The participants that host each shared party, as its topology lists them. */
  readonly hosting = new Map<string, string[]>()
  readonly prepared = new Map<string, Prepared>()
  /** The transactions that ran, in order, with the key fingerprints that signed. */
  readonly executions: {
    preparedTransaction: string
    party: string
    commands: unknown[]
    signedBy: string[]
    updateId: string
  }[] = []
  /** Makes the next prepares return another hash than the transaction's, like a faulty node. */
  wrongHash = false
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

/**
 * What goes wrong with an execute answer after the ledger committed the
 * transaction: a gateway loses the answer, or the answer has no update id.
 */
export type ExecuteFault = 'answer lost' | 'no update id'

export class FakeParticipant {
  readonly network: FakeNetwork
  readonly participantId: string
  /** Every call, in the order the participant received them. */
  readonly requests: { method: string; path: string; body?: unknown }[] = []
  /** Error answers for the next allocations, used up in order. */
  readonly allocateRefusals: LedgerRefusal[] = []
  /** Faults for the next executions that run, used up in order. */
  readonly executeFaults: ExecuteFault[] = []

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
      type Filter = { identifierFilter?: { InterfaceFilter?: { value: { interfaceId: string } } } }
      const filters = (body as { eventFormat: { filtersByParty: Record<string, { cumulative?: Filter[] }> } })
        .eventFormat.filtersByParty
      return Object.entries(filters).flatMap(([party, filter]) => {
        const interfaces = (filter.cumulative ?? []).flatMap((f) => f.identifierFilter?.InterfaceFilter?.value ?? [])
        if (interfaces.length === 0) return this.network.ledger.activeContracts(party)
        return this.tokensOf(
          party,
          interfaces.map((i) => i.interfaceId),
        )
      })
    }
    if (method === 'POST' && path === '/v2/updates') return []
    if (method === 'POST' && path === '/v2/interactive-submission/prepare') return this.prepare(body)
    if (method === 'POST' && path === '/v2/interactive-submission/executeAndWait') return this.execute(body)
    if (method === 'GET' && path.startsWith('/v2/parties/')) {
      const party = decodeURIComponent(path.slice('/v2/parties/'.length))
      return { partyDetails: this.network.isLocal(this.participantId, party) ? [{ party, isLocal: true }] : [] }
    }
    throw new LedgerRefusal(404, { code: 'NOT_FOUND', cause: `No route for ${method} ${path}.` })
  }

  /** The token contracts that `party` sees through `interfaceIds`, which name packages by name. */
  private tokensOf(party: string, interfaceIds: string[]): unknown[] {
    const named = (id: string) => id.split(':').slice(-2).join(':')
    return this.network.ledger.tokens
      .filter((t) => t.stakeholders.includes(party) && interfaceIds.some((id) => named(id) === named(t.interfaceId)))
      .map(({ contractId, interfaceId, view, viewError, moving }) => {
        const createdEvent = {
          contractId,
          interfaceViews: [
            viewError === undefined
              ? { interfaceId, viewStatus: { code: 0, message: '', details: [] }, viewValue: view }
              : { interfaceId, viewStatus: { code: 13, message: viewError, details: [] } },
          ],
        }
        const source = this.network.synchronizerId
        const target = `other-domain::1220${'0b'.repeat(32)}`
        const reassignment = { source, target, reassignmentId: '1', submitter: party, reassignmentCounter: 1 }
        const contractEntry =
          moving === 'unassigned'
            ? { JsIncompleteUnassigned: { createdEvent, unassignedEvent: { ...reassignment, contractId } } }
            : moving === 'assigned'
              ? { JsIncompleteAssigned: { assignedEvent: { ...reassignment, createdEvent } } }
              : { JsActiveContract: { createdEvent, synchronizerId: source, reassignmentCounter: 0 } }
        return { workflowId: '', contractEntry }
      })
  }

  private async prepare(body: unknown): Promise<unknown> {
    const b = body as {
      actAs: string[]
      commandId: string
      commands: unknown[]
      disclosedContracts?: unknown[]
      maxRecordTime?: string
      hashingSchemeVersion?: string
    }
    const [party] = b.actAs
    if (b.actAs.length !== 1 || !this.network.signing.has(party)) {
      throw new LedgerRefusal(400, {
        code: 'INVALID_ARGUMENT',
        cause: `${b.actAs.join(', ')} is not a party that this fake runs.`,
      })
    }
    const bytes = preparedTransactionBytes({
      actAs: b.actAs,
      commandId: b.commandId,
      synchronizerId: this.network.synchronizerId,
      preparationTime: new Date(),
      maxRecordTime: b.maxRecordTime === undefined ? undefined : new Date(b.maxRecordTime),
    })
    const hash = await standInHash(bytes)
    const preparedTransaction = toBase64(bytes)
    this.network.prepared.set(preparedTransaction, {
      party,
      hash,
      commands: b.commands,
      disclosedContracts: b.disclosedContracts ?? [],
    })
    return {
      preparedTransaction,
      preparedTransactionHash: toBase64(this.network.wrongHash ? new Uint8Array(32).fill(7) : hash),
      hashingSchemeVersion: b.hashingSchemeVersion ?? 'HASHING_SCHEME_VERSION_V2',
      hashingDetails: null,
      costEstimation: null,
    }
  }

  /** Runs a prepared transaction once enough of its party's keys signed its hash. */
  private async execute(body: unknown): Promise<unknown> {
    type PartySignatures = { party: string; signatures: { signature: string; signedBy: string }[] }
    const b = body as { preparedTransaction: string; partySignatures: { signatures: PartySignatures[] } }
    const refuse = (cause: string) => new LedgerRefusal(400, { code: 'FAILED_TO_EXECUTE_TRANSACTION', cause })
    const prepared = this.network.prepared.get(b.preparedTransaction)
    if (!prepared) throw refuse('The participant did not prepare this transaction.')
    if (this.network.executions.some((e) => e.preparedTransaction === b.preparedTransaction)) {
      throw refuse('The transaction already ran, so its input contracts are gone.')
    }
    const party = this.network.signing.get(prepared.party)
    const given = b.partySignatures.signatures.find((s) => s.party === prepared.party)?.signatures ?? []
    const signedBy: string[] = []
    for (const s of given) {
      const key = party?.keys.find((k) => publicKeyNamespace(toHex(k)) === s.signedBy)
      if (key && !signedBy.includes(s.signedBy) && (await verifies(key, prepared.hash, s.signature)))
        signedBy.push(s.signedBy)
    }
    if (!party || signedBy.length < party.threshold) {
      throw refuse(
        `Received ${signedBy.length} valid signatures, but expected at least ${party?.threshold} for ${prepared.party}.`,
      )
    }
    this.network.ledger.offset += 1
    const updateId = `update-${this.network.ledger.offset}`
    this.network.executions.push({
      preparedTransaction: b.preparedTransaction,
      party: prepared.party,
      commands: prepared.commands,
      signedBy,
      updateId,
    })
    const fault = this.executeFaults.shift()
    if (fault === 'answer lost') throw new LedgerRefusal(504, { code: 'GATEWAY_TIMEOUT', cause: 'No answer in time.' })
    if (fault === 'no update id') return { completionOffset: this.network.ledger.offset }
    return { updateId, completionOffset: this.network.ledger.offset }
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
      const answer = await participants[base].handle(init?.method ?? 'GET', url.slice(base.length), body)
      return new Response(JSON.stringify(answer), { status: 200 })
    } catch (e) {
      if (!(e instanceof LedgerRefusal)) throw e
      return new Response(JSON.stringify(e.answer), { status: e.status })
    }
  }) as typeof fetch
}
