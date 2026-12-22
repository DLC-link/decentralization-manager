# DecMan dApp operator guide

This guide is for the operators of owner nodes and covalidators. It also helps
owners who prepare a party with their operators. The [index](README.md#terms)
defines the terms.

## Roles

A decentralized party that the dApp creates has two kinds of host:

- **Owner nodes.** Each owner node hosts the wallet party of at least one
  owner. The owner's wallet reaches the node.
- **Covalidators.** A covalidator hosts the decentralized party in addition to
  the owner nodes. It holds no owner key.

Owners can share a node. The hosts of the party are the distinct owner nodes
and the covalidators. A covalidator that is also an owner node adds no host.

Every host must consent to host the party. The dApp never works around this
consent.

## What each node needs

| Need                                                      | Owner node | Covalidator only |
| --------------------------------------------------------- | ---------- | ---------------- |
| The package, uploaded and vetted                          | Yes        | No               |
| A JSON Ledger API that the owner's wallet reaches         | Yes        | No               |
| A connection to the synchronizer of the proposal          | Yes        | Yes              |
| Vetting of the packages that the decentralized party uses | Yes        | Yes              |
| Uptime after the party exists                             | Yes        | Yes              |

## Owner nodes

### Upload and vet the package

Each owner node must vet the package before its owners create or sign a
proposal. [Package vetting](PACKAGE_VETTING.md) gives the steps.

### Let the wallet reach the node

The dApp reaches an owner node only through the owner's wallet. The wallet
passes these calls to the node's JSON Ledger API:

| Call                                          | Use                                          |
| --------------------------------------------- | -------------------------------------------- |
| `GET /v2/parties/participant-id`              | The node's id, at login                      |
| `GET /v2/state/connected-synchronizers`       | The synchronizer, when the owner proposes    |
| `POST /v2/parties/external/generate-topology` | The topology format, when the owner proposes |
| `GET /v2/state/ledger-end`                    | Whether the ledger moved                     |
| `POST /v2/state/active-contracts`             | The proposals of the owner                   |
| `POST /v2/parties/external/allocate`          | The node's consent to host the party         |
| `GET /v2/parties/{partyId}`                   | Whether the node hosts the party             |

The dApp also submits commands through the wallet's `prepareExecuteAndWait`
method. The wallet prepares, signs and submits each command as the wallet
party.

The wallet's access to the node must allow each of these calls. Check the
allocate call in particular. Its request names no user. So Canton accepts it
only from a user with admin rights, such as participant-admin rights.

`POST /v2/parties/external/generate-topology` allocates nothing. The dApp uses
its answer only to learn the topology format of the synchronizer.

### Keep one synchronizer

The proposer's owner node must connect to exactly one synchronizer. The dApp
refuses to propose otherwise. Every owner node must connect to the
synchronizer that the proposal names.

## Covalidators

A covalidator does not need the package. It is not a stakeholder of a
proposal. The localnet test in CI gives the package to the owner nodes only,
and the covalidator still hosts the party.

A covalidator consents when it approves its hosting request. A hosting request
is a `PartyToParticipant` topology transaction that waits for the signature of
the covalidator.

Today the dApp sends this approval itself, as a stand-in:

- An owner adds the covalidator on the **Settings** page, with the URL of its
  JSON Ledger API and a token.
- The dApp sends the approval with a button that it marks as a stand-in.
- The button works only after the owner node of that owner has received the
  party.
- The token needs admin rights, such as participant-admin rights, because the
  request names no user.
- The browser stores the token as plain text. Use the stand-in only on test
  networks, with short-lived tokens. Never give a production token.
- After the token expires, the owner uses **Replace token**. The proposal does
  not end.

Planned: nodes that run DecMan approve a hosting request automatically, under
the policy of their operator.

Before you agree to host a party, check its confirmation threshold. If the
threshold equals the number of hosts, one offline host blocks every
transaction of the party.

## Limits

| Limit                                     | Value                 |
| ----------------------------------------- | --------------------- |
| Owners for each party                     | 2 to 10               |
| Contracts for each read                   | 100                   |
| Proposal deadline                         | 7 days after creation |
| Synchronizers of the proposer's node      | Exactly 1             |
| Timeout of a direct call to a covalidator | 30 seconds            |
| Wait for one background poll              | 60 seconds            |

### Contracts for each read

The dApp reads the proposals of an owner in one read. One read returns at most
100 contracts. When a read returns 100 contracts, the dApp warns that some
proposals may be missing.

A complete proposal stays on the ledger, because the party list comes from the
complete proposals. So the number of proposals on the ledger grows with each
party that an owner creates. At 100 proposals, the owner sees this warning.

### Namespace threshold

Every party with the same owners shares one namespace, and so one namespace
threshold. The dApp creates the namespace definition at serial 1 only. So a
second party with the same owners must use the same namespace threshold.
Canton refuses a different one, and the dApp shows the node's own text.

## Deadlines

- The deadline of a proposal is 7 days after its creation.
- From the deadline on, the contract refuses signatures and rejections. The
  browser refuses them too.
- After the deadline, any owner can **Close** an open proposal. Close
  archives the contract. The contract refuses Close before the deadline.
- After the deadline, any owner can also **Close** an invalid proposal: the
  contract says that every owner signed, but a signature fails in the browser.
  The party id is then free for a new proposal. A valid complete proposal
  stays.
- A rejection or a withdrawal archives the proposal at once, for every owner.
- The hosting has no deadline in the dApp. Each owner's tab sends the party to
  its owner node only while the tab is visible and the wallet has the
  owner's account selected. So each owner must open the dApp after the last
  signature.

## What to monitor

On each owner node, monitor these items:

- The package stays vetted.
  [Package vetting](PACKAGE_VETTING.md#check-the-vetting) gives the command.
- The node keeps its connection to the synchronizer. Use
  `GET /v2/state/connected-synchronizers`.
- The node hosts each decentralized party that its owners created.
  `GET /v2/parties/{partyId}` must report the party with `"isLocal": true`.
- Refused `AllocateExternalParty` calls in the node's logs.
- The number of proposals on the ledger for each wallet party. From 100 on, the
  dApp can miss proposals.

On each covalidator, monitor these items:

- Hosting requests that wait for the node's approval. The topology read
  service of the Admin API lists them.
- The node hosts each party after its approval.
  `GET /v2/parties/{partyId}` must report `"isLocal": true`.

On every host, monitor these items:

- The uptime of the node, compared with the confirmation threshold of each
  party.
- The vetting of the packages that each decentralized party uses. A host must
  vet them to confirm the party's transactions.

This example checks whether a node hosts a party. Set `API` to the node's JSON
Ledger API, `TOKEN` to a valid token, and `PARTY_ID` to the party id:

```sh
curl -fsS "$API/v2/parties/$PARTY_ID" \
  -H "Authorization: Bearer $TOKEN" \
  | jq '.partyDetails[] | {party, isLocal}'
```
