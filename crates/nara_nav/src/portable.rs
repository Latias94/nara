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
    ($export:ident, $import:ident, $d:literal, $query:ty, $steering:ty, $agent:ty, $obstacle:ty, $($extra:ty),*) => {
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
            let extra = ($(<$extra>::prepare(&mut r, world)?,)*);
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
            extra.write(&mut w)?;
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
            Extra::publish(extra, world);
            if let Some(mut latch) = world.get_resource_mut::<crate::repath::RepathLatch>() {
                *latch = Default::default();
            }
            Ok(())
        }
    };
}
trait Extra {
    fn write(&self, w: &mut Writer) -> Result<()>;
    fn publish(self, world: &mut World);
}
impl Extra for () {
    fn write(&self, _: &mut Writer) -> Result<()> {
        Ok(())
    }
    fn publish(self, _: &mut World) {}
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
    ObstacleOrigins,
    TiledNavMesh3d,
    NavTileBakeFocus,
    TiledNavMeshBakeSettings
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
impl Extra
    for (
        Option<ObstacleOrigins>,
        Option<TiledNavMesh3d>,
        Option<NavTileBakeFocus>,
        Option<TiledNavMeshBakeSettings>,
    )
{
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.0)?;
        w.put(&self.1)?;
        w.put(&self.2)?;
        w.put(&self.3)
    }
    fn publish(self, w: &mut World) {
        install(w, self.0);
        install(w, self.1);
        install(w, self.2);
        install(w, self.3)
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
            }
            (None, None) => (),
            _ => return Err(Bundle),
        }
        Ok(grid)
    }
}

#[cfg(all(test, feature = "3d"))]
mod tests {
    use super::*;
    use glam::Vec3;
    #[test]
    fn interning_uses_first_encounter_and_preserves_aliases() {
        let encode = |reverse: bool| {
            let mut writer = Writer::new(&[], 3).unwrap();
            let mut tokens = (0..128).map(|_| Arc::new(())).collect::<Vec<_>>();
            let mut handles = (0..128)
                .map(|_| OffMeshLinkId::allocate().unwrap())
                .collect::<Vec<_>>();
            if reverse {
                tokens.reverse();
                handles.reverse();
            }
            for i in (0..128).chain((0..128).rev()) {
                writer.put(&tokens[i]).unwrap();
                writer.put(&handles[i]).unwrap();
                writer
                    .publication(if reverse { 127 - i as u64 } else { i as u64 })
                    .unwrap();
            }
            assert_eq!(writer.indices.tokens.len(), 128);
            assert_eq!(writer.indices.links.len(), 128);
            assert_eq!(writer.indices.publications.len(), 128);
            writer.finish().unwrap()
        };
        assert_eq!(encode(false), encode(true));
    }
    #[test]
    fn writer_and_reader_share_row_entity_and_cumulative_limits() {
        let mut w = Writer::new(&[], 3).unwrap();
        assert!(matches!(w.put(&vec![0u8; MAX_ROWS + 1]), Err(Limit)));
        assert!(matches!(w.count::<(usize, u8)>(MAX_ROWS + 1), Err(Limit)));
        let mut budget = BinaryBudget::default();
        charge_rows(&mut budget, MAX_ROWS, 64).unwrap();
        assert!(matches!(
            charge_rows(&mut budget, MAX_ROWS + 1, 64),
            Err(Limit)
        ));
        let values = vec![3u8; MAX_ROWS];
        w.put(&values).unwrap();
        let bytes = w.finish().unwrap();
        let mut r = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
        assert_eq!(r.get::<Vec<u8>>().unwrap(), values);
        let mut w = Writer::new(&[], 3).unwrap();
        w.budget
            .charge(BinaryLimits::default().max_total_bytes - 64)
            .unwrap();
        assert!(matches!(w.put(&vec![1u64; 2]), Err(Limit)));
        #[cfg(feature = "2d")]
        {
            let entities = vec![Entity::PLACEHOLDER; MAX_ROWS + 1];
            assert!(matches!(export_2d(&World::new(), &entities), Err(Limit)));
            assert!(matches!(
                Reader::new(&bytes, &entities, 3, Default::default()),
                Err(Limit)
            ));
        }
    }
    #[test]
    fn shared_product_charges_every_reconstruction_on_both_sides() {
        let mesh = Arc::new(tiles(0.).next().unwrap().1.mesh().clone());
        let a = NavMesh3dQuery::new(mesh.clone()).unwrap();
        let b = NavMesh3dQuery::new(mesh).unwrap();
        let mut w = Writer::new(&[], 3).unwrap();
        a.write_host(&mut w).unwrap();
        let first = w.budget.used();
        b.write_host(&mut w).unwrap();
        let work = w.budget.used();
        assert!(work > first);
        let data = w.finish().unwrap();
        let total = work + data.len() as u64;
        for limit in [total - 1, total] {
            let limits = BinaryLimits {
                max_total_bytes: limit,
                ..Default::default()
            };
            let mut r = Reader::new(&data, &[], 3, limits).unwrap();
            NavMesh3dQuery::read_host(&mut r, &a).unwrap();
            let read = NavMesh3dQuery::read_host(&mut r, &b);
            assert_eq!(read.is_ok(), limit == total);
            let mut w = Writer::new(&[], 3).unwrap();
            w.budget = BinaryBudget::new(limits);
            a.write_host(&mut w).unwrap();
            b.write_host(&mut w).unwrap();
            assert_eq!(matches!(w.finish(), Err(Limit)), limit < total);
        }
    }
    #[test]
    fn dynamic_area_and_old_recipe_use_their_own_products() {
        let make =
            |y| NavMesh3dQuery::new(Arc::new(tiles(y).next().unwrap().1.mesh().clone())).unwrap();
        let old = make(2.);
        let path = old
            .find_path(Vec3::new(1., 2., 1.), Vec3::new(6., 2., 6.), 0.)
            .unwrap();
        let mut q = make(0.);
        q.set_triangle_area(0, NavAreaId(1)).unwrap();
        let digest = q.world_digest();
        let mut source = World::new();
        source.insert_resource(q);
        let mut agent = NavAgent3d::default();
        agent.follow_path(path);
        let e = source.spawn(agent).id();
        let bytes = export_3d(&source, &[e]).unwrap();
        let mut target = World::new();
        target.insert_resource(make(0.));
        let t = target.spawn(NavAgent3d::default()).id();
        import_3d(&mut target, &[t], &bytes, Default::default()).unwrap();
        assert_eq!(target.resource::<NavMesh3dQuery>().world_digest(), digest);
        assert_eq!(bytes, export_3d(&target, &[t]).unwrap());
        target.insert_resource(make(1.));
        assert!(matches!(
            import_3d(&mut target, &[t], &bytes, Default::default()),
            Err(Bundle)
        ));
    }
    #[test]
    fn partial_import_cannot_remove_plugin_resources_or_publish_earlier_rows() {
        for omit_origins in [false, true] {
            let mut target = World::new();
            target.insert_resource(ObstacleOrigins::default());
            target.insert_resource(NavTileBakeFocus(Some(Vec3::X)));
            let before = export_3d(&target, &[]).unwrap();
            let mut source = World::new();
            if omit_origins {
                source.insert_resource(NavTileBakeFocus(Some(Vec3::Y)));
            } else {
                source.insert_resource(ObstacleOrigins::default());
            }
            let bytes = export_3d(&source, &[]).unwrap();
            assert!(import_3d(&mut target, &[], &bytes, Default::default()).is_err());
            assert_eq!(export_3d(&target, &[]).unwrap(), before);
            assert!(import_3d(&mut source, &[], &before, Default::default()).is_err());
            assert_eq!(export_3d(&source, &[]).unwrap(), bytes);
        }
    }

    #[test]
    fn import_rejects_nonportable_work_before_publication() {
        use crate::rollback::BakeCheckpointError;
        let mut w = Writer::new(&[], 3).unwrap();
        w.put(&crate::tiled::DirtyNavTiles::default()).unwrap();
        let n = w.out.len();
        w.out[n - 4..].copy_from_slice(&1u32.to_le_bytes());
        let bytes = w.finish().unwrap();
        let mut reader = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
        assert!(matches!(
            reader.get::<crate::tiled::DirtyNavTiles>(),
            Err(Bake(BakeCheckpointError::Unsettled))
        ));

        let mut target = world();
        target.insert_resource(TiledNavMeshBakeSettings {
            deterministic: true,
            ..Default::default()
        });
        let mut w = Writer::new(&[], 3).unwrap();
        w.put(&Some(TiledNavMeshBakeSettings::default())).unwrap();
        let bytes = w.finish().unwrap();
        let mut reader = Reader::new(&bytes, &[], 3, Default::default()).unwrap();
        assert!(matches!(
            TiledNavMeshBakeSettings::prepare(&mut reader, &target),
            Err(Bake(BakeCheckpointError::Settings))
        ));
        assert!(target.resource::<TiledNavMeshBakeSettings>().deterministic);
    }

    #[test]
    fn imported_connectivity_uses_the_new_decision_authority() {
        let mut world = World::new();
        let mesh = tiles(0.).next().unwrap().1.mesh().clone();
        let mut query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let old = query.stage_connectivity(false).unwrap();
        world.insert_resource(query);
        let bytes = export_3d(&world, &[]).unwrap();
        import_3d(&mut world, &[], &bytes, Default::default()).unwrap();
        let mut query = world.resource_mut::<NavMesh3dQuery>();
        assert!(query.cancel_connectivity(&old).is_err());
        let active = query.connectivity_token().unwrap();
        query.finalize_connectivity(&active).unwrap();
        assert!(query.stage_connectivity(true).is_ok());
    }
    #[test]
    fn portable_binding_checks_the_envelope_before_a_first_mount() {
        let mut target = World::new();
        let grid = |radius| {
            TiledNavMesh3d::new_with_profile(
                Default::default(),
                id::AgentProfile::new(radius, 2., 0.5, 1.).unwrap(),
            )
            .unwrap()
        };
        target.insert_resource(grid(0.4));
        let bytes = export_3d(&target, &[]).unwrap();
        target.insert_resource(grid(0.5));
        let previous = export_3d(&target, &[]).unwrap();
        assert!(import_3d(&mut target, &[], &bytes, Default::default()).is_err());
        assert_eq!(export_3d(&target, &[]).unwrap(), previous);
    }
    fn tiles(y: f32) -> impl Iterator<Item = (NavTileCoord, NavMeshTile3d)> {
        (0..2).map(move |x| {
            let p = Vec3::new(x as f32 * 8., y, 0.);
            let mesh = NavMesh3dAsset::new(
                vec![
                    p,
                    p + Vec3::X * 8.,
                    p + Vec3::new(8., 0., 8.),
                    p + Vec3::Z * 8.,
                ],
                vec![[0, 1, 2], [0, 2, 3]],
            )
            .unwrap();
            (NavTileCoord::new(x, 0), NavMeshTile3d::new(mesh))
        })
    }
    fn world() -> World {
        let mut w = World::new();
        let mut g = TiledNavMesh3d::new(NavTileConfig {
            tile_size: 8.,
            ..Default::default()
        })
        .unwrap();
        g.prepare_batch(tiles(0.), owner(1)).unwrap();
        g.decide_batch(true).unwrap();
        w.insert_resource(g);
        w
    }
    fn owner(generation: u64) -> hodox::TileOwner {
        hodox::TileOwner {
            region: 1,
            instance: generation,
            generation,
        }
    }
    #[test]
    fn different_products_at_the_same_addresses_survive_cancel_and_finalize() {
        let mut source = world();
        source
            .resource_mut::<TiledNavMesh3d>()
            .prepare_batch(tiles(2.), owner(2))
            .unwrap();
        let bytes = export_3d(&source, &[]).unwrap();
        assert_eq!(&bytes[..9], b"NARNAV\x02\x00\x03");
        for accept in [false, true] {
            let mut target = world();
            import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
            assert_eq!(export_3d(&target, &[]).unwrap(), bytes);
            let mut g = target.resource_mut::<TiledNavMesh3d>();
            let tile = id::TileCoord(0, 0);
            assert_eq!(g.view().tile_owner(tile), Some(owner(1)));
            assert_eq!(
                g.provisional_view().unwrap().tile_owner(tile),
                Some(owner(2))
            );
            g.decide_batch(accept).unwrap();
            let y = if accept { 2. } else { 0. };
            assert!(
                g.find_path(Vec3::new(1., y, 1.), Vec3::new(15., y, 1.), 0.)
                    .is_some()
            );
            let bytes = export_3d(&target, &[]).unwrap();
            import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
        }
    }
    #[test]
    fn invalid_host_and_budget_rejection_leave_live_authority_intact() {
        let mut world = world();
        let q = NavMesh3dQuery::default();
        let edit = q.prepare_connectivity(false);
        world.insert_resource(q);
        let original = export_3d(&world, &[]).unwrap();
        let mut bad = original.clone();
        bad[13] = 2;
        let n = bad.len() - 32;
        let hash = blake3::hash(&bad[..n]);
        bad[n..].copy_from_slice(hash.as_bytes());
        assert!(import_3d(&mut world, &[], &bad, Default::default()).is_err());
        assert!(
            import_3d(
                &mut world,
                &[],
                &original,
                BinaryLimits {
                    max_total_bytes: original.len() as u64,
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert_eq!(export_3d(&world, &[]).unwrap(), original);
        world
            .resource_mut::<NavMesh3dQuery>()
            .publish_connectivity(edit)
            .unwrap();
    }

    #[test]
    fn split_cooked_surface_restores_its_shared_borders_and_bake_queue() {
        let mesh = NavMesh3dAsset::new(
            vec![
                Vec3::ZERO,
                Vec3::X * 16.,
                Vec3::new(16., 0., 8.),
                Vec3::Z * 8.,
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        let installed = || {
            let mut w = World::new();
            w.insert_resource(
                TiledNavMesh3d::from_mesh(
                    NavTileConfig {
                        tile_size: 8.,
                        ..Default::default()
                    },
                    &mesh,
                )
                .unwrap(),
            );
            w
        };
        let mut source = installed();
        let mut target = installed();
        let coord = NavTileCoord::new(1, 0);
        let stale = source
            .resource_mut::<TiledNavMesh3d>()
            .mark_dirty(coord)
            .unwrap();
        let bytes = export_3d(&source, &[]).unwrap();
        import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
        let mut g = target.resource_mut::<TiledNavMesh3d>();
        assert!(!g.publish_dirty_tile(coord, &stale, None).unwrap());
        assert_eq!(
            g.world_digest(),
            source.resource::<TiledNavMesh3d>().world_digest()
        );
        assert!(
            g.find_path(Vec3::new(1., 0., 1.), Vec3::new(15., 0., 1.), 0.)
                .is_some()
        );
        assert_eq!(
            g.dirty_tiles().pending_ticket(coord).unwrap().generation(),
            stale.generation()
        );
    }
}
