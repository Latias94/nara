//! Plugin-owned checkpoints for fixed systems whose concrete types cannot be linked by a driver.
use crate::App;
use nara_ecs::{Component, Entity, World, bevy_ecs::component::Mutable};
use std::time::Duration;

pub type FixedRestore = Box<dyn Fn(&mut World) + Send + Sync>;

/// Registers native clones, a simulation scope and a canonical encoding together.
/// The snapshot must not own irreversible presentation resources.
pub trait FixedCheckpoint: Component<Mutability = Mutable> + Clone {
    const KEY: &'static str;
    fn fixed(&self) -> bool;
    fn related(&self, _world: &World, _owner: Entity, _entities: &mut Vec<Entity>) {}
    fn encode(&self, world: &World, owner: Entity, out: &mut FixedBytes<'_>);
    /// Merge only simulation-owned state for components shared with presentation clocks.
    fn restore(&mut self, saved: &Self) {
        self.clone_from(saved);
    }
    /// Return true to retain a host-owned remainder on a component added after capture.
    fn prune(&mut self) -> bool {
        false
    }
    fn capture_related(_world: &World, _owners: &[Entity]) -> FixedRestore {
        Box::new(|_| {})
    }
    fn encode_shared(_world: &World, _out: &mut FixedBytes<'_>) {}
}

/// Length-framed little-endian input to the driver's simulation digest. Entity references
/// use the driver's stable simulation ordinals rather than allocator slots.
pub struct FixedBytes<'a> {
    bytes: Vec<u8>,
    finite: bool,
    ordinal: &'a dyn Fn(Entity) -> Option<u64>,
}
impl<'a> FixedBytes<'a> {
    pub fn new(ordinal: &'a dyn Fn(Entity) -> Option<u64>) -> Self {
        Self {
            bytes: Vec::new(),
            finite: true,
            ordinal,
        }
    }
    pub fn try_finish(self) -> Option<Vec<u8>> {
        self.finite.then_some(self.bytes)
    }
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
    pub fn bytes(&mut self, b: &[u8]) {
        self.len_prefix(b.len());
        self.bytes.extend_from_slice(b);
    }
    pub fn text(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    pub fn flag(&mut self, b: bool) {
        self.tag(u8::from(b));
    }
    pub fn tag(&mut self, v: u8) {
        self.bytes.push(v);
    }
    pub fn u64(&mut self, v: u64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    pub fn len_prefix(&mut self, v: usize) {
        self.u64(v as u64);
    }
    pub fn f32(&mut self, v: f32) {
        self.finite &= v.is_finite();
        self.bytes.extend_from_slice(&(v + 0.0).to_le_bytes());
    }
    pub fn floats(&mut self, values: impl IntoIterator<Item = f32>) {
        for v in values {
            self.f32(v);
        }
    }
    pub fn f64(&mut self, v: f64) {
        self.finite &= v.is_finite();
        self.bytes.extend_from_slice(&(v + 0.0).to_le_bytes());
    }
    pub fn duration(&mut self, d: Duration) {
        self.u64(d.as_secs());
        self.u64(d.subsec_nanos().into());
    }
    pub fn entity(&mut self, e: Entity) {
        self.u64(self.order(e));
    }
    pub fn order(&self, e: Entity) -> u64 {
        (self.ordinal)(e).unwrap_or(u64::MAX)
    }
    pub fn option<T>(&mut self, v: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.flag(v.is_some());
        if let Some(v) = v {
            write(self, v);
        }
    }
}

pub(crate) struct Hooks {
    entities: fn(&World, &mut Vec<Entity>),
    encode: fn(&World, &[Entity], &mut FixedBytes<'_>),
}
fn owners<T: FixedCheckpoint>(world: &World) -> impl Iterator<Item = (Entity, &T)> {
    let id = world.component_id::<T>();
    world
        .archetypes()
        .iter()
        .filter(move |a| id.is_some_and(|id| a.contains(id)))
        .flat_map(|a| a.entities())
        .filter_map(|row| {
            let value = world.get::<T>(row.id())?;
            value.fixed().then_some((row.id(), value))
        })
}
fn capture<T: FixedCheckpoint>(world: &World) -> FixedRestore {
    let rows: std::collections::BTreeMap<_, _> =
        owners::<T>(world).map(|(e, v)| (e, v.clone())).collect();
    let related = T::capture_related(world, &rows.keys().copied().collect::<Vec<_>>());
    Box::new(move |world| {
        let extra: Vec<_> = owners::<T>(world)
            .filter_map(|(e, _)| (!rows.contains_key(&e)).then_some(e))
            .collect();
        for e in extra {
            if !world.get_mut::<T>(e).is_some_and(|mut value| value.prune()) {
                world.entity_mut(e).remove::<T>();
            }
        }
        for (&e, value) in &rows {
            if let Some(mut current) = world.get_mut::<T>(e) {
                current.restore(value);
            } else if let Ok(mut row) = world.get_entity_mut(e) {
                row.insert(value.clone());
            }
        }
        related(world);
    })
}
impl App {
    pub fn register_fixed_checkpoint<T: FixedCheckpoint>(&mut self) {
        if !self.fixed_hooks.contains_key(T::KEY) {
            self.fixed_resource_checkpoints.push(capture::<T>);
        }
        self.fixed_hooks.insert(
            T::KEY,
            Hooks {
                entities: |world, out| {
                    for (e, v) in owners::<T>(world) {
                        out.push(e);
                        v.related(world, e, out);
                    }
                },
                encode: |world, entities, out| {
                    for &e in entities {
                        if let Some(v) = world.get::<T>(e).filter(|v| v.fixed()) {
                            out.flag(true);
                            out.entity(e);
                            v.encode(world, e, out);
                        }
                    }
                    out.flag(false);
                    T::encode_shared(world, out);
                },
            },
        );
    }
    pub fn fixed_checkpoint_entities(&self, entities: &mut Vec<Entity>) {
        for hooks in self.fixed_hooks.values() {
            (hooks.entities)(&self.world, entities);
        }
    }
    pub fn encode_fixed_checkpoints(&self, ordered: &[Entity], out: &mut FixedBytes<'_>) {
        for (key, hooks) in &self.fixed_hooks {
            out.text(key);
            (hooks.encode)(&self.world, ordered, out);
        }
    }
}
