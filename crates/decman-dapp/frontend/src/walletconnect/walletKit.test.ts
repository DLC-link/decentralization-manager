// The tab lock that keeps WalletConnect to one tab per owner. A fake stands
// in for the browser's Web Locks API.
import { afterEach, expect, test, vi } from 'vitest'

import { NO_WEB_LOCKS, holdTabLock } from './walletKit'

type Callback = (lock: { name: string } | null) => Promise<void> | undefined

/** The browser's lock manager, shared by every tab, for `ifAvailable` requests. */
class FakeLocks {
  private readonly held = new Set<string>()

  async request(name: string, _options: { ifAvailable: boolean }, callback: Callback): Promise<void> {
    if (this.held.has(name)) return callback(null)
    this.held.add(name)
    try {
      return await callback({ name })
    } finally {
      this.held.delete(name)
    }
  }
}

afterEach(() => {
  vi.unstubAllGlobals()
})

test('gives the lock to one tab, and to the next tab once the first releases it', async () => {
  vi.stubGlobal('navigator', { locks: new FakeLocks() })

  const release = await holdTabLock('decman-dapp-wc-alice')
  expect(release).toBeTypeOf('function')
  expect(await holdTabLock('decman-dapp-wc-alice')).toBeNull()
  expect(await holdTabLock('decman-dapp-wc-bob')).toBeTypeOf('function')

  release?.()
  // The browser frees the lock once the callback's promise settles.
  await vi.waitFor(async () => expect(await holdTabLock('decman-dapp-wc-alice')).toBeTypeOf('function'))
})

test('fails, and does not wait forever, when the browser refuses the lock', async () => {
  const refusal = new Error('The request is not allowed in this context.')
  vi.stubGlobal('navigator', { locks: { request: () => Promise.reject(refusal) } })

  await expect(holdTabLock('decman-dapp-wc-alice')).rejects.toBe(refusal)
})

test('fails without the Web Locks API, so no two tabs answer the same requests', async () => {
  vi.stubGlobal('navigator', {})

  await expect(holdTabLock('decman-dapp-wc-alice')).rejects.toThrow(NO_WEB_LOCKS)
})
