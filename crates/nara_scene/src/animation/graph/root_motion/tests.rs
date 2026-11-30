use std::f32::consts::FRAC_1_SQRT_2;

use bevy_ecs::world::World;
use nara_reflect::ComponentTypeId;

use super::*;
use crate::animation::{Easing, PropertyKeyframe};

const DURATION: Duration = Duration::from_secs(1);
const QUARTER_TURN: Quat = Quat::from_xyzw(0.0, FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2);

fn track(
    field: &str,
    start: KeyframeValue,
    end: KeyframeValue,
    duration: Duration,
) -> PropertyTrack {
    PropertyTrack::new(
        None,
        ComponentTypeId::new("nara.Transform3d"),
        field.parse().unwrap(),
        vec![
            PropertyKeyframe::new(Duration::ZERO, start, Easing::Linear),
            PropertyKeyframe::new(duration, end, Easing::Linear),
        ],
    )
    .unwrap()
}

fn turning_tracks() -> (PropertyTrack, PropertyTrack) {
    let position = Vec3::new(4.0, -1.0, 3.0);
    let orientation = Quat::from_rotation_x(0.6);
    (
        track(
            "translation",
            KeyframeValue::Vec3(position),
            KeyframeValue::Vec3(position + orientation * (2.0 * Vec3::Z)),
            DURATION,
        ),
        track(
            "rotation",
            KeyframeValue::Quat(orientation),
            KeyframeValue::Quat(orientation * QUARTER_TURN),
            DURATION,
        ),
    )
}

fn assert_delta(actual: RootMotionDelta, expected: RootMotionDelta) {
    const EPSILON: f32 = 1e-5;
    assert!(
        actual
            .translation
            .abs_diff_eq(expected.translation, EPSILON),
        "translation: expected {:?}, got {:?}",
        expected.translation,
        actual.translation,
    );
    assert!(actual.rotation.is_normalized());
    assert!(
        actual.rotation.abs_diff_eq(expected.rotation, EPSILON)
            || actual.rotation.abs_diff_eq(-expected.rotation, EPSILON),
        "rotation: expected {:?}, got {:?}",
        expected.rotation,
        actual.rotation,
    );
}

#[test]
fn take_delta_resets_the_latest_tick_without_changing_the_root() {
    let root = "2f0d71c7-14fc-4ed4-b48b-1c61bba8b97f".parse().unwrap();
    let mut world = World::new();
    let entity = world.spawn(RootMotion3d::new(Some(root))).id();
    let mut motion = world.get_mut::<RootMotion3d>(entity).unwrap();
    assert_eq!(RootMotion3d::default().root(), None);
    assert_eq!(motion.delta(), RootMotionDelta::IDENTITY);
    let delta = RootMotionDelta {
        translation: Vec3::Y,
        rotation: QUARTER_TURN,
    };
    motion.set_delta(delta);
    let latest = RootMotionDelta {
        translation: Vec3::X,
        ..delta
    };
    motion.set_delta(latest);
    assert_eq!(motion.delta(), latest);
    assert_eq!(motion.take_delta(), latest);
    assert_eq!(motion.take_delta(), RootMotionDelta::IDENTITY);
    assert_eq!(motion.root(), Some(root));
}

#[test]
fn loop_conserves_turning_motion_across_partitions_and_in_reverse() {
    let (translation, rotation) = turning_tracks();
    let tracks = (Some(&translation), Some(&rotation));
    let delta = |before, after| {
        sample_delta(
            tracks,
            DURATION,
            PropertyPlaybackMode::Loop,
            Duration::from_millis(before),
            Duration::from_millis(after),
        )
        .unwrap()
    };
    let cycle = RootMotionDelta {
        translation: 2.0 * Vec3::Z,
        rotation: QUARTER_TURN,
    };
    assert_delta(delta(0, 1_000), cycle);
    let two_cycles = RootMotionDelta {
        translation: Vec3::new(2.0, 0.0, 2.0),
        rotation: Quat::from_xyzw(0.0, 1.0, 0.0, 0.0),
    };
    assert_delta(cycle.then(cycle), two_cycles);
    assert_delta(delta(0, 2_000), two_cycles);

    let cuts = [160, 750, 1_000, 1_610, 2_000, 2_999, 3_000, 3_600];
    let partitioned = cuts
        .windows(2)
        .fold(RootMotionDelta::IDENTITY, |total, cut| {
            total.then(delta(cut[0], cut[1]))
        });
    let whole = delta(160, 3_600);
    assert_delta(whole, partitioned);
    assert_delta(whole.then(delta(3_600, 160)), RootMotionDelta::IDENTITY);
}

#[test]
fn once_clamps_and_ping_pong_retraces_the_turning_path() {
    let (translation, rotation) = turning_tracks();
    let tracks = (Some(&translation), Some(&rotation));
    let delta = |mode, before, after| {
        sample_delta(
            tracks,
            DURATION,
            mode,
            Duration::from_millis(before),
            Duration::from_millis(after),
        )
        .unwrap()
    };
    let once = PropertyPlaybackMode::Once;
    let outbound = delta(once, 250, 1_000);
    assert_eq!(delta(once, 250, 5_000), outbound);
    assert_eq!(delta(once, 1_000, 5_000), RootMotionDelta::IDENTITY);

    let ping_pong = PropertyPlaybackMode::PingPong;
    assert_eq!(delta(ping_pong, 250, 1_000), outbound);
    assert_delta(
        outbound.then(delta(ping_pong, 1_000, 1_750)),
        RootMotionDelta::IDENTITY,
    );
    assert_eq!(delta(ping_pong, 250, 1_750), RootMotionDelta::IDENTITY);
    assert_eq!(delta(ping_pong, 250, 6_250), RootMotionDelta::IDENTITY);
}

#[test]
fn zero_time_and_missing_tracks_produce_identity() {
    let (translation, rotation) = turning_tracks();
    let tracks = (Some(&translation), Some(&rotation));
    let time = Duration::from_millis(400);
    let mode = PropertyPlaybackMode::Loop;
    let identity = Some(RootMotionDelta::IDENTITY);
    assert_eq!(sample_delta(tracks, DURATION, mode, time, time), identity);
    assert_eq!(
        sample_delta(tracks, Duration::ZERO, mode, time, Duration::MAX),
        identity,
    );
    assert_eq!(
        sample_delta((None, None), DURATION, mode, time, Duration::MAX),
        identity,
    );
}

#[test]
fn nanosecond_loops_support_the_full_elapsed_range() {
    let length = Duration::from_nanos(1);
    let translation = track(
        "translation",
        KeyframeValue::Vec3(Vec3::ZERO),
        KeyframeValue::Vec3(Vec3::X),
        length,
    );
    let rotation = track(
        "rotation",
        KeyframeValue::Quat(Quat::IDENTITY),
        KeyframeValue::Quat(QUARTER_TURN),
        length,
    );
    let loop_delta = |tracks, before, after| {
        sample_delta(tracks, length, PropertyPlaybackMode::Loop, before, after).unwrap()
    };
    let moving = (Some(&translation), None);
    assert_eq!(
        loop_delta(moving, Duration::MAX - length, Duration::MAX),
        RootMotionDelta {
            translation: Vec3::X,
            ..RootMotionDelta::IDENTITY
        },
    );
    assert_eq!(
        loop_delta(moving, Duration::ZERO, Duration::MAX).translation,
        Vec3::X * Duration::MAX.as_nanos() as f32,
    );
    // Four cycles return to the start. Duration::MAX leaves three additional turns.
    assert_delta(
        loop_delta(
            (Some(&translation), Some(&rotation)),
            Duration::ZERO,
            Duration::MAX,
        ),
        RootMotionDelta {
            translation: -Vec3::Z,
            rotation: QUARTER_TURN.conjugate(),
        },
    );
}

#[test]
fn rejects_wrong_value_kinds_and_overflow() {
    let enormous = track(
        "translation",
        KeyframeValue::Vec3(Vec3::ZERO),
        KeyframeValue::Vec3(Vec3::X * f32::MAX),
        DURATION,
    );
    assert_eq!(
        sample_delta(
            (None, Some(&enormous)),
            DURATION,
            PropertyPlaybackMode::Once,
            Duration::ZERO,
            Duration::ZERO,
        ),
        None,
    );
    assert_eq!(
        sample_delta(
            (Some(&enormous), None),
            DURATION,
            PropertyPlaybackMode::Loop,
            Duration::ZERO,
            2 * DURATION,
        ),
        None,
    );
}

#[test]
fn mirror_rotation_matches_reflection_of_the_local_basis() {
    let rotation =
        Quat::from_rotation_x(0.3) * Quat::from_rotation_y(0.7) * Quat::from_rotation_z(0.5);
    let reflect = |vector: Vec3| Vec3::new(-vector.x, vector.y, vector.z);
    let mirrored = mirror_rotation(rotation);
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        assert!((mirrored * axis).abs_diff_eq(reflect(rotation * reflect(axis)), 1e-6));
    }
    assert_eq!(mirror_rotation(mirrored), rotation);
}
