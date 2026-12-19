use crate::spatial::{Transform2d, Transform3d, hierarchy_into};
use nara_core::{Affine2, Affine3A, Vec2};
use nara_ecs::{ChildOf, Entity, World};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReparentError {
    InvalidHierarchy,
    MissingTransform,
    SingularParent,
    UnrepresentableTransform,
}

impl std::fmt::Display for ReparentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidHierarchy => "missing entity or cyclic hierarchy",
            Self::MissingTransform => "the child has no local transform",
            Self::SingularParent => "the parent transform has no stable inverse",
            Self::UnrepresentableTransform => {
                "the required local transform is non-finite or sheared"
            }
        })
    }
}
impl std::error::Error for ReparentError {}

/// Preserve both spatial dimensions, including draw depth. Reads current local chains
/// even before propagation. Rejects cycles, singular parents and unrepresentable shear
/// before mutating either dimension. Global components refresh on normal propagation.
pub fn set_parent_in_place(
    world: &mut World,
    child: Entity,
    parent: Entity,
) -> Result<(), ReparentError> {
    reparent(world, child, Some(parent))
}

/// Make this entity a root while preserving its world pose.
pub fn detach_parent_in_place(world: &mut World, child: Entity) -> Result<(), ReparentError> {
    reparent(world, child, None)
}

fn pose2(world: &World, path: &[Entity]) -> (Affine2, f32) {
    path.iter()
        .rev()
        .filter_map(|&e| world.get::<Transform2d>(e))
        .fold((Affine2::IDENTITY, 0.), |(a, z), local| {
            (a * local.affine(), z + local.z)
        })
}
fn pose3(world: &World, path: &[Entity]) -> Affine3A {
    path.iter()
        .rev()
        .filter_map(|&e| world.get::<Transform3d>(e))
        .fold(Affine3A::IDENTITY, |a, local| a * local.affine())
}

fn close<const N: usize>(a: [f32; N], b: [f32; N]) -> bool {
    a.into_iter().zip(b).all(|(x, y)| {
        x.is_finite() && y.is_finite() && (x - y).abs() <= 1e-5 * x.abs().max(y.abs()).max(1.0)
    })
}

fn reparent(world: &mut World, child: Entity, parent: Option<Entity>) -> Result<(), ReparentError> {
    use ReparentError::*;
    let mut old = Vec::new();
    let mut new = Vec::new();
    if !hierarchy_into(world, child, &mut old)
        || parent.is_some_and(|p| !hierarchy_into(world, p, &mut new) || new.contains(&child))
    {
        return Err(InvalidHierarchy);
    }
    let has2 = world.get::<Transform2d>(child).is_some();
    let has3 = world.get::<Transform3d>(child).is_some();
    if !has2 && !has3 {
        return Err(MissingTransform);
    }
    if world.get::<ChildOf>(child).map(ChildOf::parent) == parent {
        return Ok(());
    }
    let local2 = if has2 {
        let (target, depth) = pose2(world, &old);
        let (base, z) = pose2(world, &new);
        let det = base.matrix2.determinant();
        if !det.is_finite() || det == 0. {
            return Err(SingularParent);
        }
        let inv = base.inverse();
        if !inv.is_finite() || inv.matrix2.to_cols_array().iter().any(|v| v.abs() > 1e7) {
            return Err(SingularParent);
        }
        let relative = inv * target;
        let x = relative.matrix2.x_axis;
        let y = relative.matrix2.y_axis;
        let rotation = if x == Vec2::ZERO {
            (-y.x).atan2(y.y)
        } else {
            x.y.atan2(x.x)
        };
        let local = Transform2d {
            translation: relative.translation,
            rotation,
            scale: Vec2::new(x.length(), y.dot(Vec2::from_angle(rotation).perp())),
            z: depth - z,
        };
        if !close([depth], [z + local.z])
            || !close(
                target.to_cols_array(),
                (base * local.affine()).to_cols_array(),
            )
        {
            return Err(UnrepresentableTransform);
        }
        Some(local)
    } else {
        None
    };
    let local3 = if has3 {
        let target = pose3(world, &old);
        let base = pose3(world, &new);
        let det = base.matrix3.determinant();
        if !det.is_finite() || det == 0. {
            return Err(SingularParent);
        }
        let inv = base.inverse();
        if !inv.is_finite() || inv.matrix3.to_cols_array().iter().any(|v| v.abs() > 1e7) {
            return Err(SingularParent);
        }
        let local = Transform3d::try_from_affine(inv * target).ok_or(UnrepresentableTransform)?;
        if !close(
            target.to_cols_array(),
            (base * local.affine()).to_cols_array(),
        ) {
            return Err(UnrepresentableTransform);
        }
        Some(local)
    } else {
        None
    };
    let mut entity = world.entity_mut(child);
    if let Some(local) = local2 {
        entity.insert(local);
    }
    if let Some(local) = local3 {
        entity.insert(local);
    }
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    } else {
        entity.remove::<ChildOf>();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::{
        GlobalTransform2d, GlobalTransform3d, propagate_spatial, propagate_spatial_3d,
    };
    use nara_core::{Quat, Vec3};
    use nara_ecs::Schedule;

    #[test]
    fn both_dimensions_follow_live_chains_and_survive_detachment() {
        let mut world = World::new();
        crate::spatial::register_spatial(&mut world);
        crate::spatial::register_spatial_3d(&mut world);
        let mut schedule = Schedule::default();
        schedule.add_systems((propagate_spatial, propagate_spatial_3d));
        let poses = |v: f32| {
            (
                Transform2d {
                    translation: Vec2::new(v, -3.),
                    rotation: v,
                    scale: Vec2::splat(v),
                    z: v,
                },
                Transform3d {
                    translation: Vec3::new(1., v, -2.),
                    rotation: Quat::from_rotation_y(v),
                    scale: Vec3::splat(v),
                },
            )
        };
        let a = world.spawn(poses(2.)).id();
        let b = world.spawn((ChildOf(a), poses(0.5))).id();
        let child = world.spawn((ChildOf(b), poses(1.5))).id();
        schedule.run(&mut world);
        let before2 = *world.get::<GlobalTransform2d>(child).unwrap();
        let before3 = *world.get::<GlobalTransform3d>(child).unwrap();
        let parent = world.spawn(poses(0.75)).id();
        for next in [Some(parent), None] {
            reparent(&mut world, child, next).unwrap();
            schedule.run(&mut world);
            assert_eq!(world.get::<ChildOf>(child).map(ChildOf::parent), next);
            let after = world.get::<GlobalTransform2d>(child).unwrap();
            assert_eq!(after.z(), before2.z());
            assert!(close(
                after.affine().to_cols_array(),
                before2.affine().to_cols_array()
            ));
            assert!(close(
                world
                    .get::<GlobalTransform3d>(child)
                    .unwrap()
                    .affine()
                    .to_cols_array(),
                before3.affine().to_cols_array()
            ));
        }
    }
    #[test]
    fn nonuniform_scale_round_trips_and_errors_leave_both_poses_intact() {
        let mut w = World::new();
        let p = w
            .spawn((
                Transform2d {
                    scale: Vec2::new(-2., 3.),
                    ..Default::default()
                },
                Transform3d {
                    scale: Vec3::new(2., 3., 4.),
                    ..Default::default()
                },
            ))
            .id();
        let e = w.spawn((Transform2d::IDENTITY, Transform3d::IDENTITY)).id();
        set_parent_in_place(&mut w, e, p).unwrap();
        assert_eq!(
            set_parent_in_place(&mut w, p, e),
            Err(ReparentError::InvalidHierarchy)
        );
        detach_parent_in_place(&mut w, e).unwrap();
        let original = *w.get::<Transform2d>(e).unwrap();
        w.get_mut::<Transform3d>(e).unwrap().rotation = Quat::from_rotation_z(0.4);
        assert_eq!(
            set_parent_in_place(&mut w, e, p),
            Err(ReparentError::UnrepresentableTransform)
        );
        w.get_mut::<Transform3d>(p).unwrap().scale.x = 1e-12;
        assert_eq!(
            set_parent_in_place(&mut w, e, p),
            Err(ReparentError::SingularParent)
        );
        assert_eq!(w.get::<Transform2d>(e), Some(&original));
        assert!(w.get::<ChildOf>(e).is_none());
    }
}
