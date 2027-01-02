//! Portable navigation sections. The caller supplies the same stable entity order
//! on both peers. No ECS index, pointer or process-local link ID is written.
use crate::*;
use hodox::identity as id;
pub use hodox_cook::{
    BinaryBudget, BinaryLimits, PortableCheckpoint, SparseDelta, apply_delta, compute_delta,
    diff::diff_checkpoints,
};
use nara_ecs::{Entity, World};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
};
mod roots;
mod state;
pub(crate) use state::digest_corridor;

const SECTION_HEADER: &[u8; 8] = b"NARNAV\x02\x00";

#[derive(Debug, thiserror::Error)]
pub enum PortableNavError {
    #[cfg(feature = "3d")]
    #[error(transparent)]
    Bake(#[from] crate::rollback::BakeCheckpointError),
    #[error("invalid navigation host checkpoint")]
    Invalid,
    #[error("navigation checkpoint capacity exceeded")]
    Limit,
    #[error("installed navigation products differ")]
    Bundle,
    #[error("navigation checkpoint codec: {0:?}")]
    Cook(hodox_cook::CookError),
}
use PortableNavError::*;
pub(crate) type Result<T> = std::result::Result<T, PortableNavError>;
pub(crate) fn check(valid: bool) -> Result<()> {
    if valid { Ok(()) } else { Err(Invalid) }
}

#[derive(Default)]
struct Tables {
    entities: Vec<Entity>,
    links: Vec<OffMeshLinkId>,
    tokens: Vec<Arc<()>>,
    #[cfg(feature = "3d")]
    publications: Vec<u64>,
    #[cfg(feature = "2d")]
    planar: roots::Catalog<hodox::verim::DVec2, 2>,
    #[cfg(feature = "3d")]
    spatial: roots::Catalog<hodox::verim::DVec3, 3>,
}
#[derive(Default)]
struct Indices {
    links: HashMap<OffMeshLinkId, usize>,
    tokens: HashMap<*const (), usize>,
    #[cfg(feature = "3d")]
    publications: HashMap<u64, usize>,
}
const MAX_ROWS: usize = 1 << 20;
fn charge_rows(budget: &mut BinaryBudget, n: usize, bytes: usize) -> Result<()> {
    if n > MAX_ROWS {
        return Err(Limit);
    }
    budget
        .charge((n as u64).checked_mul(bytes as u64).ok_or(Limit)?)
        .map_err(|_| Limit)
}
fn charge_collection<T>(budget: &mut BinaryBudget, n: usize) -> Result<()> {
    charge_rows(budget, n, size_of::<T>() + 32)
}
pub(crate) struct Writer {
    pub(crate) budget: BinaryBudget,
    indices: Indices,
    out: Vec<u8>,
    tables: Tables,
    ordinals: HashMap<Entity, usize>,
}
pub(crate) struct Reader<'a> {
    input: &'a [u8],
    tables: Tables,
    pub(crate) budget: BinaryBudget,
}
impl Writer {
    pub(crate) fn count<T>(&mut self, n: usize) -> Result<()> {
        charge_collection::<T>(&mut self.budget, n)?;
        self.put(&n)
    }
    // The embedded codec also charges internal allocations and validation work.
    // Run its budgeted decoder on exactly the frames the reader will encounter.
    pub(crate) fn bundle<const D: usize>(&mut self, bytes: &[u8]) -> Result<()> {
        hodox_cook::CookedBundle::<D>::decode_with_budget(bytes, &mut self.budget)?;
        self.blob(bytes)
    }
    pub(crate) fn put(&mut self, v: &impl Wire) -> Result<()> {
        v.write(self)
    }
    fn bytes(&mut self, b: &[u8]) -> Result<()> {
        if self.out.len().saturating_add(b.len())
            > BinaryLimits::default().max_payload_bytes as usize
        {
            return Err(Limit);
        }
        self.out.extend_from_slice(b);
        Ok(())
    }
    pub(crate) fn blob(&mut self, b: &[u8]) -> Result<()> {
        self.put(&b.len())?;
        self.bytes(b)
    }
    pub(crate) fn rows<T: Wire>(&mut self, entries: &HashMap<Entity, T>) -> Result<()> {
        let rows = entries
            .iter()
            .filter_map(|(e, v)| Some((*self.ordinals.get(e)?, v)))
            .collect::<BTreeMap<_, _>>();
        self.count::<(usize, T)>(rows.len())?;
        for (i, v) in rows {
            self.put(&i)?;
            self.put(v)?;
        }
        Ok(())
    }
}
impl<'a> Reader<'a> {
    pub(crate) fn get<T: Wire>(&mut self) -> Result<T> {
        T::read(self)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        self.input.split_off(..n).ok_or(Invalid)
    }
    pub(crate) fn blob(&mut self) -> Result<&'a [u8]> {
        let n = self.get()?;
        self.take(n)
    }
    pub(crate) fn count<T>(&mut self) -> Result<usize> {
        let n = self.get::<usize>()?;
        if n > self.input.len() {
            return Err(Limit);
        }
        charge_collection::<T>(&mut self.budget, n)?;
        Ok(n)
    }
    pub(crate) fn rows<T: Wire>(&mut self) -> Result<HashMap<Entity, T>> {
        self.get::<BTreeMap<usize, T>>()?
            .into_iter()
            .map(|(i, v)| Ok((*self.tables.entities.get(i).ok_or(Invalid)?, v)))
            .collect()
    }
}
pub(crate) trait Wire: Sized {
    fn write(&self, w: &mut Writer) -> Result<()>;
    fn read(r: &mut Reader<'_>) -> Result<Self>;
}
// Field order is the section ABI. Keep each declaration beside its owning type.
macro_rules! record {
    ($t:ty, $($field:ident),+ $(,)?) => {
        impl crate::portable::Wire for $t {
            fn write(&self, w: &mut crate::portable::Writer) -> crate::portable::Result<()> {
                $(w.put(&self.$field)?;)+
                Ok(())
            }
            fn read(r: &mut crate::portable::Reader<'_>) -> crate::portable::Result<Self> {
                Ok(Self { $($field: r.get()?),+ })
            }
        }
    };
}
pub(crate) use record;
macro_rules! numbers {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.bytes(&self.to_le_bytes())
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                Ok(Self::from_le_bytes(r.take(size_of::<Self>())?.try_into().map_err(|_| Invalid)?))
            }
        }
    )*};
}
numbers!(u8, u16, u32, u64, i32);
macro_rules! real {
    ($t:ty) => {
        impl Wire for $t {
            fn write(&self, w: &mut Writer) -> Result<()> {
                check(self.is_finite())?;
                w.put(&self.to_bits())
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                let x = Self::from_bits(r.get()?);
                check(x.is_finite())?;
                Ok(x)
            }
        }
    };
}
real!(f32);
real!(f64);
impl Wire for usize {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&u32::try_from(*self).map_err(|_| Limit)?)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(r.get::<u32>()? as usize)
    }
}
impl Wire for bool {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&u8::from(*self))
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.get::<u8>()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Invalid),
        }
    }
}
impl<T: Wire> Wire for Option<T> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.is_some())?;
        if let Some(v) = self {
            w.put(v)?
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        r.get::<bool>()?.then(|| r.get()).transpose()
    }
}
impl<T: Wire> Wire for Box<T> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(self.as_ref())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Box::new(r.get()?))
    }
}
impl<A: Wire, B: Wire> Wire for (A, B) {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.0)?;
        w.put(&self.1)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok((r.get()?, r.get()?))
    }
}
impl<T: Wire, const N: usize> Wire for [T; N] {
    fn write(&self, w: &mut Writer) -> Result<()> {
        for v in self {
            w.put(v)?
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        (0..N)
            .map(|_| r.get())
            .collect::<Result<Vec<_>>>()?
            .try_into()
            .map_err(|_| Invalid)
    }
}
macro_rules! sequence {
    ($t:ident) => {
        impl<T: Wire> Wire for $t<T> {
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.count::<T>(self.len())?;
                for v in self {
                    w.put(v)?
                }
                Ok(())
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                (0..r.count::<T>()?).map(|_| r.get()).collect()
            }
        }
    };
}
sequence!(Vec);
sequence!(VecDeque);
impl<K: Wire + Ord, V: Wire> Wire for BTreeMap<K, V> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.count::<(K, V)>(self.len())?;
        for (k, v) in self {
            w.put(k)?;
            w.put(v)?
        }
        Ok(())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let mut m = Self::new();
        for _ in 0..r.count::<(K, V)>()? {
            let k = r.get()?;
            check(m.last_key_value().is_none_or(|(p, _)| p < &k))?;
            m.insert(k, r.get()?);
        }
        Ok(m)
    }
}
impl Wire for Entity {
    fn write(&self, w: &mut Writer) -> Result<()> {
        let i = *w.ordinals.get(self).ok_or(Invalid)?;
        w.put(&i)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let i = r.get::<usize>()?;
        r.tables.entities.get(i).copied().ok_or(Invalid)
    }
}
// Tokens are equality classes, numbered by first occurrence. Restores allocate fresh classes.
impl Wire for Arc<()> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        let next = w.indices.tokens.len();
        let i = *w
            .indices
            .tokens
            .entry(Arc::as_ptr(self))
            .or_insert_with(|| {
                // Hold the allocation for the entire pass, including temporary values.
                w.tables.tokens.push(self.clone());
                next
            });
        w.put(&i)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let i = r.get::<usize>()?;
        let t = &mut r.tables.tokens;
        if i == t.len() {
            t.push(Arc::new(()))
        }
        t.get(i).cloned().ok_or(Invalid)
    }
}
impl Wire for OffMeshLinkId {
    fn write(&self, w: &mut Writer) -> Result<()> {
        let next = w.indices.links.len();
        let i = *w.indices.links.entry(*self).or_insert(next);
        w.put(&i)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let i = r.get::<usize>()?;
        let t = &mut r.tables.links;
        if i == t.len() {
            t.push(Self::allocate().map_err(|_| Limit)?)
        }
        t.get(i).copied().ok_or(Invalid)
    }
}
impl From<hodox_cook::CookError> for PortableNavError {
    fn from(e: hodox_cook::CookError) -> Self {
        use hodox::wire::WireError;
        match e {
            hodox_cook::CookError::Wire(
                WireError::BudgetExhausted | WireError::PayloadTooLarge | WireError::Overflow,
            ) => Limit,
            _ => Self::Cook(e),
        }
    }
}
impl Writer {
    fn new(entities: &[Entity], dimension: u8) -> Result<Self> {
        let mut budget = BinaryBudget::default();
        charge_rows(&mut budget, entities.len(), 64)?;
        let ordinals = entities
            .iter()
            .copied()
            .enumerate()
            .map(|(i, e)| (e, i))
            .collect::<HashMap<_, _>>();
        check(ordinals.len() == entities.len())?;
        let mut w = Self {
            budget,
            out: SECTION_HEADER.to_vec(),
            tables: Tables::default(),
            indices: Default::default(),
            ordinals,
        };
        w.put(&dimension)?;
        w.put(&entities.len())?;
        Ok(w)
    }
    fn finish(mut self) -> Result<Vec<u8>> {
        self.bytes(blake3::hash(&self.out).as_bytes())?;
        self.budget
            .charge(self.out.len() as u64)
            .map_err(|_| Limit)?;
        Ok(self.out)
    }
    fn resource<T: nara_ecs::Resource + Wire>(&mut self, world: &World) -> Result<()> {
        let v = world.get_resource::<T>();
        self.put(&v.is_some())?;
        if let Some(v) = v {
            self.put(v)?
        }
        Ok(())
    }
    fn components<T: nara_ecs::Component + Wire>(
        &mut self,
        world: &World,
        entities: &[Entity],
    ) -> Result<()> {
        let rows = entities
            .iter()
            .enumerate()
            .filter_map(|(i, &e)| Some((i, world.get::<T>(e)?)))
            .collect::<Vec<_>>();
        self.count::<(Entity, T)>(rows.len())?;
        for (i, v) in rows {
            self.put(&i)?;
            self.put(v)?
        }
        Ok(())
    }
}
impl<'a> Reader<'a> {
    fn new(
        data: &'a [u8],
        entities: &[Entity],
        dimension: u8,
        limits: BinaryLimits,
    ) -> Result<Self> {
        let safe = BinaryLimits::default();
        if data.len() as u64 > limits.max_payload_bytes.min(safe.max_payload_bytes) {
            return Err(Limit);
        }
        let mut budget = BinaryBudget::new(BinaryLimits {
            max_total_bytes: limits.max_total_bytes.min(safe.max_total_bytes),
            max_payload_bytes: limits.max_payload_bytes.min(safe.max_payload_bytes),
        });
        budget.charge(data.len() as u64).map_err(|_| Limit)?;
        charge_rows(&mut budget, entities.len(), 64)?;
        let (input, hash) = data
            .split_at_checked(data.len().checked_sub(32).ok_or(Invalid)?)
            .ok_or(Invalid)?;
        check(blake3::hash(input).as_bytes() == hash)?;
        let mut r = Self {
            input,
            budget,
            tables: Tables {
                entities: entities.to_vec(),
                ..Default::default()
            },
        };
        check(
            r.take(8)? == SECTION_HEADER
                && r.get::<u8>()? == dimension
                && r.get::<usize>()? == entities.len(),
        )?;
        Ok(r)
    }
    fn components<T: nara_ecs::Component + Wire>(&mut self, w: &World) -> Result<Vec<(Entity, T)>> {
        let mut rows = Vec::new();
        let mut actual = self
            .tables
            .entities
            .iter()
            .copied()
            .filter(|&e| w.get::<T>(e).is_some())
            .collect::<Vec<_>>()
            .into_iter();
        for _ in 0..self.count::<(Entity, T)>()? {
            let e = self.get::<Entity>()?;
            check(actual.next() == Some(e))?;
            rows.push((e, self.get()?));
        }
        check(actual.next().is_none())?;
        Ok(rows)
    }
}
fn install<R: nara_ecs::Resource>(world: &mut World, value: Option<R>) {
    if let Some(v) = value {
        world.insert_resource(v)
    } else {
        world.remove_resource::<R>();
    }
}
fn publish<T: nara_ecs::Component>(world: &mut World, rows: Vec<(Entity, T)>) {
    for (e, v) in rows {
        world.entity_mut(e).insert(v);
    }
}
macro_rules! section {
    ($export:ident, $import:ident, $d:literal, $query:ty, $steering:ty, $agent:ty, $obstacle:ty, $($name:ident: $extra:ty),*) => {
        /// Encode resources and component rows in the caller's stable entity order.
        pub fn $export(world: &World, entities: &[Entity]) -> Result<Vec<u8>> {
            #[cfg(feature="3d")]
            if $d == 3 { crate::tiled::rollback::admit_world(world,true)?; }
            let mut w = Writer::new(entities, $d)?;
            w.resource::<NavRepathConfig>(world)?;
            let query = world.get_resource::<$query>();
            w.put(&query.is_some())?;
            if let Some(q) = query {
                q.write_host(&mut w)?;
            }
            w.resource::<$steering>(world)?;
            $(w.resource::<$extra>(world)?;)*
            w.components::<$agent>(world, entities)?;
            w.components::<$obstacle>(world, entities)?;
            w.components::<NavObstacleIsland>(world, entities)?;
            w.finish()
        }

        /// Validate the entire section against resident products and existing entity
        /// bindings. Publication begins only after the last component has passed.
        pub fn $import(world: &mut World, entities: &[Entity], bytes: &[u8], limits: BinaryLimits) -> Result<()> {
            #[cfg(feature="3d")]
            if $d == 3 { crate::tiled::rollback::admit_world(world,true)?; }
            let mut r = Reader::new(bytes, entities, $d, limits)?;
            let config = r.get::<Option<NavRepathConfig>>()?;
            let query = if r.get::<bool>()? {
                Some(<$query>::read_host(&mut r, world.get_resource::<$query>().ok_or(Bundle)?)?)
            } else {
                check(!world.contains_resource::<$query>())?;
                None
            };
            let steering = r.get::<Option<$steering>>()?;
            check(config.is_some()==world.contains_resource::<NavRepathConfig>() && steering.is_some()==world.contains_resource::<$steering>())?;
            $(let $name = <$extra>::prepare(&mut r, world)?;)*
            let agents = r.components::<$agent>(world)?;
            let obstacles = r.components::<$obstacle>(world)?;
            let islands = r.components::<NavObstacleIsland>(world)?;
            check(r.input.is_empty())?;
            for (_, agent) in &agents {
                agent.validate_portable()?;
            }
            for (_, obstacle) in &obstacles {
                obstacle.validate_portable()?;
            }
            // Re-encode the prepared values before publication. This also rejects
            // noncanonical aliases and any lossy reconstruction in host metadata.
            let mut w = Writer::new(entities, $d)?;
            w.put(&config)?;
            w.put(&query.is_some())?;
            if let Some(q) = &query {
                q.write_host(&mut w)?;
            }
            w.put(&steering)?;
            $(w.put(&$name)?;)*
            w.put(&agents)?;
            w.put(&obstacles)?;
            w.put(&islands)?;
            check(w.finish()? == bytes)?;
            install(world, config);
            install(world, query);
            install(world, steering);
            publish(world, agents);
            publish(world, obstacles);
            publish(world, islands);
            $(install(world, $name);)*
            if let Some(mut latch) = world.get_resource_mut::<crate::repath::RepathLatch>() {
                *latch = Default::default();
            }
            Ok(())
        }
    };
}
#[cfg(feature = "2d")]
section!(
    export_2d,
    import_2d,
    2,
    NavMesh2dQuery,
    NavSteeringState2d,
    NavAgent2d,
    NavObstacle2d,
);
#[cfg(feature = "3d")]
use crate::origin::ObstacleOrigins;
#[cfg(feature = "3d")]
section!(
    export_3d,
    import_3d,
    3,
    NavMesh3dQuery,
    NavSteeringState3d,
    NavAgent3d,
    NavObstacle3d,
    origins: ObstacleOrigins,
    tiles: TiledNavMesh3d,
    focus: NavTileBakeFocus,
    settings: TiledNavMeshBakeSettings
);
#[cfg(feature = "3d")]
impl Wire for ObstacleOrigins {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.rows(&self.0)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self(r.rows()?))
    }
}
#[cfg(feature = "3d")]
trait Prepare: Wire + nara_ecs::Resource {
    fn prepare(r: &mut Reader<'_>, world: &World) -> Result<Option<Self>> {
        let value = r.get::<Option<Self>>()?;
        check(value.is_some() == world.contains_resource::<Self>())?;
        Ok(value)
    }
}
#[cfg(feature = "3d")]
impl Prepare for ObstacleOrigins {}
#[cfg(feature = "3d")]
impl Prepare for NavTileBakeFocus {}
#[cfg(feature = "3d")]
impl Prepare for TiledNavMeshBakeSettings {
    fn prepare(r: &mut Reader<'_>, world: &World) -> Result<Option<Self>> {
        let v = r.get::<Option<Self>>()?;
        check(v.is_some() == world.contains_resource::<Self>())?;
        crate::tiled::rollback::admit(None, v.as_ref(), true)?;
        Ok(v)
    }
}
#[cfg(feature = "3d")]
impl Writer {
    pub(crate) fn publication(&mut self, p: u64) -> Result<()> {
        let next = self.indices.publications.len();
        let i = *self.indices.publications.entry(p).or_insert(next);
        self.put(&i)
    }
}
#[cfg(feature = "3d")]
impl Reader<'_> {
    pub(crate) fn publication(&mut self) -> Result<u64> {
        let i = self.get::<usize>()?;
        let v = &mut self.tables.publications;
        if i == v.len() {
            v.push(crate::tiled::fresh_publication().ok_or(Limit)?)
        }
        v.get(i).copied().ok_or(Invalid)
    }
}
#[cfg(feature = "3d")]
impl Prepare for TiledNavMesh3d {
    fn prepare(r: &mut Reader<'_>, world: &World) -> Result<Option<Self>> {
        let mut grid = r.get::<Option<Self>>()?;
        match (&mut grid, world.get_resource::<Self>()) {
            (Some(g), Some(old)) => {
                let signature = r.get::<Option<(Option<[u8; 32]>, f32)>>()?;
                if matches!(signature, Some((None, _))) {
                    return Err(crate::rollback::BakeCheckpointError::MissingFingerprint.into());
                }
                if signature != old.baker_signature() {
                    return Err(Bundle);
                }
                g.bind_installed(old, r)?;
                g.rebind_obstacle_order(world);
            }
            (None, None) => (),
            _ => return Err(Bundle),
        }
        Ok(grid)
    }
}

#[cfg(all(test, feature = "3d"))]
mod tests;
