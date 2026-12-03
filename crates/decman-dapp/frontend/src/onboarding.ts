// Creating a party on real participants. The Rust code builds the topology
// transactions and the request bodies. This file talks to the participants
// and keeps each one's answer in the proposal.
import {
  allocateRefusal,
  allocationRequests,
  generateTopologyRequest,
  isValidSignature,
  onboardingTransactions,
  partyHostedLocally,
  planParty,
  publicKeyNamespace,
  topologyVersionOfGenerated,
  type Onboarding,
  type PartyPlan,
  type PartyProposal,
} from './checks'
import { shortHex } from './format'
import * as ledger from './ledger'
import { generateKeyPair, signDigest } from './mock/keys'
import { isSimulated } from './mock/participants'
import {
  getState,
  update,
  type Covalidator,
  type HostResult,
  type HostStep,
  type Party,
  type ParticipantLink,
  type Proposal,
  type Signature,
  type Wallet,
} from './mock/store'
import {
  TOPOLOGY_MESSAGE_TYPE,
  WALLET_ERROR,
  WalletExtensionError,
  connectWallet,
  findWalletExtension,
  primaryAccountKey,
  signTopologyTransactions,
  walletStatus,
  type WalletExtension,
} from './walletExtension'

const HOSTING_TIMEOUT_MS = 120_000
const HOSTING_POLL_MS = 2_000

// Canton refuses a namespace definition at serial 1 that differs from the one
// these owners already have. The cause is often another threshold, but the
// participant's own text says what Canton found.
const NAMESPACE_CONFLICT =
  "These owners' namespace already exists with a different definition, for example another namespace threshold."

export const NOT_CONFIRMED = 'Not confirmed as created by this proposal'

export const NOT_CONFIRMED_NOTE =
  "No owner's participant confirmed that it accepted this proposal's bundle. The party may have existed already, or a reply was lost to a timeout or a reload."

/** Shown on every party page, since the dApp reads no topology yet. */
export const TOPOLOGY_NOTE =
  "The thresholds and hosts shown come from this browser's proposal. The dApp cannot read the party's topology yet."

const now = () => new Date().toISOString()
const newId = () => crypto.randomUUID()
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))
const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

/** The text of a failed call. A refused token most likely expired, so the text says what to do. */
const failureText = (error: unknown) =>
  error instanceof ledger.LedgerError && error.status === 401
    ? `${message(error)}\nThe token may have expired. Use Replace token on the Wallets page.`
    : message(error)

/** Runs `call`. A refused token gets the same hint as on the proposal card. */
async function withTokenHint<T>(call: Promise<T>): Promise<T> {
  try {
    return await call
  } catch (error) {
    if (error instanceof ledger.LedgerError && error.status === 401) throw new Error(failureText(error))
    throw error
  }
}

/** Whether `url`, a path, stays on this site. */
function onThisSite(url: string): boolean {
  try {
    return new URL(url, location.href).origin === location.origin
  } catch {
    return false
  }
}

// Text copied from a terminal or a document can bring a space or a symbol
// along. The participant then answers 404 or 401, which hides the cause.
const NOT_PRINTABLE_ASCII = /[^\x21-\x7e]/gu

/** `c` named for a person. A character that may look like nothing gets its code point. */
function characterName(c: string): string {
  if (c === ' ') return 'a space'
  if (c === '\t') return 'a tab'
  if (c === '\n' || c === '\r') return 'a line break'
  const code = `U+${(c.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, '0')}`
  return /[\p{L}\p{N}\p{P}\p{S}]/u.test(c) ? `"${c}" (${code})` : `the character ${code}`
}

/** The characters of `value` that a URL or a token cannot have, named for a person. */
function badCharacters(value: string): string | null {
  const names = [...new Set((value.match(NOT_PRINTABLE_ASCII) ?? []).map(characterName))]
  if (names.length === 0) return null
  return names.length === 1 ? names[0] : `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`
}

function checkedUrl(apiUrl: string): string {
  const url = apiUrl.trim()
  if (!url) throw new Error('Enter the JSON Ledger API URL.')
  const bad = badCharacters(url)
  if (bad) throw new Error(`The URL contains ${bad}, which a URL cannot have. Correct the URL and try again.`)
  if (/^https?:\/\//iu.test(url)) return url
  // The browser reads "//host" and "/\host" as another site, not as a path on this one.
  if (url.startsWith('/') && onThisSite(url)) return url
  throw new Error('The URL must start with http://, https:// or a path on this site, such as /participants/sv.')
}

function checkedToken(token: string): string {
  const value = token.trim()
  if (/^bearer\s/iu.test(value)) throw new Error('Remove the word "Bearer" from the start of the token.')
  const bad = badCharacters(value)
  if (bad) throw new Error(`The token contains ${bad}, which a token cannot have. Paste it again.`)
  return value
}

async function linkParticipant(apiUrl: string, token: string): Promise<ParticipantLink> {
  const connection = { apiUrl: checkedUrl(apiUrl), token: checkedToken(token), simulated: isSimulated() }
  return { ...connection, participantId: await ledger.participantId(connection) }
}

// ---- Wallets and covalidators ----------------------------------------------

function addWallet(wallet: Wallet): void {
  update((s) => ({
    ...s,
    wallets: [...s.wallets, wallet],
    actingWalletId: s.actingWalletId ?? wallet.id,
  }))
}

export async function createWallet(name: string, apiUrl: string, token: string): Promise<void> {
  if (!name.trim()) throw new Error('Enter a name.')
  const participant = await linkParticipant(apiUrl, token)
  const keys = await generateKeyPair()
  addWallet({
    id: newId(),
    name: name.trim(),
    participant,
    kind: 'browserKey',
    ...keys,
    namespace: publicKeyNamespace(keys.publicKey),
  })
}

/** The text for a failed call to a wallet extension. `hint` follows any other error from the wallet. */
function walletFailure(error: unknown, walletName: string, refused: string, hint?: string): string {
  if (!(error instanceof WalletExtensionError)) return message(error)
  if (error.code === WALLET_ERROR.userRejected) return refused
  if (error.code === WALLET_ERROR.disconnected) return `${walletName} stopped before it answered. Try again.`
  return hint ? `${walletName} said: ${error.message} ${hint}` : `${walletName} said: ${error.message}`
}

/**
 * Adds an owner whose key stays in a wallet extension. The user approves the
 * connection in the wallet, and the dApp reads the selected account's key.
 */
export async function createExtensionWallet(
  name: string,
  apiUrl: string,
  token: string,
  extension: WalletExtension,
): Promise<void> {
  if (!name.trim()) throw new Error('Enter a name.')
  const participant = await linkParticipant(apiUrl, token)
  let publicKey: string
  try {
    const connection = await connectWallet(extension)
    if (!connection.isConnected) {
      throw new Error(`${extension.name} did not connect. ${connection.reason ?? 'It gave no reason.'}`)
    }
    publicKey = await primaryAccountKey(extension)
  } catch (error) {
    throw new Error(walletFailure(error, extension.name, `The connection was refused in ${extension.name}.`))
  }
  const existing = getState().wallets.find((w) => w.publicKey === publicKey)
  if (existing) {
    throw new Error(`${existing.name} already holds this key. Select another account in ${extension.name}.`)
  }
  addWallet({
    id: newId(),
    name: name.trim(),
    participant,
    kind: 'extension',
    providerId: extension.id,
    providerName: extension.name,
    publicKey,
    namespace: publicKeyNamespace(publicKey),
  })
}

export async function addCovalidator(name: string, apiUrl: string, token: string): Promise<void> {
  if (!name.trim()) throw new Error('Enter a name.')
  const participant = await linkParticipant(apiUrl, token)
  if (getState().covalidators.some((c) => c.participant.participantId === participant.participantId)) {
    throw new Error(`A covalidator for participant ${participant.participantId} is already saved.`)
  }
  const covalidator: Covalidator = { id: newId(), name: name.trim(), participant }
  update((s) => ({ ...s, covalidators: [...s.covalidators, covalidator] }))
}

/**
 * Replaces the token of every real wallet and covalidator with the URL and the
 * participant of `recordId`, for participants whose tokens expire. A proposal
 * reaches a shared participant through whichever of those records it bound
 * first. Only that URL checked the new token, so records at other URLs keep
 * theirs.
 *
 * The participant must accept the new token and report the same participant
 * id. Any valid token passes that check, so it does not prove the token has
 * participant-admin rights.
 */
export async function replaceToken(recordId: string, token: string): Promise<void> {
  const { wallets, covalidators } = getState()
  const record = wallets.find((w) => w.id === recordId) ?? covalidators.find((c) => c.id === recordId)
  if (!record) throw new Error('This wallet or covalidator no longer exists.')
  const { participantId: expected, apiUrl } = record.participant
  const newToken = checkedToken(token)
  const participantId = await ledger.participantId({ ...record.participant, token: newToken })
  if (participantId !== expected) {
    throw new Error(
      `The participant at ${apiUrl} now reports id ${participantId}, not ${expected}. Add it again as a new wallet or covalidator.`,
    )
  }
  const sameUrl = (other: string) => other.replace(/\/+$/u, '') === apiUrl.replace(/\/+$/u, '')
  const withToken = <T extends { participant: ParticipantLink }>(r: T): T =>
    !r.participant.simulated && r.participant.participantId === expected && sameUrl(r.participant.apiUrl)
      ? { ...r, participant: { ...r.participant, token: newToken } }
      : r
  update((s) => ({ ...s, wallets: s.wallets.map(withToken), covalidators: s.covalidators.map(withToken) }))
}

const modeName = (simulated: boolean) => (simulated ? 'simulated' : 'real')

/**
 * The name of `participant` and the id of the record that reaches it: an
 * owner wallet of this proposal, or one of the ticked covalidators, of one
 * mode.
 */
function bindHost(
  plan: PartyPlan,
  participant: string,
  simulated: boolean,
  covalidatorIds: string[],
): { name: string; recordId: string } {
  const { wallets, covalidators } = getState()
  if (roleOf(plan, participant) === 'owner') {
    const owners = wallets.filter(
      (w) =>
        w.participant.simulated === simulated &&
        plan.owners.some((o) => o.publicKey === w.publicKey && o.participant === participant),
    )
    if (owners.length > 0) return { name: owners.map((w) => w.name).join(', '), recordId: owners[0].id }
  } else {
    const covalidator = covalidators.find(
      (c) =>
        covalidatorIds.includes(c.id) &&
        c.participant.participantId === participant &&
        c.participant.simulated === simulated,
    )
    if (covalidator) return { name: covalidator.name, recordId: covalidator.id }
  }
  throw new Error(`No ${modeName(simulated)} owner or covalidator of this proposal uses participant ${participant}.`)
}

/** The current connection of the record bound to `host`. */
function connectionOf(host: HostResult): ParticipantLink {
  const { wallets, covalidators } = getState()
  const record =
    host.role === 'owner'
      ? wallets.find((w) => w.id === host.recordId)
      : covalidators.find((c) => c.id === host.recordId)
  if (!record || record.participant.participantId !== host.participant) {
    throw new Error(`The wallet or covalidator that reaches ${host.name} no longer exists. Propose the party again.`)
  }
  return record.participant
}

/** The parts of a plan that a party record keeps, in one comparable form. */
function planSummary(plan: Pick<PartyPlan, 'owners' | 'signingThreshold' | 'namespaceThreshold' | 'confirmationThreshold'> & { hosts: string[] }): string {
  return JSON.stringify([
    plan.owners.map((o) => o.publicKey),
    plan.hosts,
    plan.signingThreshold,
    plan.namespaceThreshold,
    plan.confirmationThreshold,
  ])
}

/**
 * Refuses a party id that this browser already holds, as a party or an open
 * proposal, with another plan. A party id names one party.
 */
function checkNoOtherPlan(plan: PartyPlan, simulated: boolean): void {
  const { parties, proposals } = getState()
  const wanted = planSummary(plan)
  const otherParty = parties.some(
    (p) =>
      p.partyId === plan.partyId &&
      p.simulated === simulated &&
      planSummary({ ...p, hosts: p.hosts.map((h) => h.participant) }) !== wanted,
  )
  const otherProposal = proposals.some(
    (p) =>
      p.plan.partyId === plan.partyId &&
      p.simulated === simulated &&
      (isOpen(p) || p.status === 'submitting') &&
      !refusedEverywhere(p) &&
      planSummary(p.plan) !== wanted,
  )
  if (otherParty || otherProposal) {
    throw new Error(
      'This browser already holds this party id with other owners, hosts or thresholds. A party id names one party.',
    )
  }
}

/** Refuses a proposal whose owners or covalidators mix modes. */
function checkOneMode(proposal: PartyProposal, simulated: boolean): void {
  const { wallets, covalidators } = getState()
  const ownersMatch = proposal.owners.every((o) =>
    wallets.some((w) => w.publicKey === o.publicKey && w.participant.simulated === simulated),
  )
  const covalidatorsMatch = proposal.covalidators.every((id) =>
    covalidators.some((c) => c.participant.participantId === id && c.participant.simulated === simulated),
  )
  if (!ownersMatch || !covalidatorsMatch) {
    throw new Error(
      `Every owner and covalidator must use ${modeName(simulated)} participants, like the proposer's. Remove the others.`,
    )
  }
}

// ---- Proposals -------------------------------------------------------------

/**
 * Checks the proposal, reads the synchronizer and its topology format from
 * the proposer's participant, builds the transactions the owners sign, and
 * signs them as the proposer.
 */
export async function createProposal(
  proposal: PartyProposal,
  creator: Wallet,
  covalidatorIds: string[],
): Promise<void> {
  const plan = planParty(proposal)
  if (!plan.owners.some((o) => o.publicKey === creator.publicKey)) {
    throw new Error('Act as one of the owners to propose the party.')
  }
  const { simulated } = creator.participant
  checkOneMode(proposal, simulated)
  checkNoOtherPlan(plan, simulated)
  const hosts = plan.hosts.map((participant): HostResult => {
    const { name, recordId } = bindHost(plan, participant, simulated, covalidatorIds)
    return { participant, name, role: roleOf(plan, participant), recordId, step: 'waiting' }
  })

  const synchronizers = await withTokenHint(ledger.connectedSynchronizers(creator.participant))
  if (synchronizers.length !== 1) {
    throw new Error(
      `${creator.name}'s participant is connected to ${synchronizers.length} synchronizers. The dApp needs exactly one.`,
    )
  }
  const { synchronizerId } = synchronizers[0]
  const generated = await withTokenHint(
    ledger.generateTopology(creator.participant, generateTopologyRequest(synchronizerId, creator.publicKey)),
  )
  const topologyVersion = topologyVersionOfGenerated(generated)

  const entry: Proposal = {
    id: newId(),
    simulated,
    createdAt: now(),
    createdBy: creator.name,
    proposerKey: creator.publicKey,
    proposal,
    plan,
    synchronizerId,
    topologyVersion,
    onboarding: onboardingTransactions(proposal, topologyVersion),
    signatures: [],
    status: 'collecting',
    hosts,
  }
  // Creating the proposal carries the proposer's signature, after the same
  // check as any other signature.
  const { onboarding } = recheckProposal(entry)
  const signature = await ownerSignature(creator, onboarding)
  entry.signatures = [{ publicKey: creator.publicKey, signature, signedAt: now() }]
  update((s) => ({ ...s, proposals: [entry, ...s.proposals] }))
}

function findProposal(id: string): Proposal {
  const proposal = getState().proposals.find((p) => p.id === id)
  if (!proposal) throw new Error('The proposal no longer exists.')
  return proposal
}

function changeProposal(id: string, change: (proposal: Proposal) => Proposal): void {
  update((s) => ({ ...s, proposals: s.proposals.map((p) => (p.id === id ? change(p) : p)) }))
}

function setHost(
  id: string,
  participant: string,
  step: HostStep,
  detail?: string,
  refusedByParticipant?: boolean,
): void {
  changeProposal(id, (p) => ({
    ...p,
    hosts: p.hosts.map((h) => (h.participant === participant ? { ...h, step, detail, refusedByParticipant } : h)),
  }))
}

/**
 * The plan and transactions, computed again from the proposal itself. The
 * stored copies are only a hint: an honest client checks them against what
 * it computes, and refuses to sign if they differ.
 */
export function recheckProposal(proposal: Proposal): { plan: PartyPlan; onboarding: Onboarding } {
  const plan = planParty(proposal.proposal)
  const onboarding = onboardingTransactions(proposal.proposal, proposal.topologyVersion)
  const hosts = proposal.hosts.map((h) => ({ participant: h.participant, role: h.role }))
  const planned = plan.hosts.map((participant) => ({ participant, role: roleOf(plan, participant) }))
  if (
    JSON.stringify(plan) !== JSON.stringify(proposal.plan) ||
    JSON.stringify(onboarding) !== JSON.stringify(proposal.onboarding) ||
    JSON.stringify(hosts) !== JSON.stringify(planned)
  ) {
    throw new Error('The stored proposal does not match the transactions it describes. Do not sign it.')
  }
  return { plan, onboarding }
}

/** A host is an owner's participant or a covalidator. */
function roleOf(plan: PartyPlan, participant: string): HostResult['role'] {
  return plan.owners.some((o) => o.participant === participant) ? 'owner' : 'covalidator'
}

/** The owners whose signature on the combined hash verifies. */
export function verifiedOwners(plan: PartyPlan, onboarding: Onboarding, signatures: Signature[]): Set<string> {
  const owners = plan.owners.map((o) => o.publicKey)
  return new Set(
    signatures
      .filter((s) => owners.includes(s.publicKey))
      .filter((s) => isValidSignature(s.publicKey, onboarding.combinedHash, s.signature))
      .map((s) => s.publicKey),
  )
}

/** The owner's signature on the combined hash, as hex. */
async function ownerSignature(wallet: Wallet, onboarding: Onboarding): Promise<string> {
  if (wallet.kind !== 'extension') return signDigest(wallet.privateKeyJwk, onboarding.combinedHash)
  const { providerName } = wallet
  const extension = await findWalletExtension(wallet.providerId)
  if (!extension) {
    throw new Error(`${providerName} did not answer. Check that the wallet extension is installed and turned on, and try again.`)
  }
  const unsupported = `${providerName} cannot sign topology transactions. It must support the ${TOPOLOGY_MESSAGE_TYPE} message type.`
  const selectAccount = `Select the account with key fingerprint ${shortHex(wallet.namespace)} in ${providerName} and try again.`
  let signature: string
  try {
    const status = await walletStatus(extension)
    if (!status.supportedMessageTypes.includes(TOPOLOGY_MESSAGE_TYPE)) throw new Error(unsupported)
    // The wallet signs only for a connected site.
    if (!status.isConnected && !(await connectWallet(extension)).isConnected) {
      throw new Error(`${providerName} did not connect.`)
    }
    // The wallet computes the combined hash from the transactions itself.
    signature = await signTopologyTransactions(
      extension,
      onboarding.transactions.map((t) => t.transaction),
    )
  } catch (error) {
    if (error instanceof WalletExtensionError && error.code === WALLET_ERROR.unsupported) throw new Error(unsupported)
    // A wallet may refuse when its selected account is not one of the owners.
    throw new Error(walletFailure(error, providerName, `${wallet.name} refused to sign in ${providerName}.`, selectAccount))
  }
  if (!isValidSignature(wallet.publicKey, onboarding.combinedHash, signature)) {
    throw new Error(`${providerName} signed with another key. ${selectAccount}`)
  }
  return signature
}

export async function signProposal(id: string, wallet: Wallet): Promise<void> {
  const proposal = findProposal(id)
  const { plan, onboarding } = recheckProposal(proposal)
  if (!plan.owners.some((o) => o.publicKey === wallet.publicKey)) {
    throw new Error(`${wallet.name} is not an owner of this party.`)
  }
  checkOpen(proposal)
  // A stored signature that fails to verify is replaced, not kept.
  if (verifiedOwners(plan, onboarding, proposal.signatures).has(wallet.publicKey)) return
  const signature = await ownerSignature(wallet, onboarding)
  const entry: Signature = { publicKey: wallet.publicKey, signature, signedAt: now() }
  changeProposal(id, (p) => ({
    ...p,
    signatures: [...p.signatures.filter((s) => s.publicKey !== wallet.publicKey), entry],
  }))
}

/** Whether the proposal can still be signed, withdrawn or rejected. */
export function isOpen(proposal: Proposal): boolean {
  return proposal.status === 'collecting' || proposal.status === 'failed'
}

function checkOpen(proposal: Proposal): void {
  if (!isOpen(proposal)) throw new Error('The proposal is no longer open.')
}

/**
 * Whether no host has received anything for the proposal. After a
 * submission the signed bundle may already sit at participants, and ending
 * the proposal in this browser would not take it back.
 */
export function untouched(proposal: Proposal): boolean {
  return proposal.status === 'collecting' && proposal.hosts.every((h) => h.step === 'waiting')
}

function checkUntouched(proposal: Proposal): void {
  if (!untouched(proposal)) {
    throw new Error('The signed bundle may already have reached participants. The proposal can only be tried again.')
  }
}

/**
 * Whether every owner's participant refused the last attempt with a 4xx,
 * none ever accepted the bundle, and no owner call ever ended without a
 * definite answer.
 */
export function refusedEverywhere(proposal: Proposal): boolean {
  const owners = proposal.hosts.filter((h) => h.role === 'owner')
  return (
    proposal.status === 'failed' &&
    !proposal.bundleAccepted &&
    !proposal.ownerAnswerUncertain &&
    owners.length > 0 &&
    owners.every((h) => h.step === 'failed' && h.refusedByParticipant)
  )
}

/**
 * The proposer ends the proposal before every owner has signed it, or after
 * every owner's participant refused it.
 */
export function withdrawProposal(id: string, wallet: Wallet): void {
  const proposal = findProposal(id)
  const { plan, onboarding } = recheckProposal(proposal)
  if (proposal.proposerKey !== wallet.publicKey) throw new Error('Only the proposer can withdraw the proposal.')
  if (!refusedEverywhere(proposal)) {
    checkUntouched(proposal)
    if (verifiedOwners(plan, onboarding, proposal.signatures).size === plan.owners.length) {
      throw new Error('Every owner has signed, so the proposal can no longer be withdrawn.')
    }
  }
  changeProposal(id, (p) => ({ ...p, status: 'withdrawn', endedBy: wallet.name }))
}

/**
 * An owner who has not signed declines. Creation needs every owner, so one
 * rejection ends the proposal.
 */
export function rejectProposal(id: string, wallet: Wallet): void {
  const proposal = findProposal(id)
  const { plan, onboarding } = recheckProposal(proposal)
  if (!plan.owners.some((o) => o.publicKey === wallet.publicKey)) {
    throw new Error(`${wallet.name} is not an owner of this party.`)
  }
  checkUntouched(proposal)
  if (verifiedOwners(plan, onboarding, proposal.signatures).has(wallet.publicKey)) {
    throw new Error(`${wallet.name} has already signed.`)
  }
  changeProposal(id, (p) => ({ ...p, status: 'rejected', endedBy: wallet.name }))
}

/**
 * Creates the party. Every owner's participant receives every transaction
 * and the owners' signatures, which is its consent to host. Then each
 * covalidator approves the pending hosting. The party exists once every host
 * reports it as local. A retry skips the hosts that already report it.
 */
export async function submitProposal(id: string, wallet: Wallet): Promise<void> {
  const proposal = findProposal(id)
  const { plan } = recheckProposal(proposal)
  if (!plan.owners.some((o) => o.publicKey === wallet.publicKey)) {
    throw new Error(`${wallet.name} is not an owner, so it cannot start the creation.`)
  }
  checkOpen(proposal)
  if (wallet.participant.simulated !== proposal.simulated) {
    throw new Error(`This proposal uses ${modeName(proposal.simulated)} participants. Act as an owner of that mode.`)
  }
  checkOneMode(proposal.proposal, proposal.simulated)
  if (getState().parties.some((p) => p.partyId === plan.partyId && p.simulated === proposal.simulated)) {
    throw new Error('This party already exists.')
  }
  // Refuse before any call if a host's bound record is gone.
  proposal.hosts.forEach(connectionOf)
  const requests = allocationRequests(
    proposal.proposal,
    proposal.topologyVersion,
    proposal.synchronizerId,
    proposal.signatures.map(({ publicKey, signature }) => ({ publicKey, signature })),
  )
  changeProposal(id, (p) => ({
    ...p,
    status: 'submitting',
    error: undefined,
    hosts: p.hosts.map((h) => ({ ...h, step: 'waiting', detail: undefined, refusedByParticipant: undefined })),
  }))

  try {
    await markHostedHosts(id, plan.partyId, 'Already hosts the party.')
    await sendToHosts(id, plan.partyId, 'owner', requests.allocate, 'submitted', 'Received every transaction and the owner signatures.')
    await sendToHosts(id, plan.partyId, 'covalidator', requests.hostingApproval, 'approved', 'Signed its hosting approval.')
    await waitUntilHosted(id, plan.partyId)
  } catch (error) {
    changeProposal(id, (p) => ({ ...p, status: 'failed', error: message(error) }))
    throw error
  }

  addParty(findProposal(id), plan, wallet)
}

/** Marks every host that reports the party as local. */
async function markHostedHosts(id: string, partyId: string, detail: string): Promise<void> {
  const proposal = findProposal(id)
  await Promise.all(
    proposal.hosts
      .filter((h) => h.step !== 'hosted')
      .map(async (h) => {
        try {
          const answer = await ledger.getParty(connectionOf(h), partyId)
          if (partyHostedLocally(answer, partyId)) setHost(id, h.participant, 'hosted', detail)
        } catch (error) {
          setHost(id, h.participant, h.step, `Still waiting: ${failureText(error)}`)
        }
      }),
  )
}

/**
 * Sends `body` to every host with `role` that does not report the party yet.
 * A participant that says the party already exists counts as a success.
 */
async function sendToHosts(
  id: string,
  partyId: string,
  role: HostResult['role'],
  body: unknown,
  step: HostStep,
  detail: string,
): Promise<void> {
  const proposal = findProposal(id)
  const targets = proposal.hosts.filter((h) => h.role === role && h.step !== 'hosted')
  const results = await Promise.allSettled(
    targets.map(async (h) => ledger.allocateExternalParty(connectionOf(h), body)),
  )
  let refused = false
  results.forEach((result, index) => {
    const host = targets[index]
    if (result.status === 'fulfilled') {
      setHost(id, host.participant, step, detail)
      if (role === 'owner') changeProposal(id, (p) => ({ ...p, bundleAccepted: true }))
      return
    }
    const answer = result.reason instanceof ledger.LedgerError ? result.reason.answer : undefined
    const refusal = allocateRefusal(answer, partyId)
    if (refusal === 'partyExists') {
      setHost(id, host.participant, step, 'Says the party already exists.')
      return
    }
    refused = true
    const definite = result.reason instanceof ledger.LedgerError && result.reason.isRefusal
    if (role === 'owner' && !definite) changeProposal(id, (p) => ({ ...p, ownerAnswerUncertain: true }))
    const said = failureText(result.reason)
    setHost(
      id,
      host.participant,
      'failed',
      // Only an owner's participant receives the namespace definition. A
      // covalidator's refusal is shown as the participant wrote it.
      role === 'owner' && refusal === 'namespaceConflict' ? `${NAMESPACE_CONFLICT}\nThe participant said: ${said}` : said,
      definite,
    )
  })
  if (refused) {
    throw new Error(
      role === 'owner'
        ? "An owner's participant refused the party. See its answer below."
        : 'A covalidator refused its hosting approval. See its answer below.',
    )
  }
}

async function waitUntilHosted(id: string, partyId: string): Promise<void> {
  const deadline = Date.now() + HOSTING_TIMEOUT_MS
  for (;;) {
    await markHostedHosts(id, partyId, 'Hosts the party.')
    const pending = findProposal(id).hosts.filter((h) => h.step !== 'hosted')
    if (pending.length === 0) return
    if (Date.now() > deadline) {
      throw new Error(`Timed out waiting for ${pending.map((h) => h.name).join(', ')} to host the party.`)
    }
    await sleep(HOSTING_POLL_MS)
  }
}

/** Records the party from the plan computed from the proposal itself. */
function addParty(proposal: Proposal, plan: PartyPlan, wallet: Wallet): void {
  // Without an accepted bundle, every owner's participant said the party
  // exists or already reported it, or its reply was lost.
  const unconfirmed = !proposal.bundleAccepted
  const party: Party = {
    partyId: plan.partyId,
    namespace: plan.namespace,
    owners: plan.owners,
    simulated: proposal.simulated,
    unconfirmed,
    hosts: plan.hosts.map((participant) => {
      const role = roleOf(plan, participant)
      return {
        participant,
        role,
        approval: proposal.simulated
          ? 'Approved by a simulated participant.'
          : role === 'owner'
            ? 'Approved by its own participant.'
            : "Approved by the dApp. This stands in for the covalidator's DecMan approval.",
      }
    }),
    signingThreshold: plan.signingThreshold,
    namespaceThreshold: plan.namespaceThreshold,
    confirmationThreshold: plan.confirmationThreshold,
    createdAt: now(),
    holdings: {},
    connections: [],
    requests: [],
    history: [
      {
        at: now(),
        text: `${unconfirmed ? `${NOT_CONFIRMED_NOTE} ` : ''}Every host reports the party.${proposal.simulated ? ' The hosts are simulated.' : ''} ${wallet.name} started the creation.`,
      },
    ],
  }
  update((s) => ({
    ...s,
    proposals: s.proposals.map((p) => (p.id === proposal.id ? { ...p, status: 'submitted', unconfirmed } : p)),
    parties: [party, ...s.parties],
  }))
}
