// Connects dApp transactions to the transaction path, which turns each into
// a proposal that the owners sign. Until the transaction path is wired in
// here, the dApp proposes nothing. The pages then say why, and the owner can
// only reject a dApp transaction.
import type { Owner } from '../session'
import { NOT_WIRED, type TransactionProposer } from './transactions'

export function proposerFor(_owner: Owner): TransactionProposer {
  return NOT_WIRED
}
