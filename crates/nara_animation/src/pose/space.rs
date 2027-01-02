use super::{IkPole3d, socket};
use nara_core::Vec3;
use nara_ecs::{Entity, World};
use nara_scene::spatial::{GlobalTransform, Transform};

pub(super) const EPS: f32 = 1e-6;

macro_rules! dvec3 {
    ($x:expr, $y:expr, $z:expr) => {
        Vec3::ZERO.as_dvec3().with_x($x).with_y($y).with_z($z)
    };
}

#[inline]
pub(super) fn smoothstep_f64(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub(super) fn perpendicular(axis: Vec3) -> Vec3 {
    let reference = if axis.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
    axis.cross(reference).try_normalize().unwrap_or(Vec3::Z)
}

/// Checks whether a `Transform` has non-uniform scale magnitudes.
#[inline]
pub(super) fn is_anisotropic_scale(scale: Vec3) -> bool {
    let s = scale.abs();
    let max_s = s.max_element().max(1.0);
    (s.x - s.y).abs() > 1e-5 * max_s || (s.y - s.z).abs() > 1e-5 * max_s
}

/// Computes the exact relative vector `target - origin` in `root`'s parent affine space
/// using `f64` hierarchy composition to preserve sub-ULP offsets at `1e8`.
pub(super) fn target_in_parent_space(
    world: &World,
    root: Entity,
    target_entity: Option<Entity>,
    target_world: Vec3,
    target_offset: Vec3,
    parent_affine_f64: nara_scene::spatial::DAffine3,
    path: &mut Vec<Entity>,
) -> Option<Vec3> {
    let origin = socket::precise_point(world, root, Vec3::ZERO, path)?;
    let target = match target_entity {
        Some(target) => {
            world.get::<GlobalTransform>(target)?;
            socket::precise_point(world, target, target_offset, path)?
        }
        None => target_world.as_dvec3().to_array(),
    };
    let delta = dvec3!(
        target[0] - origin[0],
        target[1] - origin[1],
        target[2] - origin[2]
    );
    if !delta.is_finite() {
        return None;
    }
    let inv = parent_affine_f64.inverse();
    let local = inv.transform_vector3(delta);
    local.is_finite().then_some(local.as_vec3())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pole_in_parent_space(
    world: &World,
    owner: Entity,
    root: Entity,
    root_local: Transform,
    pole: Option<IkPole3d>,
    pole_entity: Option<Entity>,
    parent_affine_f64: nara_scene::spatial::DAffine3,
    path: &mut Vec<Entity>,
) -> Option<Vec3> {
    let pole = pole?;
    match pole {
        IkPole3d::WorldPosition(pos) => {
            if !pos.is_finite() {
                return None;
            }
            let origin = socket::precise_point(world, root, Vec3::ZERO, path)?;
            let delta = dvec3!(
                f64::from(pos.x) - origin[0],
                f64::from(pos.y) - origin[1],
                f64::from(pos.z) - origin[2]
            );
            let dir = parent_affine_f64.inverse().transform_vector3(delta);
            dir.is_finite().then_some(dir.as_vec3())
        }
        IkPole3d::Entity(entity) => {
            let entity = pole_entity.or_else(|| entity.resolve(world, owner))?;
            world.get::<GlobalTransform>(entity)?;
            let origin = socket::precise_point(world, root, Vec3::ZERO, path)?;
            let point = socket::precise_point(world, entity, Vec3::ZERO, path)?;
            let delta = dvec3!(
                point[0] - origin[0],
                point[1] - origin[1],
                point[2] - origin[2]
            );
            let dir = parent_affine_f64.inverse().transform_vector3(delta);
            dir.is_finite().then_some(dir.as_vec3())
        }
        IkPole3d::LocalHint(hint) => {
            if !hint.is_finite() {
                return None;
            }
            // Apply full linear transform (orientation + scale/mirror) so mirrored and
            // non-uniformly scaled roots preserve the authored local bend plane.
            let dir = root_local.affine().matrix3 * hint;
            let len_sq = dir.length_squared();
            (dir.is_finite() && len_sq > 1e-12).then(|| dir / len_sq.sqrt())
        }
    }
}

pub(super) use dvec3;
