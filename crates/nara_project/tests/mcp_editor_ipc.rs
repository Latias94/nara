#![cfg(all(
    feature = "replay",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{
    fs::File,
    io::{self, BufRead as _, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlReply, EditorControlRequest,
    EditorControlResponse, EditorIpcEndpointRecord, EditorIpcErrorCode, EditorIpcHandshake,
    EditorIpcHandshakeAck, EditorIpcTransport, MAX_EDITOR_IPC_FRAME_BYTES, PlayEpochFence,
    PlaySamplePhaseWire, ProposalStateWire, SubmitProposalWire,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const CLIENT_HALF: &str = "0123456789abcdef0123456789abcdef";
const SERVER_HALF: &str = "fedcba9876543210fedcba9876543210";
const NONCE: &str = "00000000000000000000000000000001";
const BOOT_EPOCH: u64 = 42;
const FENCE: PlayEpochFence = PlayEpochFence {
    session_epoch: 3,
    control_gen: 8,
    fixed_tick: 55,
    sample_phase: PlaySamplePhaseWire::Paused,
};
const TIMEOUT: Duration = Duration::from_secs(10);

struct StdioSession {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    id: u32,
}

impl StdioSession {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .args(["mcp", "serve", ".", "--trusted", "--editor-ipc"])
            .env("NARA_EDITOR_IPC_DIR", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut session = Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            id: 0,
        };
        let initialize = session.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "mock editor", "version": "1" },
            }),
        );
        assert_eq!(initialize["result"]["protocolVersion"], "2025-11-25");
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        session
    }

    fn send(&mut self, message: Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params }));
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        assert!(line.len() < 262_144);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], self.id);
        reply
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let reply = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let result = reply
            .pointer("/result/structuredContent")
            .unwrap_or_else(|| panic!("{reply}"));
        assert_eq!(reply["result"]["isError"], result["ok"] == false);
        result.clone()
    }

    fn finish(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
        let mut remaining = String::new();
        self.output.read_to_string(&mut remaining).unwrap();
        assert!(remaining.is_empty());
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn workspace_hash(project: &Path) -> String {
    let project = project.canonicalize().unwrap();
    #[cfg(unix)]
    let digest = {
        use std::os::unix::ffi::OsStrExt as _;
        nara_asset::source::content_digest(project.as_os_str().as_bytes())
    };
    #[cfg(windows)]
    let digest = {
        use std::os::windows::ffi::OsStrExt as _;
        let native = project
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        nara_asset::source::content_digest(&native)
    };
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn publish(root: &Path, transport: EditorIpcTransport) -> (EditorIpcEndpointRecord, PathBuf) {
    let endpoint = EditorIpcEndpointRecord {
        protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
        workspace_hash: workspace_hash(root),
        owner_nonce: NONCE.to_owned(),
        boot_epoch: BOOT_EPOCH,
        transport,
    };
    let directory = root.join("nara-editor-control");
    let record = directory.join(format!("{}.json", endpoint.workspace_hash));
    let file = private_record(&directory, &record);
    serde_json::to_writer(
        file,
        &json!({
            "endpoint": endpoint,
            "client_half_token_hex": CLIENT_HALF,
            "server_half_token_hex": SERVER_HALF,
        }),
    )
    .unwrap();
    (endpoint, record)
}

#[cfg(unix)]
fn private_record(directory: &Path, record: &Path) -> File {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(directory)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(record)
        .unwrap()
}

#[cfg(windows)]
fn private_record(directory: &Path, record: &Path) -> File {
    use std::{
        mem::size_of_val,
        os::windows::{
            ffi::OsStrExt as _,
            io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE},
        Security::{
            ACL_REVISION, AddAccessAllowedAce, GetTokenInformation, InitializeAcl,
            InitializeSecurityDescriptor, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorControl, SetSecurityDescriptorDacl,
            SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: The output pointer is writable and receives the owned process token handle.
    assert_ne!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
        0
    );
    // SAFETY: The token handle was successfully returned and is now owned here.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0_usize; 32];
    let mut length = 0;
    // SAFETY: Both pointers are valid for their respective sizes and the buffer is aligned.
    assert_ne!(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                size_of_val(&storage) as u32,
                &mut length,
            )
        },
        0
    );
    // SAFETY: The successful query wrote an aligned TOKEN_USER into storage.
    let user = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut acl = [0_u32; 32];
    let acl_ptr = acl.as_mut_ptr().cast();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let descriptor = (&raw mut descriptor).cast();
    // SAFETY: The descriptor, ACL, and token storage remain valid through both create calls.
    unsafe {
        assert_ne!(
            InitializeAcl(acl_ptr, size_of_val(&acl) as u32, ACL_REVISION),
            0
        );
        assert_ne!(
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, user),
            0
        );
        assert_ne!(InitializeSecurityDescriptor(descriptor, 1), 0);
        assert_ne!(SetSecurityDescriptorOwner(descriptor, user, 0), 0);
        assert_ne!(SetSecurityDescriptorDacl(descriptor, 1, acl_ptr, 0), 0);
        assert_ne!(
            SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, SE_DACL_PROTECTED),
            0
        );
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of_val(&SECURITY_ATTRIBUTES::default()) as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    // SAFETY: The path is terminated and the security attributes remain live through the call.
    let created = unsafe { CreateDirectoryW(wide(directory).as_ptr(), &attributes) };
    assert_ne!(
        created,
        0,
        "create private fixture directory: {}",
        io::Error::last_os_error()
    );
    // SAFETY: The terminated path and security attributes are live; the template is optional.
    let handle = unsafe {
        CreateFileW(
            wide(record).as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    assert_ne!(
        handle,
        INVALID_HANDLE_VALUE,
        "create private fixture record: {}",
        io::Error::last_os_error()
    );
    // SAFETY: The successful creation transferred ownership of this file handle.
    File::from(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn host(root: &Path) -> (TcpListener, EditorIpcEndpointRecord) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (endpoint, _) = publish(
        root,
        EditorIpcTransport::LoopbackTcp {
            port: listener.local_addr().unwrap().port(),
        },
    );
    (listener, endpoint)
}

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                stream.set_write_timeout(Some(TIMEOUT)).unwrap();
                return stream;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client did not connect");
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

fn read_frame<T: DeserializeOwned>(stream: &mut impl Read) -> T {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).unwrap();
    let length = u32::from_le_bytes(prefix) as usize;
    assert!((1..=MAX_EDITOR_IPC_FRAME_BYTES).contains(&length));
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn write_frame(stream: &mut impl Write, body: &impl Serialize) {
    let body = serde_json::to_vec(body).unwrap();
    let header = (body.len() as u32).to_le_bytes();
    stream.write_all(&header[..2]).unwrap();
    stream.write_all(&header[2..]).unwrap();
    stream.write_all(&body).unwrap();
}

fn authenticate(stream: &mut (impl Read + Write), endpoint: &EditorIpcEndpointRecord, proof: &str) {
    let hello: EditorIpcHandshake = read_frame(stream);
    assert_eq!(hello.protocol_version, endpoint.protocol_version);
    assert_eq!(hello.workspace_hash, endpoint.workspace_hash);
    assert_eq!(hello.owner_nonce, endpoint.owner_nonce);
    assert_eq!(hello.boot_epoch, endpoint.boot_epoch);
    assert_eq!(hello.half_token_hex, CLIENT_HALF);
    write_frame(
        stream,
        &EditorIpcHandshakeAck {
            protocol_version: endpoint.protocol_version,
            workspace_hash: endpoint.workspace_hash.clone(),
            owner_nonce: endpoint.owner_nonce.clone(),
            boot_epoch: endpoint.boot_epoch,
            half_token_hex: proof.to_owned(),
        },
    );
}

fn reply(stream: &mut impl Write, request_id: u64, response: EditorControlResponse) {
    write_frame(
        stream,
        &EditorControlReply {
            request_id,
            response,
        },
    );
}

fn proposal(id: &str) -> SubmitProposalWire {
    let scene_rev = "a".repeat(64);
    serde_json::from_value(json!({
        "proposal_id": id,
        "document_id": "00000000-0000-4000-8000-000000000001",
        "base_scene_rev": scene_rev,
        "expected_entity_revs": {},
        "spatial_read_revs": {},
        "ops": [],
        "verify_badges": { "verified_scene_rev": scene_rev, "navmesh_reachable": true, "floating_count": 0 },
    })).unwrap()
}

fn status(proposal_id: &str) -> EditorControlResponse {
    EditorControlResponse::ProposalStatus {
        proposal_id: proposal_id.to_owned(),
        state: ProposalStateWire::Pending,
        conflict_entities: Vec::new(),
        message: None,
    }
}

#[test]
fn loopback_submit_status_and_fenced_snapshot_use_shared_wire_types() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let (listener, endpoint) = host(root);
    let peer = thread::spawn(move || {
        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(
            envelope.request,
            EditorControlRequest::SubmitProposal {
                proposal: proposal("fixture")
            }
        );
        reply(&mut stream, envelope.request_id, status("fixture"));

        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(
            envelope.request,
            EditorControlRequest::GetProposalStatus {
                proposal_id: "fixture".to_owned()
            }
        );
        reply(&mut stream, envelope.request_id, status("fixture"));

        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(envelope.request, EditorControlRequest::GetPlayStatus);
        reply(
            &mut stream,
            envelope.request_id,
            EditorControlResponse::PlayStatus {
                active: true,
                fence: Some(FENCE),
            },
        );
        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let snapshot: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(
            snapshot.request,
            EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch: Some(FENCE.session_epoch),
                expected_control_gen: Some(FENCE.control_gen),
                expected_fixed_tick: Some(FENCE.fixed_tick),
                expected_sample_phase: Some(FENCE.sample_phase),
                max_bytes: 512,
            }
        );
        reply(
            &mut stream,
            snapshot.request_id,
            EditorControlResponse::LiveSnapshot {
                fence: FENCE,
                payload_json: json!({ "entities": [] }).to_string(),
            },
        );
    });
    let mut mcp = StdioSession::start(root);
    let submitted = mcp.call(
        "nara_editor_submit_proposal",
        json!({ "proposal": proposal("fixture") }),
    );
    assert_eq!(submitted["state"], "pending");
    assert_eq!(submitted["editor_boot_epoch"], BOOT_EPOCH);
    let status = mcp.call(
        "nara_editor_proposal_status",
        json!({ "proposal_id": "fixture", "expected_editor_boot_epoch": BOOT_EPOCH }),
    );
    assert_eq!(status["proposal_id"], "fixture");
    let play = mcp.call("nara_editor_live_snapshot", json!({ "mode": "status" }));
    assert_eq!(play["active"], true);
    assert_eq!(play["fence"], json!(FENCE));
    let snapshot = mcp.call(
        "nara_editor_live_snapshot",
        json!({
            "expected_play_epoch": play["fence"]["session_epoch"],
            "expected_control_gen": play["fence"]["control_gen"],
            "expected_fixed_tick": play["fence"]["fixed_tick"],
            "expected_sample_phase": play["fence"]["sample_phase"],
            "max_bytes": 512,
        }),
    );
    assert_eq!(snapshot["fence"], json!(FENCE));
    assert_eq!(snapshot["payload_json"], r#"{"entities":[]}"#);
    mcp.finish();
    peer.join().unwrap();
}

#[test]
fn rejects_wrong_proof_without_sending_proposal_and_resolves_unknown_outcome() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let (listener, endpoint) = host(root);
    let peer = thread::spawn(move || {
        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, CLIENT_HALF);
        assert_eq!(
            stream.read(&mut [0]).unwrap(),
            0,
            "client sent a control frame before mutual authentication"
        );

        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(
            envelope.request,
            EditorControlRequest::SubmitProposal {
                proposal: proposal("uncertain")
            }
        );
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        drop(stream);

        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert_eq!(
            envelope.request,
            EditorControlRequest::GetProposalStatus {
                proposal_id: "uncertain".to_owned()
            }
        );
        reply(&mut stream, envelope.request_id, status("uncertain"));
    });
    let mut mcp = StdioSession::start(root);
    let bad_auth = mcp.call(
        "nara_editor_submit_proposal",
        json!({ "proposal": proposal("reject") }),
    );
    assert_eq!(bad_auth["ipc_code"], "auth_failed");
    let unknown = mcp.call(
        "nara_editor_submit_proposal",
        json!({ "proposal": proposal("uncertain") }),
    );
    assert_eq!(unknown["ipc_code"], "unknown_outcome");
    assert_eq!(unknown["receipt"]["proposal_id"], "uncertain");
    assert_eq!(unknown["editor_boot_epoch"], BOOT_EPOCH);
    assert_eq!(unknown["editor_owner_nonce"], NONCE);
    let stale_owner = mcp.call(
        "nara_editor_proposal_status",
        json!({
            "proposal_id": "uncertain", "expected_editor_boot_epoch": BOOT_EPOCH,
            "expected_editor_owner_nonce": "0".repeat(32),
        }),
    );
    assert_eq!(stale_owner["ipc_code"], "fence_mismatch");
    let stale_host = mcp.call("nara_editor_proposal_status", json!({
        "proposal_id": unknown["receipt"]["proposal_id"], "expected_editor_boot_epoch": BOOT_EPOCH - 1,
    }));
    assert_eq!(stale_host["ipc_code"], "fence_mismatch");
    let status = mcp.call("nara_editor_proposal_status", json!({
        "proposal_id": unknown["receipt"]["proposal_id"], "expected_editor_boot_epoch": unknown["editor_boot_epoch"],
        "expected_editor_owner_nonce": unknown["editor_owner_nonce"],
    }));
    assert_eq!(status["state"], "pending");
    mcp.finish();
    peer.join().unwrap();
}

#[test]
fn live_snapshot_rejects_stale_sample_and_passes_through_unknown_outcome() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let (listener, endpoint) = host(root);
    let peer = thread::spawn(move || {
        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert!(
            matches!(envelope.request, EditorControlRequest::ReadLiveSnapshot {
            expected_fixed_tick: Some(tick), ..
        } if tick + 1 == FENCE.fixed_tick)
        );
        reply(
            &mut stream,
            envelope.request_id,
            EditorControlResponse::LiveSnapshot {
                fence: FENCE,
                payload_json: "{}".to_owned(),
            },
        );

        let mut stream = accept(&listener);
        authenticate(&mut stream, &endpoint, SERVER_HALF);
        let envelope: EditorControlEnvelope = read_frame(&mut stream);
        assert!(matches!(
            envelope.request,
            EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch: None,
                expected_control_gen: None,
                expected_fixed_tick: None,
                expected_sample_phase: None,
                ..
            }
        ));
        reply(
            &mut stream,
            envelope.request_id,
            EditorControlResponse::Error {
                code: EditorIpcErrorCode::UnknownOutcome,
                message: "Play restarted after dispatch".to_owned(),
            },
        );
    });
    let mut mcp = StdioSession::start(root);
    let stale = mcp.call(
        "nara_editor_live_snapshot",
        json!({ "expected_fixed_tick": FENCE.fixed_tick - 1 }),
    );
    assert_eq!(stale["ipc_code"], "fence_mismatch");
    assert_eq!(stale["receipt"]["fence"], json!(FENCE));
    let unknown = mcp.call("nara_editor_live_snapshot", json!({}));
    assert_eq!(unknown["ipc_code"], "unknown_outcome");
    assert_eq!(
        unknown["diagnostics"][0]["message"],
        "Play restarted after dispatch"
    );
    mcp.finish();
    peer.join().unwrap();
}

#[test]
fn ipc_rejects_oversized_frames_and_bounds_a_stalled_handshake() {
    let project = tempfile::tempdir().unwrap();
    let (listener, endpoint) = host(project.path());
    let peer = thread::spawn(move || {
        let mut client = accept(&listener);
        let _: EditorIpcHandshake = read_frame(&mut client);
        // Keep the connection open until the client enforces its own handshake deadline.
        assert_eq!(client.read(&mut [0]).unwrap(), 0);

        let mut client = accept(&listener);
        authenticate(&mut client, &endpoint, SERVER_HALF);
        let request: EditorControlEnvelope = read_frame(&mut client);
        assert_eq!(request.request, EditorControlRequest::GetPlayStatus);
        client
            .write_all(&((MAX_EDITOR_IPC_FRAME_BYTES + 1) as u32).to_le_bytes())
            .unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    });
    let mut mcp = StdioSession::start(project.path());
    let start = Instant::now();
    let stalled = mcp.call("nara_editor_live_snapshot", json!({ "mode": "status" }));
    assert!(start.elapsed() < TIMEOUT);
    assert_eq!(stalled["ipc_code"], "auth_failed");
    let oversized = mcp.call("nara_editor_live_snapshot", json!({ "mode": "status" }));
    assert_eq!(oversized["ipc_code"], "payload_too_large");
    mcp.finish();
    peer.join().unwrap();
}

#[cfg(unix)]
#[test]
fn unix_socket_proves_peer_and_rejects_non_private_discovery() {
    use std::{
        fs,
        os::unix::{fs::PermissionsExt as _, net::UnixListener},
    };

    let project = tempfile::Builder::new()
        .prefix("m")
        .rand_bytes(4)
        .tempdir()
        .unwrap();
    let root = project.path();
    let socket = root
        .canonicalize()
        .unwrap()
        .join("nara-editor-control")
        .join(format!("{NONCE}.sock"));
    let (endpoint, record) = publish(
        root,
        EditorIpcTransport::UnixSocket {
            path: socket.to_str().unwrap().to_owned(),
        },
    );
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut mcp = StdioSession::start(root);
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
    let rejected = mcp.call("nara_editor_live_snapshot", json!({ "mode": "status" }));
    assert_eq!(rejected["ipc_code"], "auth_failed");
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();

    let peer = thread::spawn(move || {
        let deadline = Instant::now() + TIMEOUT;
        let mut client = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("{error}"),
            }
        };
        client.set_nonblocking(false).unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        authenticate(&mut client, &endpoint, SERVER_HALF);
        let request: EditorControlEnvelope = read_frame(&mut client);
        assert_eq!(request.request, EditorControlRequest::GetPlayStatus);
        reply(
            &mut client,
            request.request_id,
            EditorControlResponse::PlayStatus {
                active: false,
                fence: None,
            },
        );
    });
    let report = mcp.call("nara_editor_live_snapshot", json!({ "mode": "status" }));
    assert_eq!(report["ok"], true);
    assert_eq!(report["active"], false);
    mcp.finish();
    peer.join().unwrap();
}
