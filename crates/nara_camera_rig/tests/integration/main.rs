#[cfg(feature = "2d")]
mod camera_rig;
#[cfg(feature = "3d")]
mod camera_vcam_shake;
#[cfg(all(feature = "2d", feature = "3d"))]
mod viewport_input;

#[cfg(any(feature = "2d", feature = "3d"))]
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

#[cfg(any(feature = "2d", feature = "3d"))]
fn cut_to_self(world: &mut nara_ecs::World, target: nara_ecs::Entity) {
    schedule_cut(world, target, nara_app::SimClock::Fixed);
}

#[cfg(any(feature = "2d", feature = "3d"))]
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
    #[cfg(feature = "schema-2d")]
    expected.extend([
        "nara.CameraBounds2d",
        "nara.CameraFraming2d",
        "nara.CameraRig2d",
        "nara.CameraShake2d",
        "nara.CameraBrain2d",
        "nara.VirtualCamera2d",
    ]);
    #[cfg(feature = "schema-3d")]
    expected.extend([
        "nara.FlyCamera3d",
        "nara.OrbitCamera3d",
        "nara.SpringArm3d",
        "nara.CameraShake3d",
        "nara.CameraBrain3d",
        "nara.VirtualCamera3d",
        "nara.CameraLens3d",
    ]);
    assert_eq!(ids, expected);
    nara_reflect::ComponentSchemaCatalog::from_components(schemas).unwrap();
}
