use std::collections::BTreeMap;

use nara_core::EntityUuid;
use nara_ecs::{Component, Entity};

/// Query table of the live instances of authored nodes, in source order.
/// The publisher owns the hierarchy and its animation binding lifetimes.
#[derive(Debug, Component)]
pub struct ModelInstance3d {
    roots: Vec<Entity>,
    nodes: Vec<Entity>,
    primitives: Vec<Entity>,
    by_id: BTreeMap<EntityUuid, Entity>,
    animation_root: Entity,
}

impl ModelInstance3d {
    /// Builds a query table for an existing model hierarchy.
    pub fn new(
        roots: Vec<Entity>,
        nodes: Vec<Entity>,
        primitives: Vec<Entity>,
        by_id: BTreeMap<EntityUuid, Entity>,
        animation_root: Entity,
    ) -> Self {
        Self {
            roots,
            nodes,
            primitives,
            by_id,
            animation_root,
        }
    }

    pub fn roots(&self) -> &[Entity] {
        &self.roots
    }

    pub fn bindings(&self) -> &BTreeMap<EntityUuid, Entity> {
        &self.by_id
    }

    #[must_use]
    pub fn nodes(&self) -> &[Entity] {
        &self.nodes
    }

    pub fn skin_entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.nodes.iter().chain(&self.primitives).copied()
    }

    #[must_use]
    pub fn node(&self, id: EntityUuid) -> Option<Entity> {
        self.by_id.get(&id).copied()
    }

    #[must_use]
    pub const fn animation_root(&self) -> Entity {
        self.animation_root
    }
}
