//! Resolve current local inputs before spatial propagation publishes global poses.
use nara_core::Affine3A;
use nara_ecs::{ChildOf, Entity, EntityHashSet};
use nara_scene::spatial::{DAffine3, SpatialAffineOverride, Transform};

type Node<'a> = (
    Option<&'a Transform>,
    Option<&'a ChildOf>,
    Option<&'a SpatialAffineOverride>,
);

pub(crate) fn resolve<'a>(
    mut id: Entity,
    mut lookup: impl FnMut(Entity) -> Option<Node<'a>>,
    accept: impl Fn(&Transform, DAffine3) -> bool,
) -> Option<Affine3A> {
    let mut seen = EntityHashSet::default();
    let mut frame = DAffine3::IDENTITY;
    while seen.insert(id) {
        let (local, parent, exact) = lookup(id)?;
        if let Some(local) = local {
            let affine = exact.map_or_else(|| local.affine().as_daffine3(), |value| value.0);
            if !accept(local, affine) {
                return None;
            }
            frame = affine * frame;
        }
        let Some(parent) = parent else {
            let result = frame.as_affine3a();
            return result.is_finite().then_some(result);
        };
        id = parent.parent();
    }
    None
}

#[cfg(any(feature = "nav", feature = "physics"))]
pub(crate) fn world_frame(
    world: &nara_ecs::World,
    id: Entity,
    accept: impl Fn(&Transform, DAffine3) -> bool,
) -> Option<Affine3A> {
    resolve(
        id,
        |id| {
            let node = world.get_entity(id).ok()?;
            Some((node.get(), node.get(), node.get()))
        },
        accept,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec3;
    #[test]
    fn honors_exact_attachments_and_stops_on_cycles() {
        let mut world = nara_ecs::World::new();
        let parent = world.spawn_empty().id();
        let child = world.spawn_empty().id();
        let up = ChildOf(parent);
        let down = ChildOf(child);
        let local = Transform::from_xyz(2., 0., 0.);
        let exact = SpatialAffineOverride(DAffine3::from_translation(Vec3::Y.as_dvec3()));
        let frame = |cycle: bool| {
            resolve(
                child,
                |id| {
                    if id == child {
                        Some((Some(&local), Some(&up), None))
                    } else {
                        Some((Some(&local), cycle.then_some(&down), Some(&exact)))
                    }
                },
                |_, _| true,
            )
        };
        assert_eq!(
            Vec3::from(frame(false).unwrap().translation),
            Vec3::new(2., 1., 0.)
        );
        assert!(frame(true).is_none());
    }
}
