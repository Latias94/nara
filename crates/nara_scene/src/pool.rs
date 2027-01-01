use nara_core::MemoryPressureLevel;
use nara_ecs::{ChildOf, Children, Component, Disabled, Entity, Resource, World};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub type PoolKey = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityPoolConfig {
    /// Reserved idle slots. Use prewarm to populate them.
    pub initial_capacity: usize,
    /// Zero evicts every release. The default is unlimited.
    pub max_idle: usize,
}

impl Default for EntityPoolConfig {
    fn default() -> Self {
        Self {
            initial_capacity: 0,
            max_idle: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub active: usize,
    pub idle: usize,
    pub total_spawns: u64,
    pub total_reuses: u64,
    /// Despawns caused by the idle limit or an explicit clear.
    pub total_evictions: u64,
}

// Each marker owns one live count. Dropping it also accounts for external
// despawns, including cascades while the pool is borrowed out of the world.
#[derive(Default)]
struct Membership {
    key: PoolKey,
    active: AtomicUsize,
    idle: AtomicUsize,
}

#[derive(Component)]
struct PooledEntity {
    owner: Arc<Membership>,
    idle: bool,
    disabled_children: Vec<Entity>,
}

impl PooledEntity {
    fn counter(&self) -> &AtomicUsize {
        if self.idle {
            &self.owner.idle
        } else {
            &self.owner.active
        }
    }

    fn set_idle(&mut self, idle: bool) {
        self.counter().fetch_sub(1, Ordering::Relaxed);
        self.idle = idle;
        self.counter().fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for PooledEntity {
    fn drop(&mut self) {
        self.counter().fetch_sub(1, Ordering::Relaxed);
    }
}

struct Bucket {
    owner: Arc<Membership>,
    idle: Vec<Entity>,
    max_idle: usize,
    limit: usize,
    totals: PoolStats,
}

impl Bucket {
    fn tag(&mut self, world: &mut World, entity: Entity, idle: bool) {
        let marker = PooledEntity {
            owner: self.owner.clone(),
            idle,
            disabled_children: Vec::new(),
        };
        marker.counter().fetch_add(1, Ordering::Relaxed);
        world.entity_mut(entity).insert(marker);
        self.totals.total_spawns += 1;
    }

    fn compact(&mut self, world: &World) {
        if self.idle.len() != self.owner.idle.load(Ordering::Relaxed) {
            self.idle.retain(|&entity| {
                world
                    .get::<PooledEntity>(entity)
                    .is_some_and(|tag| tag.idle && Arc::ptr_eq(&tag.owner, &self.owner))
            });
        }
    }

    fn is_descendant(world: &World, ancestor: Entity, mut node: Entity) -> bool {
        let mut hops = 0usize;
        while let Some(child_of) = world.get::<nara_ecs::ChildOf>(node) {
            let parent = child_of.parent();
            if parent == ancestor {
                return true;
            }
            if world.get::<PooledEntity>(parent).is_some() || hops >= 1024 {
                return false;
            }
            node = parent;
            hops += 1;
        }
        false
    }

    fn park(&mut self, world: &mut World, entity: Entity) {
        world.entity_mut(entity).insert(Disabled);
        if !world
            .get::<PooledEntity>(entity)
            .is_some_and(|tag| tag.idle && Arc::ptr_eq(&tag.owner, &self.owner))
        {
            return;
        }
        let mut pending = world
            .get::<Children>(entity)
            .map(|c| c.to_vec())
            .unwrap_or_default();
        let mut visited = nara_ecs::bevy_ecs::entity::EntityHashSet::default();
        let mut disabled = Vec::new();
        while let Some(node) = pending.pop() {
            // Independently pooled subtrees have their own enable/disable lifecycle.
            if !visited.insert(node) || world.get::<PooledEntity>(node).is_some() {
                continue;
            }
            if let Some(children) = world.get::<Children>(node) {
                pending.extend_from_slice(children);
            }
            if let Ok(mut child) = world.get_entity_mut(node)
                && !child.contains::<Disabled>()
            {
                child.insert(Disabled);
                disabled.push(node);
            }
        }
        if let Some(mut tag) = world.get_mut::<PooledEntity>(entity)
            && tag.idle
            && Arc::ptr_eq(&tag.owner, &self.owner)
        {
            tag.disabled_children = disabled;
            self.idle.push(entity);
        }
    }

    fn pop(&mut self, world: &mut World) -> Option<Entity> {
        while let Some(entity) = self.idle.pop() {
            if let Some(mut tag) = world.get_mut::<PooledEntity>(entity)
                && tag.idle
                && Arc::ptr_eq(&tag.owner, &self.owner)
            {
                tag.set_idle(false);
                let children = std::mem::take(&mut tag.disabled_children);
                for child in children {
                    if Self::is_descendant(world, entity, child)
                        && let Ok(mut child_mut) = world.get_entity_mut(child)
                    {
                        child_mut.remove::<Disabled>();
                    }
                }
                return Some(entity);
            }
        }
        None
    }

    fn evict_idle(&mut self, world: &mut World, count: usize) {
        for entity in self.idle.drain(..count) {
            if world
                .get::<PooledEntity>(entity)
                .is_some_and(|tag| tag.idle && Arc::ptr_eq(&tag.owner, &self.owner))
                && evict(world, entity)
            {
                self.totals.total_evictions += 1;
            }
        }
    }
}

/// Per-world LIFO pools. Use World::resource_scope to borrow the pool alongside
/// its world. Factories must return fresh live entities and reset must keep them alive.
#[derive(Resource, Default)]
pub struct EntityPool {
    buckets: BTreeMap<PoolKey, Bucket>,
    pressure: MemoryPressureLevel,
}

fn idle_limit(level: MemoryPressureLevel, configured: usize, live: usize) -> usize {
    match level {
        MemoryPressureLevel::Nominal => configured,
        MemoryPressureLevel::Elevated => match configured {
            usize::MAX => (live / 2).max(1),
            finite => finite / 2,
        },
        MemoryPressureLevel::Critical => 0,
    }
}

// Detach each independent pooled subtree before Bevy cascades the despawn.
fn evict(world: &mut World, entity: Entity) -> bool {
    if let Some(children) = world.get::<Children>(entity) {
        let mut pending = children.to_vec();
        let mut visited = std::collections::HashSet::from([entity]);
        while let Some(child) = pending.pop() {
            if !visited.insert(child) {
                continue;
            }
            if world.get::<PooledEntity>(child).is_some() {
                world.entity_mut(child).remove::<ChildOf>();
            } else if let Some(children) = world.get::<Children>(child) {
                pending.extend_from_slice(children);
            }
        }
    }
    world.despawn(entity)
}

impl EntityPool {
    /// Elevated halves finite limits and snapshots half the live idle inventory
    /// for unlimited pools on entry, keeping at least one reusable slot. Critical releases all idle storage.
    pub fn trim_for_pressure(&mut self, world: &mut World, level: MemoryPressureLevel) {
        for bucket in self.buckets.values_mut() {
            bucket.compact(world);
            if self.pressure != level {
                bucket.limit = idle_limit(level, bucket.max_idle, bucket.idle.len());
            }
            let excess = bucket.idle.len().saturating_sub(bucket.limit);
            bucket.evict_idle(world, excess);
            if level == MemoryPressureLevel::Critical {
                bucket.idle.shrink_to_fit();
            }
        }
        self.pressure = level;
    }

    /// First registration wins, preserving any live entities in the bucket.
    pub fn register_pool(&mut self, key: impl Into<String>, config: EntityPoolConfig) {
        let limit = idle_limit(self.pressure, config.max_idle, 0);
        self.buckets
            .entry(key.into())
            .or_insert_with_key(|key| Bucket {
                owner: Arc::new(Membership {
                    key: key.clone(),
                    ..Default::default()
                }),
                idle: Vec::with_capacity(config.initial_capacity.min(limit)),
                limit,
                max_idle: config.max_idle,
                totals: PoolStats::default(),
            });
    }

    fn bucket(&mut self, key: &str) -> &mut Bucket {
        if !self.buckets.contains_key(key) {
            self.register_pool(key, EntityPoolConfig::default());
        }
        self.buckets.get_mut(key).unwrap()
    }

    /// Adds up to count disabled entities. Unknown keys use the default config.
    pub fn prewarm(
        &mut self,
        world: &mut World,
        key: &str,
        count: usize,
        mut factory: impl FnMut(&mut World) -> Entity,
    ) -> usize {
        let bucket = self.bucket(key);
        bucket.compact(world);
        let count = count.min(bucket.limit.saturating_sub(bucket.idle.len()));
        for _ in 0..count {
            let entity = factory(world);
            bucket.tag(world, entity, true);
            bucket.park(world, entity);
        }
        count
    }

    /// Resets both freshly spawned and reused entities after enabling them.
    pub fn acquire(
        &mut self,
        world: &mut World,
        key: &str,
        factory: impl FnOnce(&mut World) -> Entity,
        reset: impl FnOnce(&mut World, Entity),
    ) -> Entity {
        let bucket = self.bucket(key);
        let entity = if let Some(entity) = bucket.pop(world) {
            bucket.totals.total_reuses += 1;
            entity
        } else {
            let entity = factory(world);
            bucket.tag(world, entity, false);
            entity
        };
        world.entity_mut(entity).remove::<Disabled>();
        reset(world, entity);
        entity
    }

    /// Returns false for stale, foreign or already released entities. The hook
    /// runs once for each accepted release, before disabling or eviction.
    pub fn release(
        &mut self,
        world: &mut World,
        entity: Entity,
        on_release: impl FnOnce(&mut World, Entity),
    ) -> bool {
        let Some(tag) = world.get::<PooledEntity>(entity) else {
            return false;
        };
        let Some(bucket) = self.buckets.get_mut(&tag.owner.key) else {
            return false;
        };
        if tag.idle || !Arc::ptr_eq(&tag.owner, &bucket.owner) {
            return false;
        }
        on_release(world, entity);
        bucket.compact(world);
        let Some(mut tag) = world.get_mut::<PooledEntity>(entity) else {
            return true;
        };
        if tag.idle || !Arc::ptr_eq(&tag.owner, &bucket.owner) {
            return false;
        }
        if bucket.idle.len() < bucket.limit {
            tag.set_idle(true);
            bucket.park(world, entity);
        } else if evict(world, entity) {
            bucket.totals.total_evictions += 1;
        }
        true
    }

    pub fn stats(&self, key: &str) -> PoolStats {
        let Some(bucket) = self.buckets.get(key) else {
            return PoolStats::default();
        };
        PoolStats {
            active: bucket.owner.active.load(Ordering::Relaxed),
            idle: bucket.owner.idle.load(Ordering::Relaxed),
            ..bucket.totals
        }
    }

    /// Evicts idle entities and retains the bucket configuration and counters.
    pub fn clear(&mut self, world: &mut World, key: &str) {
        if let Some(bucket) = self.buckets.get_mut(key) {
            let count = bucket.idle.len();
            bucket.evict_idle(world, count);
        }
    }
}
