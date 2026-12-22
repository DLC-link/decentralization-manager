# DecMan dApp developer guide

This guide is for contributors who change the DecMan dApp. The
[index](README.md#terms) defines the terms. The repository's
[contributing guide](../CONTRIBUTING.md) gives the general rules for commits
and pull requests.

## Architecture

The dApp has three parts:

- **Rust, compiled to WebAssembly.** The `decman-dapp` crate computes all
  values that must match Canton or the DecMan server.
- **A React UI in TypeScript.** It makes every network call and every wallet
  call.
- **The owner's wallet.** It holds the owner's key and reaches the
  owner node. The dApp talks to it over CIP-103.

```mermaid
flowchart LR
  subgraph Browser
    UI["React UI (TypeScript)"] <--> WASM["decman-dapp (Rust in WebAssembly)"]
  end
  UI <-->|CIP-103 window messages| Wallet["Owner's wallet"]
  Wallet <-->|JSON Ledger API| Node["Owner node"]
  UI -.->|"stand-in: URL and token"| Cov["Covalidator"]
```

### The Rust crate

The crate computes these values:

- The party id that a set of owners derives.
- The topology transactions that create the party.
- The combined hash that every owner signs.
- The signature checks.
- The bodies of the JSON Ledger API calls.
- The commands on the `SigningRequest` contract.
- The parser that reads a `SigningRequest` contract back into a proposal.

The crate does no I/O. So the native tests run the same code as the browser.
It shares the namespace, topology format and hash code with the server,
through the `common` and `decman-lib` crates.

The functions with `#[wasm_bindgen]` in `src/lib.rs` are the JavaScript
interface. They take and return JSON strings. They turn each error into a
JavaScript exception.

### The wallet is the only path to the owner node

The dApp calls the JSON Ledger API of the owner node through the wallet's
`ledgerApi` method. The wallet adds the authorization. The dApp holds no key
and no token for an owner node.

The dApp uses these wallet methods:

| Method                  | Use                                                                                   |
| ----------------------- | ------------------------------------------------------------------------------------- |
| `connect`               | Connects the site to the wallet, at login                                             |
| `status`                | Tells whether the site is connected, and which message types the wallet signs         |
| `getPrimaryAccount`     | Reads the party and the public key of the selected account                            |
| `signMessage`           | Signs the topology transactions, with the `canton-topology-transactions` message type |
| `ledgerApi`             | Sends one JSON Ledger API call to the owner node                                      |
| `prepareExecuteAndWait` | Prepares, signs and submits one command as the wallet party                           |

The crate [README](../../crates/decman-dapp/README.md#how-it-works) lists the
JSON Ledger API calls.

This rule has one exception. The covalidator stand-in on the **Settings** page
calls a covalidator directly, with a URL and a token. Later each covalidator
approves by itself, and the stand-in goes away.

## Code layout

| Path                              | Content                                                              |
| --------------------------------- | -------------------------------------------------------------------- |
| `src/lib.rs`                      | The WebAssembly exports                                              |
| `src/party.rs`                    | The checks on a proposal, and the party id                           |
| `src/onboarding.rs`               | The topology transactions, the combined hash and the allocate bodies |
| `src/coordination.rs`             | The `SigningRequest` commands, the read request and the parser       |
| `src/signature.rs`                | The Ed25519 key and signature checks                                 |
| `src/error.rs`                    | The errors                                                           |
| `frontend/src/checks.ts`          | Typed wrappers around the WebAssembly exports                        |
| `frontend/src/walletExtension.ts` | The CIP-103 client                                                   |
| `frontend/src/session.ts`         | The login of a tab                                                   |
| `frontend/src/ledger.ts`          | The JSON Ledger API calls, through the wallet or direct              |
| `frontend/src/onboarding.ts`      | The proposal flow and the submission to the hosts                    |
| `frontend/src/proposalStore.ts`   | The last read of the proposals, and what this tab saw each host do   |
| `frontend/src/settings.ts`        | The covalidators                                                     |
| `frontend/src/pages/`             | One file for each page                                               |
| `frontend/src/test/`              | A fake wallet, fake nodes and a fake ledger                          |

All paths are in `crates/decman-dapp`. The localnet test of the dApp is in
`crates/decman/tests/common/phases/dapp_party_onboarding.rs`.

## Build and test

Run these commands from the repository root:

```sh
rustup target add wasm32-unknown-unknown
cargo test -p decman-dapp
cargo check -p decman-dapp --target wasm32-unknown-unknown
cd crates/decman-dapp/frontend
npm ci
npm run build
npm test
```

- `cargo test -p decman-dapp` runs the Rust unit tests natively.
- `npm run build` runs wasm-pack, the TypeScript compiler and Vite.
- `npm test` runs the Vitest tests in `frontend/src/*.test.ts`. They load the
  WebAssembly module, so run `npm run build` first.
- `npm run dev` starts the dev server on port 5182. It builds the WebAssembly
  module first.

The crate [README](../../crates/decman-dapp/README.md#run-it-against-a-localnet)
explains how to run the dApp against a localnet.

## The proposal flow

Each proposal is one `SigningRequest` contract with a `CreateParty` payload.
The dApp names the template by its package name:
`#canton-signature-request:Signing.Request:SigningRequest`. So its reads find
the contracts of every version of the package.

1. **Propose.** The proposer's tab checks the owners and the thresholds in
   Rust. It asks the owner node for its synchronizer and its topology format.
   Rust builds the topology transactions and the combined hash.
2. **Sign as the proposer.** The wallet signs the transactions with
   `signMessage`. The wallet computes the hash itself. The browser verifies the
   signature against the owner's key.
3. **Create.** Rust builds the create command with the proposer's signature.
   The wallet submits it with `prepareExecuteAndWait`. The request id is
   `decman-` and the combined hash.
4. **Read.** Every 5 seconds, while the tab is visible, each tab reads the
   ledger end. When the ledger end moved, the tab reads the proposals of its
   owner. Rust rebuilds each proposal from its parameters and refuses one that
   differs. One poll runs at a time. A poll that has not finished after 60
   seconds no longer holds the next one, and the tab drops its late answer.
5. **Sign.** Each other owner signs in their wallet. The browser verifies the
   signature. The tab then exercises `AddSignatures`.
6. **Complete.** The contract records the completion when every owner has
   signed. The browser counts a proposal as complete only if every signature
   also verifies locally. Otherwise the dApp marks the proposal invalid.
7. **Submit.** Each owner's tab sends every transaction and every signature to
   its own owner node, through the wallet. This call is the node's consent to
   host the party.
8. **Approve.** Each covalidator approves its hosting request. Today the
   stand-in on the **Settings** page sends this approval.
9. **Watch.** Each tab asks its owner node until the node reports the party as
   local.

An owner who has not signed can `Reject` the proposal. The proposer can
`Withdraw` it before every owner has signed. Each of these choices archives the
contract. After the deadline, any owner can `Close` an open proposal, or an
invalid one. The tab renders its pages again when a deadline passes, so the
card offers `Close` without a ledger update. Log in and log out clear the
proposals that the tab keeps, and the tab drops a late answer of the previous
login.

## Security rules

The code keeps these rules. New code must keep them too.

- The browser builds every payload itself. It never signs or submits bytes
  that it did not build.
- The browser rebuilds each proposal from the contract's parameters. It
  refuses a proposal whose transactions, party id, signers, hosts or completion
  rule differ.
- The browser verifies each owner signature locally, with strict Ed25519
  verification. It refuses small-order keys and non-canonical key encodings.
- A proposal counts as complete only if every signature verifies in the
  browser.
- Before each signature and each call to the owner node, the browser checks
  that the wallet's selected account is the owner of the tab.
- The browser accepts wallet answers only from its own window and its own
  origin.
- The answer to `prepareExecuteAndWait` must name the command id that the
  browser sent.
- The dApp creates the namespace definition at serial 1 only. So it never
  changes the namespace threshold of an existing party.
- The dApp uses no inline scripts, no `eval` and no third-party origins. So the
  [Content Security Policy](SELF_HOSTING.md#content-security-policy) of a
  deployment stays strict.

Canton verifies every signature and every threshold again at submission. The
contract only collects signatures. It gives no authority over the party.

## Add a feature

1. Put each value that must match Canton or the server in the Rust crate. Keep
   that code free of I/O.
2. Export the function from `src/lib.rs` with `#[wasm_bindgen]`. Pass and
   return JSON strings.
3. Declare the JSON shape in `frontend/src/checks.ts`. In `src/lib.rs`, add a
   test that uses the field names of `checks.ts`. Then a rename in Rust fails
   in `cargo test`, not in the browser.
4. Make network calls only in TypeScript. Reach the owner node only through
   the wallet, with `throughWallet` in `frontend/src/ledger.ts`.
5. Teach the fakes in `frontend/src/test/` the new behavior. Test the
   TypeScript with Vitest.
6. If Canton must accept new bytes, add a step to the localnet test. Unit
   tests cannot prove that Canton accepts the bytes.
7. If the feature needs a new origin, update the policy in
   [SELF_HOSTING.md](SELF_HOSTING.md#content-security-policy).
8. Update the crate README and these guides.

## How CI tests the dApp

The [CI workflow](../../.github/workflows/ci.yml) tests the dApp in three jobs:

| Job                         | What it runs for the dApp                                                                                                         |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Format, Clippy & Unit Tests | `cargo fmt`, `cargo clippy` and `cargo test` on the workspace, which includes `decman-dapp`                                       |
| Check wasm32 build          | `cargo check` of `decman-lib` and `decman-dapp` for wasm32, then `npm ci`, `npm run build` and `npm test` with a pinned wasm-pack |
| Integration Tests           | The localnet suite, with the `dapp_party_onboarding` phase                                                                        |

The localnet phase runs the dApp's Rust against real Canton. It sends the same
bodies as the browser code and the wallets. It does not run a browser or a
wallet. The phase proves these points:

- Three owners each have their own one-key party. Two are on one node, and one
  is on a second node. A third node is a covalidator.
- Only the two owner nodes get the package. So a covalidator needs none.
- The first owner creates the proposal, and the others add their signatures.
  Each owner submits with their own key, by interactive submission.
- Each signer reads the proposal on its own node, with the dApp's request and
  parser.
- The owner nodes receive the party first. Then the covalidator approves its
  hosting request.
- Each host hosts the party, and the owners' keys are its signing keys.
- Canton refuses a resent bundle for an existing party. It also refuses a
  second party that tries another namespace threshold on the same owners.

Dependabot proposes updates to the npm packages of the frontend.

## Stand-ins

Some parts stand in for what comes later:

- Owners exchange their signing info by copy and paste. Later the dApp reads
  each owner's key and node from the topology. Owners then exchange only party
  ids.
- The **Settings** page sends each covalidator's hosting approval. Later each
  covalidator approves by itself.
- The party list comes from the complete proposals. The dApp cannot read the
  topology of a party yet.

The [index](README.md#planned) lists the planned features.
