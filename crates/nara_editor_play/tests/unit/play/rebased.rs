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
#[test]
fn supervised_rebase_preserves_review_and_keeps_authored_translation() {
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
    let mut editor = EditorSession::new(EditorDocument::new(source.clone()).unwrap(), registry);
    let (mut play, path) = launch_snapshot_helper(&source);
    play.snapshot.as_mut().unwrap().baseline = PlayBaselineSnapshot::from_scene(source.clone());
    fs::write(path.with_file_name(ENABLE), []).unwrap();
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
    let read = |play: &mut PlayModeSession, row: &SceneEntity| {
        let mut field = observed_sample().field;
        field.target = play
            .play_baseline()
            .unwrap()
            .provenance(row.id)
            .unwrap()
            .target;
        let ticket = play
            .read_live_field(caps.stamp.session_epoch, field, timeout)
            .unwrap();
        let LiveReply::Field(sample) = audit::collect_reply(play, ticket).unwrap() else {
            panic!()
        };
        sample
    };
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
        read(&mut play, &source.entities[1]).value.as_f64(),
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
        editor
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == source.entities[1].id)
            .unwrap()
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .translation
            .x,
        2101.
    );
    assert!(review.pending_changes(&editor).unwrap().is_empty());
}
