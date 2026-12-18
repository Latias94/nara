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
