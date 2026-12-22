// The owner this tab acts as. Each tab logs in with a CIP-103 wallet
// extension and acts only as the account selected at that moment. The login
// stays in sessionStorage, so two tabs can be two owners.
import { publicKeyNamespace } from './checks'
import { participantId, throughWallet } from './ledger'
import {
  WALLET_ERROR,
  WalletExtensionError,
  connectWallet,
  primaryAccount,
  type WalletExtension,
} from './walletExtension'

export type Owner = {
  /** The owner's Daml party, from the wallet's selected account. Other owners see the owner by it. */
  partyId: string
  publicKey: string
  namespace: string
  /** The participant of the wallet's node, which hosts the party for this owner. */
  participantId: string
  providerId: string
  providerName: string
}

const SESSION_KEY = 'decman-dapp-owner'

export function loadOwner(): Owner | null {
  try {
    const raw = sessionStorage.getItem(SESSION_KEY)
    const owner = raw ? (JSON.parse(raw) as Partial<Owner>) : null
    return owner?.partyId ? (owner as Owner) : null
  } catch {
    return null
  }
}

export function logOut(): void {
  try {
    sessionStorage.removeItem(SESSION_KEY)
  } catch {
    // Without storage the login ends with the page anyway.
  }
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

/** The text for a failed call to a wallet extension. */
export function walletFailure(error: unknown, walletName: string, refused: string): string {
  if (!(error instanceof WalletExtensionError)) return message(error)
  if (error.code === WALLET_ERROR.userRejected) return refused
  if (error.code === WALLET_ERROR.disconnected) return `${walletName} stopped before it answered. Try again.`
  return `${walletName} said: ${error.message}`
}

/**
 * Connects the wallet, reads the selected account's party and key, and asks
 * the wallet's node for its participant id. The tab then acts as that owner.
 */
export async function logIn(extension: WalletExtension): Promise<Owner> {
  let account: { partyId: string; publicKey: string }
  let participant: string
  try {
    const connection = await connectWallet(extension)
    if (!connection.isConnected) {
      throw new Error(`${extension.name} did not connect. ${connection.reason ?? 'It gave no reason.'}`)
    }
    account = await primaryAccount(extension)
    participant = await participantId(throughWallet(extension))
  } catch (error) {
    throw new Error(walletFailure(error, extension.name, `The connection was refused in ${extension.name}.`))
  }
  const owner: Owner = {
    ...account,
    namespace: publicKeyNamespace(account.publicKey),
    participantId: participant,
    providerId: extension.id,
    providerName: extension.name,
  }
  try {
    sessionStorage.setItem(SESSION_KEY, JSON.stringify(owner))
  } catch {
    // Without storage the login lasts until the page reloads.
  }
  return owner
}
