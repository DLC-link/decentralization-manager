// The acting owner, which stands in for each owner's own browser. Party
// creation lives in ../onboarding.ts.
import { update } from './store'

export function setActingWallet(id: string): void {
  update((s) => ({ ...s, actingWalletId: id }))
}
