use nara_ecs::{Entity, World};
use nara_scene::spatial::{ChildOf, Children};

/// Returns the root index and fills the painter order path within the hierarchy.
pub fn painter_hierarchy_root(world: &World, mut entity: Entity, path: &mut Vec<usize>) -> u32 {
    let initial = entity.index_u32();
    path.clear();
    while let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) {
        let Some(index) = world
            .get::<Children>(parent)
            .and_then(|children| children.iter().position(|child| *child == entity))
        else {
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
