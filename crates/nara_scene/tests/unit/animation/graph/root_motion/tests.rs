use std::f32::consts::{FRAC_1_SQRT_2, PI};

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

fn sample_delta(
    tracks: RootTracks<'_>,
    duration: Duration,
    mode: PropertyPlaybackMode,
    before: Duration,
    after: Duration,
) -> Option<RootMotionDelta> {
    let context = RootMotionContext {
        root: Entity::PLACEHOLDER,
        root_is_owner: true,
        mode: RootMotionMode::Full3d,
        frame: ParentFrame::IDENTITY,
    };
    Some(
        context
            .sample(tracks, duration, mode, before, after, false)?
            .delta,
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
    assert_rotation(actual.rotation, expected.rotation);
}

fn assert_rotation(actual: Quat, expected: Quat) {
    const EPSILON: f32 = 1e-5;
    assert!(actual.is_normalized());
    assert!(
        actual.abs_diff_eq(expected, EPSILON) || actual.abs_diff_eq(-expected, EPSILON),
        "rotation: expected {expected:?}, got {actual:?}",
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

fn armature() -> (World, Entity, Entity) {
    let mut world = World::new();
    let scene = world.spawn(Transform3d::from_translation(Vec3::X)).id();
    let owner = world
        .spawn((
            Transform3d {
                translation: Vec3::splat(20.0),
                rotation: Quat::from_rotation_x(0.4),
                scale: Vec3::splat(8.0),
            },
            ChildOf(scene),
        ))
        .id();
    let armature = world
        .spawn((
            Transform3d {
                translation: Vec3::new(1.0, 2.0, 3.0),
                rotation: QUARTER_TURN,
                scale: Vec3::new(5.0, 6.0, 7.0),
            },
            ChildOf(owner),
        ))
        .id();
    let group = world.spawn(ChildOf(armature)).id();
    let parent = world
        .spawn((
            Transform3d {
                translation: Vec3::new(-3.0, 4.0, 5.0),
                rotation: Quat::from_xyzw(FRAC_1_SQRT_2, 0.0, 0.0, FRAC_1_SQRT_2),
                scale: Vec3::new(2.0, 3.0, 4.0),
            },
            ChildOf(group),
        ))
        .id();
    let root = world.spawn((Transform3d::IDENTITY, ChildOf(parent))).id();
    (world, owner, root)
}

#[test]
fn full_motion_transports_through_a_multilevel_armature_before_composing() {
    let (world, owner, root) = armature();
    let context = RootMotionContext::new(&world, owner, root, RootMotionMode::Full3d).unwrap();
    assert_eq!(context.root(), root);
    let translation = track(
        "translation",
        KeyframeValue::Vec3(Vec3::ZERO),
        KeyframeValue::Vec3(Vec3::new(1.0, 2.0, 3.0)),
        DURATION,
    );
    let rotation = track(
        "rotation",
        KeyframeValue::Quat(Quat::IDENTITY),
        KeyframeValue::Quat(Quat::from_xyzw(0.0, 0.0, FRAC_1_SQRT_2, FRAC_1_SQRT_2)),
        DURATION,
    );
    let tracks = (Some(&translation), Some(&rotation));
    for mirror in [false, true] {
        let sample = |before, after| {
            context
                .sample(
                    tracks,
                    DURATION,
                    PropertyPlaybackMode::Loop,
                    Duration::from_millis(before),
                    Duration::from_millis(after),
                    mirror,
                )
                .unwrap()
        };
        let cycle = sample(0, 1_000);
        let sign = if mirror { -1.0 } else { 1.0 };
        assert_delta(
            cycle.delta,
            RootMotionDelta {
                translation: Vec3::new(42.0, -72.0, -sign * 10.0),
                rotation: Quat::from_xyzw(0.0, -sign * FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2),
            },
        );
        assert!(cycle.residual_translation.is_none());
        assert!(cycle.residual_rotation.is_none());
        let whole = sample(210, 1_590).delta;
        let split = sample(210, 630)
            .delta
            .then(sample(630, 1_000).delta)
            .then(sample(1_000, 1_590).delta);
        assert_delta(whole, split);
    }
}

#[test]
fn planar_motion_extracts_horizontal_walk_and_yaw_while_retaining_bob_and_tilt() {
    let mut world = World::new();
    let owner = world.spawn(Transform3d::IDENTITY).id();
    let context =
        RootMotionContext::new(&world, owner, owner, RootMotionMode::PlanarXZAndYaw).unwrap();
    let settings = RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw);
    assert_eq!(settings.mode(), RootMotionMode::PlanarXZAndYaw);
    assert_eq!(RootMotion3d::default().mode(), RootMotionMode::Full3d);

    let start = Vec3::new(2.0, 3.0, 4.0);
    let end = Vec3::new(5.0, 8.0, -1.0);
    let initial_yaw = Quat::from_rotation_y(0.4);
    let final_yaw = Quat::from_rotation_y(1.2);
    let initial_tilt = Quat::from_rotation_x(0.5);
    let final_tilt = Quat::from_rotation_z(-0.3);
    let translation = track(
        "translation",
        KeyframeValue::Vec3(start),
        KeyframeValue::Vec3(end),
        DURATION,
    );
    let rotation = track(
        "rotation",
        KeyframeValue::Quat(initial_yaw * initial_tilt),
        KeyframeValue::Quat(final_yaw * final_tilt),
        DURATION,
    );
    let tracks = (Some(&translation), Some(&rotation));
    let sampled = context
        .sample(
            tracks,
            DURATION,
            PropertyPlaybackMode::Once,
            Duration::ZERO,
            DURATION,
            false,
        )
        .unwrap();
    assert_delta(
        sampled.delta,
        RootMotionDelta {
            translation: initial_yaw.conjugate() * Vec3::new(3.0, 0.0, -5.0),
            rotation: Quat::from_rotation_y(0.8),
        },
    );
    let (translation, reference_translation) = sampled.residual_translation.unwrap();
    let (rotation, reference_rotation) = sampled.residual_rotation.unwrap();
    assert_delta(
        RootMotionDelta {
            translation,
            rotation,
        },
        RootMotionDelta {
            translation: Vec3::new(start.x, end.y, start.z),
            rotation: final_tilt,
        },
    );
    assert_delta(
        RootMotionDelta {
            translation: reference_translation,
            rotation: reference_rotation,
        },
        RootMotionDelta {
            translation: start,
            rotation: initial_tilt,
        },
    );

    let sample = |mode, before, after| {
        context
            .sample(
                tracks,
                DURATION,
                mode,
                Duration::from_millis(before),
                Duration::from_millis(after),
                true,
            )
            .unwrap()
            .delta
    };
    let loop_mode = PropertyPlaybackMode::Loop;
    let whole = sample(loop_mode, 180, 2_370);
    let split = sample(loop_mode, 180, 750)
        .then(sample(loop_mode, 750, 1_200))
        .then(sample(loop_mode, 1_200, 2_370));
    assert_delta(whole, split);
    assert_delta(
        whole.then(sample(loop_mode, 2_370, 180)),
        RootMotionDelta::IDENTITY,
    );
    assert_eq!(whole.translation.y, 0.0);
    assert_eq!(whole.rotation.x, 0.0);
    assert_eq!(whole.rotation.z, 0.0);
    let ping_pong = PropertyPlaybackMode::PingPong;
    assert_delta(
        sample(ping_pong, 180, 1_000).then(sample(ping_pong, 1_000, 1_820)),
        RootMotionDelta::IDENTITY,
    );
    assert_eq!(sample(ping_pong, 180, 4_180), RootMotionDelta::IDENTITY);
}

#[test]
fn planar_rotation_samples_drop_clip_yaw_only_for_the_owner() {
    let mut world = World::new();
    let live_yaw = Quat::from_rotation_y(0.9);
    let owner_pose = Transform3d {
        rotation: live_yaw,
        ..Transform3d::IDENTITY
    };
    let owner = world.spawn(owner_pose).id();
    let child = world.spawn(ChildOf(owner)).id();
    let mapped_root = world.spawn_empty().id();
    let reference_tilt = Quat::from_rotation_x(0.5);
    let current_tilt = Quat::from_rotation_z(-0.3);
    let path = "rotation".parse().unwrap();

    for (start_yaw, end_yaw) in [(0.4, 1.2), (-0.9, -1.7)] {
        let start_yaw = Quat::from_rotation_y(start_yaw);
        let end_yaw = Quat::from_rotation_y(end_yaw);
        let rotation = track(
            "rotation",
            KeyframeValue::Quat(start_yaw * reference_tilt),
            KeyframeValue::Quat(end_yaw * current_tilt),
            DURATION,
        );
        let sample = |root| {
            RootMotionContext::new(&world, owner, root, RootMotionMode::PlanarXZAndYaw)
                .unwrap()
                .sample(
                    (None, Some(&rotation)),
                    DURATION,
                    PropertyPlaybackMode::Once,
                    Duration::ZERO,
                    DURATION,
                    false,
                )
                .unwrap()
                .residual_rotation
                .unwrap()
        };

        let (current, reference) = sample(owner);
        assert_rotation(current, current_tilt);
        assert_rotation(reference, reference_tilt);
        assert_eq!([current.y, reference.y], [0.0; 2]);

        let mut pose_rotation = KeyframeValue::Quat(current);
        preserve_owner_plane(&owner_pose, &path, &mut pose_rotation);
        let KeyframeValue::Quat(applied) = pose_rotation else {
            panic!("expected a quaternion rotation");
        };
        assert_rotation(applied, live_yaw * current_tilt);

        for root in [child, mapped_root] {
            let (current, reference) = sample(root);
            assert_rotation(current, start_yaw * current_tilt);
            assert_rotation(reference, start_yaw * reference_tilt);
        }
    }
}

#[test]
fn planar_armature_writes_owner_vertical_motion_back_to_the_driven_root_channel() {
    let (world, owner, root) = armature();
    let context =
        RootMotionContext::new(&world, owner, root, RootMotionMode::PlanarXZAndYaw).unwrap();
    let start = Vec3::new(4.0, -2.0, 3.0);
    let translation = track(
        "translation",
        KeyframeValue::Vec3(start),
        KeyframeValue::Vec3(start + Vec3::new(1.0, 2.0, 3.0)),
        DURATION,
    );
    let sampled = context
        .sample(
            (Some(&translation), None),
            DURATION,
            PropertyPlaybackMode::Once,
            Duration::ZERO,
            DURATION,
            false,
        )
        .unwrap();
    assert_delta(
        sampled.delta,
        RootMotionDelta {
            translation: Vec3::new(42.0, 0.0, -10.0),
            ..RootMotionDelta::IDENTITY
        },
    );
    let (value, reference) = sampled.residual_translation.unwrap();
    assert_eq!(reference, start);
    assert!(value.abs_diff_eq(start + 3.0 * Vec3::Z, 1e-5), "{value:?}");
    assert!(sampled.residual_rotation.is_none());
}

#[test]
fn upside_down_swing_has_no_yaw_and_keeps_the_authored_tilt() {
    let mut world = World::new();
    let root = world.spawn_empty().id();
    let context =
        RootMotionContext::new(&world, root, root, RootMotionMode::PlanarXZAndYaw).unwrap();
    for end in [Quat::from_rotation_x(PI), -Quat::from_rotation_x(PI)] {
        let track = track(
            "rotation",
            KeyframeValue::Quat(Quat::IDENTITY),
            KeyframeValue::Quat(end),
            DURATION,
        );
        let sampled = context
            .sample(
                (None, Some(&track)),
                DURATION,
                PropertyPlaybackMode::Once,
                Duration::ZERO,
                DURATION,
                false,
            )
            .unwrap();
        assert_delta(sampled.delta, RootMotionDelta::IDENTITY);
        assert!(sampled.residual_translation.is_none());
        let (rotation, reference) = sampled.residual_rotation.unwrap();
        assert_delta(
            RootMotionDelta {
                rotation,
                ..RootMotionDelta::IDENTITY
            },
            RootMotionDelta {
                rotation: end,
                ..RootMotionDelta::IDENTITY
            },
        );
        assert_eq!(reference, Quat::IDENTITY);
    }
}

#[test]
fn separate_mapped_rigs_keep_exact_full_clip_local_motion() {
    let mut world = World::new();
    let owner = world.spawn_empty().id();
    let armature = world
        .spawn(Transform3d {
            rotation: QUARTER_TURN,
            scale: Vec3::splat(3.0),
            ..Transform3d::IDENTITY
        })
        .id();
    let external_bone = world.spawn(ChildOf(armature)).id();
    let unparented_bone = world.spawn_empty().id();
    let (translation, rotation) = turning_tracks();
    let tracks = (Some(&translation), Some(&rotation));
    let playback = PropertyPlaybackMode::Loop;
    let after = Duration::from_millis(1_650);
    let from_clip = sample_delta(tracks, DURATION, playback, Duration::ZERO, after).unwrap();
    for root in [owner, external_bone, unparented_bone] {
        let context = RootMotionContext::new(&world, owner, root, RootMotionMode::Full3d).unwrap();
        for mirror in [false, true] {
            let sample = context
                .sample(tracks, DURATION, playback, Duration::ZERO, after, mirror)
                .unwrap();
            let expected = if mirror {
                mirror_pose(from_clip)
            } else {
                from_clip
            };
            assert_eq!(sample.delta, expected);
            assert!(sample.residual_translation.is_none());
            assert!(sample.residual_rotation.is_none());
        }
    }
}

#[test]
fn signed_scale_transports_an_axial_rotation_and_degenerate_chains_stay_fallible() {
    let mut world = World::new();
    let owner = world.spawn_empty().id();
    let group = world
        .spawn((
            ChildOf(owner),
            Transform3d {
                scale: Vec3::new(-2.0, 1.0, 1.0),
                ..Transform3d::IDENTITY
            },
        ))
        .id();
    let root = world.spawn(ChildOf(group)).id();
    let translation = track(
        "translation",
        KeyframeValue::Vec3(Vec3::ZERO),
        KeyframeValue::Vec3(Vec3::X + Vec3::Y),
        DURATION,
    );
    let rotation = track(
        "rotation",
        KeyframeValue::Quat(Quat::IDENTITY),
        KeyframeValue::Quat(QUARTER_TURN),
        DURATION,
    );
    let tracks = (Some(&translation), Some(&rotation));
    let sample = |world: &World, mode, tracks| {
        RootMotionContext::new(world, owner, root, mode)
            .unwrap()
            .sample(
                tracks,
                DURATION,
                PropertyPlaybackMode::Once,
                Duration::ZERO,
                DURATION,
                false,
            )
    };
    assert_delta(
        sample(&world, RootMotionMode::Full3d, tracks)
            .unwrap()
            .delta,
        RootMotionDelta {
            translation: Vec3::new(-2.0, 1.0, 0.0),
            rotation: QUARTER_TURN.conjugate(),
        },
    );

    world.get_mut::<Transform3d>(group).unwrap().scale.x = 0.0;
    let collapsed = sample(&world, RootMotionMode::Full3d, tracks).unwrap();
    assert_eq!(collapsed.delta.translation, Vec3::Y);
    let planar = RootMotionMode::PlanarXZAndYaw;
    assert!(sample(&world, planar, tracks).is_none());
    assert!(sample(&world, planar, (None, Some(&rotation))).is_some());

    world.get_mut::<Transform3d>(group).unwrap().rotation.x = f32::NAN;
    assert!(RootMotionContext::new(&world, owner, root, RootMotionMode::Full3d).is_none());

    world.entity_mut(group).insert(ChildOf(root));
    assert!(RootMotionContext::new(&world, owner, root, RootMotionMode::Full3d).is_none());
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
