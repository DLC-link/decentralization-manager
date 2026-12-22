# decman-dapp

`decman-dapp` is the browser-only DecMan dApp. Owners use it to create a party
that several owners control, and to run that party's transactions.

The [dApp guides](../../docs/dapp/README.md) cover self-hosting, development, operation and package vetting.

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
  counts it.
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

Each proposal is a `SigningRequest` contract with a `CreateParty` payload,
from Digital Asset's `canton-signature-request` package:

- The proposer is the request's requester. They create it with their own
  signature. Each other owner adds theirs with `AddSignatures`. The owners
  are the request's signers, each with their key, party and node, so every
  owner's node sees it. The request id is `decman-` and the combined hash.
- The payload holds the topology transactions, the combined hash, the three
  thresholds and the hosts: each owner's node as an owner participant and
  each covalidator, all with `Confirmation`. The browser rebuilds all of it
  from the owners and the thresholds, and refuses a request that differs.
- Each command goes through the wallet's `prepareExecuteAndWait` method,
  which acts as the owner's party.
- Every 5 seconds, while the tab is visible, the tab reads the ledger end
  through the wallet. It reads the proposal contracts again only when the
  ledger end moved. One poll runs at a time. A poll that has not finished
  after 60 seconds no longer holds the next one, so a wallet that never
  answers a read cannot stop the polls. This bound applies to the polls
  only, never to an approval in the wallet.
- A submission's reads before the allocation have the same 60-second
  bound. A submission that runs past it gives way to the next poll, and it
  never allocates when its answers arrive late. The allocation itself has no
  bound, so two allocations of one party never run at once.
- A proposal has a deadline 7 days after its creation. The contract refuses
  a signature or a rejection from the deadline on, and the browser refuses
  both too. After the deadline, any owner can Close an unfinished proposal.
  The contract refuses Close before the deadline. No ledger update marks a
  deadline, so the tab renders its pages again by itself when one passes.
- A proposal counts as complete only when the contract says that every owner
  signed and every signature verifies in the browser. Otherwise the dApp
  marks it invalid. A complete proposal stays: the contract would close it
  after the deadline, but the dApp does not offer that, since its party list
  comes from the complete proposals. An invalid proposal is no party, so after
  the deadline any owner can Close it. Its party id is then free for a new
  proposal.
- A rejected or withdrawn proposal is archived, so it vanishes for every
  owner.
- Nothing about the hosts goes on the ledger. Each tab keeps in memory what
  it saw its owner's node and its configured covalidators do. Other owners'
  nodes show as not visible from this browser.
- Logging out and logging in clear the proposals and host results that the
  tab keeps. A read or a result that the previous login started is dropped
  when it arrives.
- A node returns at most 100 contracts for one read. When it returns 100,
  the dApp warns that some proposals may be missing.

The dApp reaches the owner's node only through the wallet's `ledgerApi`
method. It sends these calls:

| Call                                             | Use                                    |
| ------------------------------------------------ | -------------------------------------- |
| `GET /v2/parties/participant-id`                 | The node's id, at login                |
| `GET /v2/state/connected-synchronizers`          | The synchronizer, when proposing       |
| `POST /v2/parties/external/generate-topology`    | The topology format, when proposing    |
| `GET /v2/state/ledger-end`                       | Whether the ledger moved               |
| `POST /v2/state/active-contracts`                | The proposal contracts of the owner    |
| `POST /v2/parties/external/allocate`             | The node's consent to host the party   |
| `GET /v2/parties/{partyId}`                      | Whether the node hosts the party       |
| `POST /v2/interactive-submission/prepare`        | A transaction of a shared party        |
| `POST /v2/interactive-submission/executeAndWait` | Running it with the owners' signatures |

### Transactions of a shared party

A shared party acts through a `SigningRequest` contract with a
`SubmitTransaction` payload:

- An owner's node prepares the transaction with the party as its only acting
  party. The dApp asks for hashing scheme V3 and a max record time one hour
  ahead.
- The owner signs the prepared transaction in their wallet. The wallet must
  support the `canton-prepared-transaction` message type. It decodes the
  transaction, shows it, computes the hash and signs it. The browser checks
  the signature against the node's hash. A mismatch stops the request.
- The owner then creates the request with that signature. The request id is
  `decman-tx-` and the hash. The signers are the party's owners, and the
  threshold is the party's signing threshold. The deadline is the max record
  time.
- The browser reads the request's metadata from the transaction's bytes. It
  refuses a request whose transaction acts as any other party, or whose
  synchronizer or times differ from the bytes. It also refuses a request
  whose id or deadline is not the one that the transaction gives. A request
  counts only for a party that a complete creation proposal on the ledger
  names.
- Each other owner signs in their own wallet and adds the signature with
  `AddSignatures`.
- Once enough owner signatures verify, any owner's tab runs the transaction
  on that owner's node with `executeAndWait`. Then the owner archives the
  request with `MarkExecuted` and the update id. Past its deadline a request
  does not run, even with enough signatures, because the node refuses the
  transaction after its max record time.
- Only a refusal by the node or the wallet shows that the transaction did
  not run. After any other failure, such as a lost answer, the dApp says
  that the transaction may have run. The owner checks the party's ledger
  before running or proposing it again.
- A Canton Coin transfer also names its mining round, which closes after
  about 20 minutes on a localnet. Owners must sign before then.

A party's page lists its open requests. Each card shows the request's
summary as its title, the hash that every owner signs and each owner's
signature. A proposer can add a note. The card shows the note after the
summary, and a note never takes the summary's place. The dApp checks neither
the summary nor the note against the transaction, because another client can
write any summary. The card says so under its title, and the owner's wallet
shows what the owner signs. Issue #762 tracks a summary that the dApp
decodes from the transaction. The buttons sign, reject, withdraw, run and
close a request, as each owner's turn allows. Past its deadline a request
only closes, even with enough signatures, because the node refuses the
transaction after its max record time. The page also lists the transactions
that this tab ran, with their update ids. The party's tile counts the
requests that the owner has not signed yet.

### Holdings and sends of a shared party

The owner's wallet reads a shared party's Token Standard holdings and
transfer offers, with the `Holding` and `TransferInstruction` interface
views. Each list has its own read at the same offset, so many offers to the
party cannot push its holdings out of a read. The dApp totals each
instrument's unlocked and locked holdings as exact decimals. A holding
counts as locked until one minute after its lock's `expiresAt`, which allows
for clock drift. After that, a send can spend it. Canton Coin unlocks an
expired holding when a transfer spends it. Other registries may not, so a
send spends such a holding only when the holdings without a lock do not
cover the amount. A lock without an `expiresAt` counts as locked. A party's
page shows the totals and the offers to and from the party, once the
owner's node hosts the party. Each total and each offer names its
instrument's admin, because two admins can use the same instrument id. If a
read drops the instrument that the send form names, the form waits until
the owner chooses again.

A read can be incomplete in three ways: it returns the gateway's limit of
100 contracts, the node cannot compute some views, or some contracts are
moving between synchronizers. The dApp then says which list may be
incomplete. A send depends on the read of the holdings alone.

A send and an accept are transaction requests, as above:

- A send asks the instrument's registry for its transfer factory and the
  choice context. The transfer spends the party's largest unlocked holdings
  of the instrument, up to 100. If they do not cover the amount, the dApp
  proposes nothing. After an incomplete read it says that it cannot tell
  whether the party holds the amount. The owner's node prepares
  `TransferFactory_Transfer` as the party, with the registry's contracts as
  disclosed contracts.
- An accept asks the registry for the offer's accept context. The owner's
  node prepares `TransferInstruction_Accept` as the party. The ledger
  refuses an accept from the offer's `executeBefore` on. So the dApp lists
  no offer to the party past that time, and it refuses to accept one. An
  accept request closes at the offer's `executeBefore` when that comes
  before the request's usual hour.
- An offer from the party stays listed after its `executeBefore`, marked as
  expired. Its sender can still withdraw it, which the dApp cannot do yet.

The dApp keeps one registry for each instrument admin, on the **Settings**
page. It reads the admin from the registry's `/registry/metadata/v1/info`.
Canton Coin's registry is a Splice scan. A registry's server must allow
calls from the dApp's site. `frontend/src/tokenStandard.ts` holds
`assetsOf`, `sendFromParty` and `acceptOffer`.

The dApp trusts the registry URL that the user enters. A registry reports
its own admin, and the dApp keys the registry by that answer. So a wrong
URL can claim another admin's instruments, such as Canton Coin. That
registry then receives each send's receiver, amount and input holdings,
and it picks the factory and its context. It can make every send fail.
It cannot change the receiver, the amount or the instrument: the dApp
builds the transfer itself, and it takes `expectedAdmin` from the party's
own holdings. Add a registry only from a URL that you trust.

A registry can take a token, for test networks only. On a localnet,
Canton Coin's registry sits behind a validator's scan proxy, which needs
that validator's login token. The browser stores the token as plain text,
like a covalidator's token. Never paste a validator's credential on a real
network. Use a registry that answers without a token there.

`frontend/src/transactions.ts` holds the entry points for other code:

- `prepareAsParty(owner, partyId, commands, disclosedContracts)` prepares a
  transaction as the party. An optional `runBefore` brings the request's
  deadline forward, for a transaction that the ledger refuses after that
  time.
- `proposeTransaction(owner, partyId, prepared, details)` signs it as the
  owner, creates the request and returns its request id. `details` holds
  the one-line summary, the proposer's note and the application.
- `transactionOutcome(requestId)` says what became of the request: signing,
  ready, executed with its update id, expired, or gone.

The wallet's gateway must let the dApp prepare and run a transaction of a
party that the user's key co-owns. It must also let it read that party's
contracts.

Some parts still stand in for what comes later:

- Owners share their signing info by copy and paste: the party id and public
  key of their wallet's account, and the participant id of their wallet's
  node. The dApp shows each owner by their party id. Later the dApp reads the
  key and the node from the topology, and owners exchange only party ids.
- Covalidators are a list of participants with a JSON Ledger API URL and a
  token, on the **Settings** page. The dApp sends each covalidator's hosting
  approval itself, with a button marked as a stand-in. The button works once
  the owner's own node has received the party. In real life the
  covalidator's DecMan finds the pending hosting request and approves it
  under its operator's rules.
- The party list shows the complete party proposals on the ledger. Their
  thresholds and hosts come from the proposal, because the dApp cannot read
  the topology yet.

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

Upload Digital Asset's `canton-signature-request` package to each
participant that hosts an owner's wallet party. A participant that is only a
covalidator does not need it. Its DAR is in `releases/external`, with its
license and package id. List the participants' JSON Ledger API ports after
`for port in`, from the table below. This example uploads it to the SV only:

```sh
bash -c 'source integration-tests/env.sh && for port in 4975; do
  curl -fsS -X POST "http://localhost:$port/v2/packages" \
    -H "Authorization: Bearer $MOCK_TOKEN" \
    -H "Content-Type: application/octet-stream" \
    --data-binary @releases/external/canton-signature-request-0.1.0.dar
done'
```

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
the browser needs no CORS to reach a covalidator. It also proxies Canton
Coin's registry:

| Path in the dApp             | What it reaches                                              | URL                                                 |
| ---------------------------- | ------------------------------------------------------------ | --------------------------------------------------- |
| `/participants/app-provider` | App provider's JSON Ledger API                               | `http://localhost:3975`                             |
| `/participants/app-user`     | App user's JSON Ledger API                                   | `http://localhost:2975`                             |
| `/participants/sv`           | SV's JSON Ledger API                                         | `http://localhost:4975`                             |
| `/registries/localnet`       | Canton Coin's registry, through the app provider's validator | `http://localhost:3903/api/validator/v0/scan-proxy` |

The covalidator and registry forms fill in the localnet token. It is the public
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

1. Open the dApp on two computers, or in two tabs of one browser. In each,
   log in with a different account of your wallet extension. Both accounts
   can be on the same node.
2. As the second owner, open **Signing info** and copy it.
3. Optionally, add a covalidator on **Settings**. Pick a participant that is
   not an owner's node, for example the app provider when the wallet's
   accounts are on the SV. A covalidator on an owner's node adds no host.
4. As the first owner, open **New party**. Paste the second owner's signing info
   and pick the covalidators and the thresholds. The page shows the party id,
   or the reason the proposal is invalid.
5. Propose and sign. The dApp asks your node for its synchronizer and topology
   format, builds the transactions, and asks your wallet to sign them. Then
   the wallet asks you to approve the transaction that creates the proposal
   contract.
6. The proposal appears for the second owner within 5 seconds. Select that
   owner's account in the wallet and sign there. Until every owner has signed,
   an owner who has not signed can **Reject** the proposal, and the proposer
   can **Withdraw** it. A rejected or withdrawn proposal vanishes for every
   owner.
7. Every owner must sign within 7 days. After the deadline, the card shows
   only **Close**, which archives the proposal.
8. Once every owner has signed, each tab sends the party to its owner's node
   when its account is selected in the wallet. The card shows the result of
   your node and of the covalidators on your **Settings** page, with any error
   text from the participant. Other owners' nodes show as not visible from
   this browser.
9. Once your node has received the party, approve for each covalidator with
   its stand-in button.

To move Canton Coin as the party:

1. On **Settings**, add a registry. The form fills in the localnet's Canton
   Coin registry and token.
2. Send Canton Coin to the party from any wallet. The offer appears on the
   party's page.
3. As one owner, choose **Propose to accept** and sign in the wallet.
4. As another owner, sign the request on the party's page. Then choose
   **Run on your node**. The party's holdings then show the coin.
5. Use **Send** on the party's page to propose a transfer from the party.
   The other owners sign and run it the same way.

**Reset browser data** deletes the covalidators and registries that the dApp
keeps in this browser, for every tab. The proposals are contracts on the
ledger and stay.

## Act as a party's wallet over WalletConnect

To other dApps, the DecMan dApp is the wallet of a party with several owners.
A dApp connects to it over WalletConnect, takes the party as its account and
reads the ledger as the party. A dApp can also send transactions. Once the
transaction path is wired in, the DecMan dApp holds each transaction until
the owners have signed it. It then tells the dApp the outcome.

**This build cannot propose a dApp's transactions to the owners yet.** No
transaction that a connected dApp asks for runs. The connection review and
the **dApp requests** page say so. On that page, **Propose to the owners**
stays off, and you can only reject a transaction. `proposerFor` in
`frontend/src/walletconnect/proposerAdapter.ts` is where the transaction path
plugs in.

### Set the project id

WalletConnect needs a project id from the WalletConnect dashboard,
<https://dashboard.reown.com>. Create a project there and copy its id. The
dApp reads it from `VITE_WALLETCONNECT_PROJECT_ID` when it builds or starts:

```sh
cd crates/decman-dapp/frontend
VITE_WALLETCONNECT_PROJECT_ID=<your project id> npm run dev
```

Or put the line `VITE_WALLETCONNECT_PROJECT_ID=<your project id>` in
`frontend/.env.local`. Git ignores that file. Never commit a project id.

Without a project id, the WalletConnect pages say that WalletConnect is not
configured. Everything else works, and the build leaves WalletConnect out.

### Connect a dApp

1. Log in, and make sure you have a party: every owner has signed its proposal.
2. In the other dApp, choose WalletConnect and copy the connection URI. It
   starts with `wc:`.
3. On **Connected dApps**, paste the URI and press **Pair**.
4. Review the request: the dApp's name, URL and icon, what WalletConnect's
   Verify API says about its domain, the network and the methods it asks for.
   Choose the party to offer, then press **Approve**, or press **Reject**.
   The DecMan dApp offers the party only on your wallet's network, because
   your node hosts the party there. A dApp that does not ask for that
   network, or that requires another one, is refused at once.
   If the party that you chose leaves your parties, choose a party again.
   Until then, **Approve** stays off, even if that party comes back.
5. The dApp now lists the party as its account. **Disconnect** ends the
   connection.

A dApp may list another namespace, such as `eip155`, as optional. It then
gets only the Canton party, and the review names the namespaces that it does
not get. A dApp that requires another namespace is refused at once with
WalletConnect's error 5104, and the page says why. Current WalletConnect
clients send every namespace as optional. Older clients can mark one as
required.

WalletKit keeps the connections and their keys in this browser's storage, one
set per owner. Only one tab per owner runs WalletConnect. Another tab of the
same owner says so. The tab takes a lock through the browser's Web Locks API.
A browser offers that API only over HTTPS or on localhost. Without it,
WalletConnect does not start, and the page says why.

### What a connected dApp can do

| Method                      | What the DecMan dApp does                                                          |
| --------------------------- | ---------------------------------------------------------------------------------- |
| `canton_status`             | Answers at once: connected, and whether your wallet is on the connection's network |
| `canton_getActiveNetwork`   | Answers at once with the connection's network                                      |
| `canton_listAccounts`       | Answers at once with the party                                                     |
| `canton_getPrimaryAccount`  | Answers at once with the party                                                     |
| `canton_ledgerApi`          | Sends a read to your node through your wallet, see below                           |
| `canton_prepareSignExecute` | Waits for your review. This build cannot propose it yet                            |
| `canton_signMessage`        | Refuses: the party has no single key that could sign                               |

The party has several keys, so its account has an empty `publicKey`. The
refusal of `canton_signMessage` also stops the SDK's Sign-In-With-Canton. A
dApp that signs users in that way cannot log in a party with several owners.

`canton_ledgerApi` takes only reads, and every read must name the connected
party and no other. A read may hold only the fields that Canton documents for
it and that the BitSafe wallet takes. The DecMan dApp refuses commands, reads
for any party and unknown fields, and it writes each refused read to the dApp
history. Your wallet sends the read with your rights, and may refuse a read
as a party other than your own. A connection may have 4 reads running at
once. A read that your wallet does not answer in 30 seconds fails with
-32603.

The dApp SDK sends the query parameters `limit` and `stream_idle_timeout_ms`
on the active contracts and updates reads. The DecMan dApp takes them there
and refuses any other query. It does not send them to your wallet, because
the wallet refuses a query. It returns at most `limit` items itself. The
wallet still returns at most 100 items for a read, whatever `limit` asks.

While your wallet is on another network than the connection, the DecMan dApp
answers reads and transactions with 4901. `canton_status` then says that the
network is not connected. Switch your wallet back, or connect the dApp
again.

An answer may have at most 90,000 characters, because the relay refuses
larger messages. A read of many holdings can pass that limit. The DecMan dApp
and the BitSafe wallet both refuse paging, so such a read fails with -32603.
A dApp can ask for fewer items with `limit`. Issue #766, a run with a real
dApp, checks whether this matters.

A transaction acts as the connected party only. The DecMan dApp refuses an
`actAs` or `readAs` that names another party. Then it waits on **dApp
requests** for your review. The page shows each command, its template, choice
and arguments, and how long the dApp waits. **Reject** tells the dApp that
you rejected it. Once the transaction path is wired in, **Propose to the
owners** turns the transaction into a proposal that the owners sign. In this
build, that button stays off and the page says why.

### Outcomes and expiry

The outcomes below need the transaction path. In this build, a dApp's
transaction ends only when you reject it or when its request expires.

- Once the ledger runs the transaction, the dApp gets the executed
  transaction with its update id. If an owner rejects the proposal, its
  proposer withdraws it or its deadline passes, the dApp gets error 4001 with
  the reason. A failed execution gives error -32603.
- A WalletConnect request expires 15 minutes after the dApp sends it, unless
  the dApp sets another time. A request that expires before your review is
  dropped, and nothing is proposed.
- Owners may need longer than the dApp waits. When the dApp has stopped
  waiting, it gets the outcome as a `txChanged` event instead, as long as
  the connection lasts. On approval it also gets a `pending` event.
- The DecMan dApp reads an outcome through your wallet's node. So it reads
  the outcome only while your wallet is on the proposal's network.
- If the answer does not go out while WalletConnect still holds the request,
  the DecMan dApp sends it again at its next check, or after a reload. It
  never offers that transaction for your review again.
- **dApp history** lists the connections, the refused requests and the
  transactions with their outcomes, and how the outcome went out. It keeps
  nothing secret, in this browser's local storage, for you alone. Answered
  reads are not listed. It keeps about 200 entries. It drops the oldest
  refused requests first, then the oldest other settled entries. A
  transaction that waits for the owners, or whose answer is still due, always
  stays, also when you clear the history.

### Not standardized yet

No standard defines Canton over WalletConnect yet. The DecMan dApp follows
the convention of Digital Asset's dApp SDK (`@canton-network/dapp-sdk`) and
its example wallet: the `canton` namespace, chains such as `canton:devnet`,
the party id URL-encoded in the account, and CIP-103 methods with a
`canton_` prefix. This namespace is provisional and may change once the
standard exists.

WalletConnect support uses Reown WalletKit and `@walletconnect/core`, which
come under the WalletConnect Community License, not an open source license.
Portions © 2025 Reown, Inc. All Rights Reserved.

## Layout

- `src/` holds the Rust code. `cargo test -p decman-dapp` runs its tests.
- `frontend/src/checks.ts` wraps the WebAssembly exports with TypeScript types.
- `frontend/src/walletExtension.ts` talks to CIP-103 wallet extensions.
- `frontend/src/session.ts` logs a tab in with a wallet extension.
- `frontend/src/signingInfo.ts` reads and writes the signing info.
- `frontend/src/ledger.ts` calls the JSON Ledger API, directly or through the
  wallet.
- `frontend/src/proposalStore.ts` keeps the last read of the request
  contracts, what this tab saw each host do, and the transactions it ran.
- `frontend/src/settings.ts` keeps the covalidators and the registries.
- `frontend/src/onboarding.ts` creates the party on the participants.
- `frontend/src/transactions.ts` proposes, signs and runs a shared party's
  transactions.
- `frontend/src/registry.ts` calls a Token Standard registry.
- `frontend/src/tokenStandard.ts` reads a shared party's holdings and
  proposes its sends and accepts.
- `frontend/src/walletconnect/` makes the dApp a party's wallet over
  WalletConnect. `walletKit.ts` is the only file that talks to WalletKit.
  `walletconnect/transactions.ts` defines `TransactionProposer`, and
  `proposerAdapter.ts` is where the transaction path plugs in.
- `frontend/src/pages/` holds one file per page.
- `npm test` runs the frontend tests in `frontend/src/**/*.test.ts` and
  `*.test.tsx`. They load the WebAssembly module, so run `npm run build`
  first. A fake wallet extension, fake participants and a fake ledger of
  proposal and token contracts in `frontend/src/test/` stand in for real
  ones. The tests fake a registry's HTTP API. The page tests render in jsdom.
