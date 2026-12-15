use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Serialize;

use crate::{
    NetComponentId, NetDecodeLimits, NetEntityId, NetError, NetGeneration, NetTick, protocol::cap,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct NetEntityKey {
    pub id: NetEntityId,
    pub generation: NetGeneration,
}

impl NetEntityKey {
    pub(crate) fn validate(self) -> Result<(), NetError> {
        if self.id.0 == 0 {
            return Err(NetError::InvalidEntity { id: self.id });
        }
        if self.generation.0 == 0 {
            return Err(self.generation_error());
        }
        Ok(())
    }

    pub(crate) const fn generation_error(self) -> NetError {
        NetError::InvalidGeneration {
            id: self.id,
            generation: self.generation,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetComponentPayload {
    pub component_id: NetComponentId,
    pub bytes: Vec<u8>,
}

/// A full entity in a snapshot or spawn. In `updates`, contains only changed components.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetEntitySnapshot {
    pub entity: NetEntityKey,
    pub components: Vec<NetComponentPayload>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct NetComponentRemoval {
    pub entity: NetEntityKey,
    pub component_id: NetComponentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetSnapshot {
    pub server_tick: NetTick,
    pub entities: Vec<NetEntitySnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetDelta {
    pub server_tick: NetTick,
    pub baseline_tick: NetTick,
    pub spawns: Vec<NetEntitySnapshot>,
    pub despawns: Vec<NetEntityKey>,
    pub updates: Vec<NetEntitySnapshot>,
    pub removals: Vec<NetComponentRemoval>,
}

/// Canonical, validated representation of one visible entity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Replica {
    pub generation: NetGeneration,
    pub components: Arc<BTreeMap<NetComponentId, Arc<[u8]>>>,
}

pub(crate) type ReplicaState = BTreeMap<NetEntityId, Replica>;

impl Replica {
    pub fn key(&self, id: NetEntityId) -> NetEntityKey {
        NetEntityKey {
            id,
            generation: self.generation,
        }
    }

    pub fn row(&self, id: NetEntityId) -> NetEntitySnapshot {
        NetEntitySnapshot {
            entity: self.key(id),
            components: self.components.iter().map(payload).collect(),
        }
    }
}

pub(crate) fn payload(
    (&component_id, bytes): (&NetComponentId, &Arc<[u8]>),
) -> NetComponentPayload {
    NetComponentPayload {
        component_id,
        bytes: bytes.to_vec(),
    }
}

impl NetEntitySnapshot {
    pub(crate) fn check_limits(&self, limits: &NetDecodeLimits) -> Result<(), NetError> {
        self.entity.validate()?;
        cap(
            "components per entity",
            self.components.len(),
            limits.max_components_per_entity,
        )?;
        for component in &self.components {
            cap(
                "component bytes",
                component.bytes.len(),
                limits.max_component_bytes,
            )?;
        }
        Ok(())
    }
}

impl NetSnapshot {
    pub(crate) fn check_limits(&self, limits: &NetDecodeLimits) -> Result<(), NetError> {
        cap(
            "snapshot entities",
            self.entities.len(),
            limits.max_entities,
        )?;
        for row in &self.entities {
            row.check_limits(limits)?;
        }
        Ok(())
    }
}

impl NetDelta {
    pub(crate) fn check_limits(&self, limits: &NetDecodeLimits) -> Result<(), NetError> {
        if self.baseline_tick >= self.server_tick {
            return Err(NetError::Malformed(
                "delta baseline must precede its server tick",
            ));
        }
        cap("spawns", self.spawns.len(), limits.max_entities)?;
        cap("despawns", self.despawns.len(), limits.max_entities)?;
        cap("updates", self.updates.len(), limits.max_entities)?;
        cap(
            "component removals",
            self.removals.len(),
            limits
                .max_entities
                .saturating_mul(limits.max_components_per_entity),
        )?;
        let mut ids = BTreeSet::new();
        for row in self.spawns.iter().chain(&self.updates) {
            row.check_limits(limits)?;
            ids.insert(row.entity.id);
        }
        for &key in &self.despawns {
            key.validate()?;
            ids.insert(key.id);
        }
        let mut removed_per_id = BTreeMap::<_, usize>::new();
        for removal in &self.removals {
            removal.entity.validate()?;
            ids.insert(removal.entity.id);
            let count = removed_per_id.entry(removal.entity.id).or_default();
            *count += 1;
            cap(
                "component removals per entity",
                *count,
                limits.max_components_per_entity,
            )?;
        }
        cap("delta entities", ids.len(), limits.max_entities)?;
        for row in &self.updates {
            cap(
                "component changes per entity",
                row.components
                    .len()
                    .saturating_add(removed_per_id.get(&row.entity.id).copied().unwrap_or(0)),
                limits.max_components_per_entity,
            )?;
        }
        Ok(())
    }
}
