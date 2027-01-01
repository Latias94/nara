use std::time::Duration;

#[cfg(any(feature = "runtime-2d", feature = "render-3d"))]
use nara::MinimalPlugins;
use nara::{
    app::{RuntimeTimeSettings, StartupStage},
    ecs::{
        Disabled,
        bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings, ScheduleLabel},
    },
    prelude::*,
    scene::spatial::{
        FloatingOrigin3d, WorldOriginOffset3d, WorldOriginRebase, effective_sub_order_2d,
    },
};

#[derive(Component)]
struct StartupProbe;

fn startup_spawn(mut commands: Commands) {
    commands.spawn((StartupProbe, Transform::from_xyz(1.0, 2.0, 3.0)));
}

fn startup_ready(poses: Query<&GlobalTransform, With<StartupProbe>>) {
    assert_eq!(
        poses.single().unwrap().translation(),
        Vec3::new(1.0, 2.0, 3.0)
    );
}

#[cfg(any(feature = "runtime-2d", feature = "render-3d"))]
fn install(planar: bool, volume: bool, optional: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).unwrap();
    #[cfg(feature = "render-wgpu")]
    app.add_plugins((
        nara::render_core::RenderPlugin::default(),
        nara::post_process::PostProcessPlugin,
    ))
    .unwrap();
    #[cfg(any(
        feature = "runtime-2d",
        feature = "render-3d",
        feature = "presentation-ui"
    ))]
    app.add_plugin(nara::render_core::image::ImagePlugin)
        .unwrap();
    #[cfg(any(feature = "scene-cooked", feature = "animation-3d"))]
    app.add_plugins((
        AnimationPlugin,
        TweenPlugin,
        nara::animation::timeline::TimelinePlugin,
    ))
    .unwrap();
    #[cfg(feature = "runtime-2d")]
    if planar {
        app.add_plugins((
            nara::render2d::FlatViewPlugin,
            nara::render2d::mesh2d::Mesh2dPlugin,
            nara::render2d::particles::ParticlePlugin,
            nara::render2d::animation::SpriteAnimationPlugin,
            nara::render2d::animation::SpriteAnimation2dProjectionPlugin,
        ))
        .unwrap();
        #[cfg(all(feature = "presentation-2d", feature = "render-wgpu"))]
        app.add_plugins((
            nara::render_core::image::ImagePreparePlugin,
            nara::render2d::sprite_render::SpriteRenderPlugin,
        ))
        .unwrap();
    }
    #[cfg(feature = "render-3d")]
    if volume {
        app.add_plugins(nara::render3d::Render3dPlugin).unwrap();
    }
    if optional {
        #[cfg(feature = "physics-2d")]
        if planar {
            app.add_plugin(Physics2dPlugin).unwrap();
        }
        #[cfg(feature = "physics-3d")]
        if volume {
            app.add_plugin(Physics3dPlugin).unwrap();
        }
        #[cfg(feature = "ragdoll")]
        if volume {
            app.add_plugin(nara::physics3d::ragdoll::Ragdoll3dPlugin)
                .unwrap();
        }
        #[cfg(any(feature = "camera-rig-2d", feature = "camera-rig-3d"))]
        if (planar && cfg!(feature = "camera-rig-2d"))
            || (volume && cfg!(feature = "camera-rig-3d"))
        {
            app.add_plugin(CameraRigPlugin).unwrap();
        }
        #[cfg(feature = "picking-2d")]
        if planar {
            app.add_plugin(nara::picking::RayPick2dPlugin).unwrap();
        }
        #[cfg(feature = "picking-3d")]
        if volume {
            app.add_plugin(nara::picking::RayPick3dPlugin).unwrap();
        }
        #[cfg(feature = "nav-2d")]
        if planar {
            app.add_plugin(nara::nav::Nav2dPlugin).unwrap();
        }
        #[cfg(feature = "nav-3d")]
        if volume {
            app.add_plugin(nara::nav::Nav3dPlugin).unwrap();
        }
        #[cfg(feature = "world-3d-sim")]
        if volume {
            app.add_plugin(nara::world3d::World3dSimulationPlugin)
                .unwrap();
        }
        #[cfg(feature = "world-3d")]
        if volume {
            app.add_plugin(nara::world3d::World3dRenderPlugin).unwrap();
        }
        #[cfg(all(feature = "scene-3d", feature = "scene-cooked"))]
        if volume {
            app.add_plugin(nara::scene::WorldPartitionPlugin).unwrap();
        }
        #[cfg(feature = "animation-3d")]
        if volume {
            app.add_plugins((
                nara::animation::PosePostProcessPlugin,
                nara::animation::AnimationRetargetPlugin,
            ))
            .unwrap();
        }
        #[cfg(feature = "audio")]
        app.add_plugin(AudioPlugin::mock()).unwrap();
        #[cfg(feature = "audio-occlusion-3d")]
        if volume {
            app.add_plugin(nara::audio::AudioOcclusion3dPlugin).unwrap();
        }
    }
    let _ = (planar, volume);
    app
}

pub(crate) fn assert_strict_schedule(app: &mut App, label: impl ScheduleLabel) {
    let label = label.intern();
    let settings = ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    app.set_schedule_build_settings(label, settings).unwrap();
    let report = app.inspect_schedule(label).unwrap();
    assert!(
        report.ambiguities.is_empty(),
        "schedule report has ambiguities: {report:#?}"
    );
}

#[cfg(feature = "nav-2d")]
#[test]
fn standalone_nav2d_task_update_is_strict() {
    let mut app = App::new();
    app.add_plugins((
        nara::asset::AssetPlugin,
        SpatialPlugin,
        nara::nav::Nav2dPlugin,
    ))
    .unwrap();
    assert_strict_schedule(&mut app, CoreStage::TaskUpdate);
}

#[cfg(all(feature = "nav-3d", feature = "physics-3d"))]
#[test]
fn navigation_and_model_colliders_have_strict_task_order() {
    let mut app = App::new();
    app.add_plugins(nara::MinimalPlugins).unwrap();
    app.add_plugins((Physics3dPlugin, nara::nav::Nav3dPlugin))
        .unwrap();
    assert_strict_schedule(&mut app, CoreStage::TaskUpdate);
}

#[cfg(all(feature = "nav-2d", feature = "nav-3d"))]
#[test]
fn mixed_navigation_has_strict_origin_order() {
    let mut app = App::new();
    app.add_plugins(nara::MinimalPlugins).unwrap();
    app.add_plugins((nara::nav::Nav3dPlugin, nara::nav::Nav2dPlugin))
        .unwrap();
    assert_strict_schedule(&mut app, nara::app::FrameIntent);
    assert_strict_schedule(&mut app, CoreStage::TaskUpdate);
}

#[cfg(all(feature = "nav-2d", feature = "nav-3d", feature = "scene-cooked"))]
#[test]
fn mixed_navigation_bridges_have_strict_task_order() {
    let mut app = App::new();
    app.add_plugins(nara::MinimalPlugins).unwrap();
    app.add_plugins((
        nara::nav::PartitionNav3dBridgePlugin,
        nara::nav::PartitionNav2dBridgePlugin,
    ))
    .unwrap();
    assert_strict_schedule(&mut app, CoreStage::TaskUpdate);
}

#[cfg(feature = "render-wgpu")]
#[test]
fn offscreen_plugin_group_extracts_without_ambiguity() {
    let mut app = App::new();
    app.add_plugins(nara::DefaultPlugins::offscreen()).unwrap();
    #[cfg(feature = "debug-hud")]
    assert!(app.has_plugin(UiDebugHudPlugin::declaration().id));
    #[cfg(all(feature = "debug-draw", feature = "physics-2d"))]
    assert!(app.has_plugin(debug_draw::PhysicsDebugDraw2dPlugin::declaration().id));
    #[cfg(all(feature = "debug-draw", feature = "physics-3d"))]
    assert!(app.has_plugin(debug_draw::PhysicsDebugDraw3dPlugin::declaration().id));
    assert_strict_schedule(&mut app, CoreStage::Extract);
    app.update_with_delta(Duration::ZERO).unwrap();
    let frame = app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(frame.status.fixed_steps, 1);
    app.update_with_delta(Duration::ZERO).unwrap();
}

fn exercise(mut app: App, rebase: bool, order: bool) {
    app.add_systems(
        StartupStage::Scene,
        (
            startup_spawn.in_set(SpatialSet::StartupSetup),
            startup_ready.in_set(SpatialSet::StartupReady),
        ),
    )
    .unwrap();
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let runs = Arc::new([const { AtomicUsize::new(0) }; 7]);
    for (index, label) in [
        StartupStage::Scene.intern(),
        CoreStage::TaskUpdate.intern(),
        CoreStage::FixedUpdate.intern(),
        CoreStage::PostUpdate.intern(),
        CoreStage::Extract.intern(),
        CoreStage::Last.intern(),
        WorldOriginRebase.intern(),
    ]
    .into_iter()
    .enumerate()
    {
        let counts = Arc::clone(&runs);
        use nara::scene::spatial::{
            SpatialConsumerSet, SpatialExtractSet, SpatialFixedSet, SpatialTaskSet,
            WorldOriginRebaseSet,
        };
        let count = move || {
            counts[index].fetch_add(1, Ordering::Relaxed);
        };
        let probe = match index {
            0 => count.after(SpatialSet::StartupReady),
            1 => count.after(SpatialTaskSet::Effects),
            2 => count
                .in_set(nara::app::FixedUpdateSet::Finalize)
                .after(SpatialFixedSet::AudioSpatial),
            3 => count.after(SpatialConsumerSet::FloatingText),
            4 => {
                // Check the producers independently before adding our own observer.
                assert_strict_schedule(&mut app, label);
                let probe = count.after(SpatialExtractSet::PublishViews);
                // Automatic RT publishes its scene through an exclusive system after views.
                #[cfg(feature = "render-3d")]
                let probe =
                    probe.after(nara::render_core::view::RenderExtractSet::PublishSceneResources);
                probe
            }
            5 => count.into_configs(),
            _ => count.after(WorldOriginRebaseSet),
        };
        app.add_systems(label, probe).unwrap();
        assert_strict_schedule(&mut app, label);
    }
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::from_xyz(8000.0, 0.0, 0.0)).id();
    if rebase {
        world.entity_mut(root).insert(FloatingOrigin3d);
    }
    if order {
        world.entity_mut(root).insert(RenderOrder2d {
            sub_order: 2.5,
            ..Default::default()
        });
    }
    let child = world
        .spawn((Transform::from_xyz(2.0, 3.0, 4.0), ChildOf(root)))
        .id();
    let exempt = world
        .spawn((OriginExempt, Transform::from_xyz(9.0, 8.0, 7.0)))
        .id();
    let first_frame = app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(first_frame.status.fixed_steps, 0);
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().generation,
        u64::from(rebase)
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation(),
        Vec3::new(if rebase { 2.0 } else { 8002.0 }, 3.0, 4.0)
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(exempt)
            .unwrap()
            .translation(),
        Vec3::new(9.0, 8.0, 7.0)
    );
    assert_eq!(
        effective_sub_order_2d(app.world(), child),
        if order { 2.5 } else { 0.0 }
    );
    if rebase {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(root)
            .unwrap()
            .translation
            .x = -8000.0;
    }
    let fixed_frame = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(fixed_frame.status.fixed_steps, 1);
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().generation,
        if rebase { 2 } else { 0 }
    );
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<RenderOrder2d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<GlobalRenderOrder2d>(root).is_none());
    assert_eq!(effective_sub_order_2d(app.world(), child), 0.0);

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(child)
        .unwrap()
        .translation
        .y = 17.0;
    let frame = app.update_with_delta(Duration::ZERO).unwrap();
    assert!(frame.status.simulation_paused);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation()
            .y,
        17.0
    );
    app.world_mut().unwrap().entity_mut(child).insert(Disabled);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(child)
        .unwrap()
        .translation
        .z = 11.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation()
            .z,
        11.0
    );
    let counts = runs.each_ref().map(|value| value.load(Ordering::Relaxed));
    // Five display frames, three paused. The exact tick runs services but no extraction.
    assert_eq!(counts, [1, 6, 1, 2, 5, 5, if rebase { 2 } else { 0 }]);
}

#[cfg(any(feature = "runtime-2d", feature = "render-3d"))]
fn matrix(planar: bool, volume: bool) {
    for optional in [false, true] {
        for rebase in [false, true] {
            for order in [false, true] {
                exercise(install(planar, volume, optional), rebase, order);
            }
        }
    }
}

#[cfg(feature = "runtime-2d")]
#[test]
fn strict_planar_plugin_matrix_builds_and_runs_every_spatial_schedule() {
    matrix(true, false);
}

#[cfg(feature = "render-3d")]
#[test]
fn strict_volume_plugin_matrix_builds_and_runs_every_spatial_schedule() {
    matrix(false, true);
}

#[cfg(all(feature = "runtime-2d", feature = "render-3d"))]
#[test]
fn strict_mixed_plugin_matrix_builds_and_runs_every_spatial_schedule() {
    matrix(true, true);
}

#[cfg(all(feature = "render-3d", feature = "runtime-ui"))]
#[test]
fn strict_volume_with_world_ui_builds_and_runs_every_spatial_schedule() {
    let mut app = install(false, true, true);
    app.add_plugins((nara::ui::UiPlugin, nara::AtmosphereUiSchedulePlugin))
        .unwrap();
    exercise(app, true, true);
}

#[cfg(any(
    feature = "camera-rig-2d",
    all(feature = "render-3d", feature = "camera-rig-3d")
))]
#[test]
fn repeated_rig_definition_is_reused_and_manual_duplicate_rejected() {
    use nara::app::PluginDefinition;
    let mut app = install(
        cfg!(feature = "camera-rig-2d"),
        cfg!(feature = "camera-rig-3d"),
        false,
    );
    for _ in 0..2 {
        app.add_plugins(PluginDefinition::for_default::<CameraRigPlugin>())
            .unwrap();
    }
    assert!(app.add_plugin(CameraRigPlugin).is_err());
    exercise(app, true, true);
}

#[test]
fn strict_headless_defaults_build_and_run_every_spatial_schedule() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    exercise(app, true, true);
}

#[cfg(all(feature = "sprite-anim", feature = "serde"))]
#[test]
fn standalone_sprite_serde_traits() {
    fn check<T: serde::Serialize + serde::de::DeserializeOwned>() {}
    check::<nara::sprite_anim::TextureRegion>();
    check::<nara::sprite_anim::PlaybackMode>();
}

#[cfg(all(feature = "sprite-anim", feature = "render-wgpu"))]
#[test]
fn default_sprite_task_update_is_strict() {
    let mut app = App::new();
    app.add_plugins(nara::DefaultPlugins::offscreen()).unwrap();
    assert_strict_schedule(&mut app, CoreStage::TaskUpdate);
    app.update_with_delta(Duration::ZERO).unwrap();
}

#[cfg(feature = "sprite-anim")]
#[test]
fn default_sprite_plugin_has_one_identity() {
    use nara::sprite_anim::SpriteAnimationPlugin as Cpu;
    #[cfg(feature = "runtime-2d")]
    let _: Cpu = nara::render2d::animation::SpriteAnimationPlugin;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless().set(SpriteAnimationPlugin))
        .unwrap();
    assert!(app.has_plugin(Cpu::declaration().id));
    #[cfg(feature = "runtime-2d")]
    assert!(app.has_plugin(SpriteAnimation2dProjectionPlugin::declaration().id));
    let mut disabled = App::new();
    disabled
        .add_plugins(DefaultPlugins::headless().disable::<Cpu>())
        .unwrap();
    assert!(!disabled.has_plugin(Cpu::declaration().id));
    #[cfg(feature = "runtime-2d")]
    assert!(!disabled.has_plugin(SpriteAnimation2dProjectionPlugin::declaration().id));
}

#[cfg(all(feature = "camera-rig-3d", feature = "runtime-ui"))]
#[test]
fn explicit_ui_order_ignores_unrelated_publish_systems() {
    use nara::{
        render_core::view::RenderExtractSet, render_data::AtmosphereSet,
        scene::spatial::SpatialExtractSet,
    };
    let mut app = App::new();
    app.add_plugins(nara::MinimalPlugins).unwrap();
    app.add_plugins((
        AnimationPlugin,
        TweenPlugin,
        nara::animation::timeline::TimelinePlugin,
        CameraRigPlugin,
        nara::ui::UiPlugin,
    ))
    .unwrap();
    app.add_systems(
        CoreStage::Extract,
        (|| {})
            .in_set(SpatialExtractSet::PublishViews)
            .after(RenderExtractSet::Views)
            .before(AtmosphereSet::Weights),
    )
    .unwrap();
    app.add_plugin(nara::AtmosphereUiSchedulePlugin).unwrap();
    assert_strict_schedule(&mut app, CoreStage::Extract);
}

#[cfg(all(feature = "camera-rig-2d", feature = "runtime-2d"))]
#[test]
fn director_and_shake_advance_once_per_presented_interval() {
    use nara::{
        camera_rig::{
            CameraBrain, CameraFollow, CameraFollowTarget, CameraShake, CameraShakeState,
            VirtualCamera,
        },
        render_core::{ExtractedViews, RenderImage2d, RenderTarget, ViewportRect},
        render_data::Camera,
        scene::Easing,
    };
    let mut app = install(true, false, true);
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(Transform::IDENTITY).id();
    let camera = world
        .spawn((
            Camera {
                target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                viewport: ViewportRect::new(0, 0, 100, 100),
                ..Camera::flat_2d()
            },
            CameraBrain::default().with_default_blend(1., Easing::Linear),
            CameraShake {
                initial_trauma: 1.,
                decay: 1.,
                ..Default::default()
            },
            CameraFollowTarget(anchor),
            CameraFollow::default(),
        ))
        .id();
    world.spawn(VirtualCamera::default());
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut().unwrap().spawn((
        VirtualCamera {
            priority: 1,
            ..Default::default()
        },
        Transform::from_xy(10., 0.),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let sample = |app: &App| {
        let world = app.world();
        (
            world
                .get::<CameraBrain>(camera)
                .unwrap()
                .transition()
                .unwrap()
                .elapsed,
            world.get::<CameraShakeState>(camera).unwrap().trauma(),
        )
    };
    let frame = app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(frame.status.fixed_steps > 1);
    assert_eq!(sample(&app), (0.1, 0.9));
    for _ in 0..2 {
        app.update_display_boundary(true).unwrap();
        assert_eq!(sample(&app), (0.1, 0.9));
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(sample(&app), (0.1, 0.9));
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .enabled = false;
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(app.world().resource::<ExtractedViews>().is_empty());
    assert_eq!(sample(&app), (0.1, 0.9));
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .enabled = true;
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(sample(&app), (0.2, 0.9_f32 - 0.1));
    app.world_mut().unwrap().despawn(anchor);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    // Missing tracking input holds the center, while the active director keeps its clock.
    assert_eq!(sample(&app), (0.2 + 0.1, 0.9_f32 - 0.1 - 0.1));
    let world = app.world_mut().unwrap();
    let late = world.spawn(Transform::IDENTITY).id();
    world.entity_mut(camera).insert(CameraFollowTarget(late));
    world.get_mut::<Camera>(camera).unwrap().viewport = None;
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(app.world().resource::<ExtractedViews>().is_empty());
    assert_eq!(sample(&app), (0.2 + 0.1, 0.9_f32 - 0.1 - 0.1));
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .viewport = ViewportRect::new(0, 0, 100, 100);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(sample(&app), (0.4, 0.9_f32 - 0.1 - 0.1 - 0.1));
}
