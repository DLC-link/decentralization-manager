# Add-party owner proof

## Requirements and product specification

Every node records a new member’s owner key only after verifying the member’s namespace signature. The statement binds the participant, party, complete namespace public key, and exact DNS and P2P transaction bytes. A coordinator cannot substitute a DNS proposal. A member cannot claim another holder’s key.

A re-host can prove its existing owner key. Missing or unsupported proofs preserve the refresh fallback. Recording cannot overwrite a newer topology snapshot or restore a kicked member.

## Implementation specification

The statement uses a versioned domain and length-prefixed fields. Existing Ed25519 and P256 dependencies verify signatures. The verifier checks the namespace fingerprint against the claimed owner before recording.

Optional configuration fields negotiate proof version 1 without changing the Noise wire version. The coordinator persists the upload for recovery and forwards the proof to peers. Peers compare it against their locally accepted transactions. Recording reads the confirmed chain head and atomically claims both topology serials before updating the snapshot and owner claim. Neither serial may decrease. The update preserves this node’s own cached owner key.

## Mixed-version manual check

These checks describe the compatibility matrix for a deployment rehearsal. They are instructions, not claimed executed results.

1. Run a new member with an old coordinator. Confirm the coordinator advertises no proof version. Confirm the member uploads the unchanged signature pair and the run completes through refresh fallback.
2. Run an old member with a new coordinator. Confirm the legacy signature pair remains accepted. Confirm no proven owner claim is written.
3. Run a new coordinator and member with an old peer. Confirm the peer ignores optional configuration fields and completes its existing signing steps.
4. Run all new nodes. Confirm each node records the verified owner after confirmation. Stop the new member’s DecMan and kick another member without manually refreshing.
5. Repeat with a former host and its existing owner key. Confirm the unchanged DNS owner set does not prevent recording.

## Factory record

The user approves the signed-statement architecture and continuous implementation phases. The design rejects a global wire-version bump because mixed parties must continue working. The implementation adds no dependency.

Codex gpt-6.1-sol at low effort implements the proof and protocol. A separate Codex agent implements atomic cache updates. An independent Codex agent audits tests. Claude Opus 5.5 reviews security and product behavior independently. Claude’s final recheck finds no security or product blocker. The implementation fixes its remaining recovery and retry findings. Independent tests cover rejected proofs, cache races, and re-host followed by kick validation without owner requests. Real Canton rehearsals remain unexecuted. CI remains a separate required gate. The human owns the merge decision.

## Governing skill revisions

- `darkfactory`: `6bbbddb580c25c28fc949686a3aa7c0a1653f893`.
- `rust-coding-standards`: `3db2886dc6701466d2284f90e3e94511d0abc507`.
- `code-factory-test-audit`: `4e11d2049a63051283965900430fd0be077eb619`.
- `code-review`: `e4ec9c82101b8298c4c5a3bf3c4da3083aad4825`.

The feature logs proof failures once at warning level because refresh remains available. Existing log ingestion captures these warnings. The change adds no dependency, dashboard, or alert.
