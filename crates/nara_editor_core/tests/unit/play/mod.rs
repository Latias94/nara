use std::{
    fs,
    io::{BufRead, Write},
    thread,
};

use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevControlCommand, DevFrameEncoding, TOPIC_TELEMETRY,
};
use nara_scene::authoring::SceneEntity;

use super::*;

mod audit;
mod rebased;

const CONTINUE_READY: &str = "continue-ready";
const CONTINUE_PAUSE: &str = "continue-pause";
const ALLOW_EXIT: &str = "allow-exit";
const CRASH_ON_READ: &str = "crash-on-read";
const BRIDGE_REPLY: &str = "bridge-reply.json";
const BRIDGE_FLUSHED: &str = "bridge-flushed";
const BRIDGE_SILENT: &str = "bridge-silent";
const BRIDGE_SILENT_SEEN: &str = "bridge-silent-seen";
const BRIDGE_DESCRIBE_ONLY: &str = "bridge-describe-only";
const HOLD_AFTER_STOPPED: &str = "hold-after-stopped";
const STOPPED_FLUSHED: &str = "stopped-flushed";
const CRASH_AFTER_STOPPED: &str = "crash-after-stopped";
const IGNORE_CHANNEL_EOF: &str = "ignore-channel-eof";

fn observed_sample() -> LiveFieldSample {
    use nara_reflect::{ComponentTypeId, ComponentValue, Schema};
    use nara_scene::spatial::Transform;

    LiveFieldSample {
        field_version: Some(0),
        translation: Some(Box::new(TranslationSample {
            origin: None,
            spatial_parent: SpatialParent::Root,
            raw_value: ComponentValue::f64(12.).unwrap(),
        })),
        stamp: LiveSampleStamp {
            session_epoch: 37,
            control_gen: 5,
            fixed_tick: 13,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: LiveEntityAddress {
                instance: LiveSceneInstanceId(2),
                entity: "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
        value: ComponentValue::f64(12.0).unwrap(),
    }
}

#[test]
fn snapshot_resolves_prefabs_from_the_captured_source_cut() {
    use nara_scene::{
        authoring::{PrefabInstance, builtin_component_schemas},
        components::AnimationSource,
        spatial::Transform,
    };

    let catalog =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let asset = "01951a29-2e18-7000-9000-000000000003".parse().unwrap();
    let instance = "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap();
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let mut root = SceneEntity::new(instance, "Instance");
    root.prefab = Some(PrefabInstance::new(asset));
    scene.entities.push(root);

    let mut prefab = SceneDocument::new("981296f8-b92f-4868-a674-ec7b643f9953".parse().unwrap());
    let mut row = SceneEntity::new(
        "a6086d96-7d01-4142-8129-2afa8585b463".parse().unwrap(),
        "Prefab",
    );
    let authored_root = row.id;
    row.set(&Transform::from_xy(20.0, 0.0)).unwrap();
    row.set(&AnimationSource {
        clip: "01951a29-2e18-7000-9000-000000000004".parse().unwrap(),
    })
    .unwrap();
    prefab.entities.push(row);
    let captured = BTreeMap::from([(asset, prefab)]);
    let mut live = captured.clone();
    live.get_mut(&asset).unwrap().entities[0]
        .set(&Transform::from_xy(90.0, 0.0))
        .unwrap();

    let snapshot = flatten_snapshot(&scene, &captured, &catalog)
        .unwrap()
        .unwrap();
    let saved = snapshot.to_ron_with(catalog.components()).unwrap();
    let roundtrip = SceneDocument::parse_with(&saved, catalog.components()).unwrap();
    assert_eq!(roundtrip.entities[0].id, instance);
    assert!(roundtrip.entities[0].prefab.is_none());
    assert_eq!(
        roundtrip.animation_targets.resolve(instance, authored_root),
        instance
    );
    let pose = roundtrip.entities[0].typed::<Transform>().unwrap().unwrap();
    assert_eq!(pose.translation.x, 20.0);
    let changed = flatten_snapshot(&scene, &live, &catalog).unwrap().unwrap();
    assert_ne!(snapshot, changed);
}

#[test]
fn unsaved_3d_edits_survive_snapshot_undo_redo_and_reopen() {
    use crate::{EditorCommand, EditorDocument, EditorRegistry, EditorSession};
    use nara_core::Vec3;
    use nara_reflect::{ComponentTypeId, Schema};
    use nara_scene::{authoring::builtin_component_schemas, spatial::Transform};

    let temporary = tempfile::tempdir().unwrap();
    let scene_path = temporary.path().join("vault.scene.ron");
    let snapshot_path = temporary.path().join("play.scene.ron");
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let catalog = registry.catalog().clone();
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let ids = [
        "0193f300-657f-7000-8000-000000000198".parse().unwrap(),
        "0193f300-657f-7000-8000-000000000199".parse().unwrap(),
    ];
    let original = [Vec3::new(-2.1, 0.76, -0.95), Vec3::new(2.0, 1.0, 2.5)];
    let moved = [Vec3::new(0.0, 0.76, 0.4), Vec3::new(1.5, 1.0, -1.5)];
    for ((id, name), position) in ids.into_iter().zip(["Wall", "Cell"]).zip(original) {
        let mut row = SceneEntity::new(id, name);
        row.set(&Transform::from_translation(position)).unwrap();
        scene.entities.push(row);
    }
    let positions = |scene: &SceneDocument| {
        ids.map(|id| {
            scene
                .entities
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .typed::<Transform>()
                .unwrap()
                .unwrap()
                .translation
        })
    };
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    session.save_as(&scene_path).unwrap();
    for (id, position) in ids.into_iter().zip(moved) {
        let encoded = Transform::from_translation(position)
            .encode_component()
            .unwrap();
        assert!(
            session
                .apply(EditorCommand::SetField {
                    entities: vec![id],
                    component: ComponentTypeId::new(Transform::COMPONENT_ID),
                    path: "translation".parse().unwrap(),
                    value: encoded.field("translation").unwrap().clone(),
                })
                .unwrap()
        );
    }
    assert!(session.is_dirty());
    let snapshot = flatten_snapshot(session.document().scene(), &BTreeMap::new(), &catalog)
        .unwrap()
        .unwrap();
    PlayBaselineSnapshot::for_launch(snapshot, catalog, None)
        .write_scene(&snapshot_path)
        .unwrap();
    assert_eq!(
        positions(&SceneDocument::read(&snapshot_path).unwrap()),
        moved
    );
    assert_eq!(
        positions(EditorDocument::open(&scene_path).unwrap().scene()),
        original
    );

    assert!(session.undo().unwrap());
    assert_eq!(
        positions(session.document().scene()),
        [moved[0], original[1]]
    );
    assert!(session.undo().unwrap());
    assert_eq!(positions(session.document().scene()), original);
    assert!(!session.is_dirty());
    assert!(session.redo().unwrap());
    assert!(session.redo().unwrap());
    session.save().unwrap();
    assert!(!session.is_dirty());
    assert_eq!(
        positions(EditorDocument::open(&scene_path).unwrap().scene()),
        moved
    );
}

#[test]
fn external_play_streams_output_without_waiting_for_a_handshake() {
    let project = tempfile::tempdir().unwrap();
    let gate = fs::File::create(project.path().join(IGNORE_CHANNEL_EOF)).unwrap();
    gate.lock().unwrap();
    let process = PlayProcess::launch(
        project.path(),
        &std::env::current_exe().unwrap(),
        &helper_arguments("play::tests::external_game_helper"),
        ProjectTrust::Trusted,
    )
    .unwrap();
    let mut play = PlayModeSession::new(process, None);

    assert_eq!(play.mode(), EditorPlayMode::External);
    assert_eq!(play.state(), PlayState::Running);
    assert!(matches!(
        play.control(PlayControl::Pause),
        Err(PlayError::SnapshotControlRequired(PlayControl::Pause))
    ));
    wait_for(&mut play, |_, output| {
        output.iter().any(|line| line.text == "NARA_EDITOR ready")
    });
    assert_eq!(play.state(), PlayState::Running);
    assert_eq!(play.pending_control(), None);
    let stopped = play.stop(|_| {}).unwrap();
    assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(stopped));
}

#[test]
fn stopped_game_releases_its_snapshot_without_changing_the_editor_document() {
    let mut source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    source.entities.push(SceneEntity::new(
        "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
        "Pilot",
    ));
    let (mut play, path) = launch_snapshot_helper(&source);
    assert_eq!(play.mode(), EditorPlayMode::Snapshot);
    assert_eq!(play.state(), PlayState::Starting);
    allow_authenticated_ready(&mut play, &path);
    let observed = observed_sample();
    play.record_live_sample(&observed).unwrap();
    let mut replacement = observed.clone();
    replacement.value = nara_reflect::ComponentValue::f64(99.0).unwrap();
    let mut wrong_epoch = replacement.clone();
    wrong_epoch.stamp.session_epoch += 1;
    assert!(matches!(
        play.record_live_samples(&[replacement, wrong_epoch]),
        Err(CaptureError::ProvenanceMismatch)
    ));
    assert!(matches!(
        play.control(PlayControl::Step),
        Err(PlayError::ControlUnavailable(..))
    ));
    assert_eq!(play.pending_control(), None);
    play.control(PlayControl::Pause).unwrap();
    wait_until_pause_is_requested(&mut play);
    assert_eq!(play.state(), PlayState::Running);
    assert_eq!(play.pending_control(), Some(PlayControl::Pause));
    fs::write(path.with_file_name(CONTINUE_PAUSE), []).unwrap();
    wait_for(&mut play, |play, _| play.state == PlayState::Paused);
    assert_eq!(play.pending_control(), None);
    play.control(PlayControl::Step).unwrap();
    assert_eq!(play.pending_control(), Some(PlayControl::Step));
    wait_for(&mut play, |play, _| play.completed_steps() == 1);
    assert_eq!(play.state(), PlayState::Paused);
    assert_eq!(play.pending_control(), None);
    assert_eq!(
        SceneDocument::read(&path).unwrap().entities[0].name,
        "Simulated pilot"
    );
    play.control(PlayControl::Resume).unwrap();
    wait_for(&mut play, |play, _| play.state == PlayState::Running);
    let status = play.stop(|_| {}).unwrap();
    assert!(status.success());
    assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(status));
    let review = play.take_post_play_review().unwrap();
    assert_eq!(review.exit_status, Some(status));
    assert!(!review.ended_unexpectedly);
    assert_eq!(review.baseline.document_id(), source.id);
    assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&observed]);
    assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(status));
    assert!(play.post_play_review().is_none());
    assert_eq!(play.mode(), EditorPlayMode::Snapshot);
    assert!(!path.exists());
    assert_eq!(source.entities[0].name, "Pilot");
}

#[test]
fn unexpected_nonzero_exit_retains_field_reply_even_before_collection() {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    allow_authenticated_ready(&mut play, &path);
    let observed = observed_sample();
    let mut earlier = observed.clone();
    earlier.value = nara_reflect::ComponentValue::f64(11.0).unwrap();
    play.record_live_sample(&earlier).unwrap();
    fs::write(path.with_file_name(CRASH_ON_READ), []).unwrap();
    let ticket = play
        .read_live_field(
            observed.stamp.session_epoch,
            observed.field.clone(),
            Duration::from_secs(5),
        )
        .unwrap();
    let status = poll_exit(&mut play);
    assert_eq!(status.code(), Some(23));
    let review = play.post_play_review().unwrap();
    assert!(review.ended_unexpectedly);
    assert_eq!(review.exit_status, Some(status));
    assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&observed]);
    assert_eq!(
        play.take_live_reply(ticket).unwrap().unwrap(),
        LiveReply::Field(observed)
    );
}

#[test]
fn an_unanswered_control_clears_pending_and_ignores_its_late_acknowledgment() {
    for channel_only in [false, true] {
        exercise_late_acknowledgment(channel_only);
    }
}

fn exercise_late_acknowledgment(channel_only: bool) {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    allow_authenticated_ready(&mut play, &path);
    play.control(PlayControl::Pause).unwrap();
    wait_until_pause_is_requested(&mut play);
    let SnapshotReply::Control { deadline, .. } = &mut play.snapshot.as_mut().unwrap().reply else {
        panic!("Pause must still be pending");
    };
    *deadline = Instant::now();

    let result = if channel_only {
        play.poll_channel_frames(|_| {})
    } else {
        play.poll(|_| {}).map(|_| ())
    };
    assert!(matches!(result, Err(PlayError::NoAcknowledgment)));
    assert_eq!(play.pending_control(), None);
    assert!(matches!(
        play.control(PlayControl::Pause),
        Err(PlayError::ControlUnavailable(..))
    ));
    fs::write(path.with_file_name(CONTINUE_PAUSE), []).unwrap();
    wait_for_channels(&mut play, |_, _, frames| {
        frames.iter().any(|frame| {
            DevControlEvent::from_frame(frame).is_ok_and(|event| event == DevControlEvent::Paused)
        })
    });
    assert_eq!(play.state(), PlayState::Running);
    play.stop(|_| {}).unwrap();
}

#[test]
fn session_provides_custom_frames_alongside_authenticated_play() {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    allow_authenticated_ready(&mut play, &path);
    let sequence = play
        .send_channel_frame(DevChannelFrame::request(
            "test.echo",
            DevFrameEncoding::Json,
            b"[7]".to_vec(),
        ))
        .unwrap();
    let expected = DevChannelFrame::ack(
        sequence,
        "test.echo",
        DevFrameEncoding::Json,
        b"[7]".to_vec(),
    );
    wait_for_channels(&mut play, |_, _, frames| {
        frames.contains(&expected) && frames.iter().any(|frame| frame.topic == TOPIC_TELEMETRY)
    });
    assert_eq!(play.state(), PlayState::Running);
    assert!(play.stop(|_| {}).unwrap().success());
}

#[test]
fn typed_shutdown_delivers_final_frames_before_exit() {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    allow_authenticated_ready(&mut play, &path);
    assert!(matches!(
        play.send_channel_frame(DevControlCommand::Pause.into_frame()),
        Err(PlayError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput
    ));
    play.shutdown().unwrap();
    let mut frames = Vec::new();
    let status = poll_until("the game did not complete typed shutdown", || {
        match play
            .poll_with_channel_frames(|_| {}, |frame| frames.push(frame))
            .unwrap()
        {
            PlayState::Exited(status) => Some(status),
            _ => None,
        }
    });
    assert!(status.success());
    assert!(frames.iter().any(|frame| {
        DevControlEvent::from_frame(frame).is_ok_and(|event| event == DevControlEvent::Stopped)
    }));
    assert!(frames.iter().any(|frame| frame.topic == TOPIC_TELEMETRY));
    assert!(!play.post_play_review().unwrap().ended_unexpectedly);
}

#[test]
fn authenticated_eof_is_reported_while_the_game_is_still_alive() {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    assert_eq!(
        play.process.channel_state(),
        Some(PlayChannelState::Pending)
    );
    allow_authenticated_ready(&mut play, &path);
    assert_eq!(
        play.process.channel_state(),
        Some(PlayChannelState::Connected)
    );
    play.send_channel_frame(DevChannelFrame::event(
        "test.disconnect",
        DevFrameEncoding::Binary,
        vec![],
    ))
    .unwrap();
    wait_for_disconnect(&mut play);
    assert_eq!(
        play.process.channel_state(),
        Some(PlayChannelState::Disconnected)
    );
    assert!(!play.process.leader_exited().unwrap());
    fs::write(path.with_file_name(ALLOW_EXIT), []).unwrap();
    assert!(play.process.wait(|_| {}).unwrap().success());
}

fn launch_snapshot_helper(source: &SceneDocument) -> (PlayModeSession, std::path::PathBuf) {
    let snapshot = tempfile::tempdir().unwrap();
    let path = snapshot.path().join("play.scene.ron");
    source.write(&path).unwrap();
    let process = PlayProcess::launch_controlled(
        snapshot.path(),
        &std::env::current_exe().unwrap(),
        &helper_arguments("play::tests::snapshot_game_helper"),
        ProjectTrust::Trusted,
    )
    .unwrap();
    let observed = observed_sample();
    let baseline = PlayBaselineSnapshot::for_instance(
        source.clone(),
        observed.stamp.session_epoch,
        observed.field.target.instance,
    );
    (
        PlayModeSession::new(process, Some((snapshot, baseline))),
        path,
    )
}

fn helper_arguments(test: &str) -> [OsString; 5] {
    ["--exact", test, "--ignored", "--nocapture", "--quiet"].map(OsString::from)
}

fn wait_until_pause_is_requested(play: &mut PlayModeSession) {
    wait_for_channels(play, |_, output, frames| {
        stdout_contains(output, "NARA_EDITOR paused")
            && frames.iter().any(|frame| {
                DevControlEvent::from_frame(frame)
                    .is_ok_and(|event| event == DevControlEvent::Paused)
            })
    });
}

fn allow_authenticated_ready(play: &mut PlayModeSession, path: &Path) {
    wait_for(play, |_, output| {
        stdout_contains(output, "NARA_EDITOR ready")
    });
    assert_eq!(play.state(), PlayState::Starting);
    fs::write(path.with_file_name(CONTINUE_READY), []).unwrap();
    wait_for(play, |play, _| play.state == PlayState::Running);
}

fn stdout_contains(output: &[OutputLine], expected: &str) -> bool {
    output
        .iter()
        .any(|line| line.stream == OutputStream::Stdout && line.text == expected)
}

fn wait_for(play: &mut PlayModeSession, ready: impl Fn(&PlayModeSession, &[OutputLine]) -> bool) {
    wait_for_channels(play, |play, output, _| ready(play, output));
}

fn wait_for_channels(
    play: &mut PlayModeSession,
    ready: impl Fn(&PlayModeSession, &[OutputLine], &[DevChannelFrame]) -> bool,
) {
    let mut output = Vec::new();
    let mut frames = Vec::new();
    poll_until("timed out waiting for game acknowledgment", || {
        let state = play
            .poll_with_channel_frames(|line| output.push(line), |frame| frames.push(frame))
            .unwrap();
        assert!(
            !matches!(state, PlayState::Exited(_)),
            "helper exited: {output:?}"
        );
        ready(play, &output, &frames).then_some(())
    });
}

fn poll_until<T>(description: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "{description}");
        // Play's poll APIs and child-process markers expose no blocking receiver.
        thread::park_timeout(Duration::from_millis(1));
    }
}

fn poll_exit(play: &mut PlayModeSession) -> ExitStatus {
    poll_until("the game did not exit", || match play.poll(|_| {}) {
        Ok(PlayState::Exited(status)) => Some(status),
        Ok(_) | Err(PlayError::ChannelDisconnected) => None,
        result => panic!("unexpected exit result {result:?}"),
    })
}

fn wait_for_disconnect(play: &mut PlayModeSession) {
    poll_until("the game channel did not disconnect", || {
        match play.poll_channel_frames(|_| {}) {
            Err(PlayError::ChannelDisconnected) => Some(()),
            Ok(()) => None,
            result => panic!("unexpected disconnect result {result:?}"),
        }
    });
}

fn hold_for_supervisor(gate: &Path) {
    // Stay unresponsive until killed. Parent exit also releases the lock on failure.
    fs::File::open(gate).unwrap().lock().unwrap();
}

#[test]
#[ignore = "launched as a contained subprocess by the editor Play test"]
fn external_game_helper() {
    if !Path::new(IGNORE_CHANNEL_EOF).exists() {
        // A direct --run-ignored invocation has no supervisor to own the lock.
        external_play_streams_output_without_waiting_for_a_handshake();
        return;
    }
    assert!(io::stdin().lock().lines().next().is_none());
    println!("NARA_EDITOR ready");
    io::stdout().flush().unwrap();
    hold_for_supervisor(Path::new(IGNORE_CHANNEL_EOF));
}

#[test]
#[ignore = "launched as a contained subprocess by the editor Play test"]
fn snapshot_game_helper() {
    use nara_dev_protocol::dev_channel::DevTelemetrySample;

    let path = Path::new("play.scene.ron");
    let Some(channel) = DevChannelClient::connect_from_env().unwrap() else {
        // A direct `--run-ignored` invocation has no supervisor. Exercise the real
        // subprocess handshake and teardown. A staged child must always have a channel.
        assert!(
            !path.try_exists().unwrap(),
            "snapshot child missing its Play channel"
        );
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, snapshot) = launch_snapshot_helper(&source);
        allow_authenticated_ready(&mut play, &snapshot);
        assert_eq!(SceneDocument::read(&snapshot).unwrap(), source);
        assert!(play.stop(|_| {}).unwrap().success());
        assert!(!snapshot.exists());
        return;
    };
    let sender = channel.sender();
    let mut simulated = SceneDocument::read(path).unwrap();
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "NARA_EDITOR ready").unwrap();
    stdout.flush().unwrap();
    await_permission(CONTINUE_READY);
    let mut runtime = Path::new(rebased::ENABLE)
        .exists()
        .then(|| rebased::Game::load(&simulated));
    sender
        .send_frame(DevControlEvent::Ready.into_frame(0))
        .unwrap();
    loop {
        let frame = match channel.try_recv() {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                thread::park_timeout(Duration::from_millis(1));
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                if Path::new(IGNORE_CHANNEL_EOF).is_file() {
                    let gate = fs::read_to_string(IGNORE_CHANNEL_EOF).unwrap();
                    hold_for_supervisor(Path::new(&gate));
                }
                break;
            }
            Err(error) => panic!("channel read failed: {error}"),
        };
        if frame.topic == "test.echo" {
            sender
                .send_frame(DevChannelFrame::ack(
                    frame.sequence,
                    frame.topic,
                    frame.encoding,
                    frame.payload,
                ))
                .unwrap();
            sender
                .send_frame(
                    DevTelemetrySample {
                        frame_index: 10,
                        fixed_tick: 5,
                        paused: false,
                        frame_dt_ms: 16.0,
                    }
                    .into_frame(),
                )
                .unwrap();
            continue;
        }
        if frame.topic == "test.disconnect" {
            drop(channel);
            await_permission(ALLOW_EXIT);
            return;
        }
        if frame.topic == nara_dev_protocol::dev_channel::TOPIC_BRIDGE {
            if Path::new(BRIDGE_DESCRIBE_ONLY).is_file() {
                assert_eq!(frame.encoding, DevFrameEncoding::Json);
                assert_eq!(frame.payload.as_slice(), br#""describe_capabilities""#);
            }
            if Path::new(BRIDGE_SILENT).is_file() {
                if let Some(game) = &mut runtime {
                    // Commit the request but drop its response to exercise status recovery.
                    game.reply(&frame.payload);
                }
                fs::write(BRIDGE_SILENT_SEEN, []).unwrap();
                fs::write(BRIDGE_FLUSHED, []).unwrap();
                continue;
            }
            #[derive(serde::Serialize)]
            #[serde(rename_all = "snake_case")]
            enum Reply {
                Field {
                    stamp: LiveSampleStamp,
                    field_version: u64,
                    spatial_parent: SpatialParent,
                    value: nara_reflect::ComponentValue,
                },
            }
            let observed = observed_sample();
            let payload = if let Some(game) = &mut runtime {
                game.reply(&frame.payload)
            } else if Path::new(BRIDGE_REPLY).is_file() {
                fs::read(BRIDGE_REPLY).unwrap()
            } else {
                nara_reflect::runtime_wire::encode_json(&Reply::Field {
                    stamp: observed.stamp,
                    field_version: 0,
                    spatial_parent: SpatialParent::Root,
                    value: observed.value,
                })
                .unwrap()
            };
            sender
                .send_frame(DevChannelFrame::ack(
                    frame.sequence,
                    frame.topic,
                    DevFrameEncoding::Json,
                    payload,
                ))
                .unwrap();
            channel.flush(Duration::from_secs(1)).unwrap();
            fs::write(BRIDGE_FLUSHED, []).unwrap();
            if Path::new(CRASH_ON_READ).is_file() {
                std::process::exit(23);
            }
            continue;
        }
        let event = match DevControlCommand::from_frame(&frame).unwrap() {
            DevControlCommand::Pause => {
                writeln!(stdout, "NARA_EDITOR paused").unwrap();
                stdout.flush().unwrap();
                sender
                    .send_frame(DevControlEvent::Paused.into_frame(frame.sequence + 1))
                    .unwrap();
                await_permission(CONTINUE_PAUSE);
                DevControlEvent::Paused
            }
            DevControlCommand::Resume => DevControlEvent::Running,
            DevControlCommand::StepFixed { ticks: 1 } => {
                if let Some(game) = &mut runtime {
                    game.step();
                } else {
                    simulated.entities[0].name = "Simulated pilot".to_owned();
                    simulated.write(path).unwrap();
                }
                DevControlEvent::Stepped
            }
            DevControlCommand::Stop => {
                sender
                    .send_frame(DevControlEvent::Stopped.into_frame(frame.sequence))
                    .unwrap();
                sender
                    .send_frame(
                        DevTelemetrySample {
                            frame_index: 11,
                            fixed_tick: 5,
                            paused: false,
                            frame_dt_ms: 16.0,
                        }
                        .into_frame(),
                    )
                    .unwrap();
                channel.flush(Duration::from_secs(1)).unwrap();
                if Path::new(HOLD_AFTER_STOPPED).is_file() {
                    fs::write(STOPPED_FLUSHED, []).unwrap();
                    await_permission(ALLOW_EXIT);
                }
                if Path::new(CRASH_AFTER_STOPPED).is_file() {
                    std::process::exit(23);
                }
                return;
            }
            command => panic!("unexpected Snapshot Play command: {command:?}"),
        };
        sender.send_frame(event.into_frame(frame.sequence)).unwrap();
    }
}

fn await_permission(marker: &str) {
    poll_until(&format!("the test did not create {marker}"), || {
        Path::new(marker).is_file().then_some(())
    });
}
