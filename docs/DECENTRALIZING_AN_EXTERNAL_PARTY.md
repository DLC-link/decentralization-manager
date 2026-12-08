# Decentralizing an external party

This guide hosts an external party on several participants. An external party
signs its own transactions with a key that its owner holds. Its namespace is
the fingerprint of that key.

The guide covers two jobs:

- [Create a new party](#create-a-new-party) that several participants host
  from the start.
- [Add hosts to an existing party](#add-hosts-to-an-existing-party), and copy
  its contracts to them.

Both jobs use the tenant API, `/v0/tenant/*`, on each host's DecMan node.

- **Host:** a participant that hosts the party, with a DecMan node next to it.
- **Joining host:** a host that the party gains in this run.
- **Wallet:** the program that holds the party's key and calls every host. The
  private key never leaves it. DecMan only receives the public key and
  signatures.

A Rust wallet can use the [`decman-wallet`](../crates/decman-wallet/README.md)
library, which runs these steps. This guide shows the same steps with `curl`.

For a party whose namespace is a participant's key, use
[Decentralizing an existing party](DECENTRALIZING_AN_EXISTING_PARTY.md). For a
decentralized party, use
[Adding a member](ADDING_A_MEMBER_TO_A_DECENTRALIZED_PARTY.md).

## What more hosts give the party

An external party signs its own transactions, so every host has Confirmation
permission. Two things follow:

- **Failover.** The wallet can submit through any host. The party keeps
  working while one host is down.
- **Co-validation.** The threshold is how many hosts must confirm each
  transaction. At threshold 1, any one host is enough. Above 1, no single host
  can act for the party alone.

Always send `"permission": "confirmation"`, or leave it out. A Submission host
submits on behalf of a party that has no key of its own. That is the failover
offer for a local party; see
[Decentralizing an existing party](DECENTRALIZING_AN_EXISTING_PARTY.md).

## Set up each host

The operator of each host does this once.

1. **Turn on the tenant API.** Set `DECPM_TENANT_API_KEYS` to one or more
   random keys, separated by commas, and restart DecMan. With no keys, the
   node refuses every tenant call. Each key may make 120 calls per minute.
   `DECPM_TENANT_RATE_LIMIT_PER_MINUTE` changes this number, and `0` turns
   the limit off. In an ACS copy, only the import of block 1 counts toward
   the limit, so a copy that started is never refused partway.
2. **Let the wallet reach DecMan.** Route DecMan's HTTP port to the wallet over
   TLS. The tenant API checks the tenant key, not the operator login.
3. **Test the key.** A party that does not exist gives `404` with the right key
   and `401` with a wrong one:

   ```bash
   curl -sS -o /dev/null -w '%{http_code}\n' \
     -H "Authorization: Bearer $TENANT_KEY" \
     "$HOST/v0/tenant/test::1220$(printf '0%.0s' {1..64})/state"
   ```

4. **Vet the party's DARs.** A joining host needs every package that the
   party's contracts use. See [Check the DARs](#check-the-dars).
5. **Send the wallet three things:** the DecMan URL, a tenant key, and the
   participant ID. The participant ID is on the **Configuration** page, under
   **Node**.

Each host accepts only its own keys. So the wallet keeps one key per host, and
it sends each host that host's key.

## Sign a hash

Every write takes two calls. The `prepare` call returns `transaction_hashes`.
The wallet signs each hash with the party's key. The `execute` call then sends
the signatures with the `prepare` output.

These rules apply to every signature:

- Decode each hash from base64 and sign the bytes as they are. Do not hash them
  again.
- Send each signature base64-encoded, in the same order as the hashes.
- Set `signed_by` to the key's fingerprint, which is the party ID's namespace.

The fingerprint is SHA-256 over the 4-byte big-endian number 12 and the raw
32-byte Ed25519 public key, written in hex after the prefix `1220`.

This Python helper makes a key, prints its public half, and signs a `prepare`
answer. It needs the `cryptography` package.

```python
# key.py: new KEY_FILE | pub KEY_FILE | sign KEY_FILE PREPARE_JSON
import base64, hashlib, json, os, struct, sys
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

mode, path = sys.argv[1], sys.argv[2]
if mode == "new":
    seed = Ed25519PrivateKey.generate().private_bytes_raw()
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    os.write(fd, base64.b64encode(seed))
    sys.exit()
key = Ed25519PrivateKey.from_private_bytes(base64.b64decode(open(path).read()))
pub = key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
fingerprint = "1220" + hashlib.sha256(struct.pack(">i", 12) + pub).hexdigest()
if mode == "pub":
    print(json.dumps({"public_key": base64.b64encode(pub).decode(),
                      "fingerprint": fingerprint}))
else:
    prepared = json.load(open(sys.argv[3]))
    signatures = [base64.b64encode(key.sign(base64.b64decode(h))).decode()
                  for h in prepared["transaction_hashes"]]
    print(json.dumps({"signatures": signatures, "signed_by": fingerprint}))
```

An existing party can also have an ECDSA key on secp256k1, P-256 or P-384. The
host reads the key type from the party's mapping. Sign each hash with ECDSA over
SHA-256, or over SHA-384 for P-384. Send either a DER signature or the
fixed-width `r || s` pair, which is 64 bytes, or 96 bytes for P-384. Creating a
party takes an Ed25519 key only.

## Compare before you sign

The wallet calls `prepare` on **every** host and requires the same bytes from
each. The wallet cannot read a Canton hash. Without this check, one host could
return the hash of a different mapping, for example one that adds its own key.
One honest host is then enough to expose the dishonest one.

```bash
# Every line must show the same hash.
for f in prepare-*.json; do jq -S . "$f" | sha256sum; done
```

Stop if two hashes differ.

## Create a new party

The party gets 2 or more hosts and starts with no contracts.

1. Make a key and read its public half:

   ```bash
   python3 key.py new party.key
   PUB=$(python3 key.py pub party.key | jq -r .public_key)
   ```

2. Call `prepare` on every host. Each host lists the **other** hosts in
   `hosting_peers`:

   ```bash
   # hosts.txt holds one "DECMAN_URL PARTICIPANT_ID TENANT_KEY" line per host.
   # It holds the keys, so keep it private: chmod 600 hosts.txt
   HINT=alice
   while read -r url pid key; do
     peers=$(awk -v me="$pid" '$2 != me {print $2}' hosts.txt | jq -R . | jq -s .)
     curl -sS -X POST "$url/v0/tenant/prepare" \
       -H "Authorization: Bearer $key" -H 'Content-Type: application/json' \
       -d "$(jq -n --arg h "$HINT" --arg k "$PUB" --argjson p "$peers" \
             '{party_hint:$h, public_key:$k, hosting_peers:$p}')" \
       > "prepare-${pid%%::*}.json"
   done < hosts.txt
   ```

   `confirmation_threshold` is optional. It defaults to the number of hosts
   minus 1, and it may not be higher. A host can then always leave later.

3. [Compare the answers](#compare-before-you-sign), then sign one of them:

   ```bash
   python3 key.py sign party.key prepare-<any host>.json > signed.json
   ```

4. Call `execute` on **every** host with the same body:

   ```bash
   jq -n --arg h "$HINT" --arg k "$PUB" \
     --slurpfile p prepare-<any host>.json --slurpfile s signed.json \
     '{party_hint:$h, public_key:$k,
       topology_transactions:$p[0].topology_transactions,
       signatures:$s[0].signatures, signed_by:$s[0].signed_by}' > execute.json
   while read -r url pid key; do
     curl -sS -X POST "$url/v0/tenant/execute" \
       -H "Authorization: Bearer $key" -H 'Content-Type: application/json' \
       -d @execute.json
   done < hosts.txt
   ```

   Each call answers `202 Accepted`. Canton activates the party once the last
   host has signed, so the order does not matter.

5. Poll `GET /v0/tenant/{party}/status` on every host until each one answers
   `{"status": "completed"}`.

The party ID is `alice::<fingerprint>`. Each host also lists it on its
**Parties → External Parties** tab, within a few minutes.

The tab and `GET /external-parties` read a cached list. A request for a list
older than five minutes starts a new scan in the background.
`DECPM_EXTERNAL_PARTIES_TTL_SECS` changes that age. In the answer, `fetched_at`
says when the last scan finished, and `refreshing` says whether a scan runs
now. To read a fresh list, repeat the request until `refreshing` is `false`.

After a restart, the first scan can take minutes. Until it ends, `fetched_at`
is `null` and `parties` is empty. An empty list then does not mean that the
host has no external parties.

## Add hosts to an existing party

> [!WARNING]
> **Each joiner disconnects before the source authorizes its hosting.** Its
> downtime starts during staging and includes authorization, export, and import.
> Every other party on that participant pauses too. The current hosts keep
> serving the party, including transactions that other parties initiate.
>
> A failed staged import leaves the joiner offline on manual connection.
> Its operator must resolve the failure before reconnecting it.

Each joiner checks its readiness during `prepare`.
The caller must prepare every host before staging any joiner.
Prepare refuses a joiner with quarantine, another import window, a running
workflow or purge, or an active relay. It also checks connection health and
verifies that locally vetted packages are present.
These checks reserve nothing, and staging checks readiness again.
A state change after prepare can still leave earlier joiners offline.
The existing operator recovery limits therefore remain applicable.

### Check the DARs

The joining hosts need every package the party's contracts use. DecMan cannot
check this for an external party. The check reads the contracts over the
Ledger API, and the hosts hold no ledger credential for the party.

A missing package can prevent import while the joining host is offline.
Compare the vetted packages on the **Packages** page of each
joining host with a current host, and distribute what is missing.

### Steps

1. **Read the serial** from one current host. This guide calls that host the
   source: `$SOURCE`, with the key `$SOURCE_KEY`. Every write pins the serial
   it builds on:

   ```bash
   curl -sS "$SOURCE/v0/tenant/$PARTY/state" -H "Authorization: Bearer $SOURCE_KEY"
   # {"party_id": "...", "serial": 1, "threshold": 1, "host_count": 2,
   #  "onboarding_hosts": 0, "has_signing_key": true}
   ```

2. **Prepare on every host,** current and joining, with the same body:

   ```bash
   # all-hosts.txt: every current and joining host, in the hosts.txt format.
   # NEW_HOSTS: a JSON array of the joining hosts' participant IDs.
   jq -n --arg p "$PARTY" --argjson s "$SERIAL" --argjson n "$NEW_HOSTS" \
     '{party_id:$p, permission:"confirmation", new_hosts:$n, base_serial:$s}' > add.json
   while read -r url pid key; do
     curl -sS -X POST "$url/v0/tenant/add-hosts/prepare" \
       -H "Authorization: Bearer $key" -H 'Content-Type: application/json' \
       -d @add.json > "prepare-${pid%%::*}.json"
   done < all-hosts.txt
   ```

   [Compare the answers](#compare-before-you-sign), then sign one of them with
   `key.py sign`.

3. **Publish the incomplete proposal through the source.** The source submits
   the party's signature without any joining host's signature. Joining hosts
   refuse `execute` because publication must happen after they disconnect.

   ```bash
   jq -n --arg p "$PARTY" --argjson s "$SERIAL" \
     --slurpfile x prepare-<any host>.json --slurpfile g signed.json \
     '{party_id:$p, base_serial:$s, topology_transactions:$x[0].topology_transactions,
       signatures:$g[0].signatures, signed_by:$g[0].signed_by}' > execute.json
   curl --fail-with-body -sS -X POST "$SOURCE/v0/tenant/add-hosts/execute" \
     -H "Authorization: Bearer $SOURCE_KEY" -H 'Content-Type: application/json' \
     -d @execute.json
   ```

4. **Stage each joining host with `add.json`.** Each host waits for the exact
   proposal, signs it, and disconnects before returning its signatures.

   ```bash
   # joiners.txt contains: URL participant-ID tenant-key
   stage_files=()
   while read -r url pid key; do
     stage_file="stage-${#stage_files[@]}.json"
     curl --fail-with-body -sS -X POST "$url/v0/tenant/add-hosts/stage" \
       -H "Authorization: Bearer $key" -H 'Content-Type: application/json' \
       -d @add.json > "$stage_file" || exit 1
     stage_files+=("$stage_file")
   done < joiners.txt
   jq -s '[.[].signed_topology_transactions[]]' "${stage_files[@]}" > staged-signatures.json
   ```

   A repeated stage call returns the persisted signatures without reconnecting.
   Keep the same party, host list, permission, and pinned serial.

5. **Publish the staged signatures through the source:**

   ```bash
   jq --slurpfile signatures staged-signatures.json \
     '. + {signed_topology_transactions:$signatures[0]}' add.json > publish.json
   curl --fail-with-body -sS -X POST "$SOURCE/v0/tenant/add-hosts/publish" \
     -H "Authorization: Bearer $SOURCE_KEY" -H 'Content-Type: application/json' \
     -d @publish.json
   ```

6. **Wait for authorization on the source.** Its `/state` must include the
   joining hosts in `host_count` and `onboarding_hosts`. The joiners remain
   disconnected and cannot read the new authorized mapping yet.

7. **Copy the contracts to each joining host.** Read block N from the source
   and hand it to the joining host, until the import answers
   `"complete": true`:

   ```bash
   seq=1
   while :; do
     curl --fail-with-body -sS -H "Authorization: Bearer $SOURCE_KEY" \
       "$SOURCE/v0/tenant/$PARTY/acs/$JOINER_ID?base_serial=$SERIAL&seq=$seq" > block.json || exit 1
     jq --arg p "$PARTY" --argjson s "$SERIAL" \
       '{party_id:$p, base_serial:$s, seq, chunk, end, total_len, sha256, package_ids}' \
       block.json > import.json
     curl --fail-with-body -sS -X POST "$JOINER/v0/tenant/add-hosts/import" \
       -H "Authorization: Bearer $JOINER_KEY" -H 'Content-Type: application/json' \
       -d @import.json > result.json || exit 1
     jq -e .complete result.json > /dev/null && break
     seq=$((seq + 1))
   done
   cat result.json   # {"complete": true, "imported": true, "marker_cleared": true, ...}
   ```

   `$SERIAL` is the serial from step 1, not the new one. Use the same source
   host for every block of one copy.

8. **Wait for the onboarding markers to clear.** The joiners reconnect after
   successful imports. Poll `/state` until `onboarding_hosts` is 0. Each joiner
   can then serve the party.

### How the copy works

The joining host leaves the synchronizer during staging, before authorization.
It reconnects only after the complete snapshot imports successfully. Every
party on that participant pauses for the entire window. The current hosts
keep running.

- Neither node writes the contracts to disk or keeps more than one block in
  memory. Each import call returns once Canton has taken the block, which sets
  the pace.
- A copy cannot resume. Its operator checks the failure before restarting from
  block 1. A quarantined partial import requires repair or restoration first.
- One block may be sent twice after a network error. The source serves the
  last block again, so one retry is safe.
- A copy that stays idle for 5 minutes ends. A staged joiner stays offline
  on manual connection, so its operator must resolve the abandoned import.

### Recover a staged joiner

A staging retry uses the same request and returns the saved signatures.
A publication retry uses the same `publish.json` on the source. Neither retry
reconnects a joiner or changes its pinned serial.

A failed import needs an operator. The operator checks the host log, topology,
and import quarantine before choosing a retry, repair, or restoration. DecMan
keeps the staged participant disconnected instead of replaying incomplete state.
The operator must not reconnect it merely to restore availability.

Canton can accept the ACS before reconnect health verification finishes.
If DecMan reports that the ACS is imported, retry the identical final block.
DecMan resumes reconnect and marker clearance without importing the snapshot again.
Do not restart staging or resend the snapshot in this case.

DecMan currently provides no supported abort for the durable import window.
The operator must not delete its SQLite row or lift quarantine merely to resume other workflows.
The operator must prove that partial state and released signatures cannot cause an unsafe reconnect.
[Issue #647](https://github.com/DLC-link/decentralization-manager/issues/647) tracks a supported operator recovery procedure.

### Raise the threshold

This step is for co-validation only, and only after every marker has cleared.
A host with a marker cannot confirm, so it cannot count toward the threshold.

1. Read the serial again with `/state`. The add and each marker clear moved it.
2. Call `/v0/tenant/threshold/prepare` on every host with
   `{party_id, new_threshold, base_serial}`. Compare the answers, then sign.
3. Call `/v0/tenant/threshold/execute` on every host with
   `{party_id, base_serial, topology_transactions, signatures, signed_by}`.
4. Poll `/state` until `threshold` shows the new value.

Above threshold 1, the party needs that many hosts to confirm each transaction.
No single host can then act for it.

## Transact as the party

DecMan does not submit transactions for an external party. The wallet uses
interactive submission on the Ledger API of any host: `PrepareSubmission`, then
a signature over the prepared hash, then `ExecuteSubmission`.

The wallet needs a Ledger API user on that participant that may read as the
party and execute submissions for it. The host operator grants those rights.

The `decman-wallet` crate sends and accepts Token Standard transfers this way.
See [its README](../crates/decman-wallet/README.md#transacting).

## Set up a transfer preapproval

A `TransferPreapproval` lets the party receive Canton Coin from any sender
without accepting each transfer. Its provider party pays the fee and renews it
before it expires. The provider also earns the app rewards on the transfers
that use it.

DecMan does not create or renew preapprovals. Splice's validator does both when
the provider is the validator operator party:

1. The validator operator creates an `ExternalPartySetupProposal` for the
   party, with `POST /v0/admin/external-party/setup-proposal` on the Splice
   validator.
2. The wallet signs the acceptance with the party's key. It uses
   `/v0/admin/external-party/setup-proposal/prepare-accept`, then
   `/v0/admin/external-party/setup-proposal/submit-accept`.
3. The acceptance creates a `ValidatorRight` and a `TransferPreapproval`. The
   validator operator party is the provider of both.

Any host's validator can be the provider. In the usual setup, the wallet
provider's own validator is the provider. The wallet provider then pays the fee
and earns the rewards.

The acceptance runs as the validator's ledger user, so that user needs rights
over the party. Grant it `CanReadAs` and `CanExecuteAs` for the party. Without
them, the acceptance fails with `PERMISSION_DENIED`.

### Renewal

Splice's `RenewTransferPreapprovalTrigger` renews each preapproval whose
provider is the validator operator party. It pays the fee from the validator's
wallet. Two validator settings, under `transfer-preapproval`, control it:

| Setting | Default | Meaning |
|---|---|---|
| `preapproval-lifetime` | 90 days | How long a new preapproval lasts, and how much each renewal adds |
| `renewal-duration` | 30 days | How long before the expiry the validator renews |

The validator's wallet must hold enough Canton Coin for the fee. Otherwise the
trigger logs `Insufficient funds for the transfer pre-approval renewal` and
tries again later.

A preapproval whose provider is another party does not renew by itself. That
provider needs its own automation that exercises `TransferPreapproval_Renew`.

When a host leaves the party, DecMan cancels the preapprovals that its
validator provides. See [Remove a host](#remove-a-host).

## Remove a host

A host can leave the party with its own key. The wallet signs nothing. Call
`/v0/tenant/unhost` on that host, or click **Stop hosting** in its UI. The host
first archives the Splice contracts its validator holds for the party.
[Leaving a party](DECENTRALIZING_AN_EXISTING_PARTY.md#leaving-a-party) lists
the checks, the steps and the errors.

## If something goes wrong

The host operator can read each tenant call that wrote on the host, with its
status and error, at `GET /tenant-call-audit`. Each ACS copy also gets a row
when it completes or stops, with the reason it stopped.

An ACS copy has three separate results. Canton accepts the ACS, the joining
host reconnects and passes its health check, and Canton clears the onboarding
marker. The audit rows of a copy show them as follows:

| Row | Meaning |
|---|---|
| `import (start)` | A request with block 1, and the status it answered. For a copy of one block, this row has the role of the `(end)` row |
| `import (end)` | A request with the final block, and the status it answered. A `200` means the import and the reconnect are finished. The marker clear can still be pending. Only the response's `marker_cleared` says whether it is done |
| `import (completed)` | Canton accepted the ACS, and the host reconnected and passed its health check. The row names the key that sent block 1 |
| `import (abandoned)` | The copy stopped, and the error says why. If the error says that the ACS import itself completed, Canton accepted the ACS and only the reconnect failed |
| `import (recovered)` | A final-block retry reconnected the host after Canton had accepted the ACS. The first attempt was abandoned, or the host restarted before it finished. The retry does not import again. The row names the key that sent the retry |

A finished copy gets one `(completed)` row or one `(recovered)` row. A retry
of the final block after that adds only a request row: `(end)`, or `(start)`
for a copy of one block. A host crash at the moment the copy finishes can add a
`(recovered)` row after the `(completed)` row. The audit
does not record the marker clear. Poll `/state` until `onboarding_hosts` is 0.

| Symptom | Cause | Do this |
|---|---|---|
| `401` | The key is not one of that host's keys, or the host has no keys set | Send that host its own key. Check `DECPM_TENANT_API_KEYS` on the host |
| `403` | The party is in the host's own namespace, so it is not an external party | Use the external party's ID. A local party needs the host operator. See [Decentralizing an existing party](DECENTRALIZING_AN_EXISTING_PARTY.md) |
| `429` | More calls per minute than the host allows for that key | Wait the seconds in `Retry-After`, then retry. The operator can raise `DECPM_TENANT_RATE_LIMIT_PER_MINUTE` |
| `409` from a prepare or execute call | The party's serial changed after you read it | Read `/state` again and restart from prepare |
| `404` from a prepare or execute call | No host mapping exists for the party | Check the party ID. A joining host still answers `200`, because it reads the shared topology |
| `400` that names a field | The bundle does not match what the host built itself | Do not retry it as it is. Restart from prepare |
| The prepare answers differ | A host built a different mapping | Stop, and ask that host's operator |
| `409` from the ACS or import call | The two ends disagree about the next block | The operator checks quarantine before restarting the copy from block 1 |
| A staged import fails and the joiner stays offline | The import fails or the copy times out | The operator checks quarantine and repairs partial state before retrying |
| `500` "The ACS is imported, but its durable import window could not be released" | The database cannot persist completion | Retry the identical final block. Check the host logs if the database failure persists |
| `500` "The ACS is imported, but reconnect or health verification failed" | Canton accepts the ACS, but reconnect does not finish | Retry the identical final block. DecMan retries reconnect without importing again |
| `500` "Imported the ACS, but could not request the marker clear" on the last block | The ACS imports, but the clearance request fails | Retry the identical final block. Do not stage or import again |
| `"marker_cleared": false` | Canton clears the marker a short time after the import | Poll `/state` until `onboarding_hosts` is 0 |
| `"package_preflight": false` in a block | The source cannot list the party's packages | Normal for an external party. Check the DARs yourself before the copy |
| The joining host crash-loops after an import | It holds archives of contracts it never had | Manual repair. Contact the BitSafe team |

The host log can show `Could not record ACS transfer progress: FOREIGN KEY
constraint failed` during an import. It affects progress reporting only.

### Commitment mismatches after an import

A joining host can report commitment mismatches once it starts to confirm. Its
copy of the contracts then differs from what the other hosts expect. Canton's
`RepairCommitmentsUsingAcs` recomputes the commitments from the imported
contracts. Run it on the joining host only, and only after the import completed.

## Limits

- **No resume.** A broken copy restarts from block 1.
- **No transfer without the wallet.** The wallet carries every block. The hosts
  never talk to each other.
- **Very large parties.** The import re-validates every contract while the
  joining host is offline. For a very large party, that time is the limit, not
  the transfer.
- **No new party with contracts.** [Create a new party](#create-a-new-party)
  makes an empty party. To decentralize a party that holds contracts, add hosts
  to it.
