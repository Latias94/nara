//! Native, user-private transport for the Editor Control wire protocol.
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

use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlReply, EditorControlRequest,
    EditorControlResponse, EditorIpcEndpointRecord, EditorIpcErrorCode, MAX_EDITOR_IPC_FRAME_BYTES,
};

use self::{
    discovery::{Discovery, Publication},
    frame::{FrameReader, FrameWriter, RequestReader, receive, transmit},
    socket::{Listener, Stream},
};
use super::EditorIpcError;

pub use discovery::{discovery_path, workspace_hash};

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

pub(super) struct ControlTransport {
    publication: Publication,
    listener: Listener,
    handshakes: VecDeque<Peer>,
    peers: VecDeque<Peer>,
}

impl ControlTransport {
    pub(super) fn bind(
        runtime_dir: &Path,
        workspace_root: &Path,
        boot_epoch: u64,
    ) -> Result<Self, EditorIpcError> {
        let workspace_hash = workspace_hash(workspace_root)?;
        let directory = discovery::open_directory(runtime_dir, true)?;
        let mut entropy = [0; 48];
        native::fill_random(&mut entropy)
            .map_err(|error| io_error("get endpoint entropy", error))?;
        let owner_nonce = discovery::hex(&entropy[..16]);
        let (listener, transport) = Listener::bind(&directory, &owner_nonce)
            .map_err(|error| io_error("bind control listener", error))?;
        let info = Discovery {
            endpoint: EditorIpcEndpointRecord {
                protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                workspace_hash,
                owner_nonce,
                boot_epoch,
                transport,
            },
            client_half_token_hex: discovery::hex(&entropy[16..32]),
            server_half_token_hex: discovery::hex(&entropy[32..]),
        };
        let publication = Publication::publish(runtime_dir, directory, info)?;
        Ok(Self {
            publication,
            listener,
            handshakes: VecDeque::with_capacity(MAX_HANDSHAKES),
            peers: VecDeque::with_capacity(MAX_CLIENTS),
        })
    }

    pub(super) fn record(&self) -> &EditorIpcEndpointRecord {
        &self.publication.info.endpoint
    }

    pub(super) fn discovery_path(&self) -> &Path {
        self.publication.path()
    }

    pub(super) fn drain(&mut self) -> Vec<(EditorControlEnvelope, ReplyPort)> {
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
            if peer.advance(&self.publication.info, false, now).is_ok() {
                if matches!(peer.phase, PeerPhase::Handshake(_)) {
                    self.handshakes.push_back(peer);
                } else if self.peers.len() < MAX_CLIENTS {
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
pub(super) struct ReplyPort {
    request_id: u64,
    sender: SyncSender<FrameWriter>,
}

impl ReplyPort {
    pub(super) fn send(self, response: EditorControlResponse) {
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
                    self.deadline = now + FRAME_TIMEOUT;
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

/// A synchronous native client with one in-flight request and bounded I/O deadlines.
/// Each connection is authenticated against the private discovery record.
pub struct EditorControlClient {
    stream: Option<Stream>,
}

impl EditorControlClient {
    /// Attaches to the endpoint currently advertised for the canonical workspace root.
    pub fn connect(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        let workspace_hash = workspace_hash(workspace_root)?;
        let directory = discovery::open_directory(runtime_dir, false)?;
        let info = discovery::read(&directory, &workspace_hash)?;

        let deadline = Instant::now() + AUTH_TIMEOUT;
        let mut stream = Stream::connect(&directory, &info.endpoint, deadline)?;
        let hello = FrameWriter::encode(&info.handshake(), AUTH_FRAME_BYTES)?;
        transmit(&mut stream, hello, deadline)?;
        let ack = receive(&mut stream, AUTH_FRAME_BYTES, deadline)?;
        info.verify_acknowledgment(&ack)?;
        Ok(Self {
            stream: Some(stream),
        })
    }

    /// Sends a request and checks the reply's correlation ID. A wire failure closes the
    /// connection. If a submitted proposal's reply is lost, its outcome is unknown.
    pub fn request(
        &mut self,
        envelope: EditorControlEnvelope,
    ) -> Result<EditorControlReply, EditorIpcError> {
        let frame = FrameWriter::encode(&envelope, MAX_EDITOR_IPC_FRAME_BYTES)?;
        let mut stream = self.stream.take().ok_or_else(|| {
            EditorIpcError::new(EditorIpcErrorCode::NotFound, "control connection is closed")
        })?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        transmit(&mut stream, frame, deadline)?;
        let result = receive(&mut stream, MAX_EDITOR_IPC_FRAME_BYTES, deadline).and_then(
            |reply: EditorControlReply| {
                if reply.request_id != envelope.request_id {
                    return Err(EditorIpcError::new(
                        EditorIpcErrorCode::InvalidFrame,
                        "control reply has the wrong request ID",
                    ));
                }
                Ok(reply)
            },
        );
        match result {
            Ok(reply) => {
                self.stream = Some(stream);
                Ok(reply)
            }
            Err(error)
                if matches!(
                    envelope.request,
                    EditorControlRequest::SubmitProposal { .. }
                ) =>
            {
                Err(EditorIpcError::new(
                    EditorIpcErrorCode::UnknownOutcome,
                    error.message,
                ))
            }
            Err(error) => Err(error),
        }
    }
}

fn io_error(action: &str, error: io::Error) -> EditorIpcError {
    let code = match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => EditorIpcErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => EditorIpcErrorCode::AuthFailed,
        _ => EditorIpcErrorCode::Internal,
    };
    EditorIpcError::new(code, format!("{action}: {error}"))
}

#[cfg(test)]
mod tests;
