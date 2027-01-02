use super::{
    ChainWork, Entity, Frame, History, SpringBone3d, Vec3, World,
    collider::{Bounds, resolve_external_colliders},
    contact::enforce_cone_and_contact,
    rig::{self, Anchor, PreparedRig},
    wind_volume::sample_precise,
};
use crate::{pose::space::EPS, skeletal_clip::nara_to_afterpose_transform};
use afterpose::{
    NoopDebugSink,
    spring_bone::{ExternalForceInput, step_spring_bones},
};
use nara_app::SpatialDiscontinuity;
use nara_core::{Affine3A, Quat};
use nara_scene::spatial::{ChildOf, Transform};
use std::f32::consts::PI;

pub(super) fn simulate(
    world: &World,
    owner: Entity,
    spring: &SpringBone3d,
    frame: Frame<'_>,
    history: &mut History,
    work: &mut ChainWork,
) -> Option<()> {
    let PreparedRig {
        cached,
        parent_a,
        position,
        absolute_position,
        origin_exempt,
        max_chain_reach,
    } = rig::prepare(world, owner, spring, history, work)?;
    let root = work.joints[0];
    let link_count = work.offsets.len();
    let generation = world
        .get_resource::<nara_app::FixedRestoreGeneration>()
        .map_or(0, |g| g.get());
    let restoring = cached.anchor.is_some() && generation != cached.restore_generation;
    cached.restore_generation = generation;

    // Check teleport / parent change / SpatialDiscontinuity.
    let anchor = Anchor {
        parent: world.get::<ChildOf>(root).map(ChildOf::parent),
        generation: work
            .path
            .iter()
            .filter_map(|&entity| world.get::<SpatialDiscontinuity>(entity))
            .fold(0, |stamp, marker| stamp.wrapping_add(marker.generation())),
        position: absolute_position,
    };
    let threshold = spring.teleport_distance.max(0.0);
    let frame_shift = cached.anchor.map_or(Vec3::ZERO, |previous| {
        let [x, y, z] = previous.position;
        Vec3::new(
            (x - absolute_position[0]) as f32,
            (y - absolute_position[1]) as f32,
            (z - absolute_position[2]) as f32,
        )
    });
    let teleported = !restoring
        && cached.anchor.is_some_and(|previous| {
            previous.parent != anchor.parent
                || previous.generation != anchor.generation
                || !frame_shift.is_finite()
                || !frame_shift.length().is_finite()
                || frame_shift.length() > threshold
                || cached.last_targets.len() != work.targets.len()
                || cached
                    .last_targets
                    .iter()
                    .zip(&work.targets)
                    .any(|(&prev_t, &cur_t)| (prev_t + frame_shift).distance(cur_t) > threshold)
        });
    let first_frame = cached.anchor.is_none();
    if teleported {
        cached.state.reset();
    } else if !restoring && !first_frame && frame_shift != Vec3::ZERO {
        // Translate particle history into the new anchor-relative origin preserving world inertia.
        cached.state.shift_origin(&cached.config, frame_shift);
    }
    cached.anchor = Some(anchor);
    cached.last_targets.clear();
    cached.last_targets.extend_from_slice(&work.targets);

    // Populate `cached.pose` with animated locals (including any intermediate relays) in
    // anchor-relative frame (zero alloc!).
    cached.pose.reset_from_fn(parent_a, |id| {
        nara_to_afterpose_transform(work.skeleton_bones[id.index()].1)
    });
    cached.pose.refresh_all(&cached.skeleton);
    if restoring {
        // Both poses and both particle samples are anchor-relative. Full compensation
        // transports between those frames directly, even across very large corrections.
        cached.state.compensate_rollback_shift(
            &cached.skeleton,
            &cached.config,
            &cached.predicted,
            &cached.pose,
            1.0,
        );
    }
    // The display solve mutates pose. Retain its unsolved input for the next restore.
    cached.predicted.copy_from(&cached.pose);

    // Broadphase collider filtering (reuses work.colliders buffer, ZERO heap allocation!).
    work.colliders.clear();
    if spring.colliders.is_empty() {
        if !frame.colliders.is_empty() {
            let reach = Bounds::chain(position, max_chain_reach * 2.0, spring.radius);
            for &(_, c) in frame.colliders {
                if !max_chain_reach.is_finite() || reach.intersects(c.bounds) {
                    work.colliders.push(c.to_external(position));
                }
            }
        }
    } else {
        for collider_ref in &spring.colliders {
            if let Some(target_e) = collider_ref.resolve(world, owner)
                && let Some(&idx) = frame.collider_index.get(&target_e)
            {
                work.colliders
                    .push(frame.colliders[idx].1.to_external(position));
            }
        }
    }

    let constant_wind = if spring.wind_sensitivity > 0.0 {
        let sampled = sample_precise(
            frame.wind.as_ref(),
            frame
                .volumes
                .iter()
                .filter_map(|(_, exempt, v)| (*exempt == origin_exempt).then_some(v)),
            position,
            absolute_position,
            frame.time,
        ) * spring.wind_sensitivity;
        if sampled.is_finite() {
            sampled
        } else {
            Vec3::ZERO
        }
    } else {
        Vec3::ZERO
    };

    let forces = ExternalForceInput {
        constant_wind,
        external_colliders: &work.colliders,
        ..Default::default()
    };
    // Afterpose seeds fresh state itself. A zero-time contact solve here would
    // replace the animated cone axes with the already deflected pose.
    let step_dt = if teleported { 0.0 } else { frame.dt.max(0.0) };
    step_spring_bones(
        &cached.skeleton,
        &mut cached.pose,
        &cached.config,
        &mut cached.state,
        &forces,
        step_dt,
        &mut NoopDebugSink,
    );

    // Pre-resolve active colliders once per chain into `work.resolved_colliders` (zero alloc
    // in steady state) using `afterpose`'s exact scale and oblique plane math.
    resolve_external_colliders(&work.colliders, &mut work.resolved_colliders);

    // The native solver owns joint projection. Check the final ECS affine because relay
    // transforms may differ from the projected parent. A feasible direction is unchanged.
    // Nara collides endpoints only, so never apply a second rod/pivot correction.
    work.rotations.clear();
    let max_angle = spring.max_angle.clamp(0.0, PI);
    let hit_radius = spring.radius.max(0.0);
    let mut link_parent = parent_a;
    for idx in 0..link_count {
        let bone_id = cached.joint_bone_ids[idx];
        let mut rot = cached.pose.local(bone_id).rotation.normalize();
        let local = work.locals[idx];
        let joint_pivot = link_parent * Affine3A::from_translation(local.translation);
        let scaled = local.scale * work.offsets[idx];
        let seg_len = scaled.length();
        if seg_len > EPS && (max_angle < PI - 1e-4 || !work.resolved_colliders.is_empty()) {
            let rest_dir = (local.orientation() * scaled) / seg_len;
            let solved_dir = (rot * scaled) / seg_len;
            let refined = enforce_cone_and_contact(
                solved_dir,
                rest_dir,
                max_angle,
                joint_pivot,
                seg_len,
                hit_radius,
                &work.resolved_colliders,
            );
            if (refined - solved_dir).length_squared() > 1e-12 {
                let arc = Quat::from_rotation_arc(solved_dir, refined);
                let mapped = arc * solved_dir;
                let cross = mapped.cross(refined);
                let residual =
                    Quat::from_xyzw(cross.x, cross.y, cross.z, 1.0 + mapped.dot(refined))
                        .normalize();
                rot = (residual * arc * rot).normalize();
            }
        }
        if !rot.is_finite() {
            return None;
        }
        let solved_local = Transform {
            translation: local.translation,
            rotation: rot,
            scale: local.scale,
        };
        link_parent = link_parent * solved_local.affine() * work.relays[idx];
        work.rotations.push(rot);
    }
    Some(())
}
