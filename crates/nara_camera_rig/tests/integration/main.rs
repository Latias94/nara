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
fn cut_to_self(world: &mut nara_ecs::World, target: nara_ecs::Entity) {
    use nara_animation::timeline::{
        CameraCutMarker, TimelineAsset, TimelinePlayer, TimelineTarget, TimelineTrack,
    };
    use nara_app::SimClock;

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
    player.clock = SimClock::Fixed;
    world.entity_mut(target).insert(player);
}
