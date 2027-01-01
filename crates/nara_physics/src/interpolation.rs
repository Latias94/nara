use crate::PhysicsInterpolation;
use nara_ecs::{Entity, EntityHashSet};

/// Check the committed interpolation work list after decoding the active body table.
/// Equal samples are legal for listed movers after a soft correction or origin rounding.
pub fn validate_moving_bodies(
    moving: &[Entity],
    tick: u64,
    active: impl Iterator<Item = (Entity, u64, bool)>,
) -> bool {
    let mut listed: EntityHashSet = moving.iter().copied().collect();
    if listed.len() != moving.len() {
        return false;
    }
    for (entity, pose_tick, required) in active {
        let present = listed.remove(&entity);
        if (present && pose_tick != tick) || (required && !present) {
            return false;
        }
    }
    listed.is_empty()
}

/// Consume the insertion or teleport snap exactly once. Return whether there is motion to sample.
pub fn commit_pose<P: Copy + PartialEq>(
    previous: &mut P,
    current: &mut P,
    snap: &mut bool,
    pose: P,
) -> bool {
    *previous = if std::mem::take(snap) { pose } else { *current };
    *current = pose;
    *previous != pose
}

/// Fixed time uses Duration. Only the fractional render step can be invalid here.
/// None selects the exact current pose, avoiding a round trip through rotation math.
#[must_use]
pub fn interpolation_weight(
    mode: PhysicsInterpolation,
    alpha: f32,
    sample_tick: u64,
    tick: u64,
) -> Option<f32> {
    if sample_tick != tick || !alpha.is_finite() {
        return None;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    match mode {
        PhysicsInterpolation::None => None,
        PhysicsInterpolation::Interpolate => Some(alpha),
        PhysicsInterpolation::Extrapolate => Some(1.0 + alpha),
    }
}

/// Merge dirty bodies with both island generations so a newly sleeping body writes back once.
pub fn collect_writeback_candidates<K: Ord>(
    dirty: &mut Vec<Entity>,
    awake: &mut Vec<Entity>,
    active: impl Iterator<Item = Entity>,
    kinematics: &EntityHashSet,
    order: impl Fn(Entity) -> K,
) {
    dirty.append(awake);
    awake.extend(active);
    dirty.extend(awake.iter().copied());
    dirty.extend(kinematics.iter().copied());
    dirty.sort_unstable_by_key(|&entity| (order(entity), entity));
    dirty.dedup();
}

#[test]
fn snap_consumes_one_step_and_stale_or_invalid_samples_use_current_pose() {
    use PhysicsInterpolation::{Extrapolate, Interpolate};

    let (mut previous, mut current, mut snap) = (0, 1, true);
    assert!(!commit_pose(&mut previous, &mut current, &mut snap, 42));
    assert_eq!((previous, current), (42, 42));
    assert!(commit_pose(&mut previous, &mut current, &mut snap, 43));
    assert_eq!((previous, current), (42, 43));
    assert_eq!(interpolation_weight(Interpolate, -0.5, 2, 2), Some(0.0));
    assert_eq!(interpolation_weight(Interpolate, 1.5, 2, 2), Some(1.0));
    assert_eq!(interpolation_weight(Extrapolate, 1.5, 2, 2), Some(2.0));
    assert_eq!(interpolation_weight(Interpolate, f32::NAN, 2, 2), None);
    assert_eq!(interpolation_weight(Interpolate, 0.5, 2, 3), None);
}

#[test]
fn writeback_coalesces_dirty_and_awake_bodies_and_expires_sleepers() {
    let mut world = nara_ecs::World::new();
    let mut ids: [Entity; 3] = std::array::from_fn(|_| world.spawn_empty().id());
    ids.sort_unstable();
    let [sleeping, moving, driven] = ids;
    let mut awake = vec![sleeping, moving];
    let mut dirty = vec![driven, moving];
    let mut kinematics = EntityHashSet::default();
    kinematics.insert(driven);
    for expected in [&ids[..], &ids[1..]] {
        collect_writeback_candidates(
            &mut dirty,
            &mut awake,
            std::iter::once(moving),
            &kinematics,
            |id| id,
        );
        assert_eq!(dirty.as_slice(), expected);
        dirty.clear();
    }
}

#[test]
fn tied_writeback_keys_coalesce_nonadjacent_duplicates() {
    let mut world = nara_ecs::World::new();
    let [a, b] = std::array::from_fn(|_| world.spawn_empty().id());
    let mut dirty = vec![a, b, a];
    collect_writeback_candidates(
        &mut dirty,
        &mut Vec::new(),
        [b].into_iter(),
        &EntityHashSet::default(),
        |_| (),
    );
    assert_eq!(dirty, [a.min(b), a.max(b)]);
}
