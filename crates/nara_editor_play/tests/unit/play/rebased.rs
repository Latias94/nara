use super::*;
use nara_app::App;
use nara_reflect::{ComponentRegistryPlugin, RegisterRuntimeAccess, RuntimeComponentPermissions};
use nara_scene::{
    SceneAsset, SceneManager, ScenePlugin, SpatialPlugin, WorldOriginOffset3d,
    bridge::{RuntimeBridgeSession, live as runtime},
    cook::cook_flattened_scene,
    spatial::Transform,
    switch_scene_asset_sync,
};

pub(super) const ENABLE: &str = "run-spatial-bridge";
const ROOT: &str = "e66193e0-2e80-4a44-934a-08330b93cb75";

pub(super) struct Game {
    app: App,
    root: nara_scene::LiveEntityAddress,
    stamp: runtime::LiveSampleStamp,
}

impl Game {
    pub(super) fn load(source: &SceneDocument) -> Self {
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            nara_asset::AssetPlugin,
            SpatialPlugin,
            ScenePlugin,
        ))
        .unwrap();
        app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
            .unwrap();
        let cooked = cook_flattened_scene(source, &ComponentSchemaCatalog::default()).unwrap();
        let scene = SceneAsset::from_cooked(cooked.bytes).unwrap();
        let asset = AssetId::try_from_uuid(source.id.as_uuid()).unwrap();
        let world = app.world_mut().unwrap();
        let instance = switch_scene_asset_sync(world, asset, &scene).unwrap();
        world.insert_resource(runtime::LiveStartupScene {
            document: source.id,
            asset,
        });
        RuntimeBridgeSession::open_live(world, 37, Default::default(), Default::default()).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<WorldOriginOffset3d>()
                .accumulated_offset,
            [2048., 0., 0.]
        );
        if Path::new("reparent").exists() {
            let world = app.world_mut().unwrap();
            let resolve = |id: &str| {
                world
                    .resource::<SceneManager>()
                    .resolve_live_entity(
                        world,
                        nara_scene::LiveEntityAddress {
                            instance,
                            entity: id.parse().unwrap(),
                        },
                    )
                    .unwrap()
            };
            let anchor = resolve("0193f300-657f-7000-8000-000000000101");
            let root = resolve(ROOT);
            let child = resolve("0193f300-657f-7000-8000-000000000103");
            nara_scene::detach_parent_in_place(world, child).unwrap();
            nara_scene::set_parent_in_place(world, root, anchor).unwrap();
        }
        Self {
            app,
            root: nara_scene::LiveEntityAddress {
                instance,
                entity: ROOT.parse().unwrap(),
            },
            stamp: runtime::LiveSampleStamp {
                session_epoch: 37,
                control_gen: 1,
                fixed_tick: 0,
                sample_phase: runtime::SamplePhase::Paused,
            },
        }
    }

    pub(super) fn step(&mut self) {
        let world = self.app.world_mut().unwrap();
        let entity = world
            .resource::<SceneManager>()
            .resolve_live_entity(world, self.root)
            .unwrap();
        let mut pose = world.get_mut::<Transform>(entity).unwrap();
        assert_eq!(pose.translation.x, 52.);
        pose.translation.x += 1.;
        self.app
            .step_fixed(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        self.stamp.fixed_tick += 1;
    }

    pub(super) fn reply(&mut self, request: &[u8]) -> Vec<u8> {
        runtime::execute_live_bridge_json(self.app.world_mut().unwrap(), self.stamp, request)
            .unwrap()
    }
}

#[cfg(feature = "authoring")]
fn launch(
    reparent: bool,
) -> (
    PlayModeSession,
    std::path::PathBuf,
    nara_editor_core::EditorSession,
) {
    use nara_editor_core::{EditorDocument, EditorRegistry, EditorSession};
    use nara_scene::{
        FloatingOrigin3d, authoring::builtin_component_schemas, spatial::OriginExempt,
    };

    let mut source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    for (id, name, x) in [
        ("0193f300-657f-7000-8000-000000000101", "Anchor", 2048.),
        (ROOT, "Root", 2100.),
        ("0193f300-657f-7000-8000-000000000103", "Child", 12.),
        ("0193f300-657f-7000-8000-000000000104", "Exempt", 42.),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), name);
        row.set(&Transform::from_xyz(x, 0., 0.)).unwrap();
        source.entities.push(row);
    }
    source.entities[0].set(&FloatingOrigin3d).unwrap();
    source.entities[2].parent = Some(ROOT.parse().unwrap());
    source.entities[3].set(&OriginExempt).unwrap();
    let registry =
        EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
    let editor = EditorSession::new(EditorDocument::new(source.clone()).unwrap(), registry);
    let (mut play, path) = launch_snapshot_helper(&source);
    play.snapshot.as_mut().unwrap().baseline = PlayBaselineSnapshot::from_scene(source.clone());
    fs::write(path.with_file_name(ENABLE), []).unwrap();
    if reparent {
        fs::write(path.with_file_name("reparent"), []).unwrap();
    }
    allow_authenticated_ready(&mut play, &path);
    play.control(PlayControl::Pause).unwrap();
    wait_until_pause_is_requested(&mut play);
    fs::write(path.with_file_name(CONTINUE_PAUSE), []).unwrap();
    wait_for(&mut play, |play, _| play.state() == PlayState::Paused);
    let timeout = Duration::from_secs(5);
    let ticket = play.describe_live_capabilities(timeout).unwrap();
    let LiveReply::Capabilities(caps) = audit::collect_reply(&mut play, ticket).unwrap() else {
        panic!()
    };
    assert_eq!(caps.stamp.session_epoch, 37);
    (play, path, editor)
}

#[cfg(feature = "authoring")]
fn root_row(source: &SceneDocument) -> &SceneEntity {
    source
        .entities
        .iter()
        .find(|row| row.id == ROOT.parse().unwrap())
        .unwrap()
}

#[cfg(feature = "authoring")]
fn read_path(play: &mut PlayModeSession, row: &SceneEntity, path: &str) -> LiveFieldSample {
    let mut field = observed_sample().field;
    field.target = play
        .play_baseline()
        .unwrap()
        .provenance(row.id)
        .unwrap()
        .target;
    field.path = path.parse().unwrap();
    let ticket = play
        .read_live_field(37, field, Duration::from_secs(5))
        .unwrap();
    let LiveReply::Field(sample) = audit::collect_reply(play, ticket).unwrap() else {
        panic!()
    };
    sample
}

#[cfg(feature = "authoring")]
#[test]
fn supervised_rebase_preserves_review_and_keeps_authored_translation() {
    let (mut play, _, mut editor) = launch(false);
    let source = editor.preview_scene().clone();
    let read =
        |play: &mut PlayModeSession, row: &SceneEntity| read_path(play, row, "translation.x");
    let samples = source
        .entities
        .iter()
        .map(|row| read(&mut play, row))
        .collect::<Vec<_>>();
    let initial =
        PostPlayReview::new(play.play_baseline().unwrap().clone(), None, false, samples).unwrap();
    assert_eq!(initial.latest_samples().len(), 4);
    assert!(initial.pending_changes(&editor).unwrap().is_empty());
    play.control(PlayControl::Step).unwrap();
    wait_for(&mut play, |play, _| play.completed_steps() == 1);
    assert_eq!(
        read(&mut play, root_row(&source)).value.as_f64(),
        Some(2101.)
    );
    assert!(play.stop(|_| {}).unwrap().success());
    let review = play.take_post_play_review().unwrap();
    assert_eq!(review.latest_samples().len(), 4);
    assert_eq!(review.pending_changes(&editor).unwrap().len(), 1);
    let report = review
        .keep_all(&mut editor, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, 1);
    assert_eq!(
        root_row(editor.preview_scene())
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .translation
            .x,
        2101.
    );
    assert!(review.pending_changes(&editor).unwrap().is_empty());
}

#[cfg(feature = "authoring")]
#[test]
fn reparented_root_and_detached_child_are_both_blocked_from_keep() {
    let (mut play, _, mut editor) = launch(true);
    let before = editor.preview_scene().clone();
    for row in before
        .entities
        .iter()
        .filter(|row| matches!(row.name.as_str(), "Root" | "Child"))
    {
        read_path(&mut play, row, "translation.x");
    }
    play.stop(|_| {}).unwrap();
    let review = play.take_post_play_review().unwrap();
    let changes = review.pending_changes(&editor).unwrap();
    assert_eq!(changes.len(), 2);
    assert!(
        changes
            .iter()
            .all(|change| matches!(change, PendingLiveChange::Detached(_)))
    );
    let report = review.keep_all(&mut editor, Default::default()).unwrap();
    assert_eq!(report.detached.len(), 2);
    assert_eq!(report.captured_count, 0);
    assert_eq!(editor.preview_scene(), &before);
}

#[cfg(feature = "authoring")]
fn batch(op_id: u64, write: FencedWrite) -> ReliableWriteBatch {
    ReliableWriteBatch::new(
        37,
        1,
        op_id,
        ReliableWritePayload {
            fence: LiveFence::default(),
            expected_revision: None,
            operations: vec![write],
        },
    )
    .unwrap()
}

#[cfg(feature = "authoring")]
#[test]
fn rebased_fenced_write_and_lookup_receipts_never_become_authoring_samples() {
    use nara_reflect::ComponentValue;
    for lookup in [false, true] {
        let (mut play, path, mut editor) = launch(false);
        let before = editor.preview_scene().clone();
        let sample = read_path(&mut play, root_row(&before), "translation.x");
        assert_eq!(sample.value.as_f64(), Some(2100.));
        let write = sample.fenced_write(ComponentValue::f64(53.).unwrap());
        assert_eq!(write.expected_value.as_ref().unwrap().as_f64(), Some(52.));
        assert_eq!(write.expected_field_version, Some(0));
        let batch = batch(1, write);
        let timeout = Duration::from_secs(5);
        if lookup {
            fs::write(path.with_file_name(BRIDGE_SILENT), []).unwrap();
        }
        let ticket = play
            .write_live_reliably(
                &batch,
                if lookup {
                    Duration::from_millis(15)
                } else {
                    timeout
                },
            )
            .unwrap();
        let ticket = if lookup {
            poll_until("missing dropped receipt", || {
                path.with_file_name(BRIDGE_SILENT_SEEN)
                    .exists()
                    .then_some(())
            });
            assert!(matches!(
                audit::collect_reply(&mut play, ticket),
                Err(LiveRequestError::UnknownOutcome { .. })
            ));
            fs::remove_file(path.with_file_name(BRIDGE_SILENT)).unwrap();
            play.lookup_live_operation_status(batch.key(), 1, timeout)
                .unwrap()
        } else {
            ticket
        };
        match audit::collect_reply(&mut play, ticket).unwrap() {
            LiveReply::Receipt(receipt)
            | LiveReply::OperationStatus(OperationStatus::Recorded { receipt }) => {
                assert_eq!(receipt.committed_prefix, 1, "{receipt:?}")
            }
            other => panic!("unexpected reply {other:?}"),
        }
        play.stop(|_| {}).unwrap();
        let review = play.take_post_play_review().unwrap();
        assert_eq!(review.latest_samples().len(), 0);
        assert_eq!(
            review
                .keep_all(&mut editor, Default::default())
                .unwrap()
                .captured_count,
            0
        );
        assert_eq!(editor.preview_scene(), &before);
    }
}

#[cfg(feature = "authoring")]
#[test]
fn full_reread_after_packed_xy_supersedes_retained_z_before_keep() {
    let (mut play, _, mut editor) = launch(false);
    let root = root_row(editor.preview_scene());
    let sample = read_path(&mut play, root, "translation");
    let batch = batch(
        1,
        FencedWrite {
            operation: LiveWriteOp::WriteTransformsXy {
                targets: vec![sample.field.target],
                values: vec![53., 2.],
            },
            expected_value: None,
            expected_field_version: None,
        },
    );
    let ticket = play
        .write_live_reliably(&batch, Duration::from_secs(5))
        .unwrap();
    assert!(
        matches!(audit::collect_reply(&mut play, ticket).unwrap(), LiveReply::Receipt(receipt) if receipt.committed_prefix == 1)
    );
    let latest = read_path(&mut play, root, "translation");
    assert!(latest.field_version > sample.field_version);
    play.stop(|_| {}).unwrap();
    let review = play.take_post_play_review().unwrap();
    assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&latest]);
    assert_eq!(
        review
            .keep_all(&mut editor, Default::default())
            .unwrap()
            .captured_count,
        1
    );
    let pose = root_row(editor.preview_scene())
        .typed::<Transform>()
        .unwrap()
        .unwrap();
    assert_eq!(pose.translation.to_array(), [2101., 2., 0.]);
}

#[cfg(feature = "authoring")]
#[test]
fn rebased_fences_reject_a_stale_version_even_with_the_correct_raw_value() {
    use nara_reflect::ComponentValue;
    let (mut play, _, editor) = launch(false);
    let root = root_row(editor.preview_scene());
    let first = read_path(&mut play, root, "translation.x");
    let submit = |play: &mut PlayModeSession, id, write| {
        let ticket = play
            .write_live_reliably(&batch(id, write), Duration::from_secs(5))
            .unwrap();
        let LiveReply::Receipt(receipt) = audit::collect_reply(play, ticket).unwrap() else {
            panic!()
        };
        receipt
    };
    assert_eq!(
        submit(
            &mut play,
            1,
            first.fenced_write(ComponentValue::f64(53.).unwrap())
        )
        .committed_prefix,
        1
    );
    let second = read_path(&mut play, root, "translation.x");
    assert_eq!(second.value.as_f64(), Some(2101.));
    assert_eq!(second.field_version, Some(1));
    let valid = second.fenced_write(ComponentValue::f64(54.).unwrap());
    let mut stale = valid.clone();
    stale.expected_field_version = first.field_version;
    assert_eq!(
        submit(&mut play, 2, stale).failed_op.unwrap().error,
        LiveWriteError::StaleFieldVersion
    );
    assert_eq!(submit(&mut play, 3, valid).committed_prefix, 1);
    play.stop(|_| {}).unwrap();
}
