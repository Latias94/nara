//! Editor Control IPC v1 client. A connection is opened only for an editor tool call.
//!
//! `NARA_EDITOR_IPC_DIR` points to the runtime directory passed to the editor host. Its
//! `nara-editor-control` child holds the private `<workspace-hash>.json` discovery record.
//! Both peers authenticate the endpoint identity and their separate token halves before
//! exchanging request envelopes. All frames are JSON with a little-endian `u32` length.

mod private;
mod transport;

use std::{
    env,
    fmt::Write as _,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlReply, EditorControlRequest,
    EditorControlResponse, EditorIpcEndpointRecord, EditorIpcErrorCode as Code, EditorIpcHandshake,
    EditorIpcHandshakeAck, MAX_EDITOR_IPC_FRAME_BYTES, MAX_LIVE_SNAPSHOT_BYTES,
    MAX_PROPOSAL_ID_BYTES, PlayEpochFence, PlaySamplePhaseWire, SubmitProposalWire,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::tools::ToolOutput;
use crate::workflow::diagnostics::Diagnostic;
use transport::DeadlineStream;

const DISCOVERY_ENV: &str = "NARA_EDITOR_IPC_DIR";
const DISCOVERY_BYTES: usize = 4096;
const AUTH_FRAME_BYTES: usize = 1024;
const AUTH_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// One atomic private record, keyed by lowercase BLAKE3-256 of the native canonical path.
#[derive(Deserialize)]
struct Discovery {
    endpoint: EditorIpcEndpointRecord,
    client_half_token_hex: String,
    server_half_token_hex: String,
}

pub(super) fn submit(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: SubmitArgs,
) -> ToolOutput {
    let proposal = args.proposal;
    if let Err(code) = proposal.validate_bounds() {
        return Failure::new(
            code,
            "Proposal ID, operation, or revision map bounds are invalid",
        )
        .into_output();
    }
    let proposal_id = proposal.proposal_id.clone();
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            let reply = client.exchange(
                EditorControlRequest::SubmitProposal { proposal },
                Some(&proposal_id),
            )?;
            match &reply {
                EditorControlResponse::ProposalStatus {
                    proposal_id: returned,
                    ..
                } if returned == &proposal_id => Ok(reply),
                _ => Err(unknown_outcome(&proposal_id)),
            }
        },
    )
}

pub(super) fn status(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    args: StatusArgs,
) -> ToolOutput {
    let proposal_id = args.proposal_id;
    if proposal_id.is_empty() || proposal_id.len() > MAX_PROPOSAL_ID_BYTES {
        return Failure::new(Code::InvalidRequest, "Invalid proposal ID length").into_output();
    }
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            let reply = client.exchange(
                EditorControlRequest::GetProposalStatus {
                    proposal_id: proposal_id.clone(),
                },
                None,
            )?;
            match &reply {
                EditorControlResponse::ProposalStatus {
                    proposal_id: returned,
                    ..
                } if returned == &proposal_id => Ok(reply),
                _ => Err(Failure::new(
                    Code::InvalidFrame,
                    "The editor returned a status for a different request",
                )),
            }
        },
    )
}

pub(super) fn live(project: &Path, editor_ipc_dir: Option<&Path>, args: LiveArgs) -> ToolOutput {
    let max_bytes = args.max_bytes.unwrap_or(8 * 1024);
    if !(1..=MAX_LIVE_SNAPSHOT_BYTES).contains(&max_bytes) {
        return Failure::new(
            Code::InvalidRequest,
            format!("max_bytes must be between 1 and {MAX_LIVE_SNAPSHOT_BYTES}"),
        )
        .into_output();
    }
    with_client(
        project,
        editor_ipc_dir,
        args.expected_editor_boot_epoch,
        args.expected_editor_owner_nonce.as_deref(),
        |client| {
            if args.mode == LiveMode::Status {
                let status = client.exchange(EditorControlRequest::GetPlayStatus, None)?;
                let EditorControlResponse::PlayStatus { active, fence } = status else {
                    return Err(Failure::new(
                        Code::InvalidFrame,
                        "Expected editor Play status",
                    ));
                };
                if args.has_expected_play_fence() {
                    if !active {
                        return Err(Failure::new(Code::PlayInactive, "Editor Play is inactive"));
                    }
                    let fence = fence.ok_or_else(|| {
                        Failure::new(Code::FenceMismatch, "Editor Play has no sampled fence yet")
                    })?;
                    args.check_fence(fence)?;
                }
                return Ok(status);
            }
            // The editor applies these preconditions to the same sample it returns. A separate
            // status sample could pick a tick that has already advanced by the time this arrives.
            let reply = client.exchange(
                EditorControlRequest::ReadLiveSnapshot {
                    expected_play_epoch: args.expected_play_epoch,
                    expected_control_gen: args.expected_control_gen,
                    expected_fixed_tick: args.expected_fixed_tick,
                    expected_sample_phase: args.expected_sample_phase,
                    max_bytes,
                },
                None,
            )?;
            match &reply {
                EditorControlResponse::LiveSnapshot {
                    fence: observed,
                    payload_json,
                } => {
                    args.check_fence(*observed)?;
                    if payload_json.len() > max_bytes as usize {
                        return Err(Failure::new(
                            Code::PayloadTooLarge,
                            "The editor snapshot exceeds max_bytes. Narrow the request or use mode=status.",
                        ));
                    }
                    if serde_json::from_str::<serde::de::IgnoredAny>(payload_json).is_err() {
                        return Err(Failure::new(
                            Code::InvalidFrame,
                            "Invalid editor snapshot JSON",
                        ));
                    }
                    Ok(reply)
                }
                _ => Err(Failure::new(Code::InvalidFrame, "Expected a live snapshot")),
            }
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubmitArgs {
    proposal: SubmitProposalWire,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StatusArgs {
    proposal_id: String,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LiveMode {
    #[default]
    Snapshot,
    Status,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveArgs {
    #[serde(default)]
    mode: LiveMode,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<String>,
    expected_play_epoch: Option<u64>,
    expected_control_gen: Option<u64>,
    expected_fixed_tick: Option<u64>,
    expected_sample_phase: Option<PlaySamplePhaseWire>,
    max_bytes: Option<u32>,
}

impl LiveArgs {
    fn has_expected_play_fence(&self) -> bool {
        self.expected_play_epoch.is_some()
            || self.expected_control_gen.is_some()
            || self.expected_fixed_tick.is_some()
            || self.expected_sample_phase.is_some()
    }

    fn check_fence(&self, fence: PlayEpochFence) -> Result<(), Failure> {
        if self
            .expected_play_epoch
            .is_some_and(|epoch| epoch != fence.session_epoch)
            || self
                .expected_control_gen
                .is_some_and(|generation| generation != fence.control_gen)
            || self
                .expected_fixed_tick
                .is_some_and(|tick| tick != fence.fixed_tick)
            || self
                .expected_sample_phase
                .is_some_and(|phase| phase != fence.sample_phase)
        {
            return Err(Failure::fence_mismatch(fence));
        }
        Ok(())
    }
}

fn with_client(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
    expected_boot_epoch: Option<u64>,
    expected_owner_nonce: Option<&str>,
    operation: impl FnOnce(&mut Client) -> Result<EditorControlResponse, Failure>,
) -> ToolOutput {
    let result = (|| {
        let (directory, discovery) = discover(project, editor_ipc_dir)?;
        let boot_epoch = discovery.endpoint.boot_epoch;
        let owner_nonce = discovery.endpoint.owner_nonce.clone();
        if expected_boot_epoch.is_some_and(|expected| expected != boot_epoch)
            || expected_owner_nonce.is_some_and(|expected| expected != owner_nonce)
        {
            return Err(
                Failure::new(Code::FenceMismatch, "The editor has restarted")
                    .with_identity(boot_epoch, &owner_nonce),
            );
        }
        let mut client = Client::connect(&directory, discovery)?;
        let response = operation(&mut client)
            .map_err(|error| error.with_identity(boot_epoch, &owner_nonce))?;
        let mut result = ToolOutput::report(&response, &[]);
        result.value["editor_boot_epoch"] = json!(boot_epoch);
        result.value["editor_owner_nonce"] = json!(owner_nonce);
        Ok(result)
    })();
    result.unwrap_or_else(Failure::into_output)
}

fn discover(
    project: &Path,
    editor_ipc_dir: Option<&Path>,
) -> Result<(PathBuf, Discovery), Failure> {
    let root = editor_ipc_dir
        .map(Path::to_path_buf)
        .or_else(|| env::var_os(DISCOVERY_ENV).map(PathBuf::from))
        .ok_or_else(|| {
            Failure::new(
                Code::NotFound,
                format!("Set {DISCOVERY_ENV} to the editor's runtime directory"),
            )
        })?;
    if !root.is_absolute() {
        return Err(Failure::new(
            Code::InvalidRequest,
            format!("{DISCOVERY_ENV} must be an absolute runtime directory"),
        ));
    }
    let directory = root
        .canonicalize()
        .map_err(|_| {
            Failure::new(
                Code::NotFound,
                "Could not resolve the editor's runtime directory",
            )
        })?
        .join("nara-editor-control");
    let canonical = project.canonicalize().map_err(|_| {
        Failure::new(
            Code::NotFound,
            "Could not resolve the editor's project directory",
        )
    })?;
    if !canonical.is_dir() {
        return Err(Failure::new(
            Code::InvalidRequest,
            "The editor workspace must be a directory",
        ));
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt as _;
        canonical.as_os_str().as_bytes()
    };
    #[cfg(windows)]
    let bytes = {
        use std::os::windows::ffi::OsStrExt as _;
        canonical
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let mut workspace_hash = String::with_capacity(64);
    #[cfg(unix)]
    let digest = nara_asset::source::content_digest(bytes);
    #[cfg(windows)]
    let digest = nara_asset::source::content_digest(&bytes);
    for byte in digest {
        let _ = write!(workspace_hash, "{byte:02x}");
    }
    let file =
        private::open(&directory, &format!("{workspace_hash}.json")).map_err(
            |error| match error.kind() {
                io::ErrorKind::NotFound => Failure::new(
                    Code::NotFound,
                    "No editor endpoint was found for this workspace",
                ),
                _ => Failure::new(
                    Code::AuthFailed,
                    "The editor endpoint directory and record must be private to the current user",
                ),
            },
        )?;
    let mut bytes = Vec::new();
    file.take((DISCOVERY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::new(Code::Internal, "Could not read the editor endpoint record"))?;
    if bytes.len() > DISCOVERY_BYTES {
        return Err(Failure::new(
            Code::PayloadTooLarge,
            "Editor endpoint record is too large",
        ));
    }
    let discovery: Discovery = serde_json::from_slice(&bytes)
        .map_err(|_| Failure::new(Code::InvalidFrame, "Invalid editor endpoint record"))?;
    if discovery.endpoint.protocol_version != EDITOR_IPC_PROTOCOL_VERSION {
        return Err(Failure::new(
            Code::ProtocolMismatch,
            "Unsupported editor IPC protocol version",
        ));
    }
    if discovery.endpoint.workspace_hash != workspace_hash
        || !valid_token(&discovery.endpoint.owner_nonce)
        || !valid_token(&discovery.client_half_token_hex)
        || !valid_token(&discovery.server_half_token_hex)
        || equal_token(
            &discovery.client_half_token_hex,
            &discovery.server_half_token_hex,
        )
    {
        return Err(Failure::new(
            Code::AuthFailed,
            "Invalid editor endpoint identity or credentials",
        ));
    }
    Ok((directory, discovery))
}

fn valid_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn equal_token(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0, |difference, (left, right)| {
                std::hint::black_box(difference | (left ^ right))
            })
            == 0
}

struct Client {
    stream: DeadlineStream,
    request_id: u64,
}

impl Client {
    fn connect(directory: &Path, discovery: Discovery) -> Result<Self, Failure> {
        let mut stream = DeadlineStream::connect(directory, &discovery.endpoint, AUTH_TIMEOUT)
            .map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    Failure::new(Code::NotFound, "The editor IPC connection deadline expired")
                        .timed_out()
                }
                io::ErrorKind::InvalidInput => Failure::new(
                    Code::InvalidRequest,
                    "Unsupported local editor endpoint transport",
                ),
                io::ErrorKind::PermissionDenied => Failure::new(
                    Code::AuthFailed,
                    "The editor socket is outside the private endpoint or belongs to another user",
                ),
                _ => Failure::new(
                    Code::NotFound,
                    "Could not connect to the local editor endpoint",
                ),
            })?;
        let EditorIpcEndpointRecord {
            protocol_version,
            workspace_hash,
            owner_nonce,
            boot_epoch,
            ..
        } = discovery.endpoint;
        let hello = EditorIpcHandshake {
            protocol_version,
            workspace_hash,
            owner_nonce,
            boot_epoch,
            half_token_hex: discovery.client_half_token_hex,
        };
        let body = encode_frame(&hello, AUTH_FRAME_BYTES)?;
        write_frame(&mut stream, &body)
            .map_err(|_| Failure::new(Code::AuthFailed, "Could not send editor IPC handshake"))?;
        let ack: EditorIpcHandshakeAck =
            read_frame(&mut stream, AUTH_FRAME_BYTES).map_err(|_| {
                Failure::new(
                    Code::AuthFailed,
                    "The editor did not return a valid handshake",
                )
            })?;
        if ack.protocol_version != hello.protocol_version {
            return Err(Failure::new(
                Code::ProtocolMismatch,
                "Editor handshake protocol version differs",
            ));
        }
        if ack.workspace_hash != hello.workspace_hash
            || ack.owner_nonce != hello.owner_nonce
            || ack.boot_epoch != hello.boot_epoch
            || !equal_token(&ack.half_token_hex, &discovery.server_half_token_hex)
        {
            return Err(Failure::new(
                Code::AuthFailed,
                "Editor handshake identity or credentials differ",
            ));
        }
        Ok(Self {
            stream,
            request_id: 0,
        })
    }

    fn exchange(
        &mut self,
        request: EditorControlRequest,
        submitted_proposal: Option<&str>,
    ) -> Result<EditorControlResponse, Failure> {
        self.request_id += 1;
        let envelope = EditorControlEnvelope {
            request_id: self.request_id,
            request,
        };
        let body = encode_frame(&envelope, MAX_EDITOR_IPC_FRAME_BYTES)?;
        self.stream.set_deadline(Instant::now() + REQUEST_TIMEOUT);
        let response = write_frame(&mut self.stream, &body).and_then(|()| {
            read_frame::<EditorControlReply>(&mut self.stream, MAX_EDITOR_IPC_FRAME_BYTES)
        });
        let frame_error = |code, message| {
            submitted_proposal.map_or_else(|| Failure::new(code, message), unknown_outcome)
        };
        let reply = response.map_err(|error| match error.kind() {
            io::ErrorKind::FileTooLarge => frame_error(
                Code::PayloadTooLarge,
                "Editor reply exceeds the frame limit",
            ),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                frame_error(Code::Internal, "The editor reply deadline expired").timed_out()
            }
            _ => frame_error(
                Code::InvalidFrame,
                "The editor did not return a complete valid reply",
            ),
        })?;
        if reply.request_id != self.request_id {
            return Err(frame_error(
                Code::InvalidFrame,
                "Editor reply request ID differs",
            ));
        }
        match reply.response {
            EditorControlResponse::Error { code, message } => {
                let failure = if let (Code::UnknownOutcome, Some(id)) = (code, submitted_proposal) {
                    unknown_outcome(id)
                } else {
                    Failure::new(code, "Editor rejected the control request")
                };
                Err(failure.with_message(message))
            }
            response => Ok(response),
        }
    }
}

fn unknown_outcome(proposal_id: &str) -> Failure {
    Failure::new(
        Code::UnknownOutcome,
        "The editor did not confirm proposal submission",
    )
    .with_receipt(proposal_id)
}

fn write_frame(stream: &mut impl Write, body: &[u8]) -> io::Result<()> {
    stream.write_all(&(body.len() as u32).to_le_bytes())?;
    stream.write_all(body)
}

fn encode_frame(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut frame = FrameBody {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut frame, value).map_err(|error| {
        if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            Failure::new(
                Code::PayloadTooLarge,
                "Editor request exceeds the frame limit",
            )
        } else {
            Failure::new(Code::InvalidRequest, "Could not encode editor IPC request")
        }
    })?;
    Ok(frame.bytes)
}

struct FrameBody {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for FrameBody {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_frame<T: DeserializeOwned>(stream: &mut impl Read, limit: usize) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    if len == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(io::Error::other)
}

struct Failure {
    code: Code,
    message: String,
    context: Option<Value>,
    identity: Option<(u64, String)>,
    timed_out: bool,
}

impl Failure {
    fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            context: None,
            identity: None,
            timed_out: false,
        }
    }

    fn timed_out(mut self) -> Self {
        self.timed_out = true;
        self
    }

    fn with_message(mut self, message: String) -> Self {
        if !message.is_empty() {
            self.message = message;
        }
        self
    }

    fn with_identity(mut self, boot_epoch: u64, owner_nonce: &str) -> Self {
        self.identity = Some((boot_epoch, owner_nonce.to_owned()));
        self
    }

    fn with_receipt(mut self, proposal_id: &str) -> Self {
        self.context = Some(json!({
            "proposal_id": proposal_id,
            "hint": "Look up this proposal_id using nara_editor_proposal_status and the returned editor_boot_epoch and editor_owner_nonce before deciding whether to resubmit.",
        }));
        self
    }

    fn fence_mismatch(observed: PlayEpochFence) -> Self {
        let mut failure = Self::new(
            Code::FenceMismatch,
            "The editor Play sample differs from the requested fence",
        );
        failure.context = Some(json!({ "fence": observed }));
        failure
    }

    fn into_output(self) -> ToolOutput {
        let code = json!(self.code);
        let diagnostic_code = if self.timed_out {
            "timeout"
        } else {
            code.as_str().unwrap_or("internal")
        };
        let mut output = ToolOutput::failed(Diagnostic::error(
            &format!("nara.editor_ipc.{diagnostic_code}"),
            "editor_ipc",
            self.message,
        ));
        output.value["ipc_code"] = code;
        if let Some(context) = self.context {
            output.value["receipt"] = context;
        }
        if let Some((epoch, nonce)) = self.identity {
            output.value["editor_boot_epoch"] = json!(epoch);
            output.value["editor_owner_nonce"] = json!(nonce);
        }
        output
    }
}
