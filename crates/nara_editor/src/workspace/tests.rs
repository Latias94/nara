use super::*;
use nara_editor_core::play::{
    LiveFieldAddress, LiveFieldSample, LiveSampleStamp, LiveSceneInstanceId, PlayBaselineSnapshot,
    PostPlayReview, SamplePhase,
};
use nara_editor_core::viewport::{Gizmo2D, GizmoDelta2D, GizmoSelection2D, WorldPoint};

#[test]
fn switch_and_gizmo_samples_invalidate_preview() {
    let (_copy, mut ws) = fixture();
    let first = ws.preview_revision();
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    assert_ne!(ws.preview_revision().document.id, first.document.id);
    assert!(ws.switch_tab(first.document.id));
    assert_eq!(ws.preview_revision(), first);
    let id = ws.create(Vec2::ZERO, None, None).unwrap();
    let before = ws.preview_revision();
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let mut drag =
        GizmoSelection2D::begin_in_workspace(&mut ws.documents, first.document.id, gizmo, |_| None)
            .unwrap()
            .unwrap();
    for offset in [1.0, 2.0] {
        let stamp = ws.preview_revision();
        assert!(
            drag.apply_in_workspace(
                &mut ws.documents,
                first.document.id,
                GizmoDelta2D::Translation(Vec2::splat(offset))
            )
            .unwrap()
        );
        assert_ne!(stamp.document, ws.preview_revision().document);
    }
    assert!(
        drag.finish_in_workspace(&mut ws.documents, first.document.id, true)
            .unwrap()
    );
    assert_ne!(ws.preview_revision(), before);
    assert!(ws.undo());
    let row = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(
        row.typed::<Transform2d>().unwrap().unwrap().translation,
        Vec2::ZERO
    );
}

#[test]
fn stale_reload_restores_all_request_flags() {
    let (_copy, mut ws) = fixture();
    let prepared = PreparedReload {
        guard: ws.reload_guard(),
        project: ws.project.clone(),
        disks: BTreeMap::new(),
        prefabs: BTreeMap::new(),
        assets: PreviewAssets::default(),
    };
    ws.create(Vec2::ZERO, None, None).unwrap();
    ws.pending_reload_flags = hot_reload::PREVIEW;
    let flags = hot_reload::EXTERNAL | hot_reload::DISCOVER;
    assert!(!ws.apply_prepared_reload(flags, Ok(prepared), false));
    assert_eq!(ws.pending_reload_flags, flags | hot_reload::PREVIEW);
}

#[test]
fn post_play_capture_targets_launch_document_after_tab_switch() {
    let (_copy, mut ws) = fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    let owner = ws.active_tab().id;
    stage_post_play_review(&mut ws, entity);
    assert_eq!(ws.live_deltas.len(), 1);
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    assert!(ws.keep_live_all());
    assert!(!ws.session().is_dirty());
    assert!(ws.switch_tab(owner));
    let rotation = |ws: &Workspace| {
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .unwrap()
            .typed::<Transform2d>()
            .unwrap()
            .unwrap()
            .rotation
    };
    assert_eq!(rotation(&ws), 1.25);
    assert!(ws.undo());
    assert_eq!(rotation(&ws), 0.0);
}

pub(crate) fn stage_post_play_review(ws: &mut Workspace, entity: EntityUuid) {
    let baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        ws.session().preview_scene().clone(),
        ws.session().registry().catalog().clone(),
        9,
        LiveSceneInstanceId(1),
    );
    let sample = LiveFieldSample {
        stamp: LiveSampleStamp {
            session_epoch: 9,
            control_gen: 1,
            fixed_tick: 3,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: baseline.provenance(entity).unwrap().target,
            component: ComponentTypeId::new("nara.Transform2d"),
            path: "rotation".parse().unwrap(),
        },
        value: ComponentValue::f64(1.25).unwrap(),
    };
    ws.review_live(PostPlayReview::new(baseline, None, false, [sample]).unwrap());
    ws.post_play_review_open = true;
}

#[test]
fn native_workspace_polls_the_published_editor_control_endpoint() {
    use nara_project::workflow::mcp::{McpOptions, serve_io};
    let (_copy, mut ws) = fixture();
    let runtime = tempfile::tempdir().unwrap();
    ws.bind_control_at(runtime.path());
    let server = ws.ipc.as_ref().unwrap();
    let path = server.discovery_path().to_owned();
    let nonce = server.endpoint().owner_nonce.clone();
    let project = ws.project.directory().to_owned();
    let directory = runtime.path().to_owned();
    let client = std::thread::spawn(move || {
        let request=br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"editor-test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nara_editor_live_snapshot","arguments":{"mode":"status"}}}
"#;
        let mut output = Vec::new();
        serve_io(
            &project,
            &McpOptions {
                trusted: true,
                editor_ipc: true,
            },
            Some(&directory),
            std::io::Cursor::new(request),
            &mut output,
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    });
    while !client.is_finished() {
        ws.poll_control();
        std::thread::yield_now();
    }
    let reply = client.join().unwrap();
    assert!(
        reply.contains(&nonce) && reply.contains(r#""active":false"#),
        "{reply}"
    );
    ws.shutdown();
    assert!(!path.exists());
}
