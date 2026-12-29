use super::*;

/// Checkpoint of generated tilemap colliders in the originating ECS world. Retains the
/// child entity slots so the solver checkpoint can refer to the same entities after a grid edit.
#[derive(Default)]
pub struct TilemapColliderCheckpoint2d {
    caches: BTreeMap<Entity, TilemapColliders2d>,
    #[cfg(feature = "scene-runtime")]
    grids: BTreeMap<Entity, (TilemapMutationLog, nara_asset::tilemap::TilemapSnapshot)>,
    children: BTreeMap<Entity, SavedChild>,
    #[cfg(feature = "scene-runtime")]
    authored: BTreeMap<Entity, AuthoredGrid>,
}

#[cfg(feature = "scene-runtime")]
struct AuthoredGrid {
    source: TilemapSource,
    intent: Option<TilemapTerrainIntent>,
}

struct SavedChild {
    transform: Transform,
    shape: CompoundCollider2d,
    groups: CollisionGroups2d,
    one_way: Option<OneWayCollider2d>,
}

impl TilemapColliderCheckpoint2d {
    pub fn capture(world: &World) -> Self {
        let mut saved = Self::default();
        let tilemaps = world.component_id::<TilemapColliders2d>();
        #[cfg(feature = "scene-runtime")]
        let logs = world.component_id::<TilemapMutationLog>();
        for arch in world.archetypes().iter() {
            let has_cache = tilemaps.is_some_and(|id| arch.contains(id));
            #[cfg(feature = "scene-runtime")]
            if logs.is_some_and(|id| arch.contains(id)) {
                for row in arch.entities() {
                    if let Some(log) = world.get::<TilemapMutationLog>(row.id()) {
                        saved
                            .grids
                            .insert(row.id(), (log.clone(), log.checkpoint()));
                    }
                }
            }
            if !has_cache {
                continue;
            }
            for row in arch.entities() {
                let Some(cache) = world.get::<TilemapColliders2d>(row.id()) else {
                    continue;
                };
                for &child in cache.entities() {
                    if let (Some(transform), Some(shape), Some(groups)) = (
                        world.get::<Transform>(child),
                        world.get::<CompoundCollider2d>(child),
                        world.get::<CollisionGroups2d>(child),
                    ) {
                        saved.children.insert(
                            child,
                            SavedChild {
                                transform: *transform,
                                shape: shape.clone(),
                                groups: *groups,
                                one_way: world.get::<OneWayCollider2d>(child).copied(),
                            },
                        );
                    }
                }
                saved.caches.insert(row.id(), cache.checkpoint_copy());
            }
        }
        #[cfg(feature = "scene-runtime")]
        for &map in saved.caches.keys().chain(
            saved
                .grids
                .keys()
                .filter(|&e| !saved.caches.contains_key(e)),
        ) {
            if let Some(source) = world.get::<TilemapSource>(map) {
                saved.authored.insert(
                    map,
                    AuthoredGrid {
                        source: source.clone(),
                        intent: world.get::<TilemapTerrainIntent>(map).cloned(),
                    },
                );
            }
        }
        saved
    }

    pub fn entities(&self) -> impl Iterator<Item = Entity> + '_ {
        let entities = self
            .caches
            .iter()
            .flat_map(|(&map, cache)| std::iter::once(map).chain(cache.entities().iter().copied()));
        #[cfg(feature = "scene-runtime")]
        let entities = entities.chain(
            self.grids
                .keys()
                .copied()
                .filter(|map| !self.caches.contains_key(map)),
        );
        entities
    }

    /// Restores logical inputs and reattaches retained children with their generated shapes.
    /// Returns the ID of a required entity if it was explicitly despawned.
    pub fn restore(&self, world: &mut World) -> Result<(), Entity> {
        if let Some(missing) = self
            .entities()
            .find(|&entity| !world.entities().contains_spawned(entity))
        {
            return Err(missing);
        }
        #[cfg(feature = "scene-runtime")]
        for (&map, authored) in &self.authored {
            if world.get::<TilemapSource>(map) != Some(&authored.source) {
                world.entity_mut(map).insert(authored.source.clone());
            }
            if world.get::<TilemapTerrainIntent>(map) != authored.intent.as_ref() {
                if let Some(plane) = &authored.intent {
                    world.entity_mut(map).insert(plane.clone());
                } else {
                    world.entity_mut(map).remove::<TilemapTerrainIntent>();
                }
            }
        }
        #[cfg(feature = "scene-runtime")]
        for (&map, (log, snapshot)) in &self.grids {
            let mut restored = log.clone();
            if let Some(mut stamp) = log.source()
                && let Some(source) = world.entity(map).get_ref::<TilemapSource>()
            {
                stamp.0 = source.last_changed();
                restored = restored.with_source(stamp);
            }
            restored.restore_entity(world, map, snapshot);
        }
        let extra: Vec<_> = world
            .component_id::<TilemapColliders2d>()
            .into_iter()
            .flat_map(|tilemaps| {
                world
                    .archetypes()
                    .iter()
                    .filter(move |arch| arch.contains(tilemaps))
                    .flat_map(|arch| arch.entities().iter().map(|row| row.id()))
            })
            .filter(|entity| !self.caches.contains_key(entity))
            .collect();
        for entity in extra {
            world.entity_mut(entity).remove::<TilemapColliders2d>();
        }
        for (&map, saved) in &self.caches {
            if let Some(current) = world.get::<TilemapColliders2d>(map)
                && Arc::ptr_eq(&current.entities, &saved.entities)
            {
                if current.source != saved.source
                    || current.scale != saved.scale
                    || current.grid_changed != saved.grid_changed
                {
                    let mut current = world
                        .get_mut::<TilemapColliders2d>(map)
                        .expect("existing cache");
                    current.source = saved.source.clone();
                    current.scale = saved.scale;
                    current.grid_changed = saved.grid_changed;
                }
            } else {
                world.entity_mut(map).insert(saved.checkpoint_copy());
            }
            #[cfg(feature = "scene-runtime")]
            if let GridSource::Dynamic { log, .. } = &saved.source
                && let Some(mut cache) = world.get_mut::<TilemapColliders2d>(map)
                && let GridSource::Dynamic { epoch, .. } = &mut cache.source
            {
                *epoch = log.snapshot().epoch();
            }
            for &child in saved.entities() {
                if world.get::<RetiredTilemapCollider>(child).is_some() {
                    world
                        .entity_mut(child)
                        .remove::<(RetiredTilemapCollider, Disabled)>()
                        .insert(ChildOf(map));
                    if let Some(saved) = self.children.get(&child) {
                        let mut child = world.entity_mut(child);
                        child.insert((saved.transform, saved.shape.clone(), saved.groups));
                        if let Some(platform) = saved.one_way {
                            child.insert(platform);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl TilemapColliders2d {
    fn checkpoint_copy(&self) -> Self {
        Self {
            entities: Arc::clone(&self.entities),
            source: self.source.clone(),
            scale: self.scale,
            grid_changed: self.grid_changed,
        }
    }
}
