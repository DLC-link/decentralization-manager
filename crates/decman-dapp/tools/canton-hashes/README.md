# canton-hashes

The test `hashes_match_what_canton_computed_for_the_same_transactions` in
`src/onboarding.rs` pins topology transaction hashes. This program computes
them again with Canton's own code, so anyone can check the pinned values.

The Rust test `write_the_hash_vector_transactions` writes the exact bytes that
the pinned test hashes. `CantonHashes.java` reads them and parses each one with
Canton's `TopologyTransaction.fromByteString`. Format 30 parses at protocol
version 36, and format 31 at protocol version 37. The program prints
`TopologyTransaction.hash` for each transaction and
`MultiTransactionSignature.computeCombinedHash` for each format.

## What you need

- JDK 17. With Homebrew, `export JAVA_HOME="$(brew --prefix openjdk@17)"`.
- The Splice 0.10.0 release bundle, which holds Canton 3.7 in
  `splice-node/lib/splice-node.jar`. It is about 900 MB.
  - URL: <https://github.com/digital-asset/decentralized-canton-sync/releases/download/v0.10.0/0.10.0_splice-node.tar.gz>
  - sha256: `6fec4b6fbc5e91b820f3164e91b10aed61bbd75906786cf79f5f9609042114ec`

Keep the bundle outside the repository, and never commit the jar.

## Run it

From anywhere in the repository:

```sh
REPO="$(git rev-parse --show-toplevel)"
WORK="$(mktemp -d)"

# The transactions, one line each: format, mapping, bytes in hex.
HASH_VECTOR_TRANSACTIONS="$WORK/transactions.txt" \
  cargo test -p decman-dapp --lib -- --ignored write_the_hash_vector_transactions

cd "$WORK"
curl -fsSLO https://github.com/digital-asset/decentralized-canton-sync/releases/download/v0.10.0/0.10.0_splice-node.tar.gz
echo "6fec4b6fbc5e91b820f3164e91b10aed61bbd75906786cf79f5f9609042114ec  0.10.0_splice-node.tar.gz" \
  | shasum -a 256 --check -
tar -xzf 0.10.0_splice-node.tar.gz splice-node/lib/splice-node.jar
JAR="$WORK/splice-node/lib/splice-node.jar"

"$JAVA_HOME/bin/javac" -cp "$JAR" -d "$WORK/classes" \
  "$REPO/crates/decman-dapp/tools/canton-hashes/CantonHashes.java"
"$JAVA_HOME/bin/java" -cp "$WORK/classes:$JAR" CantonHashes "$WORK/transactions.txt"
```

Put the compiled classes first on the class path, as above.

## The output

```text
Topology format 30, protocol version 36
  1220dc939f79c45436990f97c0bde262023812a5d40b386d0e1decd8588d522e64a6  NamespaceDelegation
  122016960b46f54aa713092897f77fa4bc12bed7ee44b62ed4371139d55fdcf20553  NamespaceDelegation
  1220e63ecfcf1bb83ecdc8909d7b0f69b1aa4aef11eacbd230957271e6993beef2c2  DecentralizedNamespaceDefinition
  1220acc485e5b7a8b3d37dbd8ab9d300157fa55ef991798aec17a7903f5bafc59bb9  PartyToParticipant
  12204dfafc2777feec7fb1792cb682c030d2c42e4b5fd2619ab9b19c0c7be9575c06  combined hash
Topology format 31, protocol version 37
  12202ec5c7c54ca90a9d2e30cf38d5cb4ef92712ade0ec0fa923d5bf2c86fd284dc1  NamespaceDelegation
  1220bae82fab497564c5819726e69b53b7348cf51d00bce6d00671148c0b48fb7544  NamespaceDelegation
  12201e097bc227e827d545e82e0790382a12e5f40ecb86a6c03d9540b3addbc31a94  DecentralizedNamespaceDefinition
  1220272683001121416b544880a7476fc3a90eaafd14bded9af5b2c6274f21e98007  PartyToParticipant
  122099f6dac8533356527b00aab69e344f9ebe001596a05db01a572e401f730def6d  combined hash
```

Each block is one case of the pinned test. Format 30 is the `TopologyFormat::V30`
case, and format 31 is the `TopologyFormat::V31` case. The four transaction
lines are the case's `hashes`, in the same order. The `combined hash` line is
the case's combined hash.

The program stops with an error if Canton refuses a transaction, or reads
another mapping than the file names.
