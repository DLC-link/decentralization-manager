use std::{marker::PhantomData, sync::Arc, time::Duration};

use bytes::Bytes;
use hyper::{Body, Request};
use secp256k1::PublicKey;
use tokio::net::TcpStream;
use tokio_noise::handshakes::nn_psk2::Initiator;

use crate::{
    config::{NodeConfig, Peer},
    noise::{
        MAX_ACS_BLOCK_SIZE, Message, MessageType, NOISE_ACS_BLOCK_TIMEOUT, NOISE_CHUNK_TIMEOUT,
        NOISE_REQUEST_TIMEOUT, NoiseError, NoiseKeypair, check_chunked_metadata, is_transient,
        parse_flexible_uri, parse_public_key,
    },
    workflow::party_replication::pipe::{PipeBlock, decode_data, decode_end},
};

/// Max attempts to fetch a single chunk (each on a fresh connection) before the
/// chunked transfer gives up. Lets a transient stall/reset recover in place
/// instead of restarting the whole download.
pub(crate) const CHUNK_FETCH_MAX_ATTEMPTS: usize = 3;

/// Client for connecting to the coordinator
#[derive(Clone)]
pub struct NoiseClient {
    node_config: Arc<NodeConfig>,
    keypair: Arc<NoiseKeypair>,
    coordinator: Peer,
    coordinator_pub_key: PublicKey,
    /// The coordinator's run `instance_name`. Stamped onto every outbound
    /// command (`Message::instance`) that doesn't already carry one, so the
    /// coordinator's always-on listener routes this peer's traffic to the right
    /// concurrent run. Empty when the invite predated instance routing — the
    /// coordinator then falls back to its sole active run.
    route_instance: String,
    _p: PhantomData<()>,
}

impl NoiseClient {
    /// Create a new Noise client to connect to a specific coordinator.
    /// `route_instance` is the coordinator's run identifier used to route this
    /// peer's workflow commands; pass an empty string when unknown.
    ///
    /// # Errors
    /// Returns an error if this node's Noise key file cannot be loaded.
    /// Returns `NoiseError::InvalidMessage` if the coordinator's public key is
    /// not a valid hex-encoded secp256k1 key.
    pub async fn new(
        node_config: NodeConfig,
        coordinator: Peer,
        route_instance: String,
    ) -> Result<Self, NoiseError> {
        // Load keypair
        let keypair = NoiseKeypair::from_file(&node_config.key_file_path()).await?;

        // Parse coordinator's public key
        let coordinator_pub_key = parse_public_key(&coordinator.public_key)?;

        Ok(Self {
            node_config: Arc::new(node_config),
            keypair: Arc::new(keypair),
            coordinator,
            coordinator_pub_key,
            route_instance,
            _p: PhantomData,
        })
    }

    /// Send a message to the coordinator with the default control-plane timeout.
    ///
    /// # Errors
    /// Returns an error in the same cases as `send_message_with_timeout`, with
    /// `NOISE_REQUEST_TIMEOUT` as the timeout.
    pub async fn send_message(&self, message: &Message) -> Result<Bytes, NoiseError> {
        self.send_message_with_timeout(message, NOISE_REQUEST_TIMEOUT)
            .await
    }

    /// Send a message to the coordinator, applying `request_timeout` to both the
    /// TCP connect and the Noise/HTTP round-trip. Used so large chunk fetches can
    /// run on a longer budget than fast control-plane polls.
    ///
    /// # Errors
    /// Returns `NoiseError::InvalidUri` or `NoiseError::Http` if the
    /// coordinator's address does not form a valid request.
    /// Returns `TcpConnectionFailed` or `TcpConnectionTimeout` if the TCP
    /// connect fails or exceeds `request_timeout`.
    /// Returns a Noise, Hyper or `RequestTimeout` error if the handshake, the
    /// request, or reading the response body fails or times out.
    /// Returns `BadStatusCode` or `WireVersionMismatch` if the coordinator
    /// answers with a status other than 200 OK.
    pub async fn send_message_with_timeout(
        &self,
        message: &Message,
        request_timeout: Duration,
    ) -> Result<Bytes, NoiseError> {
        let socket_addr = format!(
            "{address}:{port}",
            address = self.coordinator.address,
            port = self.coordinator.port
        );

        tracing::debug!(
            "Sending message type {msg_type:?} to coordinator at {socket_addr}",
            msg_type = message.msg_type
        );

        // Create HTTP request
        let uri = parse_flexible_uri(&format!("http://{socket_addr}/message"))?;
        // Stamp the coordinator's run instance for routing unless the caller
        // already set one. encode_with_instance substitutes the routing key at
        // encode time — no clone of the (potentially chunk-sized) payload.
        let request_body = if message.instance.is_empty() && !self.route_instance.is_empty() {
            message.encode_with_instance(&self.route_instance)
        } else {
            message.to_bytes()
        };

        // Single-shot connection: ask the server to close after replying so
        // hyper runs poll_shutdown and blocking-drains tokio-noise's
        // partial-write buffer, rather than stranding the final packet on the
        // keep-alive path (truncates multi-packet responses). See #242.
        let request = Request::builder()
            .uri(uri)
            .method("POST")
            .header(hyper::header::CONNECTION, "close")
            .body(Body::from(request_body))?;

        // Connect with timeout
        let tcp_stream =
            match tokio::time::timeout(request_timeout, TcpStream::connect(&socket_addr)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => {
                    return Err(NoiseError::TcpConnectionFailed(format!(
                        "Failed to connect to {socket_addr}: {e}"
                    )));
                }
                Err(_) => return Err(NoiseError::TcpConnectionTimeout(socket_addr)),
            };

        // Derive PSK for this connection
        let psk = self.keypair.derive_psk(&self.coordinator_pub_key);

        // Use our participant_id as identity
        let identity = self.node_config.participant_id().to_string();
        let identity = identity.as_bytes();

        // Create Noise initiator
        let initiator = Initiator {
            psk: &psk[..],
            identity,
        };

        // Send request over Noise-encrypted channel
        let mut response = hyper_noise::client::send_request(
            tcp_stream,
            initiator,
            request,
            Some(request_timeout),
        )
        .await?;

        // The refusal body names the peer's reason or its wire version, which
        // tells "the peer refused us" apart from "the peer is down" (#332).
        // Best-effort and bounded by the same request timeout.
        if response.status() != hyper::StatusCode::OK {
            let status = response.status();
            let body = match tokio::time::timeout(
                request_timeout,
                hyper::body::to_bytes(response.body_mut()),
            )
            .await
            {
                Ok(Ok(bytes)) => bytes,
                _ => Bytes::new(),
            };
            return Err(NoiseError::from_refusal(status, &body));
        }

        // Read response body, bounded by `request_timeout`. `send_request`'s
        // timeout only covers receiving the response *head*, not streaming the
        // body — so without this, a stalled large body (e.g. a chunk that
        // freezes mid-transfer) would hang until the server closes the
        // connection instead of failing fast here and letting the caller retry.
        let resp_body_bytes =
            match tokio::time::timeout(request_timeout, hyper::body::to_bytes(response.body_mut()))
                .await
            {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(e)) => return Err(NoiseError::from(e)),
                Err(_) => return Err(NoiseError::RequestTimeout),
            };

        tracing::debug!(
            "Received response from coordinator: {count} bytes",
            count = resp_body_bytes.len()
        );

        Ok(resp_body_bytes)
    }

    /// Helper method to send a message and verify Ack response
    async fn send_and_verify_ack(
        &self,
        msg_type: MessageType,
        payload: Vec<u8>,
        action: &str,
    ) -> Result<(), NoiseError> {
        tracing::info!("{action}");

        let message = Message::new(msg_type, payload);
        let response = self.send_message(&message).await?;

        // Parse response
        let resp_msg = Message::from_bytes(&response).map_err(|_| NoiseError::InvalidMessage)?;

        if resp_msg.msg_type != MessageType::Ack {
            return Err(NoiseError::InvalidMessage);
        }

        tracing::info!("{action} completed successfully");
        Ok(())
    }

    /// Send `payload` to the coordinator as a `kind` message and check that it
    /// answers with an Ack.
    ///
    /// # Errors
    /// Returns an error if the request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode or is not an Ack.
    pub async fn send(&self, kind: MessageType, payload: Vec<u8>) -> Result<(), NoiseError> {
        self.send_and_verify_ack(kind, payload, sending(kind)).await
    }

    /// Tell the coordinator we are declining an outstanding invitation so it
    /// can fail its in-progress run with a descriptive error instead of
    /// hanging until timeout. Payload is the JSON-encoded
    /// `DeclineInvitationPayload`.
    ///
    /// # Errors
    /// Returns an error if the request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode or is not an Ack.
    pub async fn send_decline_invitation(&self, payload: Vec<u8>) -> Result<(), NoiseError> {
        self.send(MessageType::DeclineInvitation, payload).await
    }

    /// Tell the coordinator this peer gave up on the run. Payload is the
    /// JSON-encoded `DeclineInvitationPayload` with `abandoned` set.
    ///
    /// # Errors
    /// Returns an error if the request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode or is not an Ack.
    pub async fn report_failure(&self, payload: Vec<u8>) -> Result<(), NoiseError> {
        self.send_and_verify_ack(
            MessageType::DeclineInvitation,
            payload,
            "Reporting this peer's failure to coordinator",
        )
        .await
    }

    /// Verify this authenticated peer's durable terminal receipt.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode or is not an Ack. The coordinator sends no Ack when it holds no
    /// receipt for this peer.
    pub async fn verify_add_party_receipt(&self) -> Result<(), NoiseError> {
        self.send_and_verify_ack(
            MessageType::AddPartyReceipt,
            Vec::new(),
            "Querying completion receipt",
        )
        .await
    }

    /// Poll coordinator for next command, returning full message with payload
    ///
    /// # Errors
    /// Returns an error if the poll request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode. For a chunked command, returns an error if the metadata is
    /// malformed or over the size caps. Returns an error if the assembled size
    /// does not match the metadata. Also returns an error if a chunk cannot be
    /// fetched or carries the wrong index. Transient chunk failures get up to
    /// `CHUNK_FETCH_MAX_ATTEMPTS` attempts first.
    pub async fn get_next_command_with_payload(&self) -> Result<Message, NoiseError> {
        self.get_next_command_leaving_chunks(None).await
    }

    /// Poll coordinator for next command, returning full message with payload,
    /// except for a chunked payload of command `left`. That command arrives
    /// with an empty payload, and its chunks stay on the coordinator.
    ///
    /// # Errors
    ///
    /// Returns an error if the poll request fails, as `send_message_with_timeout`
    /// describes. Returns `NoiseError::InvalidMessage` if the response does not
    /// decode. For a chunked command other than `left`, returns an error if the
    /// metadata is malformed or over the size caps. Returns an error if a chunk
    /// cannot be fetched or carries the wrong index. Returns an error if the
    /// assembled size does not match the metadata. Transient chunk failures get
    /// up to `CHUNK_FETCH_MAX_ATTEMPTS` attempts first.
    pub async fn get_next_command_leaving_chunks(
        &self,
        left: Option<MessageType>,
    ) -> Result<Message, NoiseError> {
        tracing::debug!("Polling coordinator for next command");

        let message = Message::new_empty(MessageType::GetNextCommand);
        let response = self.send_message(&message).await?;

        // Parse response
        let resp_msg = Message::from_bytes(&response).map_err(|_| NoiseError::InvalidMessage)?;

        // Handle chunked transfer
        if resp_msg.msg_type == MessageType::ChunkedCommand {
            if let Some(command) = left
                && chunked_command_is(&resp_msg.payload, command)
            {
                tracing::info!("Leaving the chunked payload of {command:?} on the coordinator");
                return Ok(Message::new_empty(command));
            }
            return self.receive_chunked_payload(&resp_msg.payload).await;
        }

        Ok(resp_msg)
    }

    /// Receive a chunked payload from the coordinator
    async fn receive_chunked_payload(&self, meta: &[u8]) -> Result<Message, NoiseError> {
        if meta.len() < 10 {
            return Err(NoiseError::InvalidMessage);
        }

        // Parse metadata: [command_type (2 bytes)] [total_size (4 bytes)] [chunk_count (4 bytes)]
        let command_type = u16::from_be_bytes([meta[0], meta[1]]);
        let total_size = u32::from_be_bytes([meta[2], meta[3], meta[4], meta[5]]) as usize;
        let chunk_count = u32::from_be_bytes([meta[6], meta[7], meta[8], meta[9]]) as usize;

        let command =
            MessageType::try_from(command_type).map_err(|_| NoiseError::InvalidMessage)?;

        // Bound coordinator-supplied metadata before allocating or looping
        // (mirrors `receive_chunked_response`): a malicious or
        // buggy coordinator could otherwise advertise multi-GB sizes and OOM
        // us, or send a chunk_count inconsistent with total_size.
        if let Err(e) = check_chunked_metadata(total_size, chunk_count) {
            tracing::warn!(
                "Refused chunked {command:?} from the coordinator: total_size={total_size} \
                 chunk_count={chunk_count}: {e}"
            );
            return Err(e);
        }

        tracing::info!(
            "Receiving chunked payload for {command:?}: {total_size} bytes in {chunk_count} chunks"
        );

        // Fetch all chunks. Each chunk is retried in place on a fresh
        // connection so a single slow/stalled chunk (e.g. transient coordinator
        // load) doesn't discard every already-downloaded chunk and force the
        // whole transfer to restart from chunk 0.
        let mut payload = Vec::with_capacity(total_size);
        for chunk_index in 0..chunk_count {
            let chunk_data = self.request_chunk_with_retry(chunk_index as u32).await?;
            payload.extend_from_slice(&chunk_data);
        }

        if payload.len() != total_size {
            tracing::warn!(
                "chunked-response assembly produced {len} bytes but metadata declared {total_size}",
                len = payload.len()
            );
            return Err(NoiseError::InvalidMessage);
        }

        tracing::info!(
            "Received complete payload: {len} bytes",
            len = payload.len()
        );

        Ok(Message::new(command, payload))
    }

    /// Fetch block `seq` of the coordinator's open ACS export.
    ///
    /// Retries transient failures on a fresh connection. The coordinator
    /// replays the block it served last, so a retry of the same `seq` is safe;
    /// anything further out of step fails the run, because an export stream
    /// cannot rewind.
    ///
    /// # Errors
    /// Returns an error if the block cannot be fetched, or if the response does
    /// not carry the sequence number that was asked for.
    pub async fn request_next_acs_block(&self, seq: u64) -> Result<PipeBlock, NoiseError> {
        let message = Message::new(MessageType::GetNextAcsBlock, seq.to_be_bytes().to_vec());

        let mut attempt = 1;
        let response = loop {
            match self
                .send_message_with_timeout(&message, NOISE_ACS_BLOCK_TIMEOUT)
                .await
            {
                Ok(r) => break r,
                Err(e) if attempt < CHUNK_FETCH_MAX_ATTEMPTS && is_transient(&e) => {
                    tracing::warn!(
                        "ACS block {seq} attempt {attempt}/{CHUNK_FETCH_MAX_ATTEMPTS} \
                         failed: {e}; retrying"
                    );
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        };

        let resp_msg = Message::from_bytes(&response).map_err(|_| NoiseError::InvalidMessage)?;
        let block = match resp_msg.msg_type {
            MessageType::AcsBlock => {
                // The source picks the block size from its own configuration,
                // so bound what we will accept — same reasoning as
                // MAX_CHUNKED_TOTAL_SIZE on the chunked path, which exists so a
                // buggy or hostile peer cannot dictate our allocation.
                if resp_msg.payload.len() > MAX_ACS_BLOCK_SIZE + 8 {
                    tracing::warn!(
                        "ACS block {seq} is {len} bytes, above the {MAX_ACS_BLOCK_SIZE} ceiling",
                        len = resp_msg.payload.len()
                    );
                    return Err(NoiseError::InvalidMessage);
                }
                let (got, bytes) =
                    decode_data(&resp_msg.payload).map_err(|_| NoiseError::InvalidMessage)?;
                PipeBlock::Data { seq: got, bytes }
            }
            MessageType::AcsBlockEnd => {
                let (got, trailer) =
                    decode_end(&resp_msg.payload).map_err(|_| NoiseError::InvalidMessage)?;
                PipeBlock::End { seq: got, trailer }
            }
            // The coordinator answers a refusal with an Error frame carrying its
            // own reason. Collapsing that into InvalidMessage is what made the
            // first CI failure here undiagnosable, so pass it through.
            MessageType::Error => {
                let reason = String::from_utf8_lossy(&resp_msg.payload).to_string();
                return Err(NoiseError::Anyhow(anyhow::anyhow!(
                    "coordinator refused ACS block {seq}: {reason}"
                )));
            }
            other => {
                tracing::warn!("ACS block {seq} answered with unexpected {other:?}");
                return Err(NoiseError::InvalidMessage);
            }
        };

        // The echoed sequence is what proves this response belongs to the block
        // we asked for: a stale one fed into the import stream would land at the
        // wrong position, and there is no copy to check it against afterwards.
        let got = match &block {
            PipeBlock::Data { seq, .. } | PipeBlock::End { seq, .. } => *seq,
        };
        if got != seq {
            tracing::warn!("ACS block response carried seq {got}, requested {seq}");
            return Err(NoiseError::InvalidMessage);
        }
        Ok(block)
    }

    /// Request a chunk, retrying transient failures (connection reset, timeout,
    /// truncated body) on a fresh connection up to `CHUNK_FETCH_MAX_ATTEMPTS`.
    /// Non-transient errors (bad message, decode failure) fail immediately.
    async fn request_chunk_with_retry(&self, chunk_index: u32) -> Result<Vec<u8>, NoiseError> {
        let mut attempt = 1;
        loop {
            match self.request_chunk(chunk_index).await {
                Ok(data) => return Ok(data),
                Err(e) if attempt < CHUNK_FETCH_MAX_ATTEMPTS && is_transient(&e) => {
                    tracing::warn!(
                        "chunk {chunk_index} fetch attempt {attempt}/{CHUNK_FETCH_MAX_ATTEMPTS} \
                         failed: {e}; retrying"
                    );
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Request a specific chunk from the coordinator
    async fn request_chunk(&self, chunk_index: u32) -> Result<Vec<u8>, NoiseError> {
        let message = Message::new(MessageType::GetChunk, chunk_index.to_be_bytes().to_vec());
        // Chunks can be up to CHUNK_SIZE (1 MiB); give them the longer budget so
        // a slow stream isn't cut short by the control-plane timeout.
        let response = self
            .send_message_with_timeout(&message, NOISE_CHUNK_TIMEOUT)
            .await?;

        let resp_msg = Message::from_bytes(&response).map_err(|_| NoiseError::InvalidMessage)?;

        if resp_msg.msg_type != MessageType::Chunk || resp_msg.payload.len() < 4 {
            return Err(NoiseError::InvalidMessage);
        }

        // Chunk response: [chunk_index (4 bytes)] [chunk_data (variable)].
        // Verify the echoed index matches what we asked for so a server bug or
        // cross-peer cache mix-up can't silently corrupt the assembled payload.
        let received_index = u32::from_be_bytes([
            resp_msg.payload[0],
            resp_msg.payload[1],
            resp_msg.payload[2],
            resp_msg.payload[3],
        ]);
        if received_index != chunk_index {
            tracing::warn!(
                "chunk response carried wrong index: requested {chunk_index}, got {received_index}"
            );
            return Err(NoiseError::InvalidMessage);
        }

        Ok(resp_msg.payload[4..].to_vec())
    }
}

/// Whether `ChunkedCommand` metadata announces a payload of `command`.
fn chunked_command_is(meta: &[u8], command: MessageType) -> bool {
    meta.get(..2) == Some(command.to_u16().to_be_bytes().as_slice())
}

/// The log line for a peer sending `kind` to the coordinator.
fn sending(kind: MessageType) -> &'static str {
    match kind {
        MessageType::KeysUpload => "Uploading keys to coordinator",
        MessageType::DnsSignature => "Sending DNS signature to coordinator",
        MessageType::P2pSignatures => "Sending P2P signatures to coordinator",
        MessageType::SubmissionSignatures => "Sending submission signatures to coordinator",
        MessageType::KickSignatures => "Sending kick signatures to coordinator",
        MessageType::ChangeThresholdSignatures => {
            "Sending change-threshold signatures to coordinator"
        }
        MessageType::RotateKeySignatures => "Sending rotate-key signatures to coordinator",
        MessageType::AddPartyKeysUpload => "Uploading add-party keys to coordinator",
        MessageType::AddPartySignatures => "Sending add-party signatures to coordinator",
        MessageType::AddPartyClearProposal => "Sending authored clearing proposal to coordinator",
        MessageType::AddPartyClearSignatures => {
            "Sending add-party clearing signature to coordinator"
        }
        MessageType::DeclineInvitation => "Sending decline-invitation to coordinator",
        MessageType::StatusUpdate => "Sending status update to coordinator",
        _ => "Sending a message to coordinator",
    }
}
