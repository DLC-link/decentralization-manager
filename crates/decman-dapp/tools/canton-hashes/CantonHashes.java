// Computes the hashes of the dApp's hash-vector transactions with Canton's own
// code. The test `hashes_match_what_canton_computed_for_the_same_transactions`
// in src/onboarding.rs pins its output. README.md says how to run it.

import com.digitalasset.canton.crypto.Hash;
import com.digitalasset.canton.crypto.HashAlgorithm;
import com.digitalasset.canton.crypto.HashOps;
import com.digitalasset.canton.protocol.SynchronizerLimits;
import com.digitalasset.canton.topology.transaction.MultiTransactionSignature$;
import com.digitalasset.canton.topology.transaction.TopologyTransaction;
import com.digitalasset.canton.topology.transaction.TopologyTransaction$;
import com.digitalasset.canton.topology.transaction.TopologyTransactionDeserializationContext;
import com.digitalasset.canton.version.ProtocolVersion;
import com.digitalasset.canton.version.ProtocolVersion$;
import com.google.protobuf.ByteString;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import scala.jdk.javaapi.CollectionConverters;
import scala.util.Either;

public final class CantonHashes {
  private CantonHashes() {}

  /** The protocol version that writes topology format `format` in Canton 3.7. */
  private static ProtocolVersion protocolVersion(int format) {
    switch (format) {
      case 30:
        return ProtocolVersion$.MODULE$.v36();
      case 31:
        return ProtocolVersion$.MODULE$.v37();
      default:
        throw new IllegalArgumentException("Unknown topology format " + format + ".");
    }
  }

  public static void main(String[] args) throws Exception {
    if (args.length != 1) {
      System.err.println("Usage: java CantonHashes <transactions file>");
      System.exit(2);
    }
    // `default` is a Java keyword, so the Scala method is called by reflection.
    SynchronizerLimits limits =
        (SynchronizerLimits) SynchronizerLimits.class.getMethod("default").invoke(null);
    TopologyTransactionDeserializationContext context =
        new TopologyTransactionDeserializationContext(limits);
    // The combined hash takes the hash algorithm from here. Canton uses SHA-256.
    HashOps hashOps = () -> HashAlgorithm.Sha256$.MODULE$;

    // Each line: the topology format, the mapping, and the transaction in hex.
    Map<Integer, List<String[]>> byFormat = new LinkedHashMap<>();
    for (String line : Files.readAllLines(Path.of(args[0]))) {
      if (line.isBlank()) continue;
      String[] fields = line.trim().split(" ");
      if (fields.length != 3) throw new IllegalArgumentException("Bad line: " + line);
      byFormat.computeIfAbsent(Integer.parseInt(fields[0]), k -> new ArrayList<>()).add(fields);
    }

    for (Map.Entry<Integer, List<String[]>> entry : byFormat.entrySet()) {
      int format = entry.getKey();
      ProtocolVersion version = protocolVersion(format);
      System.out.println("Topology format " + format + ", protocol version " + version);
      Set<TopologyTransaction.TxHash> hashes = new LinkedHashSet<>();
      for (String[] fields : entry.getValue()) {
        String mapping = fields[1];
        ByteString bytes = ByteString.copyFrom(HexFormat.of().parseHex(fields[2]));
        // Refuses a transaction in another format than this protocol version writes.
        Either<?, ?> parsed = TopologyTransaction$.MODULE$.fromByteString(version, context, bytes);
        if (parsed.isLeft()) {
          throw new IllegalStateException(
              "Canton refused the " + mapping + ": " + parsed.swap().toOption().get());
        }
        TopologyTransaction<?, ?> transaction = (TopologyTransaction<?, ?>) parsed.toOption().get();
        String parsedMapping = transaction.mapping().getClass().getSimpleName();
        if (!parsedMapping.equals(mapping)) {
          throw new IllegalStateException(
              "Canton read a " + parsedMapping + " where the file says " + mapping + ".");
        }
        Hash hash = transaction.hash();
        hashes.add(new TopologyTransaction.TxHash(hash));
        System.out.println("  " + hash.toHexString() + "  " + mapping);
      }
      Hash combined =
          MultiTransactionSignature$.MODULE$.computeCombinedHash(
              CollectionConverters.asScala(hashes).toSet(), hashOps);
      System.out.println("  " + combined.toHexString() + "  combined hash");
    }
  }
}
