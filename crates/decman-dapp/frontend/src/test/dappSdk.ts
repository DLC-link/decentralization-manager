// What a dApp built with Digital Asset's dApp SDK sends when it connects over
// WalletConnect, for the tests.

/** How the dApp names itself. */
export const DAPP = {
  name: 'Example dApp',
  description: 'A dApp that uses Canton parties.',
  url: 'https://dapp.example',
  icons: ['https://dapp.example/icon.png'],
}

/** The Canton namespace that Digital Asset's dApp SDK requires. */
export const SDK_NAMESPACES = {
  canton: {
    chains: ['canton:devnet'],
    methods: [
      'canton_prepareSignExecute',
      'canton_listAccounts',
      'canton_getPrimaryAccount',
      'canton_getActiveNetwork',
      'canton_status',
      'canton_ledgerApi',
      'canton_signMessage',
    ],
    events: ['accountsChanged', 'statusChanged'],
  },
}

/**
 * The SDK's proposal as a wallet gets it. WalletConnect's client moves the
 * required namespaces into the optional ones and sends none as required.
 */
export const SDK_PROPOSAL = { requiredNamespaces: {}, optionalNamespaces: SDK_NAMESPACES }
