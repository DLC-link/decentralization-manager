# DecMan dApp documentation

The DecMan dApp is a browser application. Owners use it to create a
decentralized party that several owners control. Each owner signs with the key
in their own wallet. The dApp has no backend.

The code is in [`crates/decman-dapp`](../../crates/decman-dapp). The crate's
[README](../../crates/decman-dapp/README.md) describes the flow step by step,
and how to try it on a localnet.

## Guides

| Guide                                 | Reader                                            |
| ------------------------------------- | ------------------------------------------------- |
| [Self-hosting](SELF_HOSTING.md)       | Anyone who serves the dApp from their own domain  |
| [Developer guide](DEVELOPER_GUIDE.md) | Contributors who change the dApp                  |
| [Operator guide](OPERATOR_GUIDE.md)   | Operators of owner nodes and covalidators         |
| [Package vetting](PACKAGE_VETTING.md) | Operators who upload and vet the proposal package |

## Terms

These guides use each term below for one concept only:

- **Node**: a Canton participant node. Its id is its participant id.
- **Owner**: a person who controls the decentralized party with the key in
  their wallet.
- **Wallet**: the owner's CIP-103 wallet extension in the browser. It holds
  the owner's key and reaches the owner node.
- **Wallet party**: the party of an owner's wallet account. Its key becomes one
  of the keys of the decentralized party.
- **Owner node**: a node that hosts the wallet party of an owner.
- **Covalidator**: a node that the owners add as an extra host of the
  decentralized party. A covalidator holds no owner key.
- **Host**: a node that hosts the decentralized party. The hosts are the
  owner nodes and the covalidators.
- **Proposal**: a `SigningRequest` contract on the ledger. It collects the
  owners' signatures for one decentralized party.
- **Open proposal**: a proposal that is on the ledger and that not every owner
  has signed yet.
- **Package**: Digital Asset's `canton-signature-request` Daml package. It
  defines the `SigningRequest` template.
- **Deployment**: the dApp's built files, served at one origin. An origin is
  the scheme, the host name and the port of a URL.

## Licensing

BitSafe licenses its code in this repository under the
[Apache License 2.0](../../LICENSE). This includes the dApp. The
[NOTICE](../../NOTICE) file names the copyright holder.

The package comes from Digital Asset as a DAR file, in
[`releases/external`](../../releases/external). Digital Asset licenses it under
the Apache License 2.0. Its license file,
[`releases/external/LICENSE`](../../releases/external/LICENSE), is in the same
folder. This repository has no source for the package.

A build of the dApp contains third-party npm packages and Rust crates. Each of
them keeps its own license. `package-lock.json` and `Cargo.lock` list them.

## Planned

The grant for the dApp plans these additions. The guides describe only what
exists now.

- Owners sign ledger transactions of the decentralized party through
  proposals, in addition to party creation.
- The dApp acts as the wallet of the decentralized party towards other dApps,
  over WalletConnect. The owner approves each connection and reviews each
  transaction.
- Nodes that run DecMan approve a hosting request automatically, under the
  policy of their operator.
- BitSafe hosts a reference deployment. Wallets can offer its URL as the
  default DecMan dApp URL.
