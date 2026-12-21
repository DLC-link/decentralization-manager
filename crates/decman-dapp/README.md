# decman-dapp

`decman-dapp` is the browser-only DecMan dApp. Owners use it to create a party
that several owners control.

## How it works

Each owner logs in with a CIP-103 wallet extension. The wallet holds the
owner's key and reaches the owner's node. A browser tab acts only as the owner
who logged in there. The login stays in the tab's session storage, so two tabs
can be two owners.

The wallet has one selected account for the whole browser. Before each
signature, and before each call to the owner's node, the dApp checks that the
selected account is still the tab's owner. If it is not, the dApp asks the user
to select it. Before each signature, the dApp also checks that the wallet's node
is the node that the proposal names for the owner. An owner cannot sign a
proposal that names another node, but can reject it. Right before the dApp sends
the party to the owner's node, it checks the account and the node again.

A proposal is the owner's only when one of its owners has both the owner's
party and the owner's key. A proposal that pairs the owner's key with another
party does not show, and the owner cannot sign or reject it.

Party creation is real:

- The party id is the decentralized namespace of the owners' keys.
- The dApp builds the topology transactions in Rust: a root certificate per
  owner, the decentralized namespace, and the party-to-participant mapping.
- The mapping names the owners' keys as the party's signing keys. One key per
  owner does both jobs.
- A party has three thresholds. The signing threshold counts owner keys needed
  to transact. The namespace threshold counts owners needed to change the
  topology. The confirmation threshold counts hosts needed to confirm.
- Every party with the same owners shares one namespace, and so one namespace
  threshold. The dApp creates the namespace definition at serial 1, so it can
  never change the threshold of an existing party.
- Each owner signs one hash that covers every transaction, in their wallet.
  The wallet must support the `canton-topology-transactions` message type. The
  dApp sends it the transactions, and the wallet computes the hash and signs
  it. The browser checks each signature against the owner's key before it
  stores it.
- Once every owner has signed, each owner's tab sends every transaction and
  every signature to that owner's node, through the wallet, by itself. That
  submission is the node's consent to host the party. Owners can share a node,
  so the hosts are the distinct nodes of the owners plus the covalidators.
- Then each covalidator approves the pending hosting.
- Each tab watches its owner's node until the node reports the party as local.
- A node that says the party already exists counts as a success. A retry skips
  a node that already reports the party. A refused submission waits for **Try
  again**.
- The localnet integration test sends in this order: the owners' participants
  first, then the covalidator. Other orders are not tested.
- If the owners' namespace already exists with a different definition, for
  example another namespace threshold, Canton refuses the party. The dApp
  says so and shows the participant's own text.

The dApp reaches the owner's node only through the wallet's `ledgerApi`
method. It sends these calls:

| Call                                           | Use                                      |
| ---------------------------------------------- | ---------------------------------------- |
| `GET /v2/parties/participant-id`               | The node's id, at login                  |
| `GET /v2/state/connected-synchronizers`        | The synchronizer, when proposing         |
| `POST /v2/parties/external/generate-topology`  | The topology format, when proposing      |
| `POST /v2/parties/external/allocate`           | The node's consent to host the party     |
| `GET /v2/parties/{partyId}`                    | Whether the node hosts the party         |

Some parts still stand in for what comes later:

- Owners share their signing info by copy and paste: the party id and public
  key of their wallet's account, and the participant id of their wallet's
  node. The dApp shows each owner by their party id. Later the dApp reads the
  key and the node from the topology, and owners exchange only party ids.
- Proposals, signatures and each host's result live in this browser's local
  storage, and reach its other tabs at once. A coordination contract on the
  ledger replaces that storage. Until then, two computers cannot share
  proposals.
- Covalidators are a list of participants with a JSON Ledger API URL and a
  token, on the **Settings** page. The dApp sends each covalidator's hosting
  approval itself, with a button marked as a stand-in. In real life the
  covalidator's DecMan finds the pending hosting request and approves it
  under its operator's rules.
- The party list shows the parties of the proposals that every owner signed.
  Their thresholds and hosts come from the proposal, because the dApp cannot
  read the topology yet.

The Rust code is in this crate, compiled to WebAssembly. It shares the
namespace, topology format and hash code with the server through the `common`
and `decman-lib` crates.

## Run it against a localnet

You need Node 20.19 or later, the `wasm32-unknown-unknown` Rust target,
[`wasm-pack`](https://rustwasm.github.io/wasm-pack/) and Docker. Each owner
needs a CIP-103 wallet extension whose wallet reaches a localnet participant.

Start a Splice localnet. The integration suite's helpers download and start
the same localnet that CI uses:

```sh
bash -c 'source integration-tests/env.sh && download_localnet && start_localnet'
```

Run the commands in this README from the repository root. Stop the localnet
with `bash -c 'source integration-tests/env.sh && stop_localnet'`.

Then start the dApp:

```sh
rustup target add wasm32-unknown-unknown
cd crates/decman-dapp/frontend
npm ci
npm run dev
```

`npm ci` installs the exact versions in `package-lock.json`. wasm-pack
downloads a wasm-bindgen CLI the first time it builds, to match the
`wasm-bindgen` version in `Cargo.lock`.

Open <http://localhost:5182>. The dev server and `npm run preview` use that
port and fail if it is taken. `npm run dev` and `npm run build` build the
WebAssembly module first, into `frontend/src/wasm`.

The Vite dev server proxies the localnet participants' JSON Ledger APIs, so
the browser needs no CORS to reach a covalidator:

| Path in the dApp              | Participant  | JSON Ledger API          |
| ----------------------------- | ------------ | ------------------------ |
| `/participants/app-provider`  | App provider | `http://localhost:3975`  |
| `/participants/app-user`      | App user     | `http://localhost:2975`  |
| `/participants/sv`            | SV           | `http://localhost:4975`  |

The covalidator form fills in the localnet token. It is the public
`ledger-api-user` token from `integration-tests/env.sh`, and it works only on
a localnet.

A covalidator's token needs participant-admin rights, because the dApp sends
AllocateExternalParty without a user id. The browser stores the token as plain
text. Use the localnet token, or a short-lived token from a test network.
Never use a production token.

A token that expires does not end a proposal. Use **Replace token** on the
covalidator, and every later call reads the new token. The check confirms the
participant only. A token without participant-admin rights still saves, and
the next approval then fails with 403.

## Try the flow

1. Open the dApp in two tabs. In each, log in with a different account of your
   wallet extension. Both accounts can be on the same node.
2. In the second tab, open **Signing info** and copy it.
3. Optionally, add a covalidator on **Settings**. Pick a participant that is
   not an owner's node, for example the app provider when the wallet's
   accounts are on the SV. A covalidator on an owner's node adds no host.
4. In the first tab, open **New party**. Paste the second owner's signing info
   and pick the covalidators and the thresholds. The page shows the party id,
   or the reason the proposal is invalid.
5. Propose and sign. The dApp asks your node for its synchronizer and topology
   format, builds the transactions, and asks your wallet to sign them.
6. The proposal appears in the second tab. Select that owner's account in the
   wallet and sign there. Before any node receives the bundle, an owner who
   has not signed can **Reject** the proposal. The proposer can **Withdraw**
   it then too, while at least one owner has not signed yet.
7. Once every owner has signed, each tab sends the party to its owner's node
   when its account is selected in the wallet. The card shows each host's
   result and any error text from its participant. If every owner's node
   refused the party, the proposer can also withdraw it.
8. Once every owner's node has received the party, approve for each
   covalidator with its stand-in button.
9. If no owner's node confirmed that it accepted the bundle, the party is
   marked **Not confirmed as created by this proposal**.

**Reset browser data** deletes every proposal and covalidator that the dApp
keeps in this browser, for every tab. It does not touch the ledger.

## Layout

- `src/` holds the Rust code. `cargo test -p decman-dapp` runs its tests.
- `frontend/src/checks.ts` wraps the WebAssembly exports with TypeScript types.
- `frontend/src/walletExtension.ts` talks to CIP-103 wallet extensions.
- `frontend/src/session.ts` logs a tab in with a wallet extension.
- `frontend/src/signingInfo.ts` reads and writes the signing info.
- `frontend/src/ledger.ts` calls the JSON Ledger API, directly or through the
  wallet.
- `frontend/src/proposalStore.ts` keeps the proposals until the coordination
  contract replaces it. No other file touches that storage.
- `frontend/src/settings.ts` keeps the covalidators.
- `frontend/src/onboarding.ts` creates the party on the participants.
- `frontend/src/pages/` holds one file per page.
- `npm test` runs the frontend tests in `frontend/src/*.test.ts`. They load
  the WebAssembly module, so run `npm run build` first. A fake wallet
  extension and fake participants in `frontend/src/test/` stand in for real
  ones.
