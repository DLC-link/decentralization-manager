// Participants on one synchronizer for the tests. Each answers the JSON
// Ledger API calls that the dApp makes, as Canton does. A party becomes local
// on its hosts once every host has consented and an owner's participant has
// received the owners' signatures. The participants share one ledger of
// MultiSigProposal contracts.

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

const PROPOSAL_TEMPLATE = '#decman-multisig-proposal-v1:DecMan.MultiSigProposal:MultiSigProposal'

type ProposalArguments = {
  initiator: string
  kind: string
  signers: { party: string; publicKey: string }[]
  threshold: string
  deadline: string
  signatures: { signer: string; publicKey: string; signature: string }[]
  rejections: string[]
  completedBy: string | null
}

type ChoiceArgument = { signer?: string; signature?: string }

type Command = {
  CreateCommand?: { templateId: string; createArguments: ProposalArguments }
  ExerciseCommand?: { templateId: string; contractId: string; choice: string; choiceArgument: ChoiceArgument }
}

function ensure(condition: unknown, message: string): asserts condition {
  if (!condition) throw new LedgerRefusal(400, { code: 'DAML_FAILURE', cause: message })
}

/** The MultiSigProposal contracts, with the template's guards. Every signer sees a contract. */
export class FakeLedger {
  offset = 0
  readonly contracts: { contractId: string; createdAt: string; argument: ProposalArguments }[] = []
  private created = 0

  /** Runs one command as `party` and moves the ledger end. */
  submit(party: string, command: unknown): void {
    const { CreateCommand: create, ExerciseCommand: exercise } = command as Command
    if (create) {
      ensure(create.templateId === PROPOSAL_TEMPLATE, 'Unknown template.')
      const { initiator, signers } = create.createArguments
      ensure(initiator === party && signers.some((s) => s.party === party), 'The initiator must be a signer.')
      this.add(create.createArguments)
    } else {
      ensure(exercise?.templateId === PROPOSAL_TEMPLATE, 'Unknown command.')
      const index = this.contracts.findIndex((c) => c.contractId === exercise.contractId)
      if (index < 0) throw new LedgerRefusal(404, { code: 'CONTRACT_NOT_FOUND', cause: 'Contract could not be found.' })
      const next = this.exercise(this.contracts[index].argument, exercise.choice, party, exercise.choiceArgument)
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
      .filter(({ argument }) => argument.signers.some((s) => s.party === party))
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

  private add(argument: ProposalArguments): void {
    this.created += 1
    const contractId = `00${this.created.toString(16).padStart(8, '0')}`
    this.contracts.push({ contractId, createdAt: new Date().toISOString(), argument: structuredClone(argument) })
  }

  /** The contract that the choice creates, or null when it only archives. */
  private exercise(
    c: ProposalArguments,
    choice: string,
    party: string,
    { signer = '', signature = '' }: ChoiceArgument,
  ): ProposalArguments | null {
    const entry = c.signers.find((s) => s.party === signer)
    const controller = choice === 'MultiSigProposal_Withdraw' ? c.initiator : signer
    ensure(party === controller, 'The submitter is not the controller.')
    const mustBeOpen = () => {
      ensure(entry, 'Party is a signer')
      ensure(!c.signatures.some((s) => s.signer === signer), 'Signer has not signed')
      ensure(!c.rejections.includes(signer), 'Signer has not rejected')
      ensure(c.completedBy === null, 'Proposal is not completed')
    }
    const threshold = Number(c.threshold)
    if (choice === 'MultiSigProposal_Sign') {
      mustBeOpen()
      const signatures = [...c.signatures, { signer, publicKey: entry?.publicKey ?? '', signature }]
      return { ...c, signatures, completedBy: signatures.length >= threshold ? signer : null }
    }
    if (choice === 'MultiSigProposal_Reject') {
      mustBeOpen()
      const rejections = [...c.rejections, signer]
      return c.signers.length - rejections.length < threshold ? null : { ...c, rejections }
    }
    if (choice === 'MultiSigProposal_Withdraw') {
      ensure(c.completedBy === null, 'Proposal is not completed')
      return null
    }
    ensure(choice === 'MultiSigProposal_Close', 'Unknown choice.')
    ensure(entry, 'Party is a signer')
    const closable = (c.completedBy !== null && c.kind !== 'PartyCreation') || Date.now() > Date.parse(c.deadline)
    ensure(closable, 'Deadline has passed, or the proposal is completed and not a PartyCreation')
    return null
  }
}

export class FakeNetwork {
  readonly synchronizerId = `global-domain::1220${'ab'.repeat(32)}`
  readonly ledger = new FakeLedger()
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
