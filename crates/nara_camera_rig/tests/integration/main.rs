#[cfg(feature = "2d")]
mod camera_rig;
#[cfg(feature = "3d")]
mod camera_vcam_shake;
#[cfg(all(feature = "2d", feature = "3d"))]
mod viewport_input;

#[cfg(feature = "runtime")]
fn batch_fixed_camera_cut(app: &mut nara_app::App) {
    use nara_animation::timeline::TimelineCameraCutEvent;
    use nara_app::FixedMessage;
    use nara_ecs::Messages;
    use std::{num::NonZeroU32, time::Duration};

    for _ in 0..2 {
        app.step_fixed_batch(Duration::from_millis(16), NonZeroU32::new(4).unwrap())
            .unwrap();
    }
    assert!(
        app.world()
            .resource::<Messages<FixedMessage<TimelineCameraCutEvent>>>()
            .is_empty()
    );
    assert!(
        app.world()
            .resource::<Messages<TimelineCameraCutEvent>>()
            .is_empty()
    );
}

#[cfg(any(feature = "2d", feature = "3d"))]
fn assert_cut_buffered(app: &nara_app::App, clock: nara_app::SimClock) {
    use nara_animation::timeline::TimelineCameraCutEvent;
    use nara_app::FixedMessage;
    use nara_ecs::Messages;

    let world = app.world();
    // Another reader can still see the edge when the brain is inserted.
    if clock == nara_app::SimClock::Fixed {
        let messages = world.resource::<Messages<FixedMessage<TimelineCameraCutEvent>>>();
        assert_eq!(messages.len(), 1);
    } else {
        assert_eq!(
            world.resource::<Messages<TimelineCameraCutEvent>>().len(),
            1
        );
    }
}

#[cfg(feature = "runtime")]
fn cut_to_self(world: &mut nara_ecs::World, target: nara_ecs::Entity) {
    schedule_cut(world, target, nara_app::SimClock::Fixed);
}

#[cfg(feature = "runtime")]
fn schedule_cut(world: &mut nara_ecs::World, target: nara_ecs::Entity, clock: nara_app::SimClock) {
    use nara_animation::timeline::{
        CameraCutMarker, TimelineAsset, TimelinePlayer, TimelineTarget, TimelineTrack,
    };

    let timeline = TimelineAsset::new(
        1.0,
        vec![TimelineTrack::CameraCut {
            markers: vec![CameraCutMarker {
                time_secs: 0.01,
                camera: TimelineTarget::SelfEntity,
                blend_secs: 0.0,
            }],
        }],
    )
    .unwrap();
    let mut player = TimelinePlayer::new(nara_asset::add_asset(world, timeline).unwrap());
    player.clock = clock;
    world.entity_mut(target).insert(player);
}

#[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
#[test]
fn enabled_camera_schemas_form_a_valid_catalog() {
    let schemas = nara_camera_rig::builtin_camera_rig_schemas().unwrap();
    let ids: Vec<_> = schemas.iter().map(|schema| schema.id().as_str()).collect();
    let mut expected: Vec<&str> = Vec::new();
    expected.extend([
        "nara.CameraBrain",
        "nara.VirtualCamera",
        "nara.CameraFollow",
        "nara.CameraFraming",
        "nara.CameraShake",
        "nara.CameraConfiner",
        "nara.AtmosphereVolume",
    ]);
    #[cfg(feature = "schema-3d")]
    expected.extend([
        "nara.FlyCamera3d",
        "nara.OrbitCamera3d",
        "nara.SpringArm3d",
        "nara.CameraLens",
        "nara.TelephotoRig",
    ]);
    assert_eq!(ids, expected);
    nara_reflect::ComponentSchemaCatalog::from_components(schemas).unwrap();
}

#[cfg(all(feature = "runtime", not(any(feature = "2d", feature = "3d"))))]
#[test]
fn fixed_batch_directs_pbr_immediately_and_flat_at_the_display_boundary() {
    use nara_animation::{AnimationPlugin, timeline::TimelinePlugin};
    use nara_camera_rig::{CameraBrain, CameraRigPlugin, VirtualCamera};
    use nara_render_data::Camera;
    use std::time::Duration;
    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_input::InputPlugin,
        nara_scene::spatial::SpatialPlugin,
        nara_render_frame::RenderPlugin::default(),
        CameraRigPlugin,
        AnimationPlugin,
        TimelinePlugin,
    ))
    .unwrap();
    let w = app.world_mut().unwrap();
    let mut camera = Camera::flat_2d();
    camera.viewport = nara_core::ViewportRect::new(0, 0, 64, 64);
    let flat = w.spawn((camera, CameraBrain::default())).id();
    let pbr = w.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    let preferred = w
        .spawn(VirtualCamera {
            priority: 1,
            ..Default::default()
        })
        .id();
    let other = w
        .spawn(VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        })
        .id();
    let flat_cut = w.spawn(VirtualCamera::default()).id();
    let pbr_cut = w.spawn(VirtualCamera::pbr_3d()).id();
    cut_to_self(w, flat_cut);
    cut_to_self(w, pbr_cut);
    let active = |app: &nara_app::App, e| app.world().get::<CameraBrain>(e).unwrap().active();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(active(&app, flat), Some(preferred));
    assert_eq!(active(&app, pbr), Some(other));
    batch_fixed_camera_cut(&mut app);
    assert_eq!(active(&app, pbr), Some(pbr_cut));
    assert_eq!(active(&app, flat), Some(preferred));
    app.update_display_boundary(true).unwrap();
    assert_eq!(active(&app, flat), Some(flat_cut));
    assert_eq!(active(&app, pbr), Some(pbr_cut));
}
