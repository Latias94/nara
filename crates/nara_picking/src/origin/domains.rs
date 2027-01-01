use nara_ecs::{Entity, Has, InclusiveQuery, SystemParam, bevy_ecs::entity::Entities};
use nara_scene::spatial::{ChildOf, OriginExempt};

#[derive(SystemParam)]
pub(crate) struct OriginDomains<'w, 's> {
    nodes: InclusiveQuery<'w, 's, (Option<&'static ChildOf>, Has<OriginExempt>)>,
    entities: &'w Entities,
}

impl OriginDomains<'_, '_> {
    pub(crate) fn is_exempt(&self, mut entity: Entity) -> bool {
        for _ in 0..self.entities.len() {
            let Ok((parent, exempt)) = self.nodes.get(entity) else {
                break;
            };
            if exempt {
                return true;
            }
            let Some(parent) = parent else { break };
            entity = parent.parent();
        }
        false
    }
}
