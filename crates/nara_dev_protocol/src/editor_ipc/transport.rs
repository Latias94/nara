//! Native, user-private transport for the Editor Control wire protocol.
//!
//! Unix sockets verify peer credentials at both ends. Windows and Unix paths that cannot fit
//! in a socket address use IPv4 loopback and an owner-private discovery record. On Windows,
//! discovery requires a protected DACL granting access only to the current user's SID.
//!
//! The discovery JSON contains `endpoint` (the shared endpoint DTO), `client_half_token_hex`,
//! and `server_half_token_hex`. Both proofs are private. A peer receives the server proof only
//! after proving possession of the client half for the published workspace, owner and boot epoch.
//! Handshakes, acknowledgments, requests and replies use little-endian `u32` lengths and JSON.

mod discovery;
mod frame;
#[cfg(unix)]
#[path = "transport/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "transport/windows.rs"]
mod native;
mod socket;

use std::{
    collections::VecDeque,
    io,
    path::Path,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    time::{Duration, Instant},
};

use super::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlReply, EditorControlRequest,
    EditorControlResponse, EditorIpcEndpointRecord, EditorIpcErrorCode, MAX_EDITOR_IPC_FRAME_BYTES,
};
use crate::local_ipc::{ZeroizingArray, encode_hex_lower};

use self::{
    discovery::{Discovery, Publication},
    frame::{FrameReader, FrameWriter, RequestReader, receive, transmit},
    socket::{Listener, Stream},
};

pub use discovery::{discovery_path, workspace_hash};

// Framed editor IPC needs polling headroom beyond the fixed-size Play authentication budget.
const AUTH_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_FRAME_TIME: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const AUTH_FRAME_BYTES: usize = 1024;
const MAX_HANDSHAKES: usize = 8;
const MAX_CLIENTS: usize = 8;
const MAX_ACCEPTS_PER_POLL: usize = 4;
const MAX_REQUESTS_PER_POLL: usize = 2;

/// Publishes a private endpoint and advances native I/O in bounded, nonblocking batches.
pub struct ControlTransport {
    publication: Publication,
    listener: Listener,
    handshakes: VecDeque<Peer>,
    peers: VecDeque<Peer>,
}

impl ControlTransport {
    pub fn bind(
        runtime_dir: &Path,
        workspace_root: &Path,
        boot_epoch: u64,
    ) -> Result<Self, EditorIpcError> {
        Self::bind_publisher(
            runtime_dir,
            workspace_root,
            boot_epoch,
            Publication::publish,
        )
    }

    /// Allocate and publish the next workspace generation under the discovery lock.
    pub fn bind_next(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        Self::bind_publisher(runtime_dir, workspace_root, 0, Publication::publish_next)
    }

    fn bind_publisher(
        runtime_dir: &Path,
        workspace_root: &Path,
        boot_epoch: u64,
        publish: impl FnOnce(
            &Path,
            native::PrivateDirectory,
            Discovery,
        ) -> Result<Publication, EditorIpcError>,
    ) -> Result<Self, EditorIpcError> {
        let workspace_hash = workspace_hash(workspace_root)?;
        let directory = discovery::open_directory(runtime_dir, true)?;
        let mut entropy = ZeroizingArray::new([0; 48]);
        getrandom::fill(&mut *entropy).map_err(|error| {
            EditorIpcError::new(
                EditorIpcErrorCode::Internal,
                format!("get endpoint entropy: {error}"),
            )
        })?;
        let owner_nonce = encode_hex_lower(&entropy[..16]);
        let (listener, transport) = Listener::bind(&directory, &owner_nonce)
            .map_err(|error| io_error("bind control listener", error))?;
        let client_half_token_hex = encode_hex_lower(&entropy[16..32]);
        let server_half_token_hex = encode_hex_lower(&entropy[32..]);
        drop(entropy);
        let info = Discovery {
            endpoint: EditorIpcEndpointRecord {
                protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                workspace_hash,
                owner_nonce,
                boot_epoch,
                transport,
            },
            client_half_token_hex,
            server_half_token_hex,
        };
        let publication = publish(runtime_dir, directory, info)?;
        Ok(Self {
            publication,
            listener,
            handshakes: VecDeque::with_capacity(MAX_HANDSHAKES),
            peers: VecDeque::with_capacity(MAX_CLIENTS),
        })
    }

    pub fn record(&self) -> &EditorIpcEndpointRecord {
        &self.publication.info.endpoint
    }

    pub fn discovery_path(&self) -> &Path {
        self.publication.path()
    }

    /// Advances peers and returns authenticated requests with their single-use reply ports.
    pub fn drain(&mut self) -> Vec<(EditorControlEnvelope, ReplyPort)> {
        let now = Instant::now();
        let mut requests = Vec::new();
        for _ in 0..self.peers.len() {
            let Some(mut peer) = self.peers.pop_front() else {
                break;
            };
            let may_dispatch = requests.len() < MAX_REQUESTS_PER_POLL;
            if let Ok(request) = peer.advance(&self.publication.info, may_dispatch, now) {
                requests.extend(request);
                self.peers.push_back(peer);
            }
        }
        if self.peers.len() > 1 {
            self.peers.rotate_left(1);
        }

        for _ in 0..self.handshakes.len() {
            let Some(mut peer) = self.handshakes.pop_front() else {
                break;
            };
            // Do not verify credentials or stage an acknowledgment while at client capacity;
            // hold the pending handshake until a slot frees or its auth deadline expires.
            if self.peers.len() >= MAX_CLIENTS {
                if frame::check_deadline(now, peer.deadline).is_ok() {
                    self.handshakes.push_back(peer);
                }
                continue;
            }
            if peer.advance(&self.publication.info, false, now).is_ok() {
                if matches!(peer.phase, PeerPhase::Handshake(_)) {
                    self.handshakes.push_back(peer);
                } else {
                    debug_assert!(self.peers.len() < MAX_CLIENTS);
                    self.peers.push_back(peer);
                }
            }
        }

        for _ in 0..MAX_ACCEPTS_PER_POLL {
            let stream = match self.listener.accept() {
                Ok(stream) => stream,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if self.handshakes.len() == MAX_HANDSHAKES
                && let Some((oldest, _)) = self
                    .handshakes
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, peer)| peer.handshake_progress)
            {
                self.handshakes.remove(oldest);
            }
            self.handshakes.push_back(Peer::new(stream, now));
        }
        requests
    }
}

/// An owned, single-use reply slot. The next editor poll writes the encoded reply.
pub struct ReplyPort {
    request_id: u64,
    sender: SyncSender<FrameWriter>,
}

impl ReplyPort {
    pub fn send(self, response: EditorControlResponse) {
        let reply = EditorControlReply {
            request_id: self.request_id,
            response,
        };
        let frame = FrameWriter::encode(&reply, MAX_EDITOR_IPC_FRAME_BYTES).or_else(|error| {
            FrameWriter::encode(
                &EditorControlReply {
                    request_id: self.request_id,
                    response: EditorControlResponse::Error {
                        code: error.code,
                        message: error.message,
                    },
                },
                MAX_EDITOR_IPC_FRAME_BYTES,
            )
        });
        if let Ok(frame) = frame {
            let _ = self.sender.try_send(frame);
        }
    }
}

struct Peer {
    stream: Stream,
    phase: PeerPhase,
    deadline: Instant,
    handshake_progress: Instant,
}

enum PeerPhase {
    Handshake(FrameReader),
    Acknowledge(FrameWriter),
    Request(RequestReader),
    AwaitReply(Receiver<FrameWriter>),
    Reply(FrameWriter),
}

impl Peer {
    fn new(stream: Stream, now: Instant) -> Self {
        Self {
            stream,
            phase: PeerPhase::Handshake(FrameReader::default()),
            deadline: now + AUTH_TIMEOUT,
            handshake_progress: now,
        }
    }

    fn advance(
        &mut self,
        info: &Discovery,
        may_dispatch: bool,
        now: Instant,
    ) -> Result<Option<(EditorControlEnvelope, ReplyPort)>, EditorIpcError> {
        if !matches!(self.phase, PeerPhase::Request(_)) {
            frame::check_deadline(now, self.deadline)?;
        }
        match &mut self.phase {
            PeerPhase::Handshake(reader) => {
                let received = reader.bytes_read();
                if let Some(hello) = reader.advance(&mut self.stream, AUTH_FRAME_BYTES)? {
                    info.verify_handshake(&hello)?;
                    self.phase = PeerPhase::Acknowledge(FrameWriter::encode(
                        &info.acknowledgment(),
                        AUTH_FRAME_BYTES,
                    )?);
                } else if reader.bytes_read() > received {
                    self.handshake_progress = now;
                }
            }
            PeerPhase::Acknowledge(writer) | PeerPhase::Reply(writer) => {
                if writer.advance(&mut self.stream)? {
                    self.phase = PeerPhase::Request(RequestReader::new(now));
                }
            }
            PeerPhase::Request(reader) => {
                if let Some(envelope) = reader.advance(&mut self.stream, may_dispatch, now)? {
                    let (sender, receiver) = mpsc::sync_channel(1);
                    self.phase = PeerPhase::AwaitReply(receiver);
                    self.deadline = now + REQUEST_TIMEOUT;
                    let port = ReplyPort {
                        request_id: envelope.request_id,
                        sender,
                    };
                    return Ok(Some((envelope, port)));
                }
            }
            PeerPhase::AwaitReply(receiver) => match receiver.try_recv() {
                Ok(frame) => {
                    self.phase = PeerPhase::Reply(frame);
                    self.deadline = now + MAX_FRAME_TIME;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(EditorIpcError::new(
                        EditorIpcErrorCode::Internal,
                        "control request was dropped without a reply",
                    ));
                }
            },
        }
        Ok(None)
    }
}

/// A checked discovery record that can be inspected for a boot fence before opening a connection.
/// Keeps the private directory handle and the credentials associated with the same record.
pub struct DiscoveredEndpoint {
    directory: native::PrivateDirectory,
    info: Discovery,
}

impl DiscoveredEndpoint {
    pub fn discover(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        let workspace_hash = workspace_hash(workspace_root)?;
        let directory = discovery::open_directory(runtime_dir, false)?;
        let info = discovery::read(&directory, &workspace_hash)?;
        Ok(Self { directory, info })
    }

    pub fn record(&self) -> &EditorIpcEndpointRecord {
        &self.info.endpoint
    }

    /// Connects to the checked endpoint and completes the mutual handshake before sending requests.
    pub fn connect(self) -> Result<EditorControlClient, EditorIpcError> {
        let deadline = Instant::now() + AUTH_TIMEOUT;
        let mut stream = Stream::connect(&self.directory, &self.info.endpoint, deadline)?;
        let mut hello = FrameWriter::encode(&self.info.handshake(), AUTH_FRAME_BYTES)?;
        let ack = transmit(&mut stream, &mut hello, deadline)
            .and_then(|()| receive(&mut stream, AUTH_FRAME_BYTES, deadline))
            .map_err(|error| error.with_code(EditorIpcErrorCode::AuthFailed))?;
        self.info.verify_acknowledgment(&ack)?;
        Ok(EditorControlClient {
            stream: Some(stream),
        })
    }
}

/// A synchronous native client with one in-flight request and bounded I/O deadlines.
/// Each connection is authenticated against the private discovery record.
pub struct EditorControlClient {
    stream: Option<Stream>,
}

impl EditorControlClient {
    /// Attaches to the endpoint currently advertised for the canonical workspace root.
    pub fn connect(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        DiscoveredEndpoint::discover(runtime_dir, workspace_root)?.connect()
    }

    /// Sends a request and checks the reply's correlation ID. An unconfirmed exchange closes
    /// the connection once any request bytes were written and returns `UnknownOutcome` for a proposal.
    pub fn request(
        &mut self,
        envelope: EditorControlEnvelope,
    ) -> Result<EditorControlReply, EditorIpcError> {
        self.request_with_timeout(envelope, REQUEST_TIMEOUT)
    }

    /// Sends a request using one deadline for the complete exchange.
    pub fn request_with_timeout(
        &mut self,
        envelope: EditorControlEnvelope,
        timeout: Duration,
    ) -> Result<EditorControlReply, EditorIpcError> {
        if timeout.is_zero() {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                "control timeout must be positive",
            ));
        }
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                "control timeout is too large",
            )
        })?;
        if let EditorControlRequest::SubmitProposal { proposal } = &envelope.request {
            proposal.validate_bounds().map_err(|code| {
                EditorIpcError::new(code, "invalid control proposal ID, size, or transform")
            })?;
        }
        let mut frame = FrameWriter::encode(&envelope, MAX_EDITOR_IPC_FRAME_BYTES)?;
        frame::check_deadline(Instant::now(), deadline)?;
        let stream = self.stream.as_mut().ok_or_else(|| {
            EditorIpcError::new(EditorIpcErrorCode::NotFound, "control connection is closed")
        })?;
        let result = transmit(stream, &mut frame, deadline)
            .and_then(|()| receive(stream, MAX_EDITOR_IPC_FRAME_BYTES, deadline))
            .and_then(|reply: EditorControlReply| {
                if reply.request_id != envelope.request_id {
                    return Err(EditorIpcError::new(
                        EditorIpcErrorCode::InvalidFrame,
                        "control reply has the wrong request ID",
                    ));
                }
                Ok(reply)
            });
        let Err(error) = result else {
            return result;
        };
        if frame.bytes_written() == 0 {
            return Err(error);
        }
        self.stream = None;
        if matches!(
            envelope.request,
            EditorControlRequest::SubmitProposal { .. }
        ) {
            Err(error.with_code(EditorIpcErrorCode::UnknownOutcome))
        } else if error.is_timeout() || error.code == EditorIpcErrorCode::PayloadTooLarge {
            Err(error)
        } else {
            Err(error.with_code(EditorIpcErrorCode::InvalidFrame))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EditorIpcError {
    pub code: EditorIpcErrorCode,
    pub message: String,
    timed_out: bool,
}

impl EditorIpcError {
    pub fn new(code: EditorIpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            timed_out: false,
        }
    }

    pub fn is_timeout(&self) -> bool {
        self.timed_out
    }

    pub fn into_response(self) -> EditorControlResponse {
        EditorControlResponse::Error {
            code: self.code,
            message: self.message,
        }
    }

    fn with_code(mut self, code: EditorIpcErrorCode) -> Self {
        self.code = code;
        self
    }
}

fn io_error(action: &str, error: io::Error) -> EditorIpcError {
    let code = match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => EditorIpcErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => EditorIpcErrorCode::AuthFailed,
        _ => EditorIpcErrorCode::Internal,
    };
    EditorIpcError {
        code,
        message: format!("{action}: {error}"),
        timed_out: matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
    }
}

#[cfg(test)]
mod tests;
