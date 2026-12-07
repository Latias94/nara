#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    io::Cursor,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use nara_core::{
    EntityUuid, Quat, Vec3,
    editor_ipc::{
        EditorIpcErrorCode, ProposalDecisionWire, ProposalOpWire, ProposalStateWire,
        SubmitProposalWire,
    },
};
use nara_editor_core::{
    EditorDocument, EditorRegistry, EditorSession, PrefabApplyWorkspace,
    editor_ipc::EditorControlServer,
};
use nara_project::workflow::mcp::{McpOptions, serve_io};
use nara_reflect::{
    ComponentSchemaCatalog, Schema,
    runtime_wire::{decode_json, encode_json},
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    spatial::Transform3d,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct RpcRequest<P> {
    jsonrpc: &'static str,
    id: u32,
    method: &'static str,
    params: P,
}

#[derive(Serialize)]
struct RpcNotification {
    jsonrpc: &'static str,
    method: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams<'a> {
    protocol_version: &'a str,
    capabilities: EmptyObj,
    client_info: ClientInfo<'a>,
}

#[derive(Serialize)]
struct EmptyObj {}

#[derive(Serialize)]
struct ClientInfo<'a> {
    name: &'a str,
    version: &'a str,
}

#[derive(Serialize)]
struct ToolCallParams<'a, A> {
    name: &'a str,
    arguments: A,
}

#[derive(Serialize)]
struct SubmitToolArgs<'a> {
    proposal: SubmitProposalWire,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<&'a str>,
}

#[derive(Serialize)]
struct StatusToolArgs<'a> {
    proposal_id: &'a str,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<&'a str>,
}

#[derive(Serialize)]
struct LiveStatusToolArgs<'a> {
    mode: &'a str,
    expected_editor_boot_epoch: Option<u64>,
    expected_editor_owner_nonce: Option<&'a str>,
}

#[derive(Deserialize)]
struct ToolRpcReply<S> {
    id: u32,
    result: ToolRpcResult<S>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolRpcResult<S> {
    is_error: bool,
    structured_content: S,
}

#[derive(Deserialize)]
struct ProposalStatusStructured {
    ok: bool,
    proposal_id: String,
    state: ProposalStateWire,
    editor_boot_epoch: u64,
    editor_owner_nonce: String,
}

#[derive(Deserialize)]
struct PlayStatusStructured {
    ok: bool,
    active: bool,
    editor_boot_epoch: u64,
    editor_owner_nonce: String,
}

#[derive(Deserialize)]
struct ErrorStructured {
    ok: bool,
    ipc_code: EditorIpcErrorCode,
    editor_boot_epoch: u64,
    editor_owner_nonce: String,
}

fn push_line(buf: &mut Vec<u8>, value: &impl Serialize) {
    let json = encode_json(value).unwrap();
    buf.extend_from_slice(&json);
    buf.push(b'\n');
}

fn run_mcp_batch(workspace_dir: &Path, runtime_dir: &Path, calls: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut stdin = Vec::new();
    push_line(
        &mut stdin,
        &RpcRequest {
            jsonrpc: "2.0",
            id: 1,
            method: "initialize",
            params: InitializeParams {
                protocol_version: "2025-11-25",
                capabilities: EmptyObj {},
                client_info: ClientInfo {
                    name: "e2e-test",
                    version: "1",
                },
            },
        },
    );
    push_line(
        &mut stdin,
        &RpcNotification {
            jsonrpc: "2.0",
            method: "notifications/initialized",
        },
    );
    for call in calls {
        stdin.extend_from_slice(call);
        stdin.push(b'\n');
    }

    let mut stdout = Vec::new();
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    serve_io(
        workspace_dir,
        &options,
        Some(runtime_dir),
        Cursor::new(stdin),
        &mut stdout,
    )
    .unwrap();
    stdout
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(Vec::from)
        .collect()
}

#[test]
fn mcp_editor_tools_interoperate_live_with_editor_control_server() {
    let workspace_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();

    let document_id = "13299ef7-45b8-46c8-9c5e-0afe10539ae2".parse().unwrap();
    let entity_id: EntityUuid = "eacc9233-14de-434b-b8ba-96a74e659710".parse().unwrap();
    let mut document = SceneDocument::new(document_id);
    let mut root = SceneEntity::new(entity_id, "Root");
    root.set(&Transform3d::IDENTITY).unwrap();
    document.entities.push(root);

    let session = EditorSession::new(
        EditorDocument::new(document).unwrap(),
        EditorRegistry::new(
            [Transform3d::type_schema().unwrap()],
            ComponentSchemaCatalog::default(),
        )
        .unwrap(),
    );
    let mut workspace = PrefabApplyWorkspace::new();
    let opened = workspace.open_scene(session).unwrap();
    assert_eq!(opened, document_id);
    let snapshot = workspace.authoring_snapshot(document_id).unwrap();

    let boot_epoch = 77;
    let server = EditorControlServer::bind(runtime_dir.path(), workspace_dir.path(), boot_epoch)
        .expect("bind real EditorControlServer");
    let owner_nonce = server.endpoint().owner_nonce.clone();

    let shared = Arc::new(Mutex::new((server, workspace)));
    let running = Arc::new(AtomicBool::new(true));
    let poll_shared = Arc::clone(&shared);
    let poll_running = Arc::clone(&running);
    let poller = thread::spawn(move || {
        while poll_running.load(Ordering::Relaxed) {
            if let Ok(mut guard) = poll_shared.try_lock() {
                let (server, workspace) = &mut *guard;
                server.poll(workspace, None);
            }
            thread::sleep(Duration::from_millis(2));
        }
    });

    let target_translation = Vec3::new(3.0, 2.0, -1.0);
    let proposal = SubmitProposalWire {
        proposal_id: "prop-e2e-1".into(),
        document_id,
        base_scene_rev: snapshot.base_scene_rev.clone(),
        expected_entity_revs: snapshot.expected_entity_revs([entity_id]),
        spatial_read_revs: snapshot.spatial_read_revs([entity_id]),
        ops: vec![ProposalOpWire::SetTransform3d {
            entity: entity_id,
            translation: target_translation,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        }],
        verify_badges: None,
        summary: Some("move root over live 4A+4B IPC".into()),
    };

    let submit_call = encode_json(&RpcRequest {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: ToolCallParams {
            name: "nara_editor_submit_proposal",
            arguments: SubmitToolArgs {
                proposal,
                expected_editor_boot_epoch: Some(boot_epoch),
                expected_editor_owner_nonce: Some(&owner_nonce),
            },
        },
    })
    .unwrap();
    let status_call = encode_json(&RpcRequest {
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: ToolCallParams {
            name: "nara_editor_proposal_status",
            arguments: StatusToolArgs {
                proposal_id: "prop-e2e-1",
                expected_editor_boot_epoch: Some(boot_epoch),
                expected_editor_owner_nonce: Some(&owner_nonce),
            },
        },
    })
    .unwrap();
    let live_status_call = encode_json(&RpcRequest {
        jsonrpc: "2.0",
        id: 4,
        method: "tools/call",
        params: ToolCallParams {
            name: "nara_editor_live_snapshot",
            arguments: LiveStatusToolArgs {
                mode: "status",
                expected_editor_boot_epoch: Some(boot_epoch),
                expected_editor_owner_nonce: Some(&owner_nonce),
            },
        },
    })
    .unwrap();

    let lines = run_mcp_batch(
        workspace_dir.path(),
        runtime_dir.path(),
        &[submit_call, status_call, live_status_call],
    );
    assert_eq!(lines.len(), 4);

    let submitted: ToolRpcReply<ProposalStatusStructured> = decode_json(&lines[1]).unwrap();
    assert_eq!(submitted.id, 2);
    assert!(!submitted.result.is_error);
    assert!(submitted.result.structured_content.ok);
    assert_eq!(
        submitted.result.structured_content.proposal_id,
        "prop-e2e-1"
    );
    assert_eq!(
        submitted.result.structured_content.state,
        ProposalStateWire::Pending
    );
    assert_eq!(
        submitted.result.structured_content.editor_boot_epoch,
        boot_epoch
    );
    assert_eq!(
        submitted.result.structured_content.editor_owner_nonce,
        owner_nonce
    );

    let pending: ToolRpcReply<ProposalStatusStructured> = decode_json(&lines[2]).unwrap();
    assert_eq!(pending.id, 3);
    assert!(!pending.result.is_error);
    assert_eq!(
        pending.result.structured_content.state,
        ProposalStateWire::Pending
    );

    let play: ToolRpcReply<PlayStatusStructured> = decode_json(&lines[3]).unwrap();
    assert_eq!(play.id, 4);
    assert!(!play.result.is_error);
    assert!(play.result.structured_content.ok);
    assert!(!play.result.structured_content.active);
    assert_eq!(play.result.structured_content.editor_boot_epoch, boot_epoch);
    assert_eq!(
        play.result.structured_content.editor_owner_nonce,
        owner_nonce
    );

    // Human approves the proposal inside the real workspace; verify transform applied.
    {
        let mut guard = shared.lock().unwrap();
        let (_, workspace) = &mut *guard;
        let decision = workspace
            .decide_proposal(ProposalDecisionWire::AcceptAll {
                proposal_id: "prop-e2e-1".into(),
            })
            .unwrap();
        assert_eq!(decision.status.state, ProposalStateWire::Accepted);
        let transform: Transform3d = workspace
            .session(document_id)
            .unwrap()
            .preview_scene()
            .entities[0]
            .typed()
            .unwrap()
            .unwrap();
        assert_eq!(transform.translation, target_translation);
    }

    // Second MCP session observes the Accepted receipt and enforces boot-epoch fencing.
    let accepted_call = encode_json(&RpcRequest {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: ToolCallParams {
            name: "nara_editor_proposal_status",
            arguments: StatusToolArgs {
                proposal_id: "prop-e2e-1",
                expected_editor_boot_epoch: Some(boot_epoch),
                expected_editor_owner_nonce: Some(&owner_nonce),
            },
        },
    })
    .unwrap();
    let stale_fence_call = encode_json(&RpcRequest {
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: ToolCallParams {
            name: "nara_editor_proposal_status",
            arguments: StatusToolArgs {
                proposal_id: "prop-e2e-1",
                expected_editor_boot_epoch: Some(boot_epoch - 1),
                expected_editor_owner_nonce: Some(&owner_nonce),
            },
        },
    })
    .unwrap();

    let follow_up = run_mcp_batch(
        workspace_dir.path(),
        runtime_dir.path(),
        &[accepted_call, stale_fence_call],
    );
    assert_eq!(follow_up.len(), 3);

    let accepted: ToolRpcReply<ProposalStatusStructured> = decode_json(&follow_up[1]).unwrap();
    assert!(!accepted.result.is_error);
    assert_eq!(
        accepted.result.structured_content.state,
        ProposalStateWire::Accepted
    );

    let stale: ToolRpcReply<ErrorStructured> = decode_json(&follow_up[2]).unwrap();
    assert!(stale.result.is_error);
    assert!(!stale.result.structured_content.ok);
    assert_eq!(
        stale.result.structured_content.ipc_code,
        EditorIpcErrorCode::FenceMismatch
    );
    assert_eq!(
        stale.result.structured_content.editor_boot_epoch,
        boot_epoch
    );
    assert_eq!(
        stale.result.structured_content.editor_owner_nonce,
        owner_nonce
    );

    running.store(false, Ordering::Relaxed);
    poller.join().unwrap();
}
