use crate::spatial::{
    OriginExempt, RenderOrder2d, SpatialAffineOverride, Transform, hierarchy_into,
};
use nara_core::Affine3A;
use nara_ecs::{ChildOf, Children, Entity, World};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReparentError {
    InvalidHierarchy,
    MissingTransform,
    SingularParent,
    UnrepresentableTransform,
    OriginDomainConflict,
    UnrepresentableRenderOrder,
}

impl std::fmt::Display for ReparentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidHierarchy => "missing entity or cyclic hierarchy",
            Self::MissingTransform => "the child has no local transform",
            Self::OriginDomainConflict => "reparenting would cross or invalidate an origin domain",
            Self::UnrepresentableRenderOrder => {
                "the required painter order is non-finite or loses precision"
            }
            Self::SingularParent => "the parent transform has no stable inverse",
            Self::UnrepresentableTransform => {
                "the required local transform cannot preserve the world pose"
            }
        })
    }
}
impl std::error::Error for ReparentError {}

/// Changes the parent while preserving world pose and inherited painter order.
/// Every check uses live locals and runs before the parent edge or components change.
pub fn set_parent_in_place(
    world: &mut World,
    child: Entity,
    parent: Entity,
) -> Result<(), ReparentError> {
    reparent(world, child, Some(parent))
}

/// Makes an entity a root while preserving world pose and painter order.
pub fn detach_parent_in_place(world: &mut World, child: Entity) -> Result<(), ReparentError> {
    reparent(world, child, None)
}

fn pose(world: &World, path: &[Entity]) -> Affine3A {
    path.iter()
        .rev()
        .fold(Affine3A::IDENTITY, |parent, &entity| {
            world.get::<Transform>(entity).map_or(parent, |local| {
                world.get::<SpatialAffineOverride>(entity).map_or_else(
                    || parent * local.affine(),
                    |exact| (parent.as_daffine3() * exact.0).as_affine3a(),
                )
            })
        })
}

fn order(world: &World, path: &[Entity]) -> f32 {
    path.iter()
        .rev()
        .filter_map(|&entity| world.get::<RenderOrder2d>(entity))
        .fold(0.0, |parent, local| parent + local.sub_order)
}

fn close<const N: usize>(a: [f32; N], b: [f32; N]) -> bool {
    a.into_iter().zip(b).all(|(x, y)| {
        x.is_finite() && y.is_finite() && (x - y).abs() <= 1e-5 * x.abs().max(y.abs()).max(1.0)
    })
}

fn domain(world: &World, path: &[Entity]) -> Result<(bool, bool), ReparentError> {
    let mut movable = false;
    for &entity in path.iter().rev() {
        if world.get::<OriginExempt>(entity).is_some() {
            return if movable {
                Err(ReparentError::OriginDomainConflict)
            } else {
                Ok((true, false))
            };
        }
        movable |= world.get::<Transform>(entity).is_some();
    }
    Ok((false, movable))
}

fn validate_subtree(
    world: &World,
    child: Entity,
    mut movable: bool,
    inherited_exempt: bool,
    has_local: bool,
) -> Result<(), ReparentError> {
    if inherited_exempt {
        return Ok(());
    }
    if world.get::<OriginExempt>(child).is_some() {
        return if movable {
            Err(ReparentError::OriginDomainConflict)
        } else {
            Ok(())
        };
    }
    movable |= has_local;
    let mut branches = vec![(child, movable)];
    while let Some((entity, movable)) = branches.pop() {
        if let Some(children) = world.get::<Children>(entity) {
            for &child in children.iter() {
                if world.get::<OriginExempt>(child).is_some() {
                    if movable {
                        return Err(ReparentError::OriginDomainConflict);
                    }
                } else {
                    branches.push((child, movable || world.get::<Transform>(child).is_some()));
                }
            }
        }
    }
    Ok(())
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
    let (old_exempt, _) = domain(world, &old)?;
    let (new_exempt, movable_parent) = domain(world, &new)?;
    if old_exempt != (new_exempt || world.get::<OriginExempt>(child).is_some()) {
        return Err(OriginDomainConflict);
    }
    let had_local = world.get::<Transform>(child).is_some();
    if world.get::<ChildOf>(child).map(ChildOf::parent) == parent {
        return validate_subtree(world, child, movable_parent, new_exempt, had_local);
    }
    let target = pose(world, &old);
    let base = pose(world, &new);
    let det = base.matrix3.determinant();
    if !det.is_finite() || det == 0.0 {
        return Err(SingularParent);
    }
    let inv = base.inverse();
    if !inv.is_finite() || inv.matrix3.to_cols_array().iter().any(|v| v.abs() > 1e7) {
        return Err(SingularParent);
    }
    let local = Transform::try_from_affine(inv * target).ok_or(UnrepresentableTransform)?;
    const MAX_WORLD_TRANSLATION_ERROR: f32 = 1e-3;
    let recomposed = base * local.affine();
    if !close(
        target.matrix3.to_cols_array(),
        recomposed.matrix3.to_cols_array(),
    ) || !target
        .translation
        .abs_diff_eq(recomposed.translation, MAX_WORLD_TRANSLATION_ERROR)
    {
        return Err(UnrepresentableTransform);
    }
    let has_local = had_local || local != Transform::IDENTITY;
    validate_subtree(world, child, movable_parent, new_exempt, has_local)?;
    let depth = order(world, &old);
    let parent_depth = order(world, &new);
    let mut render_order = world.get::<RenderOrder2d>(child).copied();
    let sub_order = depth - parent_depth;
    if !sub_order.is_finite() || parent_depth + sub_order != depth {
        return Err(UnrepresentableRenderOrder);
    }
    if render_order.is_some() || sub_order != 0.0 {
        render_order.get_or_insert_default().sub_order = sub_order;
    }
    let mut entity = world.entity_mut(child);
    if has_local {
        entity.insert(local).remove::<SpatialAffineOverride>();
    }
    if let Some(order) = render_order {
        entity.insert(order);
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
    use crate::spatial::{GlobalTransform, effective_sub_order_2d, propagate_dirty_entities};
    use nara_core::{Quat, Vec3};

    #[test]
    fn preserves_world_pose_and_order_through_relays() {
        let mut world = World::new();
        let source = world
            .spawn((
                Transform::from_xyz(2.0, 1.0, 7.0),
                RenderOrder2d {
                    sub_order: 1.25,
                    ..Default::default()
                },
            ))
            .id();
        let relay = world.spawn(ChildOf(source)).id();
        let child = world
            .spawn((
                Transform::from_xy(3.0, 5.0),
                ChildOf(relay),
                RenderOrder2d {
                    layer: 4,
                    sub_order: 0.75,
                    ..Default::default()
                },
            ))
            .id();
        let target = world
            .spawn((
                Transform::from_scale(Vec3::new(-2.0, 3.0, 4.0)),
                RenderOrder2d {
                    sub_order: 5.0,
                    ..Default::default()
                },
            ))
            .id();
        let expected = pose(&world, &[child, relay, source]);
        for parent in [Some(target), None] {
            reparent(&mut world, child, parent).unwrap();
            propagate_dirty_entities(&mut world, &[child]).unwrap();
            assert!(close(
                world
                    .get::<GlobalTransform>(child)
                    .unwrap()
                    .affine()
                    .to_cols_array(),
                expected.to_cols_array()
            ));
            assert_eq!(effective_sub_order_2d(&world, child), 2.0);
            assert_eq!(world.get::<RenderOrder2d>(child).unwrap().layer, 4);
        }
    }

    #[test]
    fn preflight_failures_preserve_local_and_parent() {
        let mut world = World::new();
        let child = world
            .spawn(Transform::from_rotation(Quat::from_rotation_z(0.4)))
            .id();
        let parent = world
            .spawn(Transform::from_scale(Vec3::new(2.0, 3.0, 4.0)))
            .id();
        let exempt = world.spawn((OriginExempt, Transform::IDENTITY)).id();
        let singular = world.spawn(Transform::from_scale(Vec3::ZERO)).id();
        let before = *world.get::<Transform>(child).unwrap();
        for (target, error) in [
            (parent, ReparentError::UnrepresentableTransform),
            (singular, ReparentError::SingularParent),
            (exempt, ReparentError::OriginDomainConflict),
            (child, ReparentError::InvalidHierarchy),
        ] {
            assert_eq!(set_parent_in_place(&mut world, child, target), Err(error));
            assert_eq!(world.get::<Transform>(child), Some(&before));
            assert!(world.get::<ChildOf>(child).is_none());
        }
    }

    #[test]
    fn same_parent_requests_validate_ancestors_and_descendants() {
        let mut world = World::new();
        let parent = world.spawn(Transform::IDENTITY).id();
        let relay = world.spawn(ChildOf(parent)).id();
        let exempt = world.spawn((ChildOf(relay), OriginExempt)).id();
        for (child, parent) in [(exempt, relay), (relay, parent)] {
            assert_eq!(
                set_parent_in_place(&mut world, child, parent),
                Err(ReparentError::OriginDomainConflict)
            );
            assert_eq!(
                world.get::<ChildOf>(child).map(ChildOf::parent),
                Some(parent)
            );
        }
    }

    #[test]
    fn distant_reparent_rejects_world_translation_rounding() {
        let mut world = World::new();
        let original = world
            .spawn(Transform::from_xyz(100_000_064.0, 0.0, 0.0))
            .id();
        let child = world.spawn(ChildOf(original)).id();
        let proposed = world
            .spawn(Transform::from_xyz(-10_000_000_000.0, 0.0, 0.0))
            .id();
        assert_eq!(
            set_parent_in_place(&mut world, child, proposed),
            Err(ReparentError::UnrepresentableTransform)
        );
        assert_eq!(
            world.get::<ChildOf>(child).map(ChildOf::parent),
            Some(original)
        );
        assert!(world.get::<Transform>(child).is_none());
    }
}
