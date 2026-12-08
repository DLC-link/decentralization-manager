# Add-party owner proof

## Requirements and product specification

Every node records a new member’s owner key only after verifying the member’s namespace signature. The statement binds the participant, party, complete namespace public key, and exact DNS and P2P transaction bytes. A coordinator cannot substitute a DNS proposal. A member cannot claim another holder’s key.

A re-host can prove its existing owner key. Missing or unsupported proofs preserve the refresh fallback. Recording cannot overwrite a newer topology snapshot or restore a kicked member.

## Implementation specification

The statement uses a versioned domain and length-prefixed fields. It binds SHA-256 digests of both transactions to keep the signing input below the KMS limit. Existing Ed25519 and P256 dependencies verify signatures. The verifier checks the namespace fingerprint against the claimed owner before recording.

Optional configuration fields negotiate proof version 1 without changing the Noise wire version. The coordinator persists the upload for recovery and forwards the proof to peers. Peers compare it against their locally accepted transactions. Recording reads the confirmed chain head and atomically claims both topology serials before updating the snapshot and owner claim. Neither serial may decrease. The update preserves this node’s own cached owner key.

## Mixed-version manual check

These checks describe the compatibility matrix for a deployment rehearsal. They are instructions, not claimed executed results.

1. Run a new member with an old coordinator. Confirm the coordinator advertises no proof version. Confirm the member uploads the unchanged signature pair and the run completes through refresh fallback.
2. Run an old member with a new coordinator. Confirm the legacy signature pair remains accepted. Confirm no proven owner claim is written.
3. Run a new coordinator and member with an old peer. Confirm the peer ignores optional configuration fields and completes its existing signing steps.
4. Run all new nodes. Confirm each node records the verified owner after confirmation. Stop the new member’s DecMan and kick another member without manually refreshing.
5. Repeat with a former host and its existing owner key. Confirm the unchanged DNS owner set does not prevent recording.
