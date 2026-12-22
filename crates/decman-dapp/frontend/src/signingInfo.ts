// What a proposer needs from each other owner: the party, the public key and
// the participant of the owner's wallet node. Owners share it by copy and
// paste until the dApp can read it from the topology.
import { isPartyId, publicKeyNamespace } from './checks'
import type { Owner } from './session'

export type SigningInfo = { partyId: string; publicKey: string; participantId: string }

/** The text an owner copies and sends to the proposer. */
export function signingInfoText(owner: Owner): string {
  const { partyId, publicKey, participantId } = owner
  return JSON.stringify({ partyId, publicKey, participantId })
}

const NOT_SIGNING_INFO = 'This is not signing info. Paste the whole text that the owner copied.'

/** Reads pasted signing info. Throws an Error with a message for the form. */
export function parseSigningInfo(text: string): SigningInfo {
  let value: unknown
  try {
    value = JSON.parse(text.trim())
  } catch {
    throw new Error(NOT_SIGNING_INFO)
  }
  if (typeof value !== 'object' || value === null) throw new Error(NOT_SIGNING_INFO)
  const { partyId, publicKey, participantId } = value as Record<string, unknown>
  const field = (v: unknown) => (typeof v === 'string' ? v.trim() : '')
  const info = { partyId: field(partyId), publicKey: field(publicKey).toLowerCase(), participantId: field(participantId) }
  if (!info.partyId || !info.publicKey || !info.participantId) throw new Error(NOT_SIGNING_INFO)
  if (!isPartyId(info.partyId)) throw new Error('The party id in this signing info is not a party id.')
  try {
    publicKeyNamespace(info.publicKey)
  } catch {
    throw new Error('The public key in this signing info is not a valid Ed25519 key.')
  }
  if (/\s/u.test(info.participantId)) throw new Error('The participant id in this signing info contains a space.')
  return info
}

/** Refuses the logged-in owner's own signing info and an owner pasted twice. */
export function checkOtherOwner(owner: Owner, others: SigningInfo[], info: SigningInfo): void {
  if (info.publicKey === owner.publicKey || info.partyId === owner.partyId) {
    throw new Error('This is your own signing info. Paste the signing info of another owner.')
  }
  const same = others.find((o) => o.publicKey === info.publicKey || o.partyId === info.partyId)
  if (same) throw new Error(`${same.partyId} is already an owner.`)
}
