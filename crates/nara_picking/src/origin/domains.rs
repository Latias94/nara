use nara_ecs::{Entity, Has, InclusiveQuery, SystemParam, bevy_ecs::entity::Entities};
use nara_scene::spatial::{ChildOf, OriginExempt};

#[derive(SystemParam)]
pub(crate) struct OriginDomains<'w, 's> {
    nodes: InclusiveQuery<'w, 's, (Option<&'static ChildOf>, Has<OriginExempt>)>,
    entities: &'w Entities,
}

pub(crate) trait OriginDomain {
    fn exempt(&self, entity: Entity) -> bool;
}

impl OriginDomain for OriginDomains<'_, '_> {
    fn exempt(&self, entity: Entity) -> bool {
        self.is_exempt(entity)
    }
}

impl OriginDomains<'_, '_> {
    pub(crate) fn is_exempt(&self, entity: Entity) -> bool {
        inherited_exemption(entity, self.entities.len(), |e| {
            let (parent, exempt) = self.nodes.get(e).ok()?;
            Some((parent.map(ChildOf::parent), exempt))
        })
    }
}

#[cfg(feature = "2d")]
impl OriginDomain for nara_ecs::World {
    fn exempt(&self, entity: Entity) -> bool {
        inherited_exemption(entity, self.entities().len(), |e| {
            let node = self.get_entity(e).ok()?;
            Some((
                node.get::<ChildOf>().map(ChildOf::parent),
                node.contains::<OriginExempt>(),
            ))
        })
    }
}

fn inherited_exemption(
    mut entity: Entity,
    depth: u32,
    node: impl Fn(Entity) -> Option<(Option<Entity>, bool)>,
) -> bool {
    for _ in 0..depth {
        let Some((parent, exempt)) = node(entity) else {
            break;
        };
        if exempt {
            return true;
        }
        let Some(parent) = parent else { break };
        entity = parent;
    }
    false
}
