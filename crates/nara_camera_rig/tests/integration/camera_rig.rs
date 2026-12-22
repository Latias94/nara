use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_camera_rig::{
    CameraConfiner, CameraFollow, CameraFollowTarget, CameraRigPlugin, CameraShake,
    CameraShakeState,
};
use nara_core::{Vec2, Vec3};
use nara_ecs::{Commands, Entity, With};
use nara_render_2d::FlatViewPlugin;
use nara_render_data::{Camera, CameraProjection, ParallaxLayer2d};
use nara_render_frame::{
    ExtractedView, ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewportRect,
    WorldCanvas,
};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};
use nara_window::{Window, WindowPlugin, WindowResolution};

mod audit_regressions;

#[test]
fn public_blend_supports_2d_shots() {
    use nara_camera_rig::prelude::{CameraBlendState, CameraShot};
    let shot = CameraShot::new(nara_core::Affine2::IDENTITY, image_camera(20.0).projection);
    let mut state = CameraBlendState::<CameraShot>::default();
    let result = state.advance(0.1, shot, |_, to, _| to);
    assert_eq!(result.projection, flat_projection(20.));
}

fn app(window: bool) -> App {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        nara_input::InputPlugin,
        FlatViewPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    if window {
        app.add_plugin(WindowPlugin::default()).unwrap();
    }
    app
}

fn flat_projection(height: f32) -> CameraProjection {
    CameraProjection::Orthographic {
        height,
        zoom: 1.,
        near: 0.1,
        far: 1000.,
    }
}
fn image_camera(height: f32) -> Camera {
    Camera {
        target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport: ViewportRect::new(0, 0, 100, 100),
        projection: flat_projection(height),
        ..Camera::default()
    }
}

fn views(app: &App) -> &[ExtractedView] {
    app.world().resource::<ExtractedViews>().as_slice()
}

fn view(app: &App, entity: Entity) -> &ExtractedView {
    views(app)
        .iter()
        .find(|view| view.camera_entity == entity)
        .unwrap()
}

fn center(app: &App, entity: Entity) -> Vec2 {
    view(app, entity)
        .mapping_2d()
        .unwrap()
        .clip_to_world(Vec2::ZERO)
}

fn advance(app: &mut App, millis: u64) {
    app.update_with_delta(Duration::from_millis(millis))
        .unwrap();
}

#[test]
fn paused_extract_resamples_without_advancing_blend_tracking_or_shake() {
    use nara_camera_rig::{CameraBrain, VirtualCamera};
    use nara_scene::Easing;

    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::IDENTITY).id();
    let camera = world
        .spawn((
            image_camera(100.0),
            CameraFollowTarget(target),
            CameraFollow {
                smooth_time: 0.5,
                ..Default::default()
            },
            CameraBrain::default().with_default_blend(1.0, Easing::Linear),
            CameraShake {
                initial_trauma: 1.0,
                decay: 1.0,
                ..Default::default()
            },
        ))
        .id();
    world.spawn(VirtualCamera::default());
    advance(&mut app, 0);
    app.world_mut().unwrap().spawn((
        VirtualCamera {
            priority: 1,
            ..Default::default()
        },
        Transform::from_xy(10.0, 0.0),
    ));
    advance(&mut app, 0);
    advance(&mut app, 100);
    let elapsed = |app: &App| {
        app.world()
            .get::<CameraBrain>(camera)
            .unwrap()
            .transition()
            .unwrap()
            .elapsed
    };
    assert_eq!(elapsed(&app), 0.1);
    let trauma = app
        .world()
        .get::<CameraShakeState>(camera)
        .unwrap()
        .trauma();
    assert_eq!(trauma, 0.9);
    let mapping = view(&app, camera).mapping_2d().unwrap();
    assert_ne!(mapping.clip_to_world(Vec2::ZERO), Vec2::X);
    app.update_display_boundary(true).unwrap();
    let mapping = view(&app, camera).mapping_2d().unwrap();
    for _ in 0..2 {
        app.update_display_boundary(true).unwrap();
        assert_eq!(view(&app, camera).mapping_2d(), Some(mapping));
    }
    assert_eq!(elapsed(&app), 0.1);
    assert_eq!(
        app.world()
            .get::<CameraShakeState>(camera)
            .unwrap()
            .trauma(),
        trauma
    );
}

fn resize(app: &mut App, window: Entity, width: u32, height: u32) {
    app.world_mut()
        .unwrap()
        .get_mut::<Window>(window)
        .unwrap()
        .resolution = WindowResolution::new(width, height);
    advance(app, 0);
}

#[test]
fn explicit_2d_cut_overrides_the_brain_blend_and_respects_channels() {
    use nara_camera_rig::{CameraBrain, CameraTransition, VirtualCamera};
    use nara_scene::Easing;

    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let output = world
        .spawn((
            image_camera(100.0),
            CameraBrain::new(7).with_default_blend(2.0, Easing::Linear),
        ))
        .id();
    let start = world
        .spawn(VirtualCamera {
            channel: 7,
            ..Default::default()
        })
        .id();
    world.spawn(VirtualCamera {
        channel: 9,
        priority: 100,
        ..Default::default()
    });
    advance(&mut app, 0);
    assert_eq!(
        app.world().get::<CameraBrain>(output).unwrap().active(),
        Some(start)
    );
    let position = Vec2::new(18.0, -12.0);
    let shot = app
        .world_mut()
        .unwrap()
        .spawn((
            VirtualCamera {
                channel: 7,
                priority: 1,
                blend_duration: 3.0,
                ..Default::default()
            }
            .with_transition(CameraTransition::Cut),
            Transform::from_translation(position.extend(0.0)),
        ))
        .id();
    advance(&mut app, 0);
    let brain = app.world().get::<CameraBrain>(output).unwrap();
    assert_eq!(brain.active(), Some(shot));
    assert!(brain.transition().is_none());
    assert!(center(&app, output).abs_diff_eq(position, 1e-5));
}

#[test]
fn cuts_without_a_2d_brain_expire_before_the_next_tick() {
    use nara_animation::{AnimationPlugin, timeline::TimelinePlugin};
    use nara_app::SimClock;
    use nara_asset::AssetPlugin;
    use nara_camera_rig::{CameraBrain, VirtualCamera};

    for (clock, fresh) in [
        (SimClock::Fixed, false),
        (SimClock::Fixed, true),
        (SimClock::Virtual, false),
        (SimClock::Virtual, true),
    ] {
        let mut app = app(false);
        app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let preferred = world
            .spawn((
                VirtualCamera {
                    priority: 1,
                    ..Default::default()
                },
                Transform::IDENTITY,
            ))
            .id();
        let cut = world
            .spawn((VirtualCamera::default(), Transform::IDENTITY))
            .id();
        super::schedule_cut(world, cut, clock);
        advance(&mut app, 0);
        advance(&mut app, 20);
        super::assert_cut_buffered(&app, clock);
        let output = app
            .world_mut()
            .unwrap()
            .spawn((image_camera(100.0), CameraBrain::default()))
            .id();
        if fresh {
            super::schedule_cut(app.world_mut().unwrap(), cut, clock);
        }
        advance(&mut app, 20);
        let active = app.world().get::<CameraBrain>(output).unwrap().active();
        assert_eq!(active, Some(if fresh { cut } else { preferred }));
    }
}

#[test]
fn fixed_timeline_cut_survives_batches_without_2d_presentation() {
    use nara_animation::{AnimationPlugin, timeline::TimelinePlugin};
    use nara_asset::AssetPlugin;
    use nara_camera_rig::{CameraBrain, VirtualCamera};

    let mut app = app(false);
    app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let output = world
        .spawn((image_camera(100.0), CameraBrain::default()))
        .id();
    let preferred = world
        .spawn((
            VirtualCamera {
                priority: 1,
                ..Default::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    let cut_position = Vec2::new(10.0, 20.0);
    let cut = world
        .spawn((
            VirtualCamera::default(),
            Transform::from_translation(cut_position.extend(0.0)),
        ))
        .id();
    super::cut_to_self(world, cut);
    let active = |app: &App| app.world().get::<CameraBrain>(output).unwrap().active();
    advance(&mut app, 0);
    assert_eq!(active(&app), Some(preferred));
    super::batch_fixed_camera_cut(&mut app);
    advance(&mut app, 0);
    assert_eq!(active(&app), Some(cut));
    assert!(center(&app, output).abs_diff_eq(cut_position, 1e-5));
}

#[test]
fn same_frame_shake_reattachment_restarts_from_authored_trauma() {
    let mut app = app(false);
    let shake = CameraShake {
        initial_trauma: 0.25,
        decay: 0.0,
        ..Default::default()
    };
    let world = app.world_mut().unwrap();
    let entity = world.spawn((image_camera(100.0), shake)).id();
    advance(&mut app, 16);
    let world = app.world_mut().unwrap();
    world
        .get_mut::<CameraShakeState>(entity)
        .unwrap()
        .add_trauma(0.5);
    world.get_mut::<CameraShake>(entity).unwrap().seed = 42;
    advance(&mut app, 16);
    assert_eq!(
        app.world()
            .get::<CameraShakeState>(entity)
            .unwrap()
            .trauma(),
        0.75
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<CameraShake>()
        .insert((Transform::from_xy(100.0, -20.0), shake));
    advance(&mut app, 16);
    assert_eq!(
        app.world()
            .get::<CameraShakeState>(entity)
            .unwrap()
            .trauma(),
        0.25
    );
}

#[test]
fn camera_plugin_accepts_an_existing_tracking_requirement() {
    use nara_camera_rig::CameraTracking;

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.register_required_components::<CameraFollow, CameraTracking>();
    let entity = world.spawn(CameraFollow::default()).id();
    app.add_plugin(FlatViewPlugin).unwrap();
    assert!(app.world().get::<CameraTracking>(entity).is_some());
}

#[test]
fn look_ahead_leads_moving_targets_and_damps_the_predicted_center() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::IDENTITY).id();
    let rig = CameraFollow::default().with_smooth_time(0.2);
    let ahead = world
        .spawn((
            image_camera(100.0),
            rig.with_look_ahead(Vec2::new(0.2, 0.0)),
            CameraFollowTarget(target),
        ))
        .id();
    let baseline = world
        .spawn((image_camera(100.0), rig, CameraFollowTarget(target)))
        .id();
    advance(&mut app, 0);
    app.world_mut()
        .unwrap()
        .entity_mut(target)
        .insert(Transform::from_xy(10.0, 5.0));
    advance(&mut app, 100);
    let weight = 1.0 - (-0.5_f32).exp();
    assert!(center(&app, ahead).abs_diff_eq(Vec2::new(30.0, 5.0) * weight, 1e-5));
    assert!(center(&app, baseline).abs_diff_eq(Vec2::new(10.0, 5.0) * weight, 1e-5));

    let world = app.world_mut().unwrap();
    let replacement = world.spawn(Transform::from_xy(-50.0, -2.0)).id();
    world
        .entity_mut(ahead)
        .insert(CameraFollowTarget(replacement));
    advance(&mut app, 100);
    let expected = (Vec2::new(30.0, 5.0) * weight).lerp(Vec2::new(-50.0, -2.0), weight);
    assert!(center(&app, ahead).abs_diff_eq(expected, 1e-5));
}

#[test]
fn parallax_preserves_authored_transforms_when_the_active_camera_changes() {
    let mut app = app(true);
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::from_xy(10.0, 20.0)).id();
    let primary = world
        .spawn((
            Camera::default(),
            CameraFollow::default(),
            CameraFollowTarget(target),
        ))
        .id();
    let second = world
        .spawn((
            Camera::default().with_order(10),
            Transform::from_xy(40.0, 50.0),
        ))
        .id();
    world.spawn((
        image_camera(100.0).with_order(-1),
        Transform::from_xy(1000.0, 1000.0),
    ));
    let root_transform = Transform::from_xy(4.0, 6.0);
    let child_transform = Transform::from_xy(3.0, 4.0);
    let root = world
        .spawn((
            root_transform,
            ParallaxLayer2d {
                factor: Vec2::new(0.5, 0.0),
                offset: Vec2::new(2.0, -3.0),
            },
        ))
        .id();
    let parent = world
        .spawn(Transform::from_xy(8.0, 1.0).with_scale(Vec3::new(2.0, -2.0, 1.0)))
        .id();
    let child = world
        .spawn((
            ChildOf(parent),
            child_transform,
            ParallaxLayer2d {
                factor: Vec2::ONE,
                offset: Vec2::new(1.0, 3.0),
            },
        ))
        .id();
    let assert_authored = |app: &App| {
        let world = app.world();
        assert_eq!(world.get::<Transform>(root), Some(&root_transform));
        assert_eq!(world.get::<Transform>(child), Some(&child_transform));
        assert_eq!(
            world.get::<GlobalTransform>(root).unwrap().translation(),
            root_transform.translation,
        );
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(14.0, -7.0, 0.0),
        );
    };
    advance(&mut app, 16);
    assert_eq!(center(&app, primary), Vec2::new(10.0, 20.0));
    assert_authored(&app);

    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(primary)
        .unwrap()
        .enabled = false;
    advance(&mut app, 16);
    assert_eq!(center(&app, second), Vec2::new(40.0, 50.0));
    assert_authored(&app);
}

#[test]
fn damping_uses_the_completed_target_and_the_same_result_at_different_frame_rates() {
    fn follow(steps: &[u64]) -> Vec2 {
        let mut app = app(false);
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::from_xy(90.0, 20.0)).id();
        let target = world.spawn(Transform::from_xy(10.0, 30.0)).id();
        let camera = world
            .spawn((
                image_camera(100.0),
                Transform::IDENTITY,
                CameraFollow {
                    deadzone: Vec2::new(20.0, 10.0),
                    smooth_time: 0.2,
                    ..CameraFollow::default()
                },
                CameraFollowTarget(target),
            ))
            .id();
        app.add_systems(CoreStage::PostUpdate, move |mut commands: Commands| {
            commands.entity(target).insert(ChildOf(parent));
        })
        .unwrap();
        for &step in steps {
            advance(&mut app, step);
        }
        center(&app, camera)
    }

    let expected = Vec2::new(90.0, 45.0) * (1.0 - (-1.0_f32).exp());
    assert!(follow(&[200]).abs_diff_eq(expected, 1e-4));
    assert!(follow(&[50; 4]).abs_diff_eq(expected, 1e-4));
}

#[test]
fn deadzone_and_world_bounds_follow_the_current_window_geometry() {
    let mut app = app(true);
    let world = app.world_mut().unwrap();
    let window = world
        .query_filtered::<Entity, With<Window>>()
        .single(world)
        .unwrap();
    let target = world.spawn(Transform::from_xy(8.0, -6.0)).id();
    let camera = world
        .spawn((
            Camera {
                projection: flat_projection(60.0),
                ..Camera::default()
            },
            Transform::IDENTITY,
            CameraFollow {
                deadzone: Vec2::new(20.0, 16.0),
                ..CameraFollow::default()
            },
            CameraConfiner::new(Vec2::new(-60.0, -90.0), Vec2::new(140.0, 90.0)),
            CameraFollowTarget(target),
        ))
        .id();

    resize(&mut app, window, 100, 100);
    assert_eq!(center(&app, camera), Vec2::ZERO);
    app.world_mut()
        .unwrap()
        .entity_mut(target)
        .insert(Transform::from_xy(30.0, -15.0));
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::new(20.0, -7.0));

    app.world_mut()
        .unwrap()
        .entity_mut(target)
        .insert(Transform::from_xy(500.0, 500.0));
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::new(110.0, 60.0));
    assert_eq!(
        view(&app, camera)
            .mapping_2d()
            .unwrap()
            .clip_to_world(Vec2::ONE),
        Vec2::new(140.0, 90.0)
    );

    resize(&mut app, window, 200, 100);
    assert_eq!(center(&app, camera), Vec2::new(80.0, 60.0));
    assert_eq!(
        view(&app, camera)
            .mapping_2d()
            .unwrap()
            .clip_to_world(Vec2::ONE),
        Vec2::new(140.0, 90.0)
    );

    resize(&mut app, window, 500, 100);
    assert_eq!(center(&app, camera), Vec2::new(40.0, 60.0));
    resize(&mut app, window, 0, 0);
    assert!(views(&app).is_empty());
}

#[test]
fn bounds_and_pixel_snap_use_the_clipped_world_canvas_viewport() {
    let mut app = app(true);
    app.insert_resource(WorldCanvas::new(100, 100).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::from_xy(200.0, 0.3)).id();
    let camera = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(50, 0, 100, 100),
                projection: flat_projection(100.0),
                ..Camera::default()
            },
            Transform::IDENTITY,
            CameraFollow {
                pixel_snap: Some(2.0),
                ..CameraFollow::default()
            },
            CameraConfiner::new(Vec2::splat(-100.0), Vec2::splat(100.3)),
            CameraFollowTarget(target),
        ))
        .id();
    advance(&mut app, 0);
    assert_eq!(
        view(&app, camera).viewport,
        ViewportRect::new(50, 0, 50, 100).unwrap()
    );
    assert_eq!(center(&app, camera), Vec2::new(75.0, 0.5));
    assert_eq!(
        view(&app, camera)
            .mapping_2d()
            .unwrap()
            .clip_to_world(Vec2::X)
            .x,
        100.0
    );

    app.world_mut().unwrap().entity_mut(target).despawn();
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::new(75.0, 0.5));
    app.world_mut()
        .unwrap()
        .get_mut::<CameraFollow>(camera)
        .unwrap()
        .pixel_snap = None;
    advance(&mut app, 0);
    assert!(center(&app, camera).abs_diff_eq(Vec2::new(75.3, 0.3), 1e-5));
}

#[test]
fn seeded_shake_decays_without_moving_the_tracking_center() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let anchor = Vec2::new(8.0, -4.0);
    let transform = Transform::from_translation(anchor.extend(0.0));
    let target = world.spawn(transform).id();
    let rig = CameraFollow {
        deadzone: Vec2::splat(2.0),
        ..CameraFollow::default()
    };
    let cameras = [37, 37, 38].map(|seed| {
        let shake = CameraShake {
            decay: 2.0,
            seed,
            ..CameraShake::default()
        };
        let mut state = CameraShakeState::default();
        state.add_trauma(f32::NAN);
        state.add_trauma(-1.0);
        assert_eq!(state.trauma(), 0.0);
        state.add_trauma(100.0);
        assert_eq!(state.trauma(), 1.0);
        world
            .spawn((
                image_camera(100.0),
                transform,
                rig,
                CameraFollowTarget(target),
                shake,
                state,
            ))
            .id()
    });
    let [first, second, other_seed] = cameras;
    advance(&mut app, 0);
    let shaken = view(&app, first).mapping;
    assert_eq!(shaken, view(&app, second).mapping);
    assert_ne!(shaken, view(&app, other_seed).mapping);
    assert_ne!(center(&app, first), anchor);
    let shaken_horizontal = view(&app, first)
        .mapping_2d()
        .unwrap()
        .clip_to_world(Vec2::X)
        - center(&app, first);
    assert!(shaken_horizontal.y.abs() > 1e-4);

    advance(&mut app, 125);
    assert_eq!(view(&app, first).mapping, view(&app, second).mapping);
    assert_eq!(
        app.world().get::<CameraShakeState>(first).unwrap().trauma(),
        0.75
    );

    advance(&mut app, 250);
    let remaining_offset = (center(&app, first) - anchor).abs();
    assert!(
        remaining_offset
            .cmple(Vec2::splat(6.0 * 0.75_f32.powi(2)))
            .all()
    );

    advance(&mut app, 125);
    advance(&mut app, 0);
    for camera in cameras {
        assert_eq!(center(&app, camera), anchor);
        assert_eq!(app.world().get::<Transform>(camera), Some(&transform));
        assert_eq!(
            app.world()
                .get::<CameraShakeState>(camera)
                .unwrap()
                .trauma(),
            0.0
        );
        assert_eq!(
            view(&app, camera)
                .mapping_2d()
                .unwrap()
                .clip_to_world(Vec2::X),
            anchor + Vec2::X * 50.0
        );
    }
}

#[test]
fn shake_displays_the_full_impulse_before_a_long_frame_consumes_it() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let shake = CameraShake {
        initial_trauma: 0.125,
        ..Default::default()
    };
    let camera = world
        .spawn((image_camera(100.0), Transform::IDENTITY, shake))
        .id();
    let reference = world
        .spawn((
            image_camera(100.0),
            Transform::IDENTITY,
            CameraShake {
                decay: 0.0,
                ..shake
            },
        ))
        .id();

    advance(&mut app, 250);
    assert_ne!(center(&app, camera), Vec2::ZERO);
    assert_eq!(view(&app, camera).mapping, view(&app, reference).mapping);
    assert_eq!(
        app.world()
            .get::<CameraShakeState>(camera)
            .unwrap()
            .trauma(),
        0.0
    );

    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::ZERO);
}

#[test]
fn invalid_effects_and_non_finite_targets_keep_the_camera_renderable() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::from_xy(f32::NAN, 4.0)).id();
    let camera = world
        .spawn((
            image_camera(100.0),
            Transform::IDENTITY,
            CameraFollow {
                deadzone: Vec2::splat(f32::NAN),
                smooth_time: f32::NEG_INFINITY,
                pixel_snap: Some(f32::INFINITY),
                ..Default::default()
            },
            CameraFollowTarget(target),
            CameraConfiner::new(Vec2::splat(20.0), Vec2::ZERO),
            CameraShake {
                initial_trauma: 1.0,
                max_translation: Vec3::new(f32::INFINITY, f32::NAN, 0.),
                max_rotation: Vec3::splat(f32::NAN),
                ..CameraShake::default()
            },
        ))
        .id();
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::ZERO);
    app.world_mut()
        .unwrap()
        .entity_mut(target)
        .insert(Transform::from_xy(18.5, -3.25));
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::new(18.5, -3.25));
}

#[test]
fn authored_camera_reload_hydrates_in_paused_tasks_and_preserves_runtime_fields() {
    use nara_app::{RuntimeInstance, RuntimeState, RuntimeTimeSettings};
    use nara_core::Color;
    use nara_ecs::{Local, Query, schedule::IntoScheduleConfigs};
    use nara_render_data::CameraHydrationSet;
    use nara_render_frame::ViewLoadOp;
    use nara_scene::components::CameraSource;

    let mut app = app(false);
    app.insert_resource(RuntimeTimeSettings::default().with_paused(true))
        .unwrap();
    let mut initial = image_camera(90.0);
    initial.clear_color = Some(Color::BLACK);
    let source = CameraSource {
        orthographic_height: Some(120.),
        ..CameraSource::default()
    };
    let updated = CameraSource {
        orthographic_height: Some(180.),
        clear_color: Some(Color::WHITE),
        order: -4,
        ..source
    };
    let camera = app.world_mut().unwrap().spawn((initial, source)).id();
    let override_height = 75.0;
    let expected = Camera {
        projection: flat_projection(override_height),
        clear_color: updated.clear_color,
        order: updated.order,
        ..initial
    };
    app.add_systems(
        CoreStage::TaskUpdate,
        (
            (move |mut commands: Commands, mut drove_once: Local<bool>| {
                if *drove_once {
                    commands.entity(camera).insert(updated);
                }
                *drove_once = true;
            })
            .before(CameraHydrationSet),
            (move |cameras: Query<(&CameraSource, &Camera)>| {
                let (source, actual) = cameras.get(camera).unwrap();
                if *source == updated {
                    assert_eq!(*actual, expected);
                } else {
                    assert_eq!(
                        actual.projection,
                        flat_projection(source.orthographic_height.unwrap())
                    );
                    assert_eq!(actual.clear_color, source.clear_color);
                }
            })
            .after(CameraHydrationSet),
        ),
    )
    .unwrap();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    assert_eq!(runtime.state(), RuntimeState::Paused);
    runtime.drive(Duration::ZERO).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<Camera>(camera).unwrap().projection =
                    flat_projection(override_height);
            })
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().get::<Camera>(camera), Some(&expected));
    let extracted = &runtime.world().resource::<ExtractedViews>().as_slice()[0];
    assert_eq!(extracted.camera_entity, camera);
    assert_eq!(extracted.load, ViewLoadOp::Clear(Color::WHITE));
    let half_height = override_height / 2.;
    assert_eq!(
        extracted.mapping_2d().unwrap().clip_to_world(Vec2::Y).y,
        half_height
    );
    runtime.finish().unwrap();
}

#[test]
fn authored_activity_and_inherited_visibility_are_independent() {
    use nara_core::Color;
    use nara_render_frame::ViewLoadOp;
    use nara_scene::{Name, components::CameraSource, spatial::Visibility};

    let mut app = app(true);
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xy(20.0, -5.0)).id();
    let default = world.spawn(CameraSource::default()).id();
    let color = Color::rgb(0.25, 0.5, 0.75);
    let authored = world
        .spawn((
            CameraSource {
                orthographic_height: Some(180.),
                clear_color: Some(color),
                order: -2,
                enabled: false,
                ..CameraSource::default()
            },
            Name::new("Alternate Camera"),
            Visibility::Inherited,
            ChildOf(parent),
        ))
        .id();
    advance(&mut app, 0);
    assert_eq!(views(&app).len(), 1);
    assert_eq!(views(&app)[0].camera_entity, default);
    assert_eq!(app.world().get::<Camera>(default), Some(&Camera::default()));
    assert_eq!(app.world().get::<Camera>(authored).unwrap().order, -2);
    assert_eq!(
        app.world().get::<Visibility>(authored),
        Some(&Visibility::Inherited)
    );
    assert_eq!(
        app.world().get::<Name>(authored).unwrap().as_str(),
        "Alternate Camera"
    );

    app.world_mut()
        .unwrap()
        .get_mut::<CameraSource>(authored)
        .unwrap()
        .enabled = true;
    advance(&mut app, 0);
    assert_eq!(views(&app)[0].camera_entity, authored);
    assert_eq!(views(&app)[0].load, ViewLoadOp::Clear(color));
    assert_eq!(views(&app)[1].load, ViewLoadOp::Load);
    assert_eq!(center(&app, authored), Vec2::new(20.0, -5.0));
    let id = view(&app, authored).id;

    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .insert(Visibility::Hidden);
    advance(&mut app, 0);
    assert_eq!(views(&app).len(), 1);
    app.world_mut()
        .unwrap()
        .entity_mut(authored)
        .insert(Visibility::Visible);
    advance(&mut app, 0);
    assert_eq!(view(&app, authored).id, id);

    let world = app.world_mut().unwrap();
    world.get_mut::<CameraSource>(authored).unwrap().enabled = false;
    world.get_mut::<Camera>(authored).unwrap().projection = flat_projection(95.);
    advance(&mut app, 0);
    assert_eq!(views(&app).len(), 1);
    app.world_mut()
        .unwrap()
        .get_mut::<CameraSource>(authored)
        .unwrap()
        .enabled = true;
    advance(&mut app, 0);
    assert_eq!(view(&app, authored).id, id);
    assert_eq!(
        app.world().get::<Camera>(authored).unwrap().projection,
        flat_projection(95.)
    );

    app.world_mut()
        .unwrap()
        .entity_mut(authored)
        .remove::<CameraSource>();
    advance(&mut app, 0);
    assert_eq!(views(&app).len(), 1);
    assert!(app.world().get::<Camera>(authored).is_none());
    assert!(app.world().get::<Name>(authored).is_some());
    assert!(app.world().get::<ChildOf>(authored).is_some());
    assert_eq!(
        app.world().get::<Transform>(authored),
        Some(&Transform::IDENTITY)
    );
}
