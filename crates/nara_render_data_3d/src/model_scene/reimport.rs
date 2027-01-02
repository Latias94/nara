use super::*;
use nara_asset::{AssetHandleId, AssetProductRef, model::ModelNode};
use nara_ecs::bevy_ecs::hierarchy::Children;
use nara_scene::components::MeshCollider3d;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Source node UUID and zero-based primitive slot within that node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Component)]
pub struct ModelPrimitiveKey {
    pub node: EntityUuid,
    pub slot: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProductChange {
    Reference(AssetProductRef),
    Resident(AssetHandleId),
    Binding(ModelPrimitiveKey),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopologyChange {
    Added(EntityUuid),
    Removed(EntityUuid),
    Reparented {
        node: EntityUuid,
        from: Option<EntityUuid>,
        to: Option<EntityUuid>,
    },
    Skin(EntityUuid),
    NodeProperties(EntityUuid),
    PrimitiveAdded(ModelPrimitiveKey),
    PrimitiveRemoved(ModelPrimitiveKey),
    Mesh(ModelPrimitiveKey),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReimportConflict {
    DuplicateNodeName {
        name: String,
        nodes: [EntityUuid; 2],
    },
    DuplicatePrimitive {
        node: EntityUuid,
        slots: [usize; 2],
    },
    PrimitiveOrder {
        node: EntityUuid,
        from: usize,
        to: usize,
    },
    MissingSocket(EntityUuid),
}

/// Reference comparisons alone cannot observe edits inside linked products.
/// Live previews include their resident revisions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Component)]
pub struct ModelReimportDiff {
    pub texture_changes: BTreeSet<ProductChange>,
    pub material_changes: BTreeSet<ProductChange>,
    pub animation_clip_changes: BTreeSet<ProductChange>,
    pub character_rig_changes: BTreeSet<ProductChange>,
    pub topology_changes: Vec<TopologyChange>,
    pub conflicts: Vec<ReimportConflict>,
}

fn parent(model: &ModelAsset, node: &ModelNode) -> Option<EntityUuid> {
    node.parent.map(|index| model.nodes()[index as usize].id)
}
impl ModelReimportDiff {
    #[must_use]
    pub fn between(previous: &ModelAsset, incoming: &ModelAsset) -> Self {
        use TopologyChange::*;
        let mut diff = Self::default();
        let mut old: BTreeMap<_, _> = previous.nodes().iter().map(|n| (n.id, n)).collect();
        let old_lookup: BTreeMap<_, _> = previous
            .nodes()
            .iter()
            .map(|n| (n.id, (parent(previous, n), n.name.as_str())))
            .collect();
        let mut names = BTreeMap::new();
        for node in incoming.nodes() {
            let id = node.id;
            let next_parent = parent(incoming, node);
            if !node.name.is_empty()
                && let Some(other) = names.insert((next_parent, &node.name), id)
            {
                let same_entry = (next_parent, node.name.as_str());
                let pre_existing = old_lookup.get(&other) == Some(&same_entry)
                    && old_lookup.get(&id) == Some(&same_entry);
                if !pre_existing {
                    diff.conflicts.push(ReimportConflict::DuplicateNodeName {
                        name: node.name.clone(),
                        nodes: [other, id],
                    });
                }
            }
            let before = old.remove(&id);
            if let Some(before) = before {
                let from = parent(previous, before);
                if from != next_parent {
                    diff.topology_changes.push(Reparented {
                        node: id,
                        from,
                        to: next_parent,
                    });
                }
                if before.skin != node.skin {
                    diff.topology_changes.push(Skin(id));
                }
                if before.name != node.name
                    || before.local_transform != node.local_transform
                    || before.camera != node.camera
                    || before.light != node.light
                    || before.morph_weights != node.morph_weights
                {
                    diff.topology_changes.push(NodeProperties(id));
                }
            } else {
                diff.topology_changes.push(Added(id));
            }
            let prior = before.map_or(&[][..], |n| n.primitives.as_slice());
            let mut slots = BTreeMap::new();
            let mut meshes = BTreeMap::new();
            for (index, p) in prior.iter().enumerate() {
                slots.insert((p.mesh, p.material), index);
                meshes.insert(p.mesh, index);
            }
            let mut seen = BTreeMap::new();
            let primitives_changed = prior != node.primitives.as_slice();
            for (slot, p) in node.primitives.iter().enumerate() {
                let key = ModelPrimitiveKey { node: id, slot };
                if let Some(other) = seen.insert((p.mesh, p.material), slot)
                    && primitives_changed
                {
                    diff.conflicts.push(ReimportConflict::DuplicatePrimitive {
                        node: id,
                        slots: [other, slot],
                    });
                }
                let prior = prior.get(slot);
                if prior != Some(p)
                    && let Some(&from) = slots.get(&(p.mesh, p.material)).or_else(|| {
                        meshes
                            .get(&p.mesh)
                            .filter(|_| prior.is_none_or(|q| q.mesh != p.mesh))
                    })
                    && from != slot
                    && node.primitives.get(from) != Some(p)
                {
                    diff.conflicts.push(ReimportConflict::PrimitiveOrder {
                        node: id,
                        from,
                        to: slot,
                    });
                }
                if let Some(q) = prior {
                    if q.mesh != p.mesh || p.lods(incoming) != q.lods(previous) {
                        diff.topology_changes.push(Mesh(key));
                    }
                    if q.material != p.material {
                        diff.material_changes.insert(ProductChange::Binding(key));
                    }
                } else {
                    diff.topology_changes.push(PrimitiveAdded(key));
                }
            }
            for slot in node.primitives.len()..prior.len() {
                diff.topology_changes
                    .push(PrimitiveRemoved(ModelPrimitiveKey { node: id, slot }));
            }
        }
        diff.topology_changes.extend(old.into_keys().map(Removed));
        for (a, b) in [(previous, incoming), (incoming, previous)] {
            for (slot, &clip) in a.animation_clips().iter().enumerate() {
                if b.animation_clips().get(slot) != Some(&clip) {
                    diff.animation_clip_changes
                        .insert(ProductChange::Reference(clip));
                }
            }
            for (slot, &clip) in a.typed_clips().iter().enumerate() {
                if b.typed_clips().get(slot) != Some(&clip) {
                    diff.animation_clip_changes
                        .insert(ProductChange::Reference(clip.product));
                }
            }
        }
        if previous.character_rig() != incoming.character_rig() {
            for rig in previous
                .character_rig()
                .into_iter()
                .chain(incoming.character_rig())
            {
                diff.character_rig_changes
                    .insert(ProductChange::Reference(rig));
            }
        }
        diff
    }

    /// Resolve candidate products without publishing or mutating the live hierarchy.
    pub fn preview(
        world: &mut World,
        root: Entity,
        request: &ModelScene3d,
    ) -> Result<Self, ModelSceneError> {
        let mut assets = AssetSnapshot::new(world);
        assets.resolve(world, request, LoadMode::Immediate)?;
        let model = PreparedModel::prepare(world, request)?;
        let live = world
            .get::<OwnedModelHierarchy>(root)
            .ok_or(ModelSceneError::MissingRoot(root))?;
        let mut diff = live.diff(world, &model, &assets);
        if !diff.topology_changes.is_empty()
            && let Err(ModelSceneError::ReimportConflict(conflict)) =
                live.sockets(world, &model.source)
        {
            diff.conflicts.push(conflict);
        }
        Ok(diff)
    }
}

/// Missing sockets depend on the live hierarchy, which can change independently of assets.
pub(super) fn socket_released(world: &World, root: Entity) -> bool {
    let Some(ModelSceneFailure(ModelSceneError::ReimportConflict(
        ReimportConflict::MissingSocket(id),
    ))) = world.get::<ModelSceneFailure>(root)
    else {
        return false;
    };
    let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
        return true;
    };
    let Some((&node, _)) = live
        .nodes
        .iter()
        .zip(live.source.nodes())
        .find(|(_, source)| source.id == *id)
    else {
        return true;
    };
    world.get::<Children>(node).is_none_or(|children| {
        children.iter().all(|child| {
            live.nodes.contains(child)
                || live.auto_spring_entities.contains(child)
                || live.propagated.iter().any(|owned| owned.entity == *child)
        })
    })
}

impl OwnedModelHierarchy {
    pub(super) fn diff(
        &self,
        world: &World,
        model: &PreparedModel,
        assets: &AssetSnapshot,
    ) -> ModelReimportDiff {
        let mut diff = ModelReimportDiff::between(&self.source, &model.source);
        model.compare_draws(world, self, &mut diff);
        self.assets.changes(assets, &mut diff);
        diff
    }

    pub(super) fn sockets(
        &self,
        world: &World,
        source: &ModelAsset,
    ) -> Result<Vec<(Entity, EntityUuid)>, ModelSceneError> {
        let owned: HashSet<_> = self
            .nodes
            .iter()
            .copied()
            .chain(self.auto_spring_entities.iter().copied())
            .chain(self.propagated.iter().map(|e| e.entity))
            .collect();
        let ids: HashSet<_> = source.nodes().iter().map(|n| n.id).collect();
        let mut sockets = Vec::new();
        for (&entity, node) in self.nodes.iter().zip(self.source.nodes()) {
            if let Some(children) = world.get::<Children>(entity) {
                for &child in children.iter().filter(|e| !owned.contains(e)) {
                    if !ids.contains(&node.id) {
                        return Err(ModelSceneError::ReimportConflict(
                            ReimportConflict::MissingSocket(node.id),
                        ));
                    }
                    sockets.push((child, node.id));
                }
            }
        }
        Ok(sockets)
    }
}

/// Live CPU-side readiness. Physics means collider inputs exist for each requested draw.
/// Render means components and images are available for extraction. Backend submission
/// and simulation ticks are owned by their respective plugins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelSceneReadiness {
    pub hierarchy_ready: bool,
    pub physics_ready: bool,
    pub render_ready: bool,
}
impl ModelSceneReadiness {
    #[must_use]
    pub fn get(world: &World, root: Entity) -> Self {
        let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
            return Self::default();
        };
        let hierarchy_ready = world.get::<ModelInstance3d>(root).is_some()
            && live
                .nodes
                .iter()
                .all(|&e| world.get::<ModelNode3d>(e).is_some());
        let mut draws = live.propagated.iter().filter(|e| e.is_primitive);
        let has_draws = hierarchy_ready && draws.clone().next().is_some();
        Self {
            hierarchy_ready,
            physics_ready: has_draws
                && live.request.overrides.collider.is_some()
                && draws
                    .clone()
                    .all(|e| world.get::<MeshCollider3d>(e.entity).is_some()),
            render_ready: has_draws
                && live.assets.images_ready(world)
                && draws.all(|e| {
                    world.get::<crate::Mesh3d>(e.entity).is_some()
                        && world.get::<crate::StandardMaterial>(e.entity).is_some()
                }),
        }
    }
}
