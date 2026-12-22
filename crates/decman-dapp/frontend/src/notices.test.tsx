import { renderToStaticMarkup } from 'react-dom/server'
import { expect, test } from 'vitest'

import coreLicense from '../node_modules/@walletconnect/core/LICENSE.md?raw'
import walletKitLicense from '../node_modules/@reown/walletkit/LICENSE.md?raw'
import servedLicense from '../public/third-party/walletconnect-community-license.txt?raw'
import { ThirdPartyNotices, WALLETCONNECT_LICENSE_URL } from './notices'

test("shows Reown's notice and links the copy of the license that the dApp serves", () => {
  const html = renderToStaticMarkup(<ThirdPartyNotices />)

  expect(html).toContain('<summary>Third-party notices</summary>')
  expect(html).toContain('Portions © 2025 Reown, Inc. All Rights Reserved.')
  expect(html).toContain(`href="${WALLETCONNECT_LICENSE_URL}"`)
  expect(WALLETCONNECT_LICENSE_URL).toBe('/third-party/walletconnect-community-license.txt')
})

test('serves the license text that comes with the installed WalletKit and @walletconnect/core', () => {
  expect(servedLicense).toBe(walletKitLicense)
  expect(servedLicense).toBe(coreLicense)
})
