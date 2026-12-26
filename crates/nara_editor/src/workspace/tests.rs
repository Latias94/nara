use super::*;
use nara_editor_core::play::{
    LiveFieldAddress, LiveFieldSample, LiveSampleStamp, LiveSceneInstanceId, PlayBaselineSnapshot,
    PostPlayReview, SamplePhase,
};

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
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .z_angle()
    };
    assert!((rotation(&ws) - 1.25).abs() < 1e-6);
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
        field_version: None,
        translation: None,
        stamp: LiveSampleStamp {
            session_epoch: 9,
            control_gen: 1,
            fixed_tick: 3,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: baseline.provenance(entity).unwrap().target,
            component: ComponentTypeId::new("nara.Transform"),
            path: "rotation".parse().unwrap(),
        },
        value: rotation_value(1.25),
    };
    ws.review_live(PostPlayReview::new(baseline, None, false, [sample]).unwrap());
    ws.post_play_review_open = true;
}

#[test]
fn native_workspace_services_ipc_on_request_wakes_only() {
    use nara_project::workflow::mcp::{McpOptions, serve_io};
    let (_copy, mut ws) = fixture();
    let runtime = tempfile::tempdir().unwrap();
    let (notify, events) = std::sync::mpsc::channel();
    let finish = notify.clone();
    ws.wake = Some(std::sync::Arc::new(move || {
        let _ = notify.send(true);
    }));
    ws.bind_control_at(runtime.path());
    assert!(matches!(
        events.recv_timeout(std::time::Duration::from_millis(250)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    let server = ws.ipc.as_ref().unwrap();
    let path = server.discovery_path().to_owned();
    let nonce = server.endpoint().owner_nonce.clone();
    let project = ws.project.directory().to_owned();
    let directory = runtime.path().to_owned();
    let client = std::thread::spawn(move || {
        let request=br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"editor-test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nara_observe","arguments":{"view":"status"}}}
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
        finish.send(false).unwrap();
        String::from_utf8(output).unwrap()
    });
    let mut dispatched = false;
    while events
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
    {
        dispatched |= ws.poll_control(|_, _| {});
    }
    assert!(dispatched);
    let reply = client.join().unwrap();
    assert!(
        reply.contains(&nonce) && reply.contains(r#"\"active\":false"#),
        "{reply}"
    );
    ws.shutdown();
    assert!(ws.retirements.wait(std::time::Duration::from_secs(5)));
    assert!(!path.exists());
}

#[test]
fn restore_skips_a_newer_sidecar_conflict() {
    let (_tmp, mut ws) = fixture();
    let root = ws.project.directory().to_owned();
    let assets = ws.project.asset_directory().to_owned();
    for path in ["earlier.png", "later.png"] {
        std::fs::write(assets.join(path), [9]).unwrap();
        nara_editor_core::delete_project_asset(&root, path, false).unwrap();
    }
    std::fs::write(assets.join("later.png.meta"), [3]).unwrap();
    ws.restore_latest_asset().unwrap();
    assert_eq!(std::fs::read(assets.join("earlier.png")).unwrap(), [9]);
    assert_eq!(std::fs::read(assets.join("later.png.meta")).unwrap(), [3]);
    assert!(!assets.join("later.png").exists());
}

#[test]
fn external_import_returns_before_copy_and_publishes_index_only_on_poll() {
    let (project, mut ws) = fixture();
    let source = project.path().join("incoming.2d.wesl");
    fs::write(&source, "// import").unwrap();
    let path = VfsPath::new("incoming.2d.wesl").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    ws.scheduler.submitter().submit(
        JobLane::IoBounded,
        Some("import".into()),
        "block import",
        move |_| {
            wait.recv().unwrap();
            Background::Process
        },
    );
    ws.queue_external_files("", std::slice::from_ref(&source));
    let before = project.path().join("assets/incoming.2d.wesl").exists();
    release.send(()).unwrap();
    assert!(!before);
    ws.scheduler.wait_for_lane(JobLane::IoBounded);
    assert!(ws.project.asset_reference(&path).is_none());
    assert!(ws.poll_jobs());
    assert!(ws.project.asset_reference(&path).is_some());
    assert_eq!(ws.selected_asset.as_ref(), Some(&path));
    assert_eq!(
        fs::read_to_string(project.path().join("assets/incoming.2d.wesl")).unwrap(),
        "// import"
    );
}

#[test]
fn rapid_autosaves_recover_the_latest_revision_and_cleaning_invalidates_old_snapshots() {
    use std::time::{Duration, Instant};
    let (project, mut ws) = fixture();
    let key = format!("autosave/{}", ws.active_tab().id);
    let (release, wait) = std::sync::mpsc::channel();
    let (started, ready) = std::sync::mpsc::channel();
    ws.scheduler
        .submitter()
        .submit_coalesced(JobLane::IoBounded, key, "in flight", move |_| {
            started.send(()).unwrap();
            wait.recv().unwrap();
            Background::Process
        });
    ready.recv().unwrap();
    let now = Instant::now();
    ws.create(Vec2::ZERO, None, None).unwrap();
    ws.tick_autosave(now);
    for i in 1..=10 {
        ws.create(Vec2::splat(i as f32), None, None).unwrap();
        ws.tick_autosave(now + Duration::from_secs(i * 30));
    }
    let status = ws.scheduler.progress_snapshot();
    release.send(()).unwrap();
    assert_eq!((status.active_count, status.queued_count), (1, 1));
    ws.drain_background_jobs_for_test();
    let expected = ws.session().document().scene().clone();
    drop(ws);
    let mut reopened = Workspace::open(project.path(), ProjectTrust::Untrusted, None).unwrap();
    reopened.recover_autosave();
    assert_eq!(reopened.session().document().scene(), &expected);
    let old = reopened.session().autosave_snapshot().unwrap().unwrap();
    reopened.clear_autosaves(true);
    assert!(
        !old.write(&std::sync::atomic::AtomicBool::new(false))
            .unwrap()
    );
    assert!(reopened.session().write_autosave().unwrap());
    assert!(reopened.undo());
    reopened.tick_autosave(now);
    reopened.drain_background_jobs_for_test();
    let root = reopened.project.directory();
    let path = reopened
        .session()
        .document()
        .path()
        .unwrap()
        .strip_prefix(root)
        .unwrap();
    assert!(nara_editor_core::detect_autosave_recovery(root, path).is_none());
}

#[test]
fn shutdown_drops_pending_import_and_autosave_without_touching_the_new_project() {
    let (root, mut old) = fixture();
    let (_other, mut new) = fixture();
    let source = root.path().join("stale.2d.wesl");
    fs::write(&source, "// stale").unwrap();
    let (started, ready) = std::sync::mpsc::channel();
    for i in 0..2 {
        let tx = started.clone();
        old.scheduler.submitter().submit(
            JobLane::IoBounded,
            None,
            format!("hold {i}"),
            move |job| {
                tx.send(()).unwrap();
                while !job.cancelled() {
                    std::thread::yield_now();
                }
                Background::Process
            },
        );
    }
    ready.recv().unwrap();
    ready.recv().unwrap();
    old.queue_external_files("", &[source]);
    old.create(Vec2::ZERO, None, None).unwrap();
    let now = std::time::Instant::now();
    old.tick_autosave(now);
    old.tick_autosave(now + std::time::Duration::from_secs(30));
    old.shutdown();
    assert!(old.drain_background_jobs_for_test().is_empty());
    assert!(!root.path().join("assets/stale.2d.wesl").exists());
    assert!(!new.poll_jobs());
    assert!(!new.project.asset_directory().join("stale.2d.wesl").exists());
    assert!(!new.session().is_dirty());
    assert!(new.selected_asset.is_none());
}

#[test]
fn replacing_workspace_revokes_before_blocked_job_exits() {
    use std::{sync::mpsc, time::Duration};
    let (_first, old) = fixture();
    let (_second, mut next) = fixture();
    let tracker = old.retirements.clone();
    next.retirements = tracker.clone();
    let (started, ready) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let context =
        old.scheduler
            .submitter()
            .submit(JobLane::ExclusiveProcess, None, "slow", move |_| {
                started.send(()).unwrap();
                let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
                done.send(released).unwrap();
                Background::Process
            });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    next.replace_previous(old);
    assert!(context.cancelled());
    next.shutdown();
    assert!(!tracker.wait(Duration::ZERO));
    release.send(()).unwrap();
    assert!(tracker.wait(Duration::from_secs(5)));
    assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
}
