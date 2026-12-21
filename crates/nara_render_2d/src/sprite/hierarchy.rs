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
#[cfg(feature = "sprite-render")]
#[derive(nara_ecs::SystemParam)]
pub(crate) struct RenderOrderScene<'w, 's> {
    orders: crate::inclusive_query::InclusiveQuery<
        'w,
        's,
        &'static nara_scene::spatial::GlobalRenderOrder2d,
        nara_ecs::With<nara_scene::spatial::RenderOrder2d>,
    >,
    parents: crate::inclusive_query::InclusiveQuery<'w, 's, &'static nara_scene::spatial::ChildOf>,
    entities: &'w nara_ecs::bevy_ecs::entity::Entities,
}

#[cfg(feature = "sprite-render")]
impl RenderOrderScene<'_, '_> {
    pub(crate) fn get(&self, entity: Entity) -> nara_scene::spatial::GlobalRenderOrder2d {
        if self.orders.0.is_empty() {
            return Default::default();
        }
        let mut ancestor = Some(entity);
        for _ in 0..self.entities.len() {
            let Some(current) = ancestor else { break };
            if let Ok(&order) = self.orders.0.get(current) {
                return if current == entity {
                    order
                } else {
                    nara_scene::spatial::GlobalRenderOrder2d {
                        sub_order: order.sub_order,
                        ..Default::default()
                    }
                };
            }
            ancestor = self
                .parents
                .0
                .get(current)
                .ok()
                .map(nara_scene::spatial::ChildOf::parent);
        }
        Default::default()
    }
}
