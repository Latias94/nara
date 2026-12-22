use std::{
    error::Error,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use nara::{
    animation::{PropertyAnimationClip, PropertyAppliers, validate_prepared_animation},
    app::FrameExecutionStart,
    asset::{AssetProductRef, AssetReloaded, AssetServer},
    ecs::{
        Local,
        bevy_ecs::{
            error::Result as SystemResult,
            message::{MessageCursor, Messages},
            observer::On,
        },
        schedule::IntoScheduleConfigs,
    },
    prelude::*,
    render_wgpu::desktop::DesktopPresentation,
    render2d::{animation::validate_sprite_animation_clip, material::SpriteMaterialBindingAsset},
    scene::{
        components::{AnimationSource, SpriteAnimatorSource},
        cooked::PreparedScene,
    },
};
use nara_asset::watch::ProjectImportWatchPlugin;
use nara_scene::{SceneHotReloadEvent, SceneHotReloadPlugin, SceneUpdateSet};

use crate::{
    arena::source::{SceneLayers, SourceProject},
    campaign::resolve_switch,
    scene_roles::Pilot,
    simulation::{bind_arena, validate_arena},
};

use super::{hud_presentation, presented_game, world::dress_arena};

#[derive(Resource)]
struct SnapshotLayer {
    root: PathBuf,
    project: SourceProject,
    layers: SceneLayers,
}

pub(super) fn install(
    app: &mut App,
    root: PathBuf,
    project: SourceProject,
    layers: SceneLayers,
) -> Result<(), Box<dyn Error>> {
    app.insert_resource(SnapshotLayer {
        root,
        project,
        layers,
    })?
    .add_plugins((
        ProjectImportWatchPlugin,
        SceneHotReloadPlugin::default()
            .with_candidate(merge_snapshot)
            .with_validator(validate_arena)
            .with_dependency_validator(validate_animations),
    ))?
    .add_systems(
        CoreStage::TaskUpdate,
        rebind_arena
            .after(SceneUpdateSet)
            .after(resolve_switch)
            .before(dress_arena),
    )?;
    if std::env::var_os("NARA_RELOAD_TRACE").is_some_and(|value| value == "1") {
        app.init_resource::<ReloadTrace>()?
            .add_observer(trace_asset)?
            .add_systems(Last, |world: &mut World| report_presented(world))?;
    }
    Ok(())
}

fn validate_animations(world: &World, scene: &PreparedScene<'_>) -> Result<(), String> {
    let server = world.resource::<AssetServer>();
    let sprite_sets = world.resource::<Assets<SpriteAnimationSet>>();
    let property_clips = world.resource::<Assets<PropertyAnimationClip>>();
    let appliers = world.resource::<PropertyAppliers>();
    for row in scene.rows() {
        if let Some(source) = row.get::<SpriteAnimatorSource>()
            && row.get::<Pilot>().is_some()
        {
            let set = server
                .get_product_handle(AssetProductRef::primary(source.set))
                .and_then(|handle| sprite_sets.get(handle));
            for clip in ["idle", "thrust"] {
                validate_sprite_animation_clip(row.id(), source.set, clip, set)
                    .map_err(|error| error.to_string())?;
            }
        }
        if let Some(source) = row.get::<AnimationSource>() {
            let clip = server
                .get_product_handle(AssetProductRef::primary(source.clip))
                .and_then(|handle| property_clips.get(handle))
                .ok_or_else(|| {
                    format!(
                        "entity {} is missing property animation {}",
                        row.id(),
                        source.clip
                    )
                })?;
            validate_prepared_animation(scene, row.id(), clip, appliers).map_err(|error| {
                format!(
                    "entity {} property animation {}: {error}",
                    row.id(),
                    source.clip
                )
            })?;
        }
    }
    Ok(())
}

fn merge_snapshot(
    world: &World,
    scene: AssetId,
    candidate: SceneAsset,
) -> Result<SceneAsset, String> {
    let SnapshotLayer {
        root,
        project,
        layers,
    } = world.resource::<SnapshotLayer>();
    if !matches!(layers, SceneLayers::Snapshot { asset, .. } if *asset == scene) {
        return Ok(candidate);
    }
    let assets = crate::open_authored_assets(root).map_err(|error| error.to_string())?;
    layers
        .read(project, &assets, scene)
        .and_then(|document| project.cook(&document))
        .map_err(|error| error.to_string())
}

fn rebind_arena(
    world: &mut World,
    mut cursor: Local<MessageCursor<SceneHotReloadEvent>>,
) -> SystemResult {
    let applied = cursor
        .read(world.resource::<Messages<SceneHotReloadEvent>>())
        .filter_map(|event| match event {
            SceneHotReloadEvent::Applied { instance, .. } => Some(*instance),
            SceneHotReloadEvent::Failed { .. } => None,
        })
        .last();
    if let Some(instance) = applied
        && world.resource::<SceneManager>().main_instance() == Some(instance)
    {
        bind_arena(world, instance, false)?;
        let frame = world.resource::<FrameExecutionStart>().frame();
        if let Some(mut trace) = world.get_resource_mut::<ReloadTrace>() {
            trace.for_frame(frame).scene = true;
        }
    }
    Ok(())
}

#[derive(Default, Resource)]
struct ReloadTrace(Option<ReloadFrame>);

#[derive(Default)]
struct ReloadFrame {
    applied: u64,
    scene: bool,
    counts: [u32; 6],
    reported: AtomicBool,
}

impl ReloadTrace {
    fn for_frame(&mut self, applied: u64) -> &mut ReloadFrame {
        if self.0.as_ref().is_none_or(|frame| frame.applied != applied) {
            self.0 = Some(ReloadFrame {
                applied,
                ..Default::default()
            });
        }
        self.0.as_mut().unwrap()
    }
}

fn trace_asset(
    event: On<AssetReloaded>,
    server: Res<AssetServer>,
    frame: Res<FrameExecutionStart>,
    mut trace: ResMut<ReloadTrace>,
) {
    let reference = event.reference;
    let kinds = [
        server.get_product_handle::<ImageAsset>(reference).is_some(),
        server
            .get_product_handle::<SpriteMaterialBindingAsset>(reference)
            .is_some(),
        server.get_product_handle::<AudioClip>(reference).is_some(),
        server
            .get_product_handle::<TileSetAsset>(reference)
            .is_some(),
        server
            .get_product_handle::<SpriteAnimationSet>(reference)
            .is_some(),
        server
            .get_product_handle::<PropertyAnimationClip>(reference)
            .is_some(),
    ];
    if let Some(index) = kinds.iter().position(|&matches| matches) {
        trace.for_frame(frame.frame()).counts[index] += 1;
    }
}

pub(super) fn report_presented(world: &World) {
    let Some(report) = world
        .get_resource::<ReloadTrace>()
        .and_then(|trace| trace.0.as_ref())
    else {
        return;
    };
    let Some(presentation) = world.get_resource::<DesktopPresentation>() else {
        return;
    };
    let Some((frame, _)) = presented_game(presentation, hud_presentation(world)) else {
        return;
    };
    if frame.frame_index < report.applied || report.reported.swap(true, Ordering::Relaxed) {
        return;
    }
    let [
        images,
        materials,
        audio,
        tilesets,
        sprite_animations,
        property_animations,
    ] = report.counts;
    println!(
        "NIGHT_RELAY_RELOAD applied_frame={} presented_frame={} scene={} images={images} materials={materials} audio={audio} tilesets={tilesets} sprite_animations={sprite_animations} property_animations={property_animations}",
        report.applied, frame.frame_index, report.scene,
    );
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    use nara::{
        app::{RuntimeControl, RuntimeControlRequestResult},
        asset::AssetStates,
        camera_rig::CameraFollowTarget,
        render2d::{material::SamplerDescriptor, sprite::SpriteSourceHydrationSet},
        scene::TilemapAsset,
    };

    use crate::{
        Round, RunRules,
        arena::source,
        campaign::{ARRIVAL_AUDIO, Campaign, Sector},
        desktop::{install_source_at, world::ArenaEffects},
        scene_roles::register_scene_roles,
    };

    use super::*;

    fn staged_project() -> std::io::Result<tempfile::TempDir> {
        let temporary = tempfile::tempdir()?;
        fs::copy(
            source::test_root().join("nara.toml"),
            temporary.path().join("nara.toml"),
        )?;
        let assets = temporary.path().join("assets");
        fs::create_dir(&assets)?;
        for file in fs::read_dir(source::test_root().join("assets"))? {
            let file = file?;
            if file.file_type()?.is_file() {
                fs::copy(file.path(), assets.join(file.file_name()))?;
            }
        }
        Ok(temporary)
    }

    fn prepare_app(
        root: &Path,
        snapshot: Option<&Path>,
        sector: Sector,
    ) -> Result<App, Box<dyn Error>> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless())?;
        register_scene_roles(&mut app)?;
        let campaign = Campaign {
            sector,
            ..Default::default()
        };
        app.insert_resource(campaign)?;
        install_source_at(&mut app, root, snapshot, sector)?;
        Ok(app)
    }

    fn drive_until(
        app: &mut App,
        mut done: impl FnMut(&World) -> bool,
    ) -> Result<(), Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !done(app.world()) {
            assert!(
                Instant::now() < deadline,
                "watcher did not publish the edit"
            );
            app.update_with_delta(Duration::ZERO)?;
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn reload_rejects_a_tileset_that_invalidates_the_live_grid() -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let path = temporary.path().join("assets/relay-deck.tileset.ron");
        let mut app = prepare_app(temporary.path(), None, Sector::Two)?;
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        let world = app.world();
        let instance = world.resource::<SceneManager>().main_instance().unwrap();
        let reference = AssetProductRef::primary("0193f100-2222-7000-8000-000000000104".parse()?);
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<TileSetAsset>(reference)
            .unwrap();
        let tilesets = world.resource::<Assets<TileSetAsset>>();
        let revision = tilesets.slot_revision(handle);
        assert_eq!(tilesets.get(handle).unwrap().tiles.len(), 2);

        let original = fs::read_to_string(&path)?;
        let shorter = original.replace(
            "tiles: [(), (solid: true, collision_group: 1)]",
            "tiles: [()]",
        );
        assert_ne!(shorter, original);
        fs::write(&path, shorter)?;
        let mut cursor = MessageCursor::default();
        drive_until(&mut app, |world| {
            cursor
                .read(world.resource::<Messages<SceneHotReloadEvent>>())
                .any(|event| {
                    matches!(event, SceneHotReloadEvent::Failed { instance: retained, message, .. }
                    if *retained == instance && message.contains("selects tile 2"))
                })
        })?;
        let world = app.world();
        assert_eq!(
            world.resource::<SceneManager>().main_instance(),
            Some(instance)
        );
        let tilesets = world.resource::<Assets<TileSetAsset>>();
        assert_eq!(tilesets.slot_revision(handle), revision);
        assert_eq!(tilesets.get(handle).unwrap().tiles.len(), 2);
        Ok(())
    }

    #[test]
    fn reload_keeps_play_edits_and_last_good_arena_until_a_valid_revision_arrives()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let scene = temporary.path().join("assets/night-relay.scene.ron");
        let prefab = temporary.path().join("assets/power-cell.prefab.ron");
        let original = fs::read_to_string(&scene)?;
        let snapshot = temporary.path().join("snapshot.scene.ron");
        fs::write(
            &snapshot,
            original.replace(
                "\"night-relay.RunRules\": ()",
                "\"night-relay.RunRules\": (shield_charges: 4)",
            ),
        )?;
        let mut app = prepare_app(temporary.path(), Some(&snapshot), Sector::One)?;
        app.update_with_delta(Duration::ZERO)?;
        let round = app.world().resource::<Round>().clone();
        assert_eq!(round.shields(), 4);
        let instance = app
            .world()
            .resource::<SceneManager>()
            .main_instance()
            .ok_or("missing active scene")?;
        fs::write(
            &scene,
            original.replace(
                "\"night-relay.RunRules\": ()",
                "\"night-relay.RunRules\": (move_speed: 301.0)",
            ),
        )?;
        let mut cursor = MessageCursor::default();
        drive_until(&mut app, |world| {
            // A failed import leaves the active scene available and reports the invalid field.
            cursor
                .read(world.resource::<Messages<SceneHotReloadEvent>>())
                .any(|outcome| {
                    matches!(
                        outcome,
                        SceneHotReloadEvent::Failed { instance: retained, message, .. }
                            if *retained == instance && message.contains("move_speed")
                    )
                })
        })?;
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            Some(instance)
        );
        assert_eq!(app.world().resource::<Round>(), &round);
        fs::write(
            &scene,
            original.replace(
                "\"night-relay.RunRules\": ()",
                "\"night-relay.RunRules\": (shield_charges: 2, move_speed: 210.0)",
            ),
        )?;
        drive_until(&mut app, |world| {
            world.resource::<SceneManager>().main_instance() != Some(instance)
        })?;
        let instance = app.world().resource::<SceneManager>().main_instance();
        fs::write(
            &prefab,
            fs::read_to_string(&prefab)?.replace("(15.0, 15.0)", "(16.0, 16.0)"),
        )?;
        drive_until(&mut app, |world| {
            world.resource::<SceneManager>().main_instance() != instance
        })?;
        let world = app.world_mut()?;
        let rules = world.query::<&RunRules>().single(world)?;
        assert_eq!(rules.shield_charges, 4);
        assert_eq!(rules.move_speed, 210.0);
        assert_eq!(world.resource::<Round>(), &round);
        assert_eq!(
            world
                .query::<&nara::scene::components::SpriteSource>()
                .iter(world)
                .filter(|sprite| sprite.size == Vec2::splat(16.0))
                .count(),
            3
        );
        Ok(())
    }

    #[test]
    fn audio_only_edits_reload_the_resident_clip_without_swapping_the_scene()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let audio = temporary.path().join("assets/arrival.wav");
        let mut app = prepare_app(temporary.path(), None, Sector::Two)?;
        app.update_with_delta(Duration::ZERO)?;
        let reference = AssetProductRef::primary(ARRIVAL_AUDIO.parse()?);
        let handle = app
            .world()
            .resource::<AssetServer>()
            .get_product_handle::<AudioClip>(reference)
            .ok_or("missing arrival audio")?;
        let version = app.world().resource::<AssetStates>().version(handle.id());
        let instance = app.world().resource::<SceneManager>().main_instance();
        let mut bytes = fs::read(&audio)?;
        assert_eq!(&bytes[36..40], b"data");
        bytes[44] ^= 0x40;
        fs::write(audio, bytes)?;
        drive_until(&mut app, |world| {
            world.resource::<AssetStates>().version(handle.id()) != version
        })?;
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            instance
        );
        Ok(())
    }

    fn wait_for_rejection(app: &mut App, message: &str) -> Result<(), Box<dyn Error>> {
        let mut cursor = MessageCursor::default();
        drive_until(app, |world| {
            cursor.read(world.resource::<Messages<SceneHotReloadEvent>>()).any(|event| {
                matches!(event, SceneHotReloadEvent::Failed { message: error, .. } if error.contains(message))
            })
        })
    }

    #[test]
    fn an_animation_reload_with_a_missing_clip_preserves_the_resident_set()
    -> Result<(), Box<dyn Error>> {
        let project = staged_project()?;
        let motion = project.path().join("assets/courier.flipbook.ron");
        let original = fs::read_to_string(&motion)?;
        let mut app = prepare_app(project.path(), None, Sector::One)?;
        let reference = AssetProductRef::primary("0193f100-2222-7000-8000-000000000101".parse()?);
        let world = app.world();
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<SpriteAnimationSet>(reference)
            .ok_or("missing courier animation")?;
        let slot = world
            .resource::<Assets<SpriteAnimationSet>>()
            .slot_revision(handle);
        let instance = world.resource::<SceneManager>().main_instance();

        for clip in ["idle", "thrust"] {
            fs::write(
                &motion,
                original.replace(&format!("\"{clip}\""), "\"different\""),
            )?;
            wait_for_rejection(&mut app, &format!("unknown clip {clip:?}"))?;
            let world = app.world();
            assert_eq!(world.resource::<SceneManager>().main_instance(), instance);
            let sets = world.resource::<Assets<SpriteAnimationSet>>();
            assert_eq!(sets.slot_revision(handle), slot);
            assert!(sets.get(handle).unwrap().get(clip).is_some());
        }

        fs::write(&motion, original.replace("110000000", "130000000"))?;
        drive_until(&mut app, |world| {
            world
                .resource::<Assets<SpriteAnimationSet>>()
                .slot_revision(handle)
                != slot
        })?;
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            instance
        );
        Ok(())
    }

    #[test]
    fn a_property_animation_reload_validates_prefab_targets_and_keyframe_types()
    -> Result<(), Box<dyn Error>> {
        let project = staged_project()?;
        let motion = project.path().join("assets/cell-breathe.anim.ron");
        let original = fs::read_to_string(&motion)?;
        let mut app = prepare_app(project.path(), None, Sector::One)?;
        let reference = AssetProductRef::primary("0193f100-2222-7000-8000-000000000103".parse()?);
        let world = app.world();
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(reference)
            .ok_or("missing property animation")?;
        let slot = world
            .resource::<Assets<PropertyAnimationClip>>()
            .slot_revision(handle);
        let instance = world.resource::<SceneManager>().main_instance();
        let missing = "1e6a425a-7625-41a7-bf24-07d4f9208dff";
        let with_target = |target: &str| {
            original.replace(
                "(component:",
                &format!("(target_child: Some(\"{target}\"), component:"),
            )
        };
        let missing_component = r#"(duration_ns: 1, tracks: [(component: "night-relay.RunRules",
            path: "move_speed", keyframes: [(time_ns: 0, value: F32(170.0))])])"#;
        for (edited, expected) in [
            (
                original.replace("path: \"scale.x\"", "path: \"rotation\""),
                "rotation",
            ),
            (with_target(missing), missing),
            (missing_component.to_owned(), "night-relay.RunRules"),
        ] {
            fs::write(&motion, edited)?;
            wait_for_rejection(&mut app, expected)?;
            let world = app.world();
            assert_eq!(world.resource::<SceneManager>().main_instance(), instance);
            assert_eq!(
                world
                    .resource::<Assets<PropertyAnimationClip>>()
                    .slot_revision(handle),
                slot
            );
        }

        fs::write(&motion, with_target("1e6a425a-7625-41a7-bf24-07d4f9208dfd"))?;
        drive_until(&mut app, |world| {
            world
                .resource::<Assets<PropertyAnimationClip>>()
                .slot_revision(handle)
                != slot
        })?;
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            instance
        );
        Ok(())
    }

    #[test]
    fn a_paused_runtime_hydrates_the_reloaded_scene_in_its_publication_frame()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let scene = temporary.path().join("assets/sector-2.scene.ron");
        // Collect all cells on the first tick, then reload while the exit is powered.
        let mut source = fs::read_to_string(&scene)?;
        for cell in [
            "(-96.0, -96.0, 0.0)",
            "(256.0, -64.0, 0.0)",
            "(160.0, 96.0, 0.0)",
        ] {
            source = source.replace(cell, "(-256.0, -96.0, 0.0)");
        }
        fs::write(&scene, source)?;
        let mut app = prepare_app(temporary.path(), None, Sector::Two)?;
        app.add_plugins(RenderPlugin::default())?
            .insert_resource(DesktopPresentation::default())?
            .add_systems(
                CoreStage::TaskUpdate,
                dress_arena
                    .after(rebind_arena)
                    .after(SpriteSourceHydrationSet),
            )?;

        app.set_schedule_build_settings(
            FixedUpdate,
            nara::ecs::bevy_ecs::schedule::ScheduleBuildSettings {
                ambiguity_detection: nara::ecs::bevy_ecs::schedule::LogLevel::Error,
                ..Default::default()
            },
        )?;
        let mut runtime = RuntimeInstance::start(app)?;
        let step = FixedTime::DEFAULT_TIMESTEP;
        runtime.drive(step)?;
        assert!(matches!(
            runtime.request_control(RuntimeControl::Pause),
            RuntimeControlRequestResult::Accepted(_)
        ));
        assert_eq!(runtime.drive(Duration::ZERO)?.state(), RuntimeState::Paused);
        let instance = runtime.world().resource::<SceneManager>().main_instance();
        let round = runtime.world().resource::<Round>().clone();
        assert!(round.can_extract());
        let tick = runtime.world().resource::<FixedTime>().tick();

        let edited = fs::read_to_string(&scene)?
            .replace(
                "\"nara.SpriteSource\": (size: (32.0, 32.0)",
                "\"nara.SpriteSource\": (size: (34.0, 34.0)",
            )
            .replacen(
                "orthographic_height: 390.0",
                "orthographic_height: 404.0",
                1,
            );
        fs::write(scene, edited)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(Instant::now() < deadline, "paused reload did not publish");
            let frame = runtime.drive(step)?;
            assert_eq!(frame.state(), RuntimeState::Paused);
            assert_eq!(
                frame
                    .frame()
                    .ok_or("expected a paused frame")?
                    .status
                    .fixed_steps,
                0
            );
            if runtime.world().resource::<SceneManager>().main_instance() != instance {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        let world = runtime.world();
        assert_eq!(world.resource::<Round>(), &round);
        assert_eq!(world.resource::<FixedTime>().tick(), tick);

        let effects = world.resource::<ArenaEffects>();
        let gate = effects.gate.ok_or("missing powered exit")?;
        assert_eq!(
            world.get::<Transform>(gate).unwrap().scale,
            Vec3::new(1.16, 1.16, 1.0)
        );
        let pilot = effects.pilot.ok_or("missing dressed courier")?;
        let sprite = world
            .get::<Sprite>(pilot)
            .ok_or("missing hydrated courier sprite")?;
        assert_eq!(sprite.size, Vec2::splat(34.0));
        assert!(sprite.material.texture.is_some());
        assert_eq!(sprite.material.sampler, SamplerDescriptor::NEAREST_CLAMP);
        assert_eq!(
            sprite.texture_region,
            Some(TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.0)))
        );
        assert_eq!(
            world.get::<SpriteAnimator>(pilot).map(SpriteAnimator::clip),
            Some("idle")
        );

        let camera = effects.camera.ok_or("missing dressed camera")?;
        assert_eq!(
            world
                .get::<Camera>(camera)
                .and_then(|camera| match camera.projection {
                    CameraProjection::Orthographic { height, .. } => Some(height),
                    _ => None,
                }),
            Some(404.0)
        );
        assert_eq!(
            world
                .get::<CameraFollowTarget>(camera)
                .map(|target| target.0),
            Some(pilot)
        );

        let manager = world.resource::<SceneManager>();
        let entities = manager
            .entities(manager.main_instance().ok_or("missing new scene")?)
            .ok_or("missing new scene entities")?;
        let tilemap = entities
            .values()
            .copied()
            .find(|&entity| world.get::<TilemapSource>(entity).is_some())
            .ok_or("missing tilemap source")?;
        let map = world.entity(tilemap);
        let source = map.get_ref::<TilemapSource>().unwrap();
        let tilesets = world.resource::<Assets<TileSetAsset>>();
        assert!(
            map.get::<TilemapAsset>()
                .unwrap()
                .ready(&source, tilesets)
                .is_some()
        );
        assert_eq!(
            world.get::<Tilemap>(tilemap).map(Tilemap::cell_count),
            Some(21 * 11)
        );
        assert_eq!(
            entities
                .values()
                .filter(|&&entity| world.get::<AnimationPlayer>(entity).is_some())
                .count(),
            3
        );
        runtime.finish()?;
        Ok(())
    }
}
