//! Stable keys and parent links for the candidate world's authored or networked entities.
use super::{RollbackWorldRunner, scope::network_key};
use crate::NetError;
use nara_ecs::{ChildOf, Component, Disabled, Entity, World, bevy_ecs::component::Mutable};
use nara_scene_data::{
    EntityIdentity,
    spatial::{GlobalTransform, Transform},
};
fn mismatch() -> NetError {
    NetError::PortableCheckpoint("incompatible portable entity scope".into())
}
pub(in crate::rollback) trait FixedInput:
    Component<Mutability = Mutable>
{
    type Value: serde::Serialize + serde::de::DeserializeOwned;
    fn value(&self) -> Result<Self::Value, NetError>;
    fn install(&mut self, value: Self::Value) -> Result<(), NetError>;
}

pub(super) fn identity(world: &World, entity: Entity) -> Result<[u8; 17], NetError> {
    let mut id = [0; 17];
    if let Some(key) = network_key(world, entity)? {
        id[0] = 1;
        id[1..9].copy_from_slice(&key.network_id.get().to_le_bytes());
        id[9..13].copy_from_slice(&key.spawn_incarnation.to_le_bytes());
    } else {
        let uuid = world.get::<EntityIdentity>(entity).ok_or_else(mismatch)?;
        id[1..].copy_from_slice(uuid.0.as_uuid().as_bytes());
    }
    Ok(id)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Node {
    key: [u8; 17],
    parent: Option<usize>,
    disabled: bool,
    pose: Option<<Transform as FixedInput>::Value>,
    global: Option<<GlobalTransform as FixedInput>::Value>,
}

pub(super) fn capture(runner: &RollbackWorldRunner, limit: u32) -> Result<Vec<Node>, NetError> {
    let scope = runner.entity_scope()?;
    if scope.entities().len() > limit as usize {
        return Err(mismatch());
    }
    let w = runner.app().world();
    scope
        .entities()
        .iter()
        .map(|&e| {
            Ok(Node {
                key: identity(w, e)?,
                parent: w
                    .get::<ChildOf>(e)
                    .map(|p| {
                        scope
                            .ordinal(p.parent())
                            .map(|n| n as usize)
                            .ok_or_else(mismatch)
                    })
                    .transpose()?,
                disabled: w.get::<Disabled>(e).is_some(),
                pose: w.get::<Transform>(e).map(FixedInput::value).transpose()?,
                global: w
                    .get::<GlobalTransform>(e)
                    .map(FixedInput::value)
                    .transpose()?,
            })
        })
        .collect()
}

fn restore<T: FixedInput>(
    w: &mut World,
    e: Entity,
    saved: Option<T::Value>,
) -> Result<(), NetError> {
    match (w.get_mut::<T>(e), saved) {
        (Some(mut v), Some(saved)) => v.install(saved),
        (None, None) => Ok(()),
        _ => Err(mismatch()),
    }
}

pub(super) fn install(
    runner: &mut RollbackWorldRunner,
    rows: Vec<Node>,
    limit: u32,
) -> Result<(), NetError> {
    let scope = runner.entity_scope()?;
    let entities = scope.entities();
    if rows.len() != entities.len() || rows.len() > limit as usize {
        return Err(mismatch());
    }
    let world = runner.app_mut().world_mut()?;
    // Validate the entire forest before invoking any relationship hooks. Each node
    // is marked by the first traversal reaching it, so a deep chain is linear.
    let mut seen = vec![None; rows.len()];
    for (i, &e) in entities.iter().enumerate() {
        if rows[i].key != identity(world, e)? {
            return Err(mismatch());
        }
        let mut next = Some(i);
        while let Some(j) = next {
            let mark = seen.get_mut(j).ok_or_else(mismatch)?;
            if *mark == Some(i) {
                return Err(mismatch());
            }
            if mark.is_some() {
                break;
            }
            *mark = Some(i);
            next = rows[j].parent;
        }
    }
    for &e in entities {
        world.entity_mut(e).remove::<ChildOf>();
    }
    for (&e, row) in entities.iter().zip(rows) {
        if let Some(p) = row.parent {
            world.entity_mut(e).insert(ChildOf(entities[p]));
        }
        if row.disabled {
            world.entity_mut(e).insert(Disabled);
        } else {
            world.entity_mut(e).remove::<Disabled>();
        }
        restore::<Transform>(world, e, row.pose)?;
        restore::<GlobalTransform>(world, e, row.global)?;
    }
    Ok(())
}
