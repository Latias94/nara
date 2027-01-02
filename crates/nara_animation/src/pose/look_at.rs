use super::space::{dvec3, smoothstep_f64};
use super::*;
use afterpose::{
    BoneAxis, BoneId, CoordSystem, Pose, Radians, SkeletonBuilder, Transform as AfterTransform,
    angular_limit::{AngularVelocityConfig, AngularVelocityState, step_angular_velocity_limit},
    ik::{LookAtConfig, LookAtState, apply_look_at},
};
use nara_app::VirtualTime;
use nara_core::Mat3;
use std::f32::consts::{FRAC_PI_2, PI};

macro_rules! dquat_rot_x {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.x = s;
        q.w = c;
        q
    }};
}

macro_rules! dquat_rot_y {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.y = s;
        q.w = c;
        q
    }};
}

macro_rules! dquat_rot_z {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.z = s;
        q.w = c;
        q
    }};
}

pub(super) struct ReferencePose {
    pub(super) path: Vec<Entity>,
    basis: [Vec3; 2],
    limits: [f32; 2],
    orientation: Quat,
    vel_state: AngularVelocityState,
    aligned: Option<(Quat, afterpose::Skeleton, Pose)>,
    point_path: Vec<Entity>,
    heading: f64,
    previous: Option<Quat>,
}

impl ReferencePose {
    fn new(path: Vec<Entity>, orientation: Quat, solver: &LookAtIk3d) -> Self {
        let mut b = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        b.add_bone(None, AfterTransform::from_rotation(orientation));
        let (sk, _) = b.build().expect("single-bone look-at skeleton");
        Self {
            path,
            basis: [solver.forward_axis, solver.up_axis],
            limits: [solver.max_yaw_rad, solver.max_pitch_rad],
            orientation,
            vel_state: AngularVelocityState::new(&sk),
            aligned: None,
            point_path: Vec::new(),
            heading: 0.0,
            previous: None,
        }
    }

    pub(super) fn reset_damping(&mut self) {
        self.vel_state.reset();
        self.heading = 0.0;
        self.previous = None;
    }
}

pub(super) fn capture_references(world: &mut World, state: &mut PoseState) {
    if crate::drain_removed(world, &mut state.removed_look_at, |entity| {
        state.look_at.remove(&entity);
    }) {
        state.look_at.clear();
    }
    state.look_at.retain(|&entity, _| {
        world.get::<Disabled>(entity).is_none()
            && world.get::<LookAtIk3d>(entity).is_some()
            && world.get::<Transform>(entity).is_some()
    });
    let mut path = Vec::new();
    for (entity, solver, local) in world
        .query::<(Entity, &LookAtIk3d, &Transform)>()
        .iter(world)
    {
        if !local.rotation.is_finite() || !hierarchy_into(world, entity, &mut path) {
            state.look_at.remove(&entity);
            continue;
        }
        if let Some(reference) = state.look_at.get_mut(&entity)
            && reference.path == path
        {
            let basis = [solver.forward_axis, solver.up_axis];
            let limits = [solver.max_yaw_rad, solver.max_pitch_rad];
            if reference.basis != basis || reference.limits != limits {
                reference.reset_damping();
                reference.basis = basis;
                reference.limits = limits;
            }
        } else {
            state.look_at.insert(
                entity,
                ReferencePose::new(path.clone(), local.orientation(), solver),
            );
        }
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    entity: Entity,
    target_entity: Option<Entity>,
) -> Result<(), BevyError> {
    let Some(&solver) = world.get::<LookAtIk3d>(entity) else {
        return Ok(());
    };
    let Some(reference) = state.look_at.get_mut(&entity) else {
        return Ok(());
    };
    let Some((base, rotation)) = solve_one(world, entity, &solver, target_entity, reference) else {
        reference.reset_damping();
        return Ok(());
    };
    state.remember_rotation(entity, base, rotation);
    if base != rotation {
        set_rotation(world, entity, rotation);
        propagate_pose(world, state, entity)?;
    }
    Ok(())
}

fn solve_one(
    world: &World,
    entity: Entity,
    solver: &LookAtIk3d,
    target_entity: Option<Entity>,
    reference: &mut ReferencePose,
) -> Option<(Quat, Quat)> {
    let (local, _) = joint(world, entity)?;
    let parent = parent_affine_in_slice(world, &reference.path[1..])?;
    if !socket::invertible(parent)
        || !solver.max_yaw_rad.is_finite()
        || !solver.max_pitch_rad.is_finite()
        || !solver.weight.is_finite()
        || !solver.forward_axis.is_finite()
        || !solver.up_axis.is_finite()
    {
        return None;
    }
    let path = &mut reference.point_path;
    let origin = socket::precise_point(world, entity, Vec3::ZERO, path)?;
    let target_pt = match target_entity {
        Some(target) => {
            world.get::<GlobalTransform>(target)?;
            socket::precise_point(world, target, solver.target_offset, path)?
        }
        None => solver.target.as_dvec3().to_array(),
    };
    let delta_ws = dvec3!(
        target_pt[0] - origin[0],
        target_pt[1] - origin[1],
        target_pt[2] - origin[2]
    );
    if !delta_ws.is_finite() || delta_ws.length() < 1e-5 {
        return None;
    }

    // Build orthonormal basis in bone-local frame (accounting for non-uniform local scale).
    let fwd = (solver.forward_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
    let up_hint = (solver.up_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
    let right = fwd.cross(up_hint);
    if right.length_squared() < 1e-12 {
        return None;
    }
    let right = right.normalize();
    let up = right.cross(fwd).normalize();
    // Basis quaternion mapping canonical (X=right, Y=up, -Z=fwd) -> bone-local frame.
    let basis_quat = Quat::from_mat3(&Mat3::from_cols(
        right.as_vec3(),
        up.as_vec3(),
        (-fwd).as_vec3(),
    ))
    .normalize();

    // Pull target direction into parent space in f64 (eliminating parent scale/shear and
    // preserving sub-ULP directions at 16_777_216.0).
    let dir_parent = parent
        .as_daffine3()
        .inverse()
        .transform_vector3(delta_ws)
        .try_normalize()?;

    // Check zenith/nadir proximity in reference basis to smoothly carry heading across poles.
    let ref_basis = (reference.orientation * basis_quat).as_dquat().normalize();
    let dir_ref = ref_basis.conjugate() * dir_parent;
    let lateral = dir_ref.x;
    let forward_comp = -dir_ref.z;
    let horizontal = lateral.hypot(forward_comp);
    let yaw_limit = f64::from(solver.max_yaw_rad.clamp(0.0, PI));
    let pitch_limit = f64::from(solver.max_pitch_rad.clamp(0.0, FRAC_PI_2));

    let raw_yaw = lateral.atan2(forward_comp);
    let clamped_target_yaw = raw_yaw.clamp(-yaw_limit, yaw_limit);
    let prev_yaw = reference.heading.clamp(-yaw_limit, yaw_limit);
    let confidence = smoothstep_f64((horizontal - 1e-5) / (1e-3 - 1e-5));
    let smooth_yaw = prev_yaw + (clamped_target_yaw - prev_yaw) * confidence;
    let next_heading = if confidence == 1.0 {
        clamped_target_yaw
    } else {
        prev_yaw
    };

    // Construct the target direction in parent space after pole-heading smoothing so
    // afterpose::ik::apply_look_at evaluates with exact yaw/pitch clamping & rest-hemisphere slerp.
    let effective_dir_parent = if confidence < 1.0 {
        let pitch = dir_ref.y.atan2(horizontal);
        let (sy, cy) = smooth_yaw.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let smoothed_ref = dvec3!(cp * sy, sp, -cp * cy);
        (ref_basis * smoothed_ref).as_vec3()
    } else {
        dir_parent.as_vec3()
    };

    // A scale change can rotate the aligned rest basis even on an unchanged rig.
    let rest_aligned = (reference.orientation * basis_quat).normalize();
    if reference
        .aligned
        .as_ref()
        .is_none_or(|(rest, ..)| *rest != rest_aligned)
    {
        let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        builder.add_bone(None, AfterTransform::from_rotation(rest_aligned));
        let (skeleton, _) = builder.build().ok()?;
        let pose = Pose::from_rest(&skeleton);
        reference.aligned = Some((rest_aligned, skeleton, pose));
    }
    let (_, skeleton, pose) = reference.aligned.as_mut()?;
    let base_aligned = (local.orientation() * basis_quat).normalize();
    pose.set_local_rotation(skeleton, BoneId(0), base_aligned);

    let cfg = LookAtConfig {
        bone: BoneId(0),
        forward_axis: BoneAxis::NegZ,
        primary_axis: BoneAxis::PosY,
        origin_offset: Vec3::ZERO,
        primary_pos: Radians(yaw_limit as f32),
        primary_neg: Radians(yaw_limit as f32),
        secondary_pos: Radians(pitch_limit as f32),
        secondary_neg: Radians(pitch_limit as f32),
        damp_threshold: 1.0,
        transition_duration: 0.0,
        weight: solver.weight.clamp(0.0, 1.0),
    };

    // Evaluate afterpose Look-At. Note afterpose's yaw convention uses side = cross(u, f) = -X,
    // which has the opposite sign from lateral (+X) heading.
    let mut eval_state = LookAtState {
        previous_yaw: Radians(-(next_heading as f32)),
        initialized: reference.previous.is_some(),
        ..LookAtState::default()
    };
    if !apply_look_at(
        skeleton,
        pose,
        &cfg,
        &mut eval_state,
        effective_dir_parent,
        0.0,
    ) {
        return None;
    }

    let mut solved_aligned = pose.local(BoneId(0)).rotation.normalize();

    // Apply optional angular speed limit using afterpose::angular_limit::step_angular_velocity_limit,
    // routing around the forbidden rear seam through 0 yaw when yaw limits prevent crossing +/-PI.
    if let Some(speed) = solver.max_angular_speed_rad_per_sec {
        if !speed.is_finite() {
            return None;
        }
        let dt = world
            .get_resource::<VirtualTime>()
            .map_or(0.0, |time| time.delta.as_secs_f32());
        let prev_aligned = reference
            .previous
            .map_or(base_aligned, |q| (q * basis_quat).normalize());

        // Measure yaw of prev_aligned and solved_aligned in the reference basis.
        let measure_ypr = |q_aligned: Quat| -> (f64, f64, f64) {
            let rel = ref_basis.conjugate() * q_aligned.as_dquat().normalize();
            let aim = rel * Vec3::NEG_Z.as_dvec3();
            let h = aim.x.hypot(-aim.z);
            let y = if h < 1e-6 {
                next_heading
            } else {
                aim.x.atan2(-aim.z)
            };
            let p = aim.y.atan2(h);
            let no_roll = (dquat_rot_y!(-y) * dquat_rot_x!(p)).normalize();
            let twist = no_roll.conjugate() * rel;
            let r = 2.0 * (-twist.z).atan2(twist.w);
            let pi = std::f64::consts::PI;
            let r = (r + pi).rem_euclid(std::f64::consts::TAU) - pi;
            (y, p, r)
        };

        let (py, pp, pr) = measure_ypr(prev_aligned);
        let (ty, tp, tr) = measure_ypr(solved_aligned);
        let dy = ty - py;
        if yaw_limit < std::f64::consts::PI - 1e-5 && dy.abs() > std::f64::consts::PI - 1e-4 {
            // Step strictly inside [-yaw_limit, +yaw_limit] instead of crossing the rear seam.
            let dp = tp - pp;
            let pi = std::f64::consts::PI;
            let dr = (tr - pr + pi).rem_euclid(std::f64::consts::TAU) - pi;
            let travel = dy.hypot(dp) + dr.abs();
            let limit = f64::from(speed.max(0.0)) * f64::from(dt.max(0.0));
            if travel > limit {
                let frac = limit / travel;
                let ny = py + dy * frac;
                let np = pp + dp * frac;
                let nr = pr + dr * frac;
                solved_aligned =
                    (ref_basis * dquat_rot_y!(-ny) * dquat_rot_x!(np) * dquat_rot_z!(-nr))
                        .normalize()
                        .as_quat();
            }
        } else if dt <= 0.0 {
            solved_aligned = prev_aligned;
        } else {
            // The last displayed rotation is authoritative, including after an
            // unlimited or seam-crossing frame. Use the limiter only as scratch.
            reference.vel_state.reset();
            pose.set_local_rotation(skeleton, BoneId(0), prev_aligned);
            step_angular_velocity_limit(
                skeleton,
                pose,
                &AngularVelocityConfig::default(),
                &mut reference.vel_state,
                0.0,
            );
            pose.set_local_rotation(skeleton, BoneId(0), solved_aligned);
            let vel_cfg = AngularVelocityConfig {
                max_angular_velocity: speed.max(0.0),
                ..Default::default()
            };
            step_angular_velocity_limit(
                skeleton,
                pose,
                &vel_cfg,
                &mut reference.vel_state,
                dt.max(0.0),
            );
            solved_aligned = pose.local(BoneId(0)).rotation.normalize();
        }
    }

    let final_rot = (solved_aligned * basis_quat.conjugate()).normalize();
    if !final_rot.is_finite() {
        return None;
    }
    reference.previous = Some(final_rot);
    reference.heading = next_heading;
    Some((local.rotation, final_rot))
}
