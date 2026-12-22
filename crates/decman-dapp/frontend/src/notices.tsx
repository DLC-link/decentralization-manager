// The notices that the licenses of third-party code in the dApp ask for.

/** Where the built dApp serves its copy of the WalletConnect Community License. */
export const WALLETCONNECT_LICENSE_URL = `${import.meta.env.BASE_URL}third-party/walletconnect-community-license.txt`

/**
 * The WalletConnect Community License covers Reown WalletKit and
 * @walletconnect/core. It asks for this notice and for a copy of the license.
 */
export function ThirdPartyNotices() {
  return (
    <details className="notices">
      <summary>Third-party notices</summary>
      <p className="muted">
        WalletConnect support uses Reown WalletKit and @walletconnect/core under the WalletConnect Community License.
        Portions © 2025 Reown, Inc. All Rights Reserved.
      </p>
      <a href={WALLETCONNECT_LICENSE_URL} target="_blank" rel="noreferrer">
        WalletConnect Community License
      </a>
    </details>
  )
}
