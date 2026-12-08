# Architecture Overview

The Decentralized Party Manager (DecMan) enables multiple organizations to jointly control a single Canton party identity without any central authority. It automates the multi-party topology operations, contract deployment, and governance workflows required to create and manage shared party namespaces on Canton blockchain networks.

## Core Concepts

If you are new to Decentralization Manager, read [How Decentralization Manager works](HOW_IT_WORKS.md) first. That page explains how the participant nodes, the parties, the three thresholds and `GovernanceRules` connect.

### Decentralized Namespace Definition (DNS)

A decentralized namespace is a Canton topology primitive that allows multiple participants to jointly own a single party identity. The namespace is computed as a **SHA-256 domain-separated hash** of the initial owners' namespace fingerprints:

```
HashPurpose = 37 (DecentralizedNamespaceNamespace)

hash = SHA-256(
    purpose_id[4 bytes, big-endian]
    for each namespace in sorted(owners):
        length(namespace_utf8)[4 bytes, big-endian]
        namespace_utf8[variable]
)

result = "1220" + hex(hash)   // Multihash SHA-256 prefix
```

Key properties:
- The hash is **immutable** -- it is computed once from the initial set of owners and never changes
- Owners are sorted lexicographically before hashing for determinism
- The threshold (minimum signers required) defaults to `ceil(n/2)` (a bare majority for even `n`), is configurable when the party is created, and can be changed later via the change-threshold workflow
- Adding or removing members, or changing the threshold, updates the `DecentralizedNamespaceDefinition` mapping but does not change the namespace hash itself

### PartyToParticipant (P2P)

The PartyToParticipant topology mapping connects a decentralized party to its hosting participants. Each entry includes:
- The party ID (derived from the decentralized namespace)
- The hosting participant's ID
- The participant's permission level (Submission, Confirmation, Observation)
- Daml signing keys embedded in the mapping (Canton 3.4+)

### Threshold Model

A decentralized party has three thresholds. Each one counts a different thing:

| Operation | Threshold |
|-----------|-----------|
| Topology changes (DNS/P2P) | `ceil(n/2)` of namespace owners must sign by default (bare majority for even `n`); set at creation and adjustable via the change-threshold workflow |
| Transaction confirmation (P2P) | Hosting participants that must confirm; equal to the namespace threshold unless set apart at creation or by change-threshold. Kick and add-party keep the two equal when they already are |
| Governance actions (`GovernanceRules.threshold`) | The number of member-party confirmations that a governed action needs. Deploy Contracts sets it. The dialog suggests two thirds of the hosts, rounded up, with a minimum of 2. An API request with no value uses the namespace threshold. After deployment, it changes separately from the topology thresholds |

The party's Daml signing keys have their own threshold, `party_signing_keys.threshold` in P2P. DecMan sets it to the namespace threshold each time it changes the topology. A topology change made directly through Canton can set the two apart. Deploy Contracts is the only DecMan workflow that submits as the party, so it is the only one that needs these signatures.

### Key Types

The system manages three distinct key types:

| Key | Algorithm | Purpose |
|-----|-----------|---------|
| Namespace key | Ed25519 (Canton) | Signs topology proposals (DNS, P2P) |
| Daml signing key | Ed25519 (Canton) | Signs ledger transactions |
| Noise key | secp256k1 | Authenticates P2P communication between nodes |

## System Components

```
                                 Internet
                                    |
           +------------------------+------------------------+
           |                        |                        |
   +--------------+         +--------------+         +--------------+
   | Participant 1|         | Participant 2|         | Participant 3|
   |              |         |              |         |              |
   | +----------+ |  Noise  | +----------+ |  Noise  | +----------+ |
   | |HTTP :8080| |<------->| |HTTP :8080| |<------->| |HTTP :8080| |
   | |Noise:9000| |  (P2P)  | |Noise:9000| |  (P2P)  | |Noise:9000| |
   | +----+-----+ |         | +----+-----+ |         | +----+-----+ |
   |      |       |         |      |       |         |      |       |
   |      v       |         |      v       |         |      v       |
   | +----------+ |         | +----------+ |         | +----------+ |
   | |Canton    | |         | |Canton    | |         | |Canton    | |
   | |Admin API | |         | |Admin API | |         | |Admin API | |
   | |Ledger API| |         | |Ledger API| |         | |Ledger API| |
   | +----------+ |         | +----------+ |         | +----------+ |
   +--------------+         +--------------+         +--------------+
```

### HTTP Server (actix-web)

The HTTP server serves the embedded React frontend and exposes REST endpoints for managing decentralized parties. Key responsibilities:
- Serving the single-page application (embedded at compile time via `build.rs`)
- Proxying topology and governance queries to Canton APIs
- Triggering and monitoring multi-party workflows
- Managing authentication tokens via Keycloak or Auth0

Payload limit: 100 MB (for DAR file uploads).

### Noise Protocol Server

Each node runs a Noise Protocol server for secure peer-to-peer communication:

- **Handshake pattern**: `NN_PSK2` (no static keys in handshake, PSK injected at message 2)
- **PSK derivation**: ECDH shared secret from secp256k1 keys (`SharedSecret::new(peer_pubkey, our_secret)`)
- **Identity**: Peers identify via compressed secp256k1 public key (33 bytes)
- **Transport**: HTTP-over-Noise via `hyper-noise` (each message is an HTTP request/response)

The server handles two categories of connections:
1. **Heartbeat pings** -- peers ping each other every 5 seconds to track connectivity
2. **Workflow messages** -- coordinator sends commands, peers return results

### Canton gRPC Client

The application communicates with Canton via gRPC using the following services:

**Admin API services:**
| Service | Purpose |
|---------|---------|
| `TopologyManagerReadService` | Query DNS, P2P, and other topology mappings |
| `TopologyManagerWriteService` | Submit topology proposals and authorize transactions |
| `VaultService` | Manage key vaults (generate keys, sign, export) |
| `IdentityInitializationService` | Query participant ID |
| `SynchronizerConnectivityService` | Discover synchronizer IDs, disconnect and reconnect during ACS import |
| `PackageService` | Upload DAR files, list vetted packages |
| `PartyManagementService` (`canton.admin.participant.v30`) | Offline party replication: `ExportPartyAcs`, `ImportPartyAcs`, `GetHighestOffsetByTimestamp`, `ClearPartyOnboardingFlag` |

**Ledger API services:**
| Service | Purpose |
|---------|---------|
| `CommandService` | Submit and execute Daml commands |
| `StateService` | Query active contracts |
| `UserManagementService` | Query user rights |
| `PartyManagementService` (`ledger.api.v2.admin`) | Query party metadata and annotations |
| `InteractiveSubmissionService` | Prepare and execute multi-party interactive submissions |
| `UpdateService` | Read transaction updates by offset |
| `EventQueryService` | Look up create/archive events for a contract |

### Workflow Engine

Each workflow type is modeled as a state machine with a defined step sequence. The engine:
1. Advances through steps sequentially
2. Sends commands to peers at steps that require their participation
3. Waits for all peer responses before advancing
4. Executes coordinator-only steps (proposal creation, submission) locally

A cancel stops a run, except while the coordinator writes topology. A submit
can be two transactions, and a cancelled run never resumes, so a cancel in the
middle leaves the party half-changed. The cancel endpoint answers 409 while a
coordinator submit, the add-party clearing submit, the onboarding DNS or final
submit, or the legacy-key signing runs, and the run goes on. The operator
cancels again when the write ends. A cancel that wins first marks the run
cancelled, and the write then sends nothing. This covers kick, add-party,
change-threshold, rotate-key and onboarding.

A cancel between two steps works, and a write that already landed stays. Such a
cancel stops the later steps: for example the legacy-key retirement, or the
rotate-key record step. The wait for the other members to finish the retirement
is not a write, so a cancel works then too. The proposal-creation steps and the
DAR upload are not covered, because they write outside this lock.

A peer run that its coordinator cancelled stops at the next command from that
coordinator. The coordinator sends the cancel on an operator cancel, and after
another peer declines. The peer row stays Cancelled when its task ends
normally, and becomes Failed when its task fails. A retry reopens only a run
that is still Failed, on the coordinator and on its peers.

## Coordinator / Peer Model

The system uses a coordinator/peer pattern for multi-party operations. Any participant can serve either role -- it is determined per-workflow, not per-node.

### Coordinator

The coordinator is the participant that initiates a workflow. Responsibilities:
- Sends invitations to selected peers via Noise protocol
- Waits for peers to accept and connect
- Orchestrates the step sequence (sends commands, collects results)
- Performs coordinator-only operations (proposal creation, Canton submissions)
- Runs a Noise server that peers poll for commands

### Peer

An peer participates in a workflow initiated by another participant. Responsibilities:
- Receives an invitation via heartbeat connection
- User accepts/declines via UI (stored as pending invitation)
- Connects to coordinator's Noise server as a client
- Polls for commands via `GetNextCommand` message
- Executes commands locally (key generation, signing)
- Sends results back to coordinator

### Invitation Flow

```
Coordinator                           Peer
    |                                     |
    |--- InviteOnboarding (Noise) ------->|
    |<-- Ack ----------------------------|
    |                                     |
    |    [User sees pending invitation    |
    |     in UI and clicks "Accept"]      |
    |                                     |
    |<-- GetNextCommand (polling) --------|
    |--- Wait / Command ----------------->|
    |<-- Data / StatusUpdate -------------|
    |    ...                              |
    |--- Disconnect --------------------->|
```

### Coordinator / Peer Trust Model

A coordinator drives the protocol; a peer executes what it is told. The two are
not equally trusted, and the boundary matters because a peer's Canton
participant holds keys that can authorize topology changes for the
decentralized party.

**What the coordinator is trusted for.** Sequencing the run: deciding which
step happens when, aggregating signatures, and submitting the result. It also
builds the payloads — the topology proposals, the DAR bytes, the prepared
ledger submissions.

**What the coordinator is not trusted for.** The *content* of those payloads. A
coordinator that is compromised, or simply running modified code, can put
anything in them. The Noise channel proves who the coordinator is, not that
what it sends is what the peer's operator agreed to.

**Where the peer's consent lives.** The invitation. The operator sees the
party, the members, the threshold, the participant being added or removed and
the DAR filenames and hashes, and accepts once per run. That invitation is
persisted on the peer's `workflow_runs` row and is the reference for
everything that follows (`workflow::validation::PeerExpectations`).

**What the peer checks before it signs or installs anything:**

- The command belongs to the accepted workflow kind. A Contracts invitation
  cannot be used to drive a kick.
- Topology proposals decode to the expected mapping kind, target the accepted
  party, carry exactly the accepted member set, keep this node's namespace
  among the owners, and use the accepted namespace and confirmation
  thresholds. For onboarding — where the party does not exist yet — the peer
  instead checks that the decentralized namespace really is the hash of the
  proposed owner set, and that the P2P proposal is for the namespace it signed
  in the DNS step.
- For kick / add-party / change-threshold, the peer reads the party's current
  namespace definition and `PartyToParticipant` from the synchronizer and
  requires each proposal to be exactly the expected change: change-threshold
  keeps the owners and signing keys as they are, and add-party adds at most
  one of each (none to the owners when a former host is hosted again). Only
  add-party hosts a participant the current mapping does not, and only one.
  Only a kick stops hosting one, and only the participant its invitation names.
  A kick removes exactly one owner, and that owner must be the key the invitation
  names. It removes a host only when the member hosts the party. It removes
  every signing key above one per host left. A kick that removes no host must
  name the owner key, because nothing else ties the removal to the invitation.
  The peer also checks the named key against the owner keys it has on record.
  The key must be the departing host's recorded key, and no staying host's.
  The peer refuses while it has no current key on record for a host. It also
  refuses a namespace in force that still lists the key. Accepting a kick
  refreshes the party and asks the peers for their keys first. A kick
  invitation without an owner key comes from an older coordinator, and its
  DNS proposal must keep one owner per member.
  Otherwise the owner count is not held to the member count, because a member
  can own the namespace without hosting the party. The new member also pins the added owner and
  key to its own, and refuses the proposal if its own key bundle is missing.
  A party whose keys still sit in a legacy `PartyToKeyMapping` may drop
  departed members' keys, and may gain only the new member's key on
  add-party. A topology read that fails refuses the proposal. A proposal at
  the head serial that equals the head mapping is already in effect, so the
  peer signs it without the delta check. Only a coordinator built before #448
  sends one: it proposed with `Authorize` against the synchronizer, which puts
  a threshold-1 namespace in force at once. The same serial with any other
  mapping is refused, and so is every serial but the head serial + 1: Canton
  checks the serial only on submission, so a signature on a later serial could
  be held back and submitted against a state the peer never checked.
- For rotate-key, the peer reads the party's current `PartyToParticipant`.
  The proposal must keep every host entry as it is, including its permission
  and onboarding state. It must also keep the confirmation threshold and the
  signing threshold in force. The inline keys' threshold is in force, or the
  legacy mapping's when the party has no inline keys. It may remove only the key its invitation names, and it must add
  exactly one new key. The peer must have a key on record for every other
  host, and each of those keys must stay. Its records must name the removed
  key as the coordinator's. The one key left over is the coordinator's new
  key, and the peer later records only that key for the coordinator. Without
  these checks, a coordinator could swap or drop another member's key, or
  keep a departed member's key. Before the coordinator invites anyone, it
  requires every other member to be a configured peer and to list the
  `rotate-key` feature in its Health reply.
- Prepared ledger submissions are re-hashed locally from the transaction that
  accompanies them (`canton_hash`), so a signature can only ever authorize the
  transaction the peer can inspect, and that transaction must act as the
  accepted party. A hashing scheme this node cannot reproduce is refused
  rather than signed blind.
- DAR files match the filenames *and* the SHA-256 hashes named in the
  invitation, so a coordinator cannot get different code vetted under an
  accepted name.

Any mismatch fails the step. Repeated mismatches abort the peer run.

A peer that aborts its run reports why to the coordinator. The coordinator
also counts out a peer it has not heard from for 10 minutes, heartbeats
included. It fails the run, naming the peer and the reason, once the step it
is on can no longer reach its peer quorum.

**What this does not cover.** The checks bound what a coordinator can obtain a
signature for; they do not make the coordinator trustworthy. Six gaps remain,
and they are load-bearing enough to state rather than imply:

- **During onboarding a peer cannot verify the other members' namespaces or
  signing keys.** It only ever sends its own key bundle to the coordinator and
  never sees the others', so it can confirm that it was not excluded but not
  that the rest of the owner set and key set belong to the members named in the
  invitation. A DNS proposal needs `threshold` signatures rather than all of
  them, so a namespace or key belonging to a member that does not sign can be
  substituted without any signer noticing. Kick / add-party / change-threshold
  close this against the on-chain state (above). Onboarding cannot: the party
  does not exist yet, so there is nothing to compare against. Closing it needs
  a protocol change, such as peers exchanging key bundles or each contributor
  attesting the coordinator's aggregated bundle.
- **An add-party DNS does not tie the added owner to the new member.** Only the
  new member knows its own namespace, and Canton authorizes an added owner with
  that owner's key plus the existing owners' quorum, not with the new
  participant. A coordinator can add an owner it holds in place of the new
  member's: the existing members see one added owner and sign, and the new
  member's refusal blocks only the P2P, where an added host must sign. Closing
  this needs an attestation of the added owner from the new member's
  participant namespace key.
- **A kick ties the removed owner to the kicked member only through each
  peer's records.** Each member reports its own owner key over
  `RequestOwnerKeys`, and a peer keeps one holder on record for each key. A
  member that reports another member's key before that member does keeps the
  record, so its kick would remove the other member's key. A later report of
  the same key is refused and logged. The signing key a kick drops is not tied
  to any member. Only the member whose key vanishes can catch it. Closing this
  needs an attested key bundle for each member.
- **A legacy `PartyToKeyMapping` does not bound how many keys a proposal
  drops.** It still holds departed members' keys, so the removal count is not
  checked for any workflow kind. A change-threshold or add-party can drop a
  member's key and keep a departed member's key, and Canton then requires the
  departed key to sign, so the holder of that key has to collude. A kick needs
  no collusion: the proposal can keep the kicked member's key and drop a
  surviving member's instead, and the key it keeps belongs to the member being
  kicked.
- **Contracts approvals pin the creates as well as the acting party.** The
  invitation commits to each resolved package/module/template and its normalized
  argument hash. Peers persist those commitments on acceptance, recompute the
  prepared transaction hash, pin `act_as` to the accepted party, and require
  exactly one matching create per commitment in the accepted order. Exercises,
  extra nodes, and substitutions are refused. Operators must still approve the
  intended commitments; accepting a malicious invitation authorizes its stated
  creates. Older invitations without commitments fail closed and must be restarted.
- **An older coordinator may send an invitation without the DAR hashes.** The
  peer then checks filenames only and logs a warning, so a network mid-upgrade
  keeps working. This is the only leniency left for an absent field, alongside
  the onboarding threshold; every other absent pin fails closed.
- **An older peer refuses two different thresholds.** A peer built before the
  confirmation threshold holds both P2P thresholds to the namespace threshold.
  It refuses to sign any proposal that sets them apart. A proposal that keeps
  them equal is exactly what it expects.

Governance confirm/execute is not covered here and does not need to be: the peer
builds those commands locally and the Daml layer re-validates them against the
on-ledger proposal.

## Communication Protocol

### Wire Format

All Noise protocol messages use a binary wire format:

```
+------------------+--------------------+------------------+
| MessageType (2B) | PayloadLength (4B) | Payload (var)    |
| big-endian u16   | big-endian u32     | raw bytes        |
+------------------+--------------------+------------------+
```

Minimum message size: 6 bytes (type + length with zero payload).

### Message Categories

**Commands (0x0001 - 0x000F, 0x0020 - 0x002F):** Sent by coordinator to peers.

| Code | Name | Payload | Description |
|------|------|---------|-------------|
| 0x0001 | UploadDars | Encoded DAR files | Upload DAR files to local Canton node |
| 0x0002 | GenerateKeys | JSON OnboardingConfig | Generate namespace + Daml keys |
| 0x0003 | SignDns | Binary DNS proposal | Sign DNS topology proposal |
| 0x0004 | SignP2p | Binary P2P proposal | Sign P2P topology proposals |
| 0x0005 | SignSubmissions | Config + prepared files | Sign ledger submissions |
| 0x0006 | StatusUpdate | UTF-8 status text | Status update from peer |
| 0x0007 | Disconnect | (empty) | Workflow complete, disconnect |
| 0x0008 | GetNextCommand | (empty) | Peer polls for next command |
| 0x0009 | SignKick | Config + kick proposals | Sign kick topology proposals |
| 0x000A | Ping | (empty) | Heartbeat ping |
| 0x000C | RequestOwnerKeys | (empty) | Request a peer's namespace owner keys |
| 0x000D | ListPeers | (empty) | Request a peer's known-peer list |
| 0x000E | RequestMemberParty | (empty) | Request a peer's member party |
| 0x000F | Health | (empty) | Health probe |
| 0x0020 | GenerateAddPartyKeys | JSON add-party config | New member generates its namespace + Daml keys (others skip) |
| 0x0021 | SignAddParty | Config + add-party proposals | Sign the add-party DNS + P2P proposals |
| 0x0022 | ImportAcs | ACS snapshot | New member imports the party's ACS (others skip) |
| 0x0023 | ClearOnboardingFlag | JSON clear config | New member drives `ClearPartyOnboardingFlag` (others skip) |
| 0x0024 | SignClearOnboarding | Clearing proposal or skip marker | Sign the onboarding-flag clearing proposal |
| 0x0025 | SignChangeThreshold | Config + threshold proposals | Sign the change-threshold DNS + P2P proposals |

**Invites (0x0010 - 0x001F):** Sent during heartbeat to invite peers.

| Code | Name | Description |
|------|------|-------------|
| 0x0010 | InviteOnboarding | Invite to onboarding workflow |
| 0x0011 | InviteKick | Invite to kick workflow |
| 0x0012 | InviteContracts | Invite to contracts workflow |
| 0x0013 | InviteDars | Invite to DARs upload workflow |
| 0x0014 | CancelInvite | Cancel a previously sent invitation |
| 0x0015 | RetryWorkflow | Coordinator tells peers to retry a failed run |
| 0x0016 | DeclineInvitation | Peer declines an invitation, or reports that it gave up on an accepted run (`abandoned`) |
| 0x0017 | InviteAddParty | Invite to add a new member to a decentralized party |
| 0x0018 | InviteChangeThreshold | Invite to change a decentralized party's threshold |
| 0x001A | QueryInvitationStatus | Coordinator asks a peer what it did with a DAR run's invitation |

**Responses (0x0100 - 0x01FF):** Replies from coordinator or peer.

| Code | Name | Description |
|------|------|-------------|
| 0x0101 | Ack | Acknowledgement |
| 0x0102 | Data | Generic data payload |
| 0x0103 | Error | Error message |
| 0x0104 | Ready | Peer is ready |
| 0x0105 | Wait | No command ready, poll again |
| 0x0106 | Pong | Heartbeat response |
| 0x0107 | OwnerKeys | Namespace owner keys (reply to RequestOwnerKeys) |
| 0x0108 | PeerList | Known-peer list (reply to ListPeers) |
| 0x0109 | MemberPartyResponse | Member party (reply to RequestMemberParty) |
| 0x010A | HealthResponse | Health status (reply to Health) |
| 0x010B | Busy | Node is busy with another workflow |
| 0x010C | InvitationStatus | Peer's answer about the invitation (reply to QueryInvitationStatus) |

**Data Transfers (0x0200 - 0x02FF):** Peer data uploads to coordinator.

| Code | Name | Description |
|------|------|-------------|
| 0x0201 | KeysUpload | Generated public keys |
| 0x0202 | DnsSignature | Signed DNS proposal |
| 0x0203 | P2pSignatures | Signed P2P proposals |
| 0x0204 | SubmissionSignatures | Signed ledger submissions |
| 0x0205 | KickSignatures | Signed kick proposals |
| 0x0206 | AddPartyKeysUpload | New member's generated keys + participant id |
| 0x0207 | AddPartySignatures | Signed add-party DNS + P2P pair |
| 0x0208 | AddPartyClearSignatures | Signed onboarding-flag clearing proposal |
| 0x0209 | AddPartyClearProposal | The clearing proposal the new member authored |
| 0x020A | ChangeThresholdSignatures | Signed change-threshold DNS + P2P pair |

**Chunked Transfer (0x0300 - 0x03FF):** For payloads exceeding 1 MiB.

| Code | Name | Payload | Description |
|------|------|---------|-------------|
| 0x0300 | ChunkedCommand | command_type(2B) + total_size(4B) + chunk_count(4B) | Announce chunked transfer |
| 0x0301 | GetChunk | chunk_index(4B) | Request specific chunk |
| 0x0302 | Chunk | chunk_index(4B) + chunk_data(var) | Chunk data response |

Chunk size: 1 MiB (`CHUNK_SIZE`). Chunking is required for payloads exceeding `MAX_PAYLOAD_SIZE` (1 MiB). An assembled chunked response is capped at 16 MiB (`MAX_CHUNKED_TOTAL_SIZE`).

A new peer does not download the chunked bundle of a Dars run. It leaves the bundle on the coordinator and pulls each DAR with `RequestDar`. The 16 MiB cap then applies to each DAR, not to the whole set. A coordinator starts a run whose bundle is above 16 MiB only when every invited peer lists `per-dar-pull`. For a DAR above 16 MiB, the coordinator announces the size and serves no chunks. The peer then names the DAR, its size and the limit.

A reply to a DAR pull, or to one of its chunk fetches, may carry at most `MAX_REPLY_SIZE`: one chunk with its index, the frame header and the longest routing instance. The read stops once such a reply passes it. Other replies, such as owner keys and peer lists, go out inline whatever their size, and are read whole. So is a chunk of a workflow command, which `NoiseClient::request_chunk` fetches. Every caller reads at most 4 KiB of a refusal, which is a reply with a status other than 200. Every reply body that stalls ends at the request timeout.

### Security

- **PSK derivation**: Each peer pair derives a unique PSK via secp256k1 ECDH. The coordinator's secret key and the peer's public key (or vice versa) produce a shared secret used as the Noise PSK.
- **Peer allowlist**: Only peers registered in the database can establish connections. Unknown public keys are rejected.
- **Transport encryption**: All data is encrypted by the Noise protocol after handshake completion.

## Workflows

### Onboarding (Decentralized Party Creation)

Creates a new decentralized party with multiple hosting participants.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for all invited peers to connect |
| 2 | GenerateKeys | All | Each participant generates namespace + Daml signing keys via Canton Admin API |
| 3 | CreateProposals | Coordinator | Compute decentralized namespace hash, create DNS and P2P topology proposals |
| 4 | SignDns | All | Each participant signs the DNS proposal with their namespace key |
| 5 | SubmitDns | Coordinator | Submit signed DNS proposal to Canton, wait for topology propagation (30s) |
| 6 | SignP2p | All | Each participant signs P2P proposals with their namespace key |
| 7 | SubmitFinal | Coordinator | Re-sign the aggregate against the synchronizer store (the coordinator's namespace key only resolves once the DNS is active), verify the owner threshold is met, submit signed P2P proposals, wait for propagation |
| 8 | Complete | All | Disconnect peers, workflow finished |

**Canton API calls:**
- `VaultService.GenerateKey` -- Generate namespace and signing keys (step 2)
- `VaultService.ExportKeyPair` -- Export public keys for proposal creation (step 2)
- `TopologyManagerWriteService.Authorize` -- Sign topology proposals (steps 4, 6)
- `TopologyManagerWriteService.AddTransactions` -- Submit signed proposals (steps 5, 7)

**Minimum participants:** 2

### Kick (Remove Participant)

Removes a member from an existing decentralized party. The member is a hosting
participant, or a namespace owner that does not host the party. A member that
removed its own hosting entry is one of the second kind, and it can leave its
signing key in the party. Kicking such an owner removes its owner key and that
leftover key, and every host stays. Any kick also removes the keys other
members left behind, so one key per host stays. That needs every remaining
host's reported signing key. When the hosting mapping would not change,
the coordinator hands the peers the mapping already in force. Canton refuses an
unchanged mapping at a new serial, so submit does not send it again.

Older builds refuse to sign a kick of an owner that hosts nothing. Each node
lists the workflow features it supports in its Health reply. The coordinator
refuses such a kick before it sends any invitation when an invited peer does
not list `owner-only-kick`.

The Health features are `owner-only-kick`, `rotate-key` and `per-dar-pull`.
A node that lists `per-dar-pull` reads each DAR of a Dars run with
`RequestDar`, as the DARs workflow below describes. The coordinator refuses a
Dars run whose bundle is above 16 MiB before it sends any invitation when an
invited peer does not list `per-dar-pull`.

The kicked member is checked against the party's hosts and owners, not against
the peer list, and it is never contacted. The coordinator invites each
remaining member that is a configured peer. A remaining member that is not a
peer stays in the invitation's member list but is not asked to sign.

Before it sends any invitation, the coordinator refuses a kick in these cases:

- This node and the invited peers cannot meet both the current and the
  requested namespace threshold. The refusal says which threshold is the limit.
- A remaining member that is not a peer must sign, because the kick moves its
  key from the older `PartyToKeyMapping` into the hosting list.
- A remaining host's signing key is not on record (`503`), or two remaining
  members claim one key (`409`).

Each member reports its own signing key, and nothing checks the report. A
remaining member's claim always wins. When the kicked member claims a
remaining member's key, its claim is ignored and its key is the one no
remaining member claims. The proposal keeps every key a remaining member
claims, and each signing peer checks the same rule against its own records.

A refresh can read a party's namespace and hosting records on either side of
the kick. The cache stores both topology serials per party and accepts a write
only when neither serial is lower, so a stale refresh cannot write the removed
member back.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for the invited remaining members to connect |
| 2 | ExportState | Coordinator | Export current DNS and P2P topology state |
| 3 | CreateProposals | Coordinator | Create new DNS (reduced owners) and P2P (removed member, or the mapping in force when it does not change) proposals |
| 4 | SignProposals | Invited members | Each invited member checks and signs the kick proposals. A quorum is enough, unless the kick moves legacy keys into the hosting list |
| 5 | SubmitKick | Coordinator | Submit signed proposals to Canton |
| 6 | RetireLegacyKeys | All | Remove the party's obsolete `PartyToKeyMapping`, if it has one (see [Legacy party-key retirement](DEPLOYMENT_GUIDE.md#legacy-party-key-retirement)) |
| 7 | Complete | All | Disconnect peers |

**Canton API calls:**
- `TopologyManagerReadService.ListDecentralizedNamespaceDefinition` -- Read current DNS (step 2)
- `TopologyManagerReadService.ListPartyToParticipant` -- Read current P2P mappings (step 2)
- `TopologyManagerWriteService.CreateTemporaryTopologyStore` / `AddTransactions` / `Authorize` / `DropTemporaryTopologyStore` -- Sign the coordinator's proposals without publishing them (step 3, see [Party Topology Proposals](#party-topology-proposals))
- `TopologyManagerWriteService.SignTransactions` -- Each member signs the proposals (step 4)
- `TopologyManagerWriteService.AddTransactions` -- Submit proposals (step 5)

**Minimum participants:** 2

### Contracts (DAR Upload + Contract Creation)

Deploys DAR packages and creates Daml contracts on the ledger.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for all participants to connect |
| 2 | UploadDars | All | Each participant uploads DAR files to their local Canton node |
| 3 | PrepareSubmissions | Coordinator | Prepare ledger command submissions from contract definitions |
| 4 | SignSubmissions | All | Each participant signs the prepared submissions |
| 5 | ExecuteSubmissions | Coordinator | Execute signed submissions on the Canton ledger |
| 6 | Complete | All | Disconnect peers |

**Canton API calls:**
- `PackageService.UploadDarFile` -- Upload DAR packages (step 2)
- `InteractiveSubmissionService.PrepareSubmission` -- Prepare ledger command submissions (step 3)
- `InteractiveSubmissionService.ExecuteSubmissionAndWaitForTransaction` -- Execute signed multi-party submissions (step 5)

**Minimum participants:** 3

### DARs (DAR Upload Only)

Uploads DAR packages to all participants without deploying contracts.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for all participants to connect. The run fails if they have not all joined within 72 hours |
| 2 | LoadDars | Coordinator | Load the DARs from the database. Peers get `Wait` until they are loaded |
| 3 | UploadDars | All | Each participant uploads DAR files to their local Canton node |
| 4 | Complete | All | Disconnect peers |

The run's row holds only the names and hashes of its DARs. The bytes are the
run's `dars_bundle` artefact, so a waiting run holds none of them in memory,
and listing runs never loads them. DecMan refuses to start or retry a run that
sends a DAR to a peer while another run in progress already sends that DAR to
that peer.

The coordinator refuses a run with a 400 when the run names a peer it cannot
invite. Such a peer is missing from the peer list, or has no public key that
parses. It would get no invitation, and the run would wait for it until it
times out.

The coordinator checks the sizes before it starts a run. It refuses a DAR above
16 MiB with a 413. It also refuses a bundle above 256 MiB
(`MAX_DAR_PULL_TOTAL`) with a 413. The bundle counts each file name and a few
bytes per file. A bundle above 16 MiB needs every invited peer to list
`per-dar-pull`. Otherwise the coordinator refuses the run with a 409 that names
those peers. The request body of `POST /dars/distribute` is at most 100 MiB,
and base64 makes the DARs a third larger. One run therefore carries about
75 MiB of DARs. A larger body gets a 413 with an `ErrorResponse` that states
the sizes and says to split the DARs over several requests.

Each `RequestDar` answer reads the run's bundle from the database and copies
out only the requested DAR. At most two answers hold a bundle in memory at
once. A third answer waits until one of the two ends. This happens when
several peers or invitation previews ask at once. Each peer holds at most one
place in that wait, so a peer that sends many requests at once delays only
itself. An answer hashes only the DAR whose name matches.

A new peer skips the bundle in step 3. It pulls each DAR with `RequestDar`, by
its index in the invitation, when the invitation carries the coordinator's run
instance and one hash for each DAR. Otherwise it takes the bundle.

- The peer hashes each DAR on arrival and ends the run at the first one that
  misses its pin. It checks the whole set again before any upload.
- The peer refuses an invitation that names one DAR twice.
- The peer adds up the sizes the coordinator announces. It ends the run once
  they pass 256 MiB (`MAX_DAR_PULL_TOTAL`), or when one DAR is above 16 MiB.
  For a chunked DAR it checks before it reads the chunks of that DAR. An
  inline DAR, at most 1 MiB, arrives whole before the check.
- The peer fetches one DAR at a time from a coordinator, because the
  coordinator keeps one chunked answer per peer. A fetch waits at most 425
  seconds for its turn.
- The peer uploads the DARs in the invitation's order, on both paths.

**Canton API calls:**
- `PackageService.UploadDarFile` -- Upload DAR packages (step 3)

**Minimum participants:** 2

### Add Party (Add a Host to an Existing Decentralized Party)

Adds a hosting participant to a decentralized party that already exists, and
replicates the party's active contracts to it. The party keeps transacting on
its existing hosts throughout: Canton's `HostingParticipant.Onboarding` marker
suspends it only on the joining node. The joining participant is off the
synchronizer from step 5 until step 7 ends, so every other party it hosts
pauses for that time too.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for the existing members and the joiner to connect |
| 2 | GenerateNewMemberKeys | New member | Generate namespace + Daml signing keys and upload the public halves |
| 3 | ExportState | Coordinator | Read the current DNS + P2P state, validate the add, capture the ledger offset |
| 4 | CreateProposals | Coordinator | Build the updated DNS + P2P proposals, with the joiner marked `Onboarding` |
| 5 | SignProposals | All | Every member signs both proposals with its namespace key. The new member then waits for the proposal to reach its own store and disconnects from the synchronizer, before the mapping that hosts it can take effect |
| 6 | SubmitProposals | Coordinator | Submit DNS then P2P, then export the party's ACS |
| 7 | SyncAcs | New member | Import the ACS while still disconnected, then reconnect. An empty ACS skips the import |
| 8 | PrepareClearOnboarding | Coordinator | Swap the command payload for the clear-flag phase |
| 9 | ProposeClearOnboarding | New member | Author the `ClearPartyOnboardingFlag` transaction past Canton's safe time |
| 10 | PrepareClearSign | Coordinator | Turn the authored proposal into a signing round (or a skip marker) |
| 11 | SignClearOnboarding | All | Every member signs the clearing proposal |
| 12 | SubmitClearOnboarding | Coordinator | Submit it and wait for the marker to drop |
| 13 | RetireLegacyKeys | All | Remove the party's obsolete `PartyToKeyMapping`, if it has one |
| 14 | Complete | All | Disconnect peers, workflow finished |

**Canton API calls:**
- `VaultService.GenerateKey` / `ExportKeyPair` -- New member's keys (step 2)
- `TopologyManagerWriteService.CreateTemporaryTopologyStore` / `AddTransactions` / `Authorize` / `DropTemporaryTopologyStore` -- Sign the coordinator's proposals, then publish only the P2P proposal for the new member (step 4, see [Party Topology Proposals](#party-topology-proposals))
- `TopologyManagerWriteService.SignTransactions` / `AddTransactions` -- Sign and submit the proposals (steps 5, 6)
- `TopologyManagerWriteService.Authorize` / `AddTransactions` -- The onboarding-flag clearing proposal (steps 9, 11, 12)
- `PartyManagementService.GetHighestOffsetByTimestamp` -- Capture the export offset (step 3)
- `PartyManagementService.ExportPartyAcs` -- Export the snapshot, scoped to the joiner (step 6)
- `SynchronizerConnectivityService.DisconnectSynchronizer` / `ReconnectSynchronizers` -- Disconnect the new member before its hosting takes effect, reconnect it after the import (steps 5, 7)
- `PartyManagementService.ImportPartyAcs` -- Import the snapshot (step 7)
- `PackageService.ListPackages` -- Preflight the joiner's vetted packages before the import (step 7)
- `PartyManagementService.ClearPartyOnboardingFlag` -- Clear the marker (steps 9, 12)

**Minimum participants:** 2 (an existing member + the joiner)

**Restriction:** the workflow requires a `DecentralizedNamespaceDefinition` and a
Noise quorum of member nodes. It cannot add a host to a local party or to an
external party. It fails at `ExportState` for any other party type.

### Change Threshold

Changes the namespace threshold, the confirmation threshold, or both, of an
existing decentralized party. An omitted confirmation threshold takes the
namespace one.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | WaitingForPeers | Coordinator | Wait for the party's members to connect |
| 2 | ExportState | Coordinator | Read the current DNS state and validate the new threshold |
| 3 | CreateProposals | Coordinator | Build the new-threshold DNS + P2P proposals |
| 4 | SignProposals | All | Every member signs the proposals |
| 5 | Submit | Coordinator | Submit the change and wait for propagation |
| 6 | RetireLegacyKeys | All | Remove the party's obsolete `PartyToKeyMapping`, if it has one |
| 7 | Complete | All | Disconnect peers |

**Canton API calls:**
- `TopologyManagerWriteService.CreateTemporaryTopologyStore` / `AddTransactions` / `Authorize` / `DropTemporaryTopologyStore` -- Sign the coordinator's proposals without publishing them (step 3, see [Party Topology Proposals](#party-topology-proposals))
- `TopologyManagerWriteService.SignTransactions` -- Each member signs the proposals (step 4)
- `TopologyManagerWriteService.AddTransactions` -- Submit the change (step 5)

**Minimum participants:** 2 (party members)

### Party Topology Proposals

Kick, add-party and change-threshold each change two mappings: the party's
`DecentralizedNamespaceDefinition` (DNS) and its `PartyToParticipant` (P2P).
Nothing that can take effect reaches the synchronizer before the submit step.

- **Signing.** The coordinator authorizes each proposal in a temporary
  topology store. Canton keeps that store in the participant's memory and
  distributes nothing from it. `Authorize` against the synchronizer store
  would distribute the proposal. At namespace threshold 1 the coordinator's
  signature alone would also put the DNS in force at once (#448).
- **Serials.** A temporary store starts empty, and Canton accepts an explicit
  serial only after the store's own head for the mapping. The coordinator
  therefore replays the party's DNS and P2P history, and the namespace
  delegations behind their signatures, into the store. It signs only once the
  store's heads match the synchronizer's, at serial head + 1 for each.
- **Fallback above threshold 1.** A replay can fail to rebuild the heads, for
  example on a history with revoked delegations. The coordinator then decides
  by the party's current namespace threshold. At threshold 1 the run stops
  and nothing is signed or published, because only there can the
  coordinator's signature alone put the DNS in force. At threshold 2 or more
  the coordinator signs with `Authorize` against the synchronizer store, as
  before #448, and logs one warning. Its signature alone cannot meet the
  threshold, so the proposals stay pending until the members sign. A
  participant that cannot be reached is not a failed replay: the step fails
  and retries on either path.
- **Add-party's P2P.** The new member disconnects before the mapping that
  hosts it is authorized, and its ACS import needs that mapping in its own
  synchronizer store. The coordinator therefore publishes the P2P proposal
  with its own signature before the signing round. Canton requires an added
  host's signature, so that proposal stays pending until the new member signs.
  The add-party DNS still waits for submit.
- **Submit.** Before it publishes anything, the coordinator compares both
  serials with the synchronizer's heads again. A serial that moved stops the
  run with nothing published. A proposal that is already the head is in force
  from an earlier attempt and is not sent again. A proposal published earlier
  as a pending proposal is not a head, so it is sent again with the peers'
  signatures.
- **Cleanup.** Every store is dropped after signing, after an error, and by a
  drop guard when a cancel aborts the run. A resumed run drops what its
  earlier attempt left, and each boot drops every store an earlier process
  left (`decman-proposals-*`). A participant restart clears them as well.

### External Party Onboarding (Tenant API)

Creates a **co-validated** party: hosted on several participants at once but
controlled by a single Ed25519 key its owner holds. This is not a Noise
workflow. It is stateless HTTP, driven by the wallet, with Canton itself as the
only coordination store.

**Steps:**

| # | Step | Actor | Description |
|---|------|-------|-------------|
| 1 | prepare | Wallet -> every host | `POST /v0/tenant/prepare`. Each host independently builds the serial-1 `PartyToParticipant` and returns it with the hash to sign |
| 2 | compare | Wallet | Require every host's bytes to be identical; reject the onboarding otherwise |
| 3 | sign | Wallet | Sign the hashes locally. The private key never leaves the wallet process |
| 4 | execute | Wallet -> every host | `POST /v0/tenant/execute`. Each host re-validates the bytes, co-signs with its own topology key, and submits |
| 5 | poll | Wallet | `GET /v0/tenant/{party}/status` on every host until each reports the party hosted |

Canton promotes the mapping once every host has authorized. The party's signing
key rides inside the mapping as `party_signing_keys`, so the party transacts
through `InteractiveSubmissionService` rather than plain submission.

**Authentication:** the `/v0/tenant/` prefix uses a separate tenant API key and
bypasses the operator JWT. Read-only `/external-parties` lists the external
parties a node hosts.

**Scope:** this flow creates a new party, which holds no contracts yet. The
tenant API also adds hosts to a party that already exists and copies its
contracts to them. See
[Decentralizing an existing party](DECENTRALIZING_AN_EXISTING_PARTY.md) and
[crates/decman-wallet/README.md](../crates/decman-wallet/README.md).

## Governance System

The governance system provides multi-party approval workflows built on Daml smart contracts. It uses a **modular, interface-based architecture** where a single `GovernanceRules` contract handles consensus logic (threshold validation, confirmation lifecycle) while domain-specific actions are defined as separate templates implementing the `GovernableAction` interface.

The system is split into the following Daml packages:

| Package | Purpose |
|---------|---------|
| `governance-action-v1` | The `GovernableAction` interface that every governed action implements |
| `governance-core` | Core governance engine (`GovernanceRules`), confirmation lifecycle, generic voting |
| `governance-token-custody` | Token transfer and preapproval actions |
| `governance-utility-onboarding` | Utility-registry onboarding actions and token mint / burn |
| `governance-utility-credential` | Credential domain: offer/accept free and paid credentials |
| `governance-rewards-automation` | Reward-coupon reassignment and minting delegation actions |

### GovernableAction Interface

The `GovernableAction` interface (module `Governance.Action` in the `governance-action-v1` package) is the single extension point for all domain-specific governance actions. Governance can control any Daml template that implements this interface, with no change to the core governance contracts.

```
interface GovernableAction where
  viewtype GovernableActionView

  executeImpl : Update ()

  choice GovernableAction_Execute : ()
    controller (view this).governanceParty
  choice GovernableAction_Cancel : ()
    controller (view this).governanceParty
  choice GovernableAction_ProposerCancel : ()
    controller (view this).proposer

data GovernableActionView = GovernableActionView with
    governanceParty : Party    -- The party whose authority is required
    proposer        : Party    -- The party that proposed this action (required for proposer authorization)
    actionLabel     : Text     -- Human-readable label (e.g., "Transfer", "GenericVote")
    description     : Text     -- Description recorded in the execution result
```

Key design properties:
- **Authority propagation**: When `GovernanceRules` executes a `GovernableAction`, the governance party's authority flows through the exercise chain, allowing domain actions to create contracts or exercise choices that require governance party authorization
- **Open for extension**: New action types are added by creating new templates that implement the interface -- no changes to `GovernanceRules` required
- **Permissionless proposals**: Anyone can create a proposal template instance, but only governance members can confirm and execute it. `GovernanceRules_ConfirmAction` also rejects a proposal whose `proposer` is not a member or an additional proposer. This check runs only at confirmation. Execution does not check the proposer again. Confirmations that members gave before a change to the proposer list still count

### GovernanceRules Contract

The `GovernanceRules` contract (from `Governance.Rules`) is the core governance engine:

```
GovernanceRules {
    governanceParty          : Party                  -- The decentralized governance party
    members                  : Set Party              -- Committee members authorized to vote
    threshold                : Int                    -- Minimum confirmations required (1 <= threshold <= |members|)
    actionConfirmationTimeout : RelTime               -- Confirmation validity period (minimum 10 seconds)
    additionalProposers      : Optional (Set Party)   -- Allowlist of non-member proposers; None means "no allowlist"
    disclosureObservers      : Optional (Set Party)   -- Opt-in observers of this contract; None means "no observers"
}
```

The `additionalProposers` field (added in `v1`) lets a committee grant propose-only rights to parties that are not full voting members — for example, an admin console, a monitoring script, or a regulatory officer. The authoritative on-chain proposer set is `members ∪ fromOptional Set.empty additionalProposers`. `GovernanceRules_ConfirmAction` enforces that every proposal's `proposer` is in this set; outsider proposals are rejected at confirm time even if a member tries to confirm them. The two `SelfAction_*AdditionalProposer` variants below mutate this allowlist under the same threshold consensus as committee changes.

The `disclosureObservers` field (added in governance-core 0.2.0, #165) names parties that observe the rules contract. Members see it because they host the governance party. An observer sees it without hosting that party, for example an additional proposer on another participant. Observing grants no right to confirm or execute. Rules contracts created under 0.1.0 read as `None`. They gain observers only when `SelfAction_SetDisclosureObservers` replaces them.

The contract provides two distinct paths for governance actions:

#### Self-Management Path (Closed Enum)

Self-management actions modify the `GovernanceRules` contract itself. They use a closed `GovernanceSelfAction` enum with value-based matching:

| Variant | Fields | Description |
|---------|--------|-------------|
| `SelfAction_AddMemberAndSetThreshold` | newMember, newThresholdAfterAdd | Add a governance member |
| `SelfAction_RemoveMemberAndSetThreshold` | removedMember, newThresholdAfterRemove | Remove a governance member |
| `SelfAction_SetThreshold` | updatedThreshold | Change the approval threshold |
| `SelfAction_SetTimeout` | updatedTimeout | Change the confirmation expiry timeout |
| `SelfAction_AddAdditionalProposer` | additionalProposer | Grant propose-only rights to a non-member party |
| `SelfAction_RemoveAdditionalProposer` | additionalProposer | Revoke propose-only rights from a party (normalizes the allowlist back to `None` when it becomes empty) |
| `SelfAction_SetDisclosureObservers` | updatedDisclosureObservers | Replace the disclosure observers (an empty set normalizes to `None`) |
| `SelfAction_CancelAction` | actionProposalCid | Archive a `GovernableAction` proposal of this governance, e.g. one whose proposer the rules no longer authorize (the rules contract is unchanged) |

Choices on `GovernanceRules` for self-management:
- `GovernanceRules_ConfirmGovernanceAction` -- Submit a self-action confirmation
- `GovernanceRules_ExecuteGovernanceAction` -- Execute when threshold is met (returns new `GovernanceRules`)
- `GovernanceRules_ExpireGovernanceSelfConfirmation` -- Remove a stale self-confirmation

Self-confirmations are stored as `GovernanceSelfConfirmation` contracts, matched by value equality on the `GovernanceSelfAction` data.

#### Domain Action Path (Interface-Based)

Domain actions are governed via `GovernableAction` proposals. Each proposal is a separate contract matched by `ContractId` (globally unique):

```
Proposer creates GovernableAction proposal
        |
        v
Members call GovernanceRules_ConfirmAction
        |
        v
GovernanceConfirmation created (per member)
        |
        v
Threshold met? ----No----> Wait for more / Expire stale
        |
       Yes
        |
        v
Member calls GovernanceRules_ExecuteConfirmedAction
        |
        v
GovernableAction_Execute fires (domain logic runs)
        |
        v
GovernanceExecutionResult created (immutable audit record)
```

Choices on `GovernanceRules` for domain actions:
- `GovernanceRules_ConfirmAction` -- Submit a confirmation for a proposal (args: `confirmer`, `actionProposalCid`)
- `GovernanceRules_ExecuteConfirmedAction` -- Execute when threshold is met (args: `executor`, `actionProposalCid`, `confirmations`)
- `GovernanceRules_ExpireConfirmation` -- Remove a stale confirmation

### GovernanceConfirmation

The `GovernanceConfirmation` contract (from `Governance.Confirmation`) represents a single member's approval of a domain action proposal:

```
GovernanceConfirmation {
    governanceParty   : Party                      -- The governance party
    confirmer         : Party                      -- The member who confirmed
    actionProposalCid : ContractId GovernableAction -- The proposal being confirmed
    actionLabel       : Text                       -- Label from the proposal (for UI/audit)
    expiresAt         : Time                       -- When this confirmation becomes invalid
}
```

Choices:
- `GovernanceConfirmation_Consume` -- Used during execution (consumes the confirmation)
- `GovernanceConfirmation_Expire` -- Remove if past `expiresAt`
- `GovernanceConfirmation_Cancel` -- Confirmer revokes their own confirmation

### Cancelling a proposal

The proposer retracts their own proposal with `GovernableAction_ProposerCancel`, which needs no vote. `POST /governance/cancel-proposal` exercises it, and the UI offers it as "Cancel proposal" on the proposer's card.

A cancel archives the proposal, and it leaves the confirmations behind. Those confirmations are inert, because execution fetches the proposal and fails without it. Decman marks such a card `orphaned` and shows the stranded contracts.

`GovernanceRules_ConfirmAction` accepts a confirmation only while the live rules contract lists the proposer as a member or an additional proposer. A proposal whose proposer has left both sets therefore never reaches threshold. Decman marks such a card `proposer_not_authorized` and withholds Confirm. Only the proposer can cancel it.

Each member clears their own confirmation whenever they want, through `GovernanceConfirmation_Cancel` ("Revoke"). Nobody clears another member's confirmation early: `GovernanceConfirmation_Expire` requires the confirmation to be past `expiresAt`, which is `actionConfirmationTimeout` after the vote. That time lock is deliberate, because the same choice would otherwise let one member strip another member's live vote.

The cancel endpoint therefore archives the proposer's own confirmation in the same transaction as the proposal. `POST /governance/propose` always creates that confirmation, so a cancel would otherwise strand a contract that only the proposer could clear.

### GovernanceExecutionResult

The `GovernanceExecutionResult` contract (from `Governance.ExecutionResult`) provides an immutable on-chain audit trail. It is created automatically when a domain action is executed:

```
GovernanceExecutionResult {
    governanceParty : Party    -- The governance party that executed this action
    actionLabel     : Text     -- The type of action (e.g., "Transfer", "GenericVote")
    description     : Text     -- Human-readable description of what was executed
    executor        : Party    -- The member who triggered execution
    confirmers      : [Party]  -- All members who confirmed
    executedAt      : Time     -- Ledger effective time
}
```

### Domain Action Templates

#### governance-core Actions

| Template | Action Label | Description |
|----------|-------------|-------------|
| `GenericVoteProposal` | `GenericVote` | Free-text governance vote with no on-chain side effect -- the vote outcome is recorded solely via the `GovernanceExecutionResult` |

The `GenericVoteProposal` template lives in module `Governance.GenericVote` (`daml/governance-core/daml/Governance/GenericVote.daml`), while the `GovernableAction` interface it implements is defined in module `Governance.Action`.

#### governance-token-custody Actions

| Template | Action Label | Description |
|----------|-------------|-------------|
| `TransferProposal` | `Transfer` | Transfer tokens from governance party via `TransferFactory` |
| `AcceptTransferProposal` | `AcceptTransfer` | Accept an incoming token transfer instruction |
| `SetupTokenPreapprovalProposal` | `SetupTokenPreapproval` | Set up utility token `TransferPreapproval` (one-step) |
| `SetupCcPreapprovalProposal` | `SetupCcPreapproval` | Set up Canton Coin `TransferPreapproval` (two-step, requires provider acceptance) |

#### governance-utility-onboarding Actions

The governance party bootstraps itself as a utility-registry provider and registrar via these actions, then mints and burns its own token instrument once onboarded. All contract IDs that the templates operate on are passed directly as fields — there is no intermediate state contract.

**Composite onboarding:**

| Template | Action Label | Description |
|----------|-------------|-------------|
| `SetupUtility` | `SetupUtility` | Runs the full onboarding chain in one vote: creates a `ProviderConfiguration`, accepts a `RegistrarServiceRequest`, and registers the instrument. Flags `createTransferRule` and `createAllocationFactory` drive optional artifact creation during the registrar-service-request accept. |

**Granular onboarding:**

| Template | Action Label | Description |
|----------|-------------|-------------|
| `ProvisionProviderService` | `ProvisionProviderService` | Create a `ProviderService` with `operator = proposer` and `provider = governanceParty`. Wraps a two-signatory create in a governance action so the operator's and governance party's authorities land in one transaction — direct creation fails on Canton when the governance party is externally signed. |
| `CreateProviderServiceRequest` | `CreateProviderServiceRequest` | Create a `ProviderServiceRequest` for a given `operator` and `provider` |
| `CreateUserServiceRequest` | `CreateUserServiceRequest` | Create a `UserServiceRequest` for a given `operator` and `user` |
| `SetProviderAppRewardBeneficiaries` | `SetProviderAppRewardBeneficiaries` | Set the provider-app reward beneficiaries on an `InstrumentConfiguration` |
| `SetEnableResultContracts` | `SetEnableResultContracts` | Toggle result-contract emission on a `RegistrarService` |
| `CreateTransferRule` | `CreateTransferRule` | Create a `TransferRule` on the governance party's `RegistrarService` through `RegistrarService_CreateTransferRule`. Setup creates the first one when asked to. The action refuses a service whose registrar is not the governance party |
| `UpdateInstrumentConfiguration` | `UpdateInstrumentConfiguration` | Replace a live `InstrumentConfiguration` through `RegistrarService_ArchiveAndCreateInstrumentConfiguration`. The proposal carries every field, and the instrument id cannot change. That create clears the provider app reward beneficiaries, so the action sets them again in the same transaction. It refuses when they are set and the governance party is not the provider |
| `CreateDelegatedBatchedMarkersProxy` | `CreateDelegatedBatchedMarkersProxy` | Authorize the operator to create batched activity markers on behalf of the governance party |
| `RequestDevNetFeaturedAppRight` | `RequestDevNetFeaturedAppRight` | Self-grant a `FeaturedAppRight` to the governance party by exercising `AmuletRules_DevNet_FeatureApp`. DevNet only: the choice refuses when `AmuletRules.isDevNet` is false. Only the DSO sees `AmuletRules`, so the execute submission must disclose it. DecMan's execute handler fetches the current `AmuletRules` from the DSO scan API and discloses it automatically |

**Token issuance:**

| Template | Action Label | Description |
|----------|-------------|-------------|
| `MintProposal` | `Mint` | Offer a mint to a specific recipient via `AllocationFactory_OfferMint`. The recipient accepts the resulting `MintOffer` outside the plugin. Proposal carries `allocationFactoryCid`, `instrumentId`, and `instrumentConfigurationCid` directly. |
| `BurnProposal` | `Burn` | Offer a burn against a specific holder via `AllocationFactory_OfferBurn`. The holder accepts the resulting `BurnOffer` outside the plugin. Same CID fields as `MintProposal`. |

`MintProposal` and `BurnProposal` enforce `amount > 0.0` at the template-precondition level.

**Prerequisite.** `SetupUtility` consumes an existing `ProviderService` for the governance party. Use `ProvisionProviderService` to create one through the governance flow — direct creation of `ProviderService` via `POST /contracts` or a multi-party daml-script submit fails on Canton when the governance party is externally signed, because `ProviderService` has two signatories (`operator, provider`).

### Featured App Rewards (FAR)

FAR is a reward distribution mechanism for featured application participants in the Amulet ecosystem. The beneficiaries live on the governance party's `InstrumentConfiguration`:

```json
{
    "beneficiaries": [
        { "beneficiary": "party::1220abc...", "weight": "0.50" },
        { "beneficiary": "party::1220def...", "weight": "0.30" },
        { "beneficiary": "party::1220ghi...", "weight": "0.20" }
    ]
}
```

Weights are decimal strings and must sum to exactly 1.0; `SetProviderAppRewardBeneficiaries` is the governance proposal that sets or clears them. `DevNetFeatureApp` registers the party as a featured app on DevNet, which is the prerequisite for holding the `FeaturedAppRight` the rewards are paid against.

## Technical Constraints

### Infrastructure Requirements

- **Canton Admin API access required**: The application needs access to privileged Admin API endpoints (topology management, key vaults, package upload). This is not the public Ledger API -- it requires high node-level privileges.
- **7 Admin API services used**: TopologyManagerRead, TopologyManagerWrite, Vault, IdentityInitialization, SynchronizerConnectivity, PackageService, PartyManagement
- **Canton protocol version**: 35 (hardcoded for key export and topology operations)
- **Network ports**: TCP 8080 (HTTP server) + TCP 9000 (Noise P2P)

### Timing Constraints

- **Topology propagation delay**: 30 seconds after the effective time of a topology change before it can be used. Without this wait, transactions may be rejected with `LOCAL_VERDICT_TIMEOUT`.
- **Topology retry settings**: 30 attempts with 2-second delays when polling for topology state changes
- **Heartbeat interval**: 5-second ping cycle for peer connectivity monitoring
- **Peer silence limit**: 10 minutes without hearing from a peer before a coordinator counts it out of a run
- **Noise timeouts**: 10-second request timeout, 25-second chunk-fetch timeout, 45-second handler timeout, 30-second handshake timeout (configurable), 120-second message timeout (configurable)

### Participant Minimums

| Workflow | Minimum Participants |
|----------|---------------------|
| Onboarding | 2 |
| Kick | 2 (remaining members) |
| Contracts | No fixed minimum. The request must list enough participant parties to meet the namespace threshold, because DecMan submits the deployment as the party |
| DARs | 2 |
| Add Party | 2 (an existing member + the joiner). The threshold may not count the joiner: it carries Canton's onboarding marker until its ACS import completes, and a write at threshold = post-add member count never becomes effective |
| Change Threshold | 2 (party members) |

### Known Limitations

- **ACS sync for existing contracts**: Adding a new member to a party that already has active contracts requires Active Contract Set (ACS) export/import. The add-party workflow does this with Canton offline party replication (`ExportPartyAcs` / `ImportPartyAcs` plus the `HostingParticipant.Onboarding` marker), so no repair mode and no participant restart are needed. The importing node does disconnect from the synchronizer for the duration of the import, which briefly pauses that node; the party keeps transacting on its other hosts. If the party has no active contracts, the workflow skips the sync.
- **Add-party is decentralized-party only**: The workflow requires a `DecentralizedNamespaceDefinition` and a Noise quorum of member nodes. It cannot add a host to a local or an already-onboarded external party. See [Canton Party Replication](CANTON_PARTY_REPLICATION.md).
- **A local party cannot be decentralized in place**: its namespace is its participant's root key, and a party id embeds its namespace permanently. The tenant API can give such a party an owner-held signing key (see [External Party Onboarding](#external-party-onboarding-tenant-api)), which makes it externally signed and co-validatable, but its source node keeps sole control of its topology forever. An existing *external* party can gain hosts and have its contracts replicated to them.
- **ACS transfer size**: The snapshot travels over the Noise chunked-transfer path, which caps an assembled response at 16 MiB (`MAX_CHUNKED_TOTAL_SIZE`). A party with a large ACS exceeds this.
- **Coordinator single point of progress**: A workflow makes no progress while its coordinator is offline. The run is persisted, so the coordinator resumes it on restart; peers retry 3 times before aborting.

### Daml Package Dependencies

The system depends on the following Daml packages:

| Package ID | Purpose |
|------------|---------|
| `#governance-action-<version>` | GovernableAction interface |
| `#governance-core-<version>` | GovernanceRules, GovernanceConfirmation, GenericVoteProposal |
| `#governance-token-custody-<version>` | TransferProposal, AcceptTransferProposal, preapproval proposals |
| `#governance-utility-onboarding-<version>` | SetupUtility, six granular onboarding proposals, MintProposal, BurnProposal |
| `#governance-utility-credential-<version>` | Credential domain: offer/accept free and paid credentials |
| `#governance-rewards-automation-<version>` | CouponReassignmentDelegation and the reward and minting delegation proposals |
| `#utility-registry-app-v0` | ProviderService, UserService, AllocationFactory |
| `#utility-credential-app-v0` | Credential offer/accept templates |
| `#utility-commercials-v0` | DelegatedBatchedMarkersProxy (required by `CreateDelegatedBatchedMarkersProxy`) |

Package IDs prefixed with `#` use symbolic lookup (resolved at runtime by Canton).
