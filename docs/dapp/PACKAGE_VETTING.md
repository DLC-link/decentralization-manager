# Vetting the proposal package

The DecMan dApp keeps each proposal in a `SigningRequest` contract. The
contract comes from Digital Asset's `canton-signature-request` package. This
guide tells node operators how to check, upload and vet that package. The
[index](README.md#terms) defines the terms.

## Who must vet the package

- **Each owner node must vet it.** The owners' wallet parties are stakeholders
  of every proposal. Canton refuses a proposal transaction when an owner node
  has not vetted the package.
- **A covalidator does not need it.** A covalidator is not a stakeholder of a
  proposal. The localnet test in CI gives the package to the owner nodes only.
- **The decentralized party adds no need.** It is not a stakeholder of a
  proposal. So a host of the party needs the package only if it is an owner
  node.

Owners must ask the operators of their owner nodes to vet the package before
their first proposal. Every owner node must vet the same package id.

Review the package as you review any package that you vet. This repository has
no source for it, so CI does not build or check it.

## The package

| File                                                   | Name                       | Version | Main package id                                                    |
| ------------------------------------------------------ | -------------------------- | ------- | ------------------------------------------------------------------ |
| `releases/external/canton-signature-request-0.1.0.dar` | `canton-signature-request` | 0.1.0   | `25263afb28a6a832721c69beb36f248002a43b2be8ecdae11ef130f0bbec8996` |

[`releases/external/README.md`](../../releases/external/README.md) lists the
same data. Use only the DAR file from that folder.

## Steps

The commands below use these variables:

- `API`: the URL of the node's JSON Ledger API.
- `TOKEN`: a token with admin rights on the node, such as participant-admin
  rights.
- `PACKAGE_ID`: the main package id from the table above.

Run the commands from the repository root. `jq` reads the JSON answers.

### Verify the package id

Compute the main package id of the DAR file:

```sh
dpm damlc inspect-dar --json releases/external/canton-signature-request-0.1.0.dar \
  | jq -r .main_package_id
```

The output must be the main package id in the table. If it differs, stop. Do
not upload the file.

`dpm` is the Daml CLI. The
[contributing guide](../CONTRIBUTING.md#prerequisites) tells how to install it.

### Validate the DAR on the node

This call runs the checks of an upload. It changes nothing on the node:

```sh
curl -fsS -X POST "$API/v2/dars/validate" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/octet-stream" \
  --data-binary @releases/external/canton-signature-request-0.1.0.dar
```

An empty answer means that the checks passed. For a new version, the node also
checks that it is a valid upgrade of the versions that it has vetted.

### Upload and vet

```sh
curl -fsS -X POST "$API/v2/dars" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/octet-stream" \
  --data-binary @releases/external/canton-signature-request-0.1.0.dar
```

- The upload vets every package in the DAR, unless you add
  `?vetAllPackages=false`.
- If the node connects to more than one synchronizer, add
  `?synchronizerId=<synchronizer id>`. Without it, the call fails.
- An upload of the same file again is not an error.

An older node may not have `/v2/dars`, `/v2/dars/validate` or
`/v2/package-vetting/list`. On such a node, send the upload to
`POST /v2/packages`, with the same body. `GET /docs/openapi` on the node lists
the calls that it has.

### Check the vetting

This call lists the nodes that vetted the package on their synchronizers:

```sh
curl -fsS -X POST "$API/v2/package-vetting/list" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"packageMetadataFilter\": {\"packageIds\": [\"$PACKAGE_ID\"]}}" \
  | jq -r '.vettedPackages[].participantId'
```

- The answer comes from the topology state of the synchronizer. So one node
  shows the vetting of every node on that synchronizer.
- Any authenticated user can send this call. An owner can use it to check the
  nodes of the other owners.
- Filter by package id, not by name. A node that does not have the package
  shows its name and version as empty.

Compare the output with the participant ids of the owners. Each owner shares
their participant id in their signing info.

## The same-name-and-version rule

A node maps one package name and version to exactly one package id. So a node
refuses a package with the same name and version as a package that it has, but
with different content. Canton reports this with the error code
`KNOWN_PACKAGE_VERSION`. Older Canton versions use `KNOWN_DAR_VERSION`.

This rule has two results:

- Never rebuild the package from source and upload the rebuild with the same
  version. A rebuild can have a different package id. The node then refuses
  it.
- If two owner nodes have different package ids, they cannot share a proposal.
  So use only the DAR file in `releases/external`, and verify its id first.

## A new version of the package

Digital Asset can publish a new version. To use it, this repository adds its
DAR to `releases/external`, with its package id. Each owner node must vet a
compatible new version before its owners use it.

1. Verify the package id of the new DAR.
2. Validate the new DAR on the node. The node checks that it is a valid
   upgrade.
3. Upload and vet it on every owner node.
4. Check the vetting on every owner node.
5. Keep the old version vetted while an open proposal uses it. Open proposals
   must stay usable during the upgrade.

The dApp names the template by its package name, not by its package id. So the
dApp reads the proposals of every version.

A covalidator needs no action for a new version.

## Other packages of the decentralized party

The decentralized party itself uses other packages, for example the packages
of a token. Every host of the party must vet those packages to confirm the
party's transactions. This includes the covalidators. So a decentralized party
can use only applications that all its hosts vet.
