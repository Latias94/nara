use super::*;

/// Checkpoint of generated tilemap colliders in the originating ECS world. Retains the
/// child entity slots so the solver checkpoint can refer to the same entities after a grid edit.
pub struct TilemapColliderCheckpoint2d(BTreeMap<Entity, TilemapColliders2d>);

impl TilemapColliderCheckpoint2d {
    pub fn capture(world: &World) -> Self {
        Self(
            world
                .iter_entities()
                .filter_map(|row| {
                    Some((row.id(), row.get::<TilemapColliders2d>()?.checkpoint_copy()))
                })
                .collect(),
        )
    }

    pub fn entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.0
            .iter()
            .flat_map(|(&map, cache)| std::iter::once(map).chain(cache.entities().iter().copied()))
    }

    /// Restores cache ownership and reattaches retained collider children. The caller also
    /// restores their transforms and physics components from the same boundary.
    /// Returns the ID of a required entity if it was explicitly despawned.
    pub fn restore(&self, world: &mut World) -> Result<(), Entity> {
        if let Some(missing) = self
            .entities()
            .find(|&entity| !world.entities().contains_spawned(entity))
        {
            return Err(missing);
        }
        let extra: Vec<_> = world
            .iter_entities()
            .filter(|row| row.contains::<TilemapColliders2d>() && !self.0.contains_key(&row.id()))
            .map(|row| row.id())
            .collect();
        for entity in extra {
            world.entity_mut(entity).remove::<TilemapColliders2d>();
        }
        for (&map, saved) in &self.0 {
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
            for &child in saved.entities() {
                if world.get::<RetiredTilemapCollider>(child).is_some() {
                    world
                        .entity_mut(child)
                        .remove::<(RetiredTilemapCollider, Disabled)>()
                        .insert(ChildOf(map));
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
