use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use bytes::{Buf, BufMut, BytesMut};
use futures::StreamExt;
use prost::Message;
use tokio::fs;

use anyhow::Context;
use canton_proto_rs::com::{
    daml::ledger::api::v2::{
        admin::{
            party_management_service_client::PartyManagementServiceClient,
            user_management_service_client::UserManagementServiceClient,
        },
        command_service_client::CommandServiceClient,
        event_query_service_client::EventQueryServiceClient,
        interactive::interactive_submission_service_client::InteractiveSubmissionServiceClient,
        state_service_client::StateServiceClient,
        update_service_client::UpdateServiceClient,
    },
    digitalasset::canton::{
        admin::participant::v30::{
            GetSynchronizerIdRequest,
            synchronizer_connectivity_service_client::SynchronizerConnectivityServiceClient,
        },
        crypto::v30::SigningPublicKey,
        topology::admin::v30::{
            GetIdRequest,
            identity_initialization_service_client::IdentityInitializationServiceClient,
        },
        version::v1::{UntypedVersionedMessage, untyped_versioned_message},
    },
};
use common::fingerprint::fingerprint_from_public_key;

use crate::{
    canton_id::{CantonId, Fingerprint},
    config::NodeConfig,
    error::Result,
};

pub use common::fingerprint::MULTIHASH_SHA256_PREFIX;

/// Read all protobuf messages from a file
///
/// Canton writes multiple protobuf messages to a single file with length prefixes.
/// Each message is prefixed with a varint indicating its length.
pub async fn read_all_messages_from_file<M: Message + Default>(
    path: impl AsRef<Path>,
) -> Result<Vec<M>> {
    let data = fs::read(path.as_ref()).await?;
    let mut cursor = &data[..];
    let mut messages = Vec::new();

    while cursor.has_remaining() {
        // Read the length prefix (varint)
        let len = prost::encoding::decode_varint(&mut cursor)? as usize;

        // Read the message bytes
        if cursor.remaining() < len {
            let remaining = cursor.remaining();
            anyhow::bail!(
                "Incomplete message: expected {len} bytes, but only {remaining} remaining"
            );
        }

        let message_bytes = &cursor[..len];
        cursor.advance(len);

        // Decode the message
        let message = M::decode(message_bytes)?;
        messages.push(message);
    }

    Ok(messages)
}

/// Read the first protobuf message from a file
pub async fn read_first_message_from_file<M: Message + Default>(
    path: impl AsRef<Path>,
) -> Result<M> {
    let messages = read_all_messages_from_file(path).await?;
    messages
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("File contains no messages"))
}

/// Read the first protobuf message from a byte slice
///
/// This is useful when receiving message data over the network instead of from a file.
pub fn read_first_message_from_bytes<M: Message + Default>(data: &[u8]) -> Result<M> {
    let mut cursor = data;

    if !cursor.has_remaining() {
        anyhow::bail!("Data is empty, no messages to read");
    }

    // Read the length prefix (varint)
    let len = prost::encoding::decode_varint(&mut cursor)? as usize;

    // Read the message bytes
    if cursor.remaining() < len {
        let remaining = cursor.remaining();
        anyhow::bail!("Incomplete message: expected {len} bytes, but only {remaining} remaining");
    }

    let message_bytes = &cursor[..len];
    let message = M::decode(message_bytes)?;
    Ok(message)
}

/// Unwrap Canton's protocol-versioning envelope.
///
/// Canton wraps every protocol-versioned message in an
/// `UntypedVersionedMessage`, so the bytes in e.g.
/// `SignedTopologyTransaction::transaction` are the envelope, not the inner
/// message. This peels one layer and decodes what is inside.
///
/// # Errors
///
/// Errors if the envelope or the message inside it fails to decode.
pub fn decode_versioned<M: Message + Default>(bytes: &[u8]) -> Result<M> {
    let versioned = UntypedVersionedMessage::decode(bytes)
        .context("Failed to decode UntypedVersionedMessage envelope")?;
    let inner = match versioned.wrapper {
        Some(untyped_versioned_message::Wrapper::Data(data)) => data,
        None => anyhow::bail!("UntypedVersionedMessage has no wrapper data"),
    };
    M::decode(inner.as_slice()).context("Failed to decode the versioned message payload")
}

/// Encode a single protobuf message as `varint(len)||proto` — the same
/// length-prefixed framing [`write_message_to_file`] writes to disk and
/// [`read_first_message_from_bytes`] reads back. Workflows share this to build
/// artefact / on-wire bytes without re-implementing the framing.
pub fn encode_length_prefixed_message<M: Message>(message: &M) -> Vec<u8> {
    let encoded = message.encode_to_vec();
    let mut buffer = BytesMut::new();
    prost::encoding::encode_varint(encoded.len() as u64, &mut buffer);
    buffer.put_slice(&encoded);
    buffer.to_vec()
}

/// Write multiple protobuf messages to a file
///
/// Each message is prefixed with a varint indicating its length, matching Canton's format.
pub async fn write_messages_to_file<M: Message>(messages: &[M], path: impl AsRef<Path>) -> Result {
    let mut buffer = BytesMut::new();

    for message in messages {
        // Encode the message to get its length
        let encoded = message.encode_to_vec();
        let len = encoded.len();

        // Write length prefix (varint)
        prost::encoding::encode_varint(len as u64, &mut buffer);

        // Write message bytes
        buffer.put_slice(&encoded);
    }

    fs::write(path.as_ref(), &buffer[..]).await?;
    Ok(())
}

/// Write a single protobuf message to a file
pub async fn write_message_to_file<M: Message>(message: &M, path: impl AsRef<Path>) -> Result {
    let mut buffer = BytesMut::new();
    let encoded = message.encode_to_vec();
    let len = encoded.len();

    // Write length prefix (varint)
    prost::encoding::encode_varint(len as u64, &mut buffer);

    // Write message bytes
    buffer.put_slice(&encoded);

    fs::write(path.as_ref(), &buffer[..]).await?;
    Ok(())
}

/// Read raw bytes from a file (for simple binary data like participant IDs)
pub async fn read_bytes_from_file(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let data = fs::read(path.as_ref()).await?;
    Ok(data)
}

/// Find files in a directory matching a prefix and suffix pattern
///
/// Returns a sorted list of file paths that match `{prefix}*{suffix}`.
/// Commonly used for discovering peer keys, signed proposals, etc.
pub async fn find_files_by_pattern(
    dir: impl AsRef<Path>,
    prefix: &str,
    suffix: &str,
) -> Result<Vec<std::path::PathBuf>> {
    let dir = dir.as_ref();
    let mut entries = fs::read_dir(dir).await?;
    let mut files = Vec::new();

    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with(prefix)
            && name.ends_with(suffix)
        {
            files.push(path);
        }
    }

    files.sort();
    Ok(files)
}

/// Write raw bytes to a file
pub async fn write_bytes_to_file(data: &[u8], path: impl AsRef<Path>) -> Result {
    fs::write(path.as_ref(), data).await?;
    Ok(())
}

/// Retry a future until it returns true or timeout is reached
///
/// Used for waiting for topology propagation or ledger state changes.
pub async fn retry_until_true<F, Fut>(
    mut check: F,
    max_attempts: usize,
    delay: std::time::Duration,
) -> Result
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    for attempt in 1..=max_attempts {
        match check().await {
            Ok(true) => {
                tracing::info!("Condition met after {attempt} attempt(s)");
                return Ok(());
            }
            Ok(false) => {
                tracing::debug!("Attempt {attempt}/{max_attempts}: condition not met, retrying...");
            }

            Err(e) => {
                tracing::warn!("Attempt {attempt}/{max_attempts}: error checking condition: {e}");
            }
        }

        if attempt < max_attempts {
            tokio::time::sleep(delay).await;
        }
    }

    anyhow::bail!("Condition not met after {max_attempts} attempts")
}

/// Compute the fingerprint (hash) of a Canton `SigningPublicKey`.
///
/// Canton uses multihash format: the `"1220"` prefix marks a SHA-256 hash
/// (`0x12`) of 32 bytes (`0x20`), followed by the hex digest of
/// `SHA-256( be32(HashPurpose.PublicKeyFingerprint=12) || data )`.
///
/// `data` depends on `(format, key_spec)`, mirroring Canton's
/// `SigningPublicKey.getDataForFingerprint` + `PublicKey.id`:
///
/// - **Ed25519 in X.509 SPKI form** hashes only the *extracted raw* public
///   key. This is a backward-compat carve-out: Ed25519 keys were once stored
///   raw, and the fingerprint had to stay stable when Canton moved them into
///   SPKI. It applies to Ed25519 **and nothing else**.
/// - **Every other key** — notably EC-P256/P-384, as generated on KMS-backed
///   nodes — hashes the `public_key` bytes verbatim.
///
/// Extracting the SPKI bit-string for a P-256 key yields a fingerprint Canton
/// never computes, which broke namespace delegation on KMS nodes with
/// `TOPOLOGY_NO_APPROPRIATE_SIGNING_KEY_IN_STORE`. See #264.
///
/// The fingerprint serves as the namespace identifier and unique key
/// identifier in Canton.
pub fn compute_fingerprint(key: &SigningPublicKey) -> Fingerprint {
    use std::borrow::Cow;

    use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
        CryptoKeyFormat, SigningKeySpec,
    };
    use x509_parser::prelude::*;

    let is_ed25519_spki = key.format == CryptoKeyFormat::DerX509SubjectPublicKeyInfo as i32
        && key.key_spec == SigningKeySpec::EcCurve25519 as i32;

    let data: Cow<[u8]> = if is_ed25519_spki {
        // Ed25519 only: hash the raw key extracted from the X.509 SPKI.
        match SubjectPublicKeyInfo::from_der(&key.public_key) {
            Ok((_, spki)) => Cow::Owned(spki.subject_public_key.data.to_vec()),
            Err(e) => {
                tracing::warn!("Failed to parse Ed25519 X.509 SPKI: {e}; hashing full key bytes");
                Cow::Borrowed(key.public_key.as_slice())
            }
        }
    } else {
        // P-256/P-384 and the general case: hash the public key bytes as-is.
        Cow::Borrowed(key.public_key.as_slice())
    };

    let fingerprint = fingerprint_from_public_key(&data);
    tracing::debug!("Computed fingerprint: {fingerprint}");

    fingerprint
}

/// How long a resolved physical synchronizer ID is trusted.
///
/// A logical synchronizer upgrade (LSU) moves the participant to a successor
/// physical synchronizer while DecMan keeps running, so the ID can change at
/// any time (#567). Resolving it costs a fresh gRPC channel and a call to the
/// Canton admin API, about 4.3s median over a kubectl-tunneled devnet (#149).
/// Five minutes keeps that cost off most requests and bounds how long a stale
/// ID survives when no error clears it first.
const SYNCHRONIZER_ID_TTL: Duration = Duration::from_secs(300);

/// Canton's error id for a topology store it does not know. A cached
/// synchronizer ID names such a store once an LSU has moved the participant on.
const TOPOLOGY_STORE_NOT_FOUND: &str = "TOPOLOGY_STORE_NOT_FOUND";

/// A resolved physical synchronizer ID and when it was resolved.
#[derive(Debug, Clone)]
struct CachedSynchronizerId {
    id: String,
    resolved_at: Instant,
}

/// Process-wide cache for the resolved physical synchronizer ID.
static SYNCHRONIZER_ID_CACHE: Mutex<Option<CachedSynchronizerId>> = Mutex::new(None);

/// The cached ID, if it is younger than [`SYNCHRONIZER_ID_TTL`] at `now`.
fn fresh_synchronizer_id(
    cache: &Mutex<Option<CachedSynchronizerId>>,
    now: Instant,
) -> Option<String> {
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|cached| now.duration_since(cached.resolved_at) < SYNCHRONIZER_ID_TTL)
        .map(|cached| cached.id.clone())
}

/// Clears `cache` when `error` reports an unknown topology store. Returns
/// whether it cleared anything.
fn forget_synchronizer_id_in(cache: &Mutex<Option<CachedSynchronizerId>>, error: &str) -> bool {
    if !error.contains(TOPOLOGY_STORE_NOT_FOUND) {
        return false;
    }
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .is_some()
}

/// Drops the cached synchronizer ID when `error` reports an unknown topology
/// store, so the next call resolves the successor after an LSU. Workflow step
/// failures pass their error text here before they retry or fail the run.
pub fn forget_synchronizer_id_on_unknown_store(error: &str) {
    if forget_synchronizer_id_in(&SYNCHRONIZER_ID_CACHE, error) {
        tracing::info!(
            "Dropped the cached synchronizer ID: Canton no longer knows its topology store, \
             most likely after a logical synchronizer upgrade"
        );
    }
}

/// Get synchronizer ID from config, cached for [`SYNCHRONIZER_ID_TTL`].
///
/// Queries the participant's synchronizer connectivity service to get the
/// physical synchronizer ID for the configured synchronizer alias. A cached
/// value younger than the TTL is returned without a network round trip.
pub async fn get_synchronizer_id(config: &NodeConfig) -> Result<String> {
    if let Some(id) = fresh_synchronizer_id(&SYNCHRONIZER_ID_CACHE, Instant::now()) {
        return Ok(id);
    }
    let id = fetch_synchronizer_id(config, config.synchronizer()).await?;
    *SYNCHRONIZER_ID_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(CachedSynchronizerId {
        id: id.clone(),
        resolved_at: Instant::now(),
    });
    Ok(id)
}

/// Get the physical synchronizer ID for an alias, over the configured Admin
/// API channel.
pub async fn fetch_synchronizer_id(
    config: &NodeConfig,
    synchronizer_alias: &str,
) -> Result<String> {
    let mut conn_client = SynchronizerConnectivityServiceClient::new(config.admin_channel().await?);

    let response = conn_client
        .get_synchronizer_id(tonic::Request::new(GetSynchronizerIdRequest {
            synchronizer_alias: synchronizer_alias.to_string(),
        }))
        .await?
        .into_inner();

    if response.physical_synchronizer_id.is_empty() {
        anyhow::bail!("No synchronizer ID returned for synchronizer alias '{synchronizer_alias}'");
    }

    Ok(response.physical_synchronizer_id)
}

/// Extract synchronizer fingerprint from full synchronizer ID
///
/// Canton 3.4+ returns synchronizer IDs in format: `<alias>::<fingerprint>::<protocol-version>`
/// For party allocation, we need the format `<alias>::<fingerprint>` (removing only the protocol version).
///
/// Example:
/// - Input: `global-domain::122033d02b977e2b698d6a6397eb62e43f7bff34bc8fa814384c4a533d1162239df8::34-0`
/// - Output: `global-domain::122033d02b977e2b698d6a6397eb62e43f7bff34bc8fa814384c4a533d1162239df8`
pub fn extract_synchronizer_fingerprint(synchronizer_id: &str) -> Result<String> {
    let parts: Vec<&str> = synchronizer_id.split("::").collect();

    if parts.len() == 3 {
        // Format: alias::fingerprint::version -> return alias::fingerprint
        Ok(format!(
            "{alias}::{fingerprint}",
            alias = parts[0],
            fingerprint = parts[1]
        ))
    } else if parts.len() == 2 {
        // Already in alias::fingerprint format
        Ok(synchronizer_id.to_string())
    } else {
        anyhow::bail!(
            "Invalid synchronizer ID format '{synchronizer_id}': expected format '<alias>::<fingerprint>::<version>' or '<alias>::<fingerprint>'"
        )
    }
}

/// Get participant ID from Canton
///
/// Queries the participant's identity initialization service to get the unique participant ID.
pub async fn get_participant_id(config: &NodeConfig) -> Result<CantonId> {
    let mut id_client = IdentityInitializationServiceClient::new(config.admin_channel().await?);
    let response = id_client
        .get_id(tonic::Request::new(GetIdRequest {}))
        .await?
        .into_inner();

    if response.unique_identifier.is_empty() {
        anyhow::bail!("No participant ID returned");
    }

    CantonId::parse(&response.unique_identifier)
}

/// Resolve the participant ID from Canton if not already set in the config.
///
/// If the participant_id is not set, queries Canton Admin API and stores
/// the result in memory. The ID is not persisted — it will be re-queried
/// on every startup.
pub async fn resolve_participant_id(config: &mut NodeConfig) -> Result {
    if config.has_participant_id() {
        tracing::debug!(
            "Participant ID already configured: {}",
            config.participant_id()
        );
        return Ok(());
    }

    tracing::info!("Participant ID not configured, querying Canton...");
    let participant_id = get_participant_id(config).await?;
    tracing::info!("Got participant ID from Canton: {participant_id}");

    config.node.participant_id = Some(participant_id);
    Ok(())
}

/// Find which participant number corresponds to the current participant ID
///
/// Reads all participant-id-*.bin files and matches the current participant ID
/// against them to determine which number this participant is.
pub async fn find_participant_number(
    ids_dir: &Path,
    current_participant_id: &CantonId,
) -> Result<u32> {
    let id_files = find_files_by_pattern(ids_dir, "participant-id", ".bin").await?;

    if id_files.is_empty() {
        anyhow::bail!(
            "No participant ID files found in {path}",
            path = ids_dir.display()
        );
    }

    // Read each file and match against current participant ID
    for (idx, id_file) in id_files.iter().enumerate() {
        let file_content = fs::read_to_string(id_file).await?;
        let stored_id = CantonId::parse_from_file(&file_content)?;

        if &stored_id == current_participant_id {
            return Ok((idx + 1) as u32);
        }
    }

    anyhow::bail!("Current participant ID '{current_participant_id}' not found in ids directory")
}

/// Max gRPC message size (512MB) - Canton ledger can return large responses
pub const MAX_GRPC_MESSAGE_SIZE: usize = 512 * 1024 * 1024;

/// Macro to define authenticated gRPC client creator functions
macro_rules! define_client_creator {
    ($fn_name:ident, $client_type:ident) => {
        pub async fn $fn_name(
            config: &NodeConfig,
            token: Option<String>,
        ) -> Result<
            $client_type<
                tonic::service::interceptor::InterceptedService<
                    tonic::transport::Channel,
                    impl Fn(
                        tonic::Request<()>,
                    ) -> std::result::Result<tonic::Request<()>, tonic::Status>
                    + Clone,
                >,
            >,
        > {
            let channel = config.ledger_channel().await?;

            let interceptor = move |mut req: tonic::Request<()>| {
                if let Some(ref token) = token {
                    let bearer_token = format!("Bearer {token}");
                    let token_value = tonic::metadata::MetadataValue::try_from(&bearer_token)
                        .map_err(|e| {
                            tonic::Status::unauthenticated(format!("Invalid token: {e}"))
                        })?;
                    req.metadata_mut().insert("authorization", token_value);
                }
                Ok(req)
            };

            Ok($client_type::with_interceptor(channel, interceptor)
                .max_decoding_message_size(MAX_GRPC_MESSAGE_SIZE))
        }
    };
}

define_client_creator!(create_party_client, PartyManagementServiceClient);
define_client_creator!(create_user_client, UserManagementServiceClient);
define_client_creator!(create_submission_client, InteractiveSubmissionServiceClient);
define_client_creator!(create_state_client, StateServiceClient);
define_client_creator!(create_update_client, UpdateServiceClient);
define_client_creator!(create_event_query_client, EventQueryServiceClient);
define_client_creator!(create_command_client, CommandServiceClient);

/// Create a directory with context for error messages
pub async fn create_directory(path: &Path) -> Result {
    fs::create_dir_all(path)
        .await
        .with_context(|| format!("Failed to create dir '{path}'", path = path.display()))
}

/// Encode files (filename + data pairs) into a single payload
///
/// Format: [count (4 bytes)] + encode_length_prefixed([filename1, data1, filename2, data2, ...])
pub fn encode_files(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(files.len() as u32).to_be_bytes());

    let items: Vec<&[u8]> = files
        .iter()
        .flat_map(|(name, data)| [name.as_bytes(), data.as_slice()])
        .collect();

    payload.extend(encode_length_prefixed(&items));
    payload
}

/// The length of the payload [`encode_files`] builds, from each file's
/// filename length and data length. `None` when the length does not fit in a
/// `usize`, because a wrapped sum would pass a size check.
pub fn encoded_files_len(files: impl IntoIterator<Item = (usize, usize)>) -> Option<usize> {
    files
        .into_iter()
        .try_fold(4_usize, |total, (name_len, data_len)| {
            total
                .checked_add(8)?
                .checked_add(name_len)?
                .checked_add(data_len)
        })
}

/// Decode files from a payload
///
/// Returns a vector of (filename, data) pairs
pub fn decode_files(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    Ok(file_slices(data)?
        .into_iter()
        .map(|(name, data)| (name.to_owned(), data.to_vec()))
        .collect())
}

/// The (filename, data) pairs of an [`encode_files`] payload, borrowed from
/// it. A caller that needs one file copies only that file.
pub fn file_slices(data: &[u8]) -> Result<Vec<(&str, &[u8])>> {
    if data.len() < 4 {
        anyhow::bail!("Invalid file payload: too short for count");
    }

    let count = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let items = length_prefixed_slices(&data[4..], count * 2)?;

    items
        .chunks(2)
        .map(|chunk| Ok((std::str::from_utf8(chunk[0])?, chunk[1])))
        .collect()
}

/// Which way [`mib`] rounds a size that does not fill its last tenth.
#[derive(Clone, Copy, Debug)]
pub enum Round {
    Up,
    Down,
}

/// `bytes` in MiB: whole when it divides evenly, else to one decimal. A size
/// rounds up and a limit rounds down, so a size above the limit never reads
/// as equal to it.
pub fn mib(bytes: usize, round: Round) -> String {
    const MIB: u128 = 1024 * 1024;
    let bytes = bytes as u128;
    if bytes.is_multiple_of(MIB) {
        return (bytes / MIB).to_string();
    }
    let tenths = match round {
        Round::Up => (bytes * 10).div_ceil(MIB),
        Round::Down => bytes * 10 / MIB,
    };
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Create multiple directories with context for error messages
pub async fn create_directories(paths: &[&Path]) -> Result {
    for path in paths {
        create_directory(path).await?;
    }
    Ok(())
}

/// Encode multiple byte slices into a length-prefixed payload
///
/// Each slice is prefixed with a 4-byte big-endian length.
/// This is used for combining multiple data items into a single payload
/// for transmission over the noise protocol.
pub fn encode_length_prefixed(items: &[&[u8]]) -> Vec<u8> {
    let total_len: usize = items.iter().map(|item| 4 + item.len()).sum();
    let mut payload = Vec::with_capacity(total_len);

    for item in items {
        payload.extend_from_slice(&(item.len() as u32).to_be_bytes());
        payload.extend_from_slice(item);
    }

    payload
}

/// Decode a length-prefixed payload into multiple byte vectors
///
/// Each item is prefixed with a 4-byte big-endian length.
/// Returns the requested number of items or an error if the data is malformed.
pub fn decode_length_prefixed(data: &[u8], expected_count: usize) -> Result<Vec<Vec<u8>>> {
    Ok(length_prefixed_slices(data, expected_count)?
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect())
}

/// The items of a length-prefixed payload, borrowed from it.
fn length_prefixed_slices(data: &[u8], expected_count: usize) -> Result<Vec<&[u8]>> {
    // Each item takes at least its 4-byte prefix, so a count the data cannot
    // hold fails below without reserving room for it.
    let mut items = Vec::with_capacity(expected_count.min(data.len() / 4));
    let mut offset = 0;

    for i in 0..expected_count {
        if offset + 4 > data.len() {
            anyhow::bail!(
                "Invalid payload: expected length prefix at offset {offset}, but only {len} bytes available (item {i}/{expected_count})",
                len = data.len()
            );
        }

        let item_len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;

        if offset + item_len > data.len() {
            anyhow::bail!(
                "Invalid payload: expected {item_len} bytes at offset {offset}, but only {remaining} remaining (item {i}/{expected_count})",
                remaining = data.len() - offset
            );
        }

        items.push(&data[offset..offset + item_len]);
        offset += item_len;
    }

    Ok(items)
}

/// Whether version `v` is at least `min`, by semver precedence: a
/// pre-release precedes its own release (`1.4.3-rc1` < `1.4.3`) but outranks
/// any lower core (`1.4.3-rc1` > `0.1.9`), and build metadata is ignored.
/// Both inputs must be full `x.y.z` semver — the only real input is a peer's
/// `CARGO_PKG_VERSION`, which Cargo guarantees is. Returns `false` for
/// anything that doesn't parse — for version gating, "can't parse" must mean
/// "can't verify", never "assume compatible".
pub fn version_at_least(v: &str, min: &str) -> bool {
    let (Ok(v), Ok(min)) = (
        semver::Version::parse(v.trim()),
        semver::Version::parse(min.trim()),
    ) else {
        return false;
    };
    v >= min
}

/// Await `tasks` with at most `limit` of them in flight, in input order,
/// keeping the values that succeeded.
///
/// The bound is the point. Awaiting a whole batch together — `join_all` over
/// one future per item — makes peak memory scale with the batch, because every
/// future's buffers and results are alive at once. Reading one party per future
/// that way OOMKilled a node hosting 213 of them (#415). Here the peak tracks
/// `limit`.
///
/// Order is preserved (`buffered`, not `buffer_unordered`) so a caller's result
/// list does not reshuffle between calls. A failed future is dropped, so the
/// caller decides nothing per item; log the cause inside the future if it
/// matters. `limit` of 0 is treated as 1, so a caller can never deadlock on a
/// misconfigured bound.
pub async fn bounded_ordered<T, F>(limit: usize, tasks: impl Iterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = anyhow::Result<T>>,
{
    futures::stream::iter(tasks)
        .buffered(limit.max(1))
        .filter_map(|r| async move { r.ok() })
        .collect()
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::{
        CachedSynchronizerId, Duration, Instant, Mutex, SYNCHRONIZER_ID_TTL, bounded_ordered,
        forget_synchronizer_id_in, fresh_synchronizer_id,
    };

    fn cache_holding(id: &str, resolved_at: Instant) -> Mutex<Option<CachedSynchronizerId>> {
        Mutex::new(Some(CachedSynchronizerId {
            id: id.to_string(),
            resolved_at,
        }))
    }

    /// The error a peer hit on devnet after the 2026-10-21 LSU (#567).
    const STALE_STORE: &str = "Aborting peer: 6 consecutive step failures: code: 'Some requested \
        entity was not found', message: \"TOPOLOGY_STORE_NOT_FOUND(11,0): Topology store \
        'global-domain::1220be58::35-5' is not known.\"";

    #[test]
    fn a_cached_id_expires_after_the_ttl() {
        let start = Instant::now();
        let cache = cache_holding("global-domain::1220be58::35-5", start);

        assert_eq!(
            fresh_synchronizer_id(&cache, start + SYNCHRONIZER_ID_TTL - Duration::from_secs(1)),
            Some("global-domain::1220be58::35-5".to_string())
        );
        assert_eq!(
            fresh_synchronizer_id(&cache, start + SYNCHRONIZER_ID_TTL),
            None
        );
        assert_eq!(fresh_synchronizer_id(&Mutex::new(None), start), None);
    }

    #[test]
    fn an_unknown_topology_store_drops_the_cached_id() {
        let cache = cache_holding("global-domain::1220be58::35-5", Instant::now());

        assert!(!forget_synchronizer_id_in(
            &cache,
            "TOPOLOGY_NO_APPROPRIATE_SIGNING_KEY_IN_STORE"
        ));
        assert!(fresh_synchronizer_id(&cache, Instant::now()).is_some());

        assert!(forget_synchronizer_id_in(&cache, STALE_STORE));
        assert_eq!(fresh_synchronizer_id(&cache, Instant::now()), None);
        // Nothing left to drop, so a second failure reports no change.
        assert!(!forget_synchronizer_id_in(&cache, STALE_STORE));
    }

    /// A future that records how many of its peers run at the same time.
    async fn tracked(
        n: usize,
        live: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    ) -> anyhow::Result<usize> {
        let now = live.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        // Yield enough times that every future the bound allows has started
        // before the first one finishes; without this the executor could run
        // them one after another and the test would pass for the wrong reason.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        live.fetch_sub(1, Ordering::SeqCst);
        Ok(n)
    }

    #[tokio::test]
    async fn bounded_ordered_never_exceeds_the_limit() {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let got = bounded_ordered(4, (0..40).map(|n| tracked(n, live.clone(), peak.clone()))).await;

        assert_eq!(got.len(), 40);
        assert!(
            peak.load(Ordering::SeqCst) <= 4,
            "ran {} at once against a limit of 4",
            peak.load(Ordering::SeqCst)
        );
        // And it really did overlap — a bound that serialised everything would
        // also satisfy the assertion above while losing all the concurrency.
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "never ran two at once, so the bound serialised the batch"
        );
    }

    #[tokio::test]
    async fn bounded_ordered_keeps_input_order() {
        // Reverse the completion order: the first future waits the longest, so
        // an unordered bound would return it last.
        let got = bounded_ordered(
            8,
            (0..8usize).map(|n| async move {
                for _ in 0..(8 - n) {
                    tokio::task::yield_now().await;
                }
                Ok(n)
            }),
        )
        .await;
        assert_eq!(got, (0..8).collect::<Vec<usize>>());
    }

    #[tokio::test]
    async fn bounded_ordered_drops_the_failures_and_keeps_the_rest() {
        let got = bounded_ordered(
            3,
            (0..6usize).map(|n| async move {
                if n % 2 == 0 {
                    Ok(n)
                } else {
                    Err(anyhow::anyhow!("no"))
                }
            }),
        )
        .await;
        assert_eq!(got, vec![0, 2, 4]);
    }

    #[tokio::test]
    async fn bounded_ordered_treats_a_zero_limit_as_one() {
        // `buffered(0)` never polls anything, which would hang the caller.
        let got = bounded_ordered(0, (0..3usize).map(|n| async move { Ok(n) })).await;
        assert_eq!(got, vec![0, 1, 2]);
    }

    #[test]
    fn version_at_least_compares_numerically() {
        assert!(version_at_least("0.1.9", "0.1.9"));
        assert!(version_at_least("0.1.10", "0.1.9"));
        assert!(version_at_least("0.2.0", "0.1.9"));
        assert!(version_at_least("1.0.0", "0.1.9"));
        assert!(!version_at_least("0.1.8", "0.1.9"));
        // Semver precedence: a pre-release precedes its own release but
        // outranks any lower core.
        assert!(!version_at_least("0.1.9-rc1", "0.1.9"));
        assert!(version_at_least("0.1.10-rc1", "0.1.9"));
        assert!(version_at_least("1.4.3-rc1", "0.1.9"));
        // Build metadata is ignored for precedence.
        assert!(version_at_least("1.4.3+build5", "0.1.9"));
        assert!(version_at_least("1.0.0-rc1+build2", "0.1.9"));
        // Unparseable — including partial versions, which a real
        // CARGO_PKG_VERSION can never be — must never pass the gate.
        assert!(!version_at_least("", "0.1.9"));
        assert!(!version_at_least("1.0", "0.1.9"));
        assert!(!version_at_least("-rc1", "0.1.9"));
        assert!(!version_at_least("abc", "0.1.9"));
    }

    use super::*;

    use prost_types::Timestamp;

    use base64::Engine;
    use canton_proto_rs::com::digitalasset::canton::crypto::v30::{
        CryptoKeyFormat, SigningKeySpec,
    };

    /// Build a `SigningPublicKey` from a base64 DER-SPKI public key, as Canton's
    /// VaultService returns it.
    fn spki_key(der_b64: &str, key_spec: SigningKeySpec) -> SigningPublicKey {
        SigningPublicKey {
            format: CryptoKeyFormat::DerX509SubjectPublicKeyInfo as i32,
            public_key: base64::engine::general_purpose::STANDARD
                .decode(der_b64)
                .unwrap(),
            key_spec: key_spec as i32,
            usage: vec![],
            // deprecated scheme field
            ..Default::default()
        }
    }

    // Real key + fingerprint pairs captured from live Canton participant nodes.
    // Each key is a node's *root* namespace key, so its Canton fingerprint is
    // the node's own namespace (the part after "::" in the participant id) —
    // ground truth we cannot get wrong.

    #[test]
    fn fingerprint_ed25519_matches_canton() {
        // JCE devnet node (iBTC-validator-1). Ed25519 in X.509 SPKI form:
        // Canton hashes the *extracted raw* key (backward-compat carve-out).
        let key = spki_key(
            "MCowBQYDK2VwAyEAdPyxaQ5QEYjsrWOMlkojsDVB7Hop7HkrP0DrJ3P2I38=",
            SigningKeySpec::EcCurve25519,
        );
        assert_eq!(
            compute_fingerprint(&key),
            "1220fa8543db6c66fe3a55b1f180c8dfc7f876265c76684fbc1d35d89e02c8aafe8e"
        );
    }

    #[test]
    fn fingerprint_ec_p256_matches_canton() {
        // AWS-KMS devnet node (bitsafe-validator-3). EC-P256 in X.509 SPKI form:
        // Canton hashes the *full* SPKI bytes, not the extracted EC point.
        // Regression for #264 — extracting the point here produced a fingerprint
        // Canton never computes, breaking the namespace delegation with
        // TOPOLOGY_NO_APPROPRIATE_SIGNING_KEY_IN_STORE.
        let key = spki_key(
            "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEqMC8MjPyOvneI165hTcATE6Log\
             A1dsdqiY+qXlMFcGWQ2EZp7MMq/c2iSMJCb/IOlaGOw7guEzDK78qxAsB5KQ==",
            SigningKeySpec::EcP256,
        );
        assert_eq!(
            compute_fingerprint(&key),
            "1220d326ba9000791574dcc0047fafa2147d077c4a6072cf640ba7b8ceb301a31129"
        );
    }

    #[tokio::test]
    async fn test_write_and_read_single_message() -> Result {
        let temp_dir = tempfile::tempdir()?;
        let file_path = temp_dir.path().join("test.bin");

        let message = Timestamp {
            seconds: 123456789,
            nanos: 987654321,
        };

        // Write
        write_message_to_file(&message, &file_path).await?;

        // Read
        let read_message: Timestamp = read_first_message_from_file(&file_path).await?;

        assert_eq!(message.seconds, read_message.seconds);
        assert_eq!(message.nanos, read_message.nanos);
        Ok(())
    }

    #[tokio::test]
    async fn test_write_and_read_multiple_messages() -> Result {
        let temp_dir = tempfile::tempdir()?;
        let file_path = temp_dir.path().join("test_multiple.bin");

        let messages = vec![
            Timestamp {
                seconds: 1,
                nanos: 100,
            },
            Timestamp {
                seconds: 2,
                nanos: 200,
            },
            Timestamp {
                seconds: 3,
                nanos: 300,
            },
        ];

        // Write
        write_messages_to_file(&messages, &file_path).await?;

        // Read
        let read_messages: Vec<Timestamp> = read_all_messages_from_file(&file_path).await?;

        assert_eq!(messages.len(), read_messages.len());
        for (original, read) in messages.iter().zip(read_messages.iter()) {
            assert_eq!(original.seconds, read.seconds);
            assert_eq!(original.nanos, read.nanos);
        }
        Ok(())
    }

    #[test]
    fn test_encode_decode_length_prefixed() -> Result {
        let item1 = b"hello";
        let item2 = b"world";
        let item3 = b"test data with more bytes";

        let encoded = encode_length_prefixed(&[item1, item2, item3]);
        let decoded = decode_length_prefixed(&encoded, 3)?;

        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], item1);
        assert_eq!(decoded[1], item2);
        assert_eq!(decoded[2], item3);
        Ok(())
    }

    #[test]
    fn test_encode_decode_empty_items() -> Result {
        let empty: &[u8] = b"";
        let non_empty = b"data";

        let encoded = encode_length_prefixed(&[empty, non_empty]);
        let decoded = decode_length_prefixed(&encoded, 2)?;

        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], empty);
        assert_eq!(decoded[1], non_empty);
        Ok(())
    }

    #[test]
    fn test_decode_invalid_payload_short() {
        let short_data = [0u8; 2]; // Less than 4 bytes
        let result = decode_length_prefixed(&short_data, 1);
        assert!(result.is_err());
    }

    #[test]
    fn test_decode_invalid_payload_truncated() {
        let mut data = Vec::new();
        data.extend_from_slice(&10u32.to_be_bytes()); // Says 10 bytes
        data.extend_from_slice(b"short"); // Only 5 bytes
        let result = decode_length_prefixed(&data, 1);
        assert!(result.is_err());
    }

    #[test]
    fn extract_synchronizer_fingerprint_strips_version() -> Result {
        // Three-segment form: drop only the trailing protocol version.
        assert_eq!(
            extract_synchronizer_fingerprint("global-domain::1220abcd::34-0")?,
            "global-domain::1220abcd"
        );
        // Two-segment form: already alias::fingerprint, returned unchanged.
        assert_eq!(
            extract_synchronizer_fingerprint("global-domain::1220abcd")?,
            "global-domain::1220abcd"
        );
        Ok(())
    }

    #[test]
    fn extract_synchronizer_fingerprint_rejects_bad_segment_count() {
        assert!(extract_synchronizer_fingerprint("noColons").is_err());
        assert!(extract_synchronizer_fingerprint("a::b::c::d").is_err());
    }

    #[test]
    fn encode_decode_files_round_trip() -> Result {
        let files = vec![
            ("a.txt".to_string(), b"hello".to_vec()),
            ("b.bin".to_string(), vec![1u8, 2, 3, 0, 255]),
            ("empty".to_string(), Vec::new()),
        ];
        let encoded = encode_files(&files);
        let decoded = decode_files(&encoded)?;
        assert_eq!(decoded, files);
        Ok(())
    }

    #[test]
    fn encoded_files_len_matches_encode_files() {
        let files = vec![
            ("a.dar".to_string(), vec![7u8; 300]),
            (String::new(), b"no name".to_vec()),
            ("empty.dar".to_string(), Vec::new()),
        ];
        let lengths = files.iter().map(|(name, data)| (name.len(), data.len()));
        assert_eq!(encoded_files_len(lengths), Some(encode_files(&files).len()));
        assert_eq!(encoded_files_len([]), Some(encode_files(&[]).len()));
    }

    #[test]
    fn encoded_files_len_refuses_a_total_that_overflows() {
        assert_eq!(encoded_files_len([(0, usize::MAX)]), None);
        assert_eq!(encoded_files_len([(5, usize::MAX - 20), (5, 10)]), None);
    }

    /// A size one byte above a limit must not read as equal to it.
    #[test]
    fn mib_rounds_a_size_up_and_a_limit_down() {
        const MIB: usize = 1024 * 1024;
        assert_eq!(mib(16 * MIB, Round::Up), "16");
        assert_eq!(mib(16 * MIB, Round::Down), "16");
        assert_eq!(mib(16 * MIB + 1, Round::Up), "16.1");
        assert_eq!(mib(16 * MIB + 1, Round::Down), "16.0");
        assert_eq!(mib(MIB / 2, Round::Up), "0.5");
    }

    /// The coordinator counts a size too large to add up as `usize::MAX`.
    #[test]
    fn mib_of_the_largest_size_does_not_overflow() {
        assert!(mib(usize::MAX, Round::Up).starts_with("17592186044416"));
    }

    #[test]
    fn file_slices_borrow_each_file_in_order() -> anyhow::Result<()> {
        let files = vec![
            ("b.dar".to_string(), b"second".to_vec()),
            ("a.dar".to_string(), b"first".to_vec()),
        ];
        let payload = encode_files(&files);

        let slices = file_slices(&payload)?;

        assert_eq!(
            slices,
            vec![("b.dar", &b"second"[..]), ("a.dar", &b"first"[..])]
        );
        Ok(())
    }

    #[test]
    fn decode_files_rejects_short_payload() {
        // Fewer than the 4 bytes needed for the count prefix.
        assert!(decode_files(&[0u8, 0, 0]).is_err());
    }

    #[test]
    fn decode_files_rejects_non_utf8_filename() {
        // count = 1, then a length-prefixed [filename, data] pair whose
        // filename bytes are not valid UTF-8.
        let mut payload = 1u32.to_be_bytes().to_vec();
        let bad_name: &[u8] = &[0xff, 0xfe];
        let data: &[u8] = b"data";
        payload.extend(encode_length_prefixed(&[bad_name, data]));
        assert!(decode_files(&payload).is_err());
    }

    #[test]
    fn decode_files_rejects_count_overrun() {
        // Claims 2 files (=> 4 length-prefixed items) but only supplies 2 items.
        let mut payload = 2u32.to_be_bytes().to_vec();
        let a: &[u8] = b"a";
        let b: &[u8] = b"x";
        payload.extend(encode_length_prefixed(&[a, b]));
        assert!(decode_files(&payload).is_err());
    }

    #[test]
    fn read_first_message_from_bytes_rejects_empty() {
        let result = read_first_message_from_bytes::<Timestamp>(b"");
        assert!(result.is_err());
    }

    #[test]
    fn read_first_message_from_bytes_rejects_truncated() {
        // Length prefix claims 10 bytes but only 2 follow.
        let mut buf: Vec<u8> = Vec::new();
        prost::encoding::encode_varint(10, &mut buf);
        buf.extend_from_slice(b"ab");
        let result = read_first_message_from_bytes::<Timestamp>(&buf);
        assert!(result.is_err());
    }
}
