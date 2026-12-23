use nara_ecs::{Entity, World};
use nara_scene::spatial::{ChildOf, Children};

/// Returns the root index and fills the painter order path within the hierarchy.
pub fn painter_hierarchy_root(world: &World, entity: Entity, path: &mut Vec<usize>) -> u32 {
    hierarchy_root(
        entity,
        path,
        world.entities().len() as usize,
        |e| world.get::<ChildOf>(e).map(ChildOf::parent),
        |parent, child| {
            world
                .get::<Children>(parent)?
                .iter()
                .position(|item| *item == child)
        },
    )
}

use std::collections::HashMap;
/// Lazily indexes each sibling group once per immutable scene snapshot.
/// Clear the index after changing any parent or sibling order.
#[derive(Default)]
pub struct PainterHierarchyIndex(HashMap<Entity, HashMap<Entity, usize>>);
impl PainterHierarchyIndex {
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn root(&mut self, world: &World, entity: Entity, path: &mut Vec<usize>) -> u32 {
        self.root_with(
            entity,
            path,
            world.entities().len() as usize,
            |e| world.get::<ChildOf>(e).map(ChildOf::parent),
            |e| world.get::<Children>(e),
        )
    }

    /// Query-backed equivalent of root for systems without direct World access.
    pub fn root_with<'a>(
        &mut self,
        entity: Entity,
        path: &mut Vec<usize>,
        max_depth: usize,
        parent_of: impl Fn(Entity) -> Option<Entity>,
        children_of: impl Fn(Entity) -> Option<&'a Children>,
    ) -> u32 {
        hierarchy_root(entity, path, max_depth, parent_of, |parent, child| {
            let children = children_of(parent)?;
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
    mut entity: Entity,
    path: &mut Vec<usize>,
    max_depth: usize,
    parent_of: impl Fn(Entity) -> Option<Entity>,
    mut sibling: impl FnMut(Entity, Entity) -> Option<usize>,
) -> u32 {
    let initial = entity.index_u32();
    path.clear();
    while let Some(parent) = parent_of(entity) {
        let Some(index) = sibling(parent, entity) else {
            break;
        };
        path.push(index);
        entity = parent;
        if path.len() >= max_depth {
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
    pub fn get(&self, entity: Entity) -> nara_scene::spatial::GlobalRenderOrder2d {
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
