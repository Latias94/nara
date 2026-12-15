use nara_ecs::{Entity, World};
use nara_scene::spatial::{ChildOf, Children};

/// Returns the root index and fills the painter order path within the hierarchy.
pub fn painter_hierarchy_root(world: &World, entity: Entity, path: &mut Vec<usize>) -> u32 {
    hierarchy_root(world, entity, path, |parent, child| {
        world
            .get::<Children>(parent)?
            .iter()
            .position(|item| *item == child)
    })
}

#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
use std::collections::HashMap;
#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
#[derive(Default)]
pub(crate) struct SiblingIndices(HashMap<Entity, HashMap<Entity, usize>>);
#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
impl SiblingIndices {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
    pub(crate) fn root(&mut self, world: &World, entity: Entity, path: &mut Vec<usize>) -> u32 {
        hierarchy_root(world, entity, path, |parent, child| {
            let children = world.get::<Children>(parent)?;
            self.0
                .entry(parent)
                .or_insert_with(|| {
                    children
                        .iter()
                        .enumerate()
                        .map(|(i, &item)| (item, i))
                        .collect()
                })
                .get(&child)
                .copied()
        })
    }
}
fn hierarchy_root(
    world: &World,
    mut entity: Entity,
    path: &mut Vec<usize>,
    mut sibling: impl FnMut(Entity, Entity) -> Option<usize>,
) -> u32 {
    let initial = entity.index_u32();
    path.clear();
    while let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) {
        let Some(index) = sibling(parent, entity) else {
            break;
        };
        path.push(index);
        entity = parent;
        if path.len() >= world.entities().len() as usize {
            path.clear();
            return initial;
        }
    }
    path.reverse();
    entity.index_u32()
}
