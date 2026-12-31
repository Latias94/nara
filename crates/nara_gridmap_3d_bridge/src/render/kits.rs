use super::*;
use nara_core::{Affine3A, Vec3, Vec4, source::AssetProductRef};
use nara_gridmap_3d::{CHUNK_SIZE, GridCellCoord, GridKitInstance};
use nara_render_data_3d::{
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError,
};

/// Resolve a pick against the exact dense publication it was captured from.
#[derive(Component, Debug)]
pub struct GridKitPickMap {
    pub instances_revision: u64,
    pub effective_reflected: bool,
    proxy: Entity,
    anchors: Vec<GridCellCoord>,
}
impl GridKitPickMap {
    pub fn resolve(
        &self,
        proxy: Entity,
        instances_revision: u64,
        ordinal: u32,
    ) -> Option<GridCellCoord> {
        if self.proxy != proxy || self.instances_revision != instances_revision {
            return None;
        }
        self.anchors.get(ordinal as usize).copied()
    }
}

// Region coordinates name their first chunk. Euclidean division keeps the
// negative side of zero in a separate bucket. Use i64 for the region base.
type Region = [i64; 3];
pub(super) type Proxies<'w, 's> =
    Query<'w, 's, (&'static mut MultiMesh3d, &'static mut GridKitPickMap)>;

fn region_origin(map: &GridMap3d, chunks: Region) -> Vec3 {
    if !map.topology().is_hex() {
        return Vec3::from_array(chunks.map(|v| v as f32)) * CHUNK_SIZE as f32 * map.cell_size();
    }
    let [Ok(x), Ok(y), Ok(z)] = chunks.map(|v| i32::try_from(v * i64::from(CHUNK_SIZE))) else {
        return Vec3::NAN;
    };
    map.topology()
        .local_origin(GridCellCoord::new(x, y, z), map.cell_size())
        .map_or(Vec3::NAN, |p| Vec3::from_array(p.map(|v| v as f32)))
}
fn region(c: GridChunkCoord, edge: u32) -> Region {
    let edge = i64::from(edge.max(1));
    c.array().map(|v| i64::from(v).div_euclid(edge) * edge)
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    mesh: AssetProductRef,
    reflected: bool,
    cast_shadow: bool,
    double_sided: bool,
}
#[derive(Default)]
struct Batch {
    records: Vec<MultiMesh3dInstance>,
    anchors: Vec<GridCellCoord>,
    margin: f32,
}
#[derive(Default)]
pub(super) struct Regions {
    edge: u32,
    parity: Option<bool>,
    chunks: BTreeMap<(Region, GridChunkCoord), Vec<GridKitInstance>>,
    dirty: BTreeSet<Region>,
    proxies: BTreeMap<Region, BTreeMap<Key, Entity>>,
    errors: BTreeMap<Region, MultiMesh3dInstancesError>,
}

// Read local transforms because this system precedes spatial propagation.
fn parent_parity(mut id: Entity, transforms: &Transforms) -> Option<bool> {
    let mut affine = Affine3A::IDENTITY;
    let mut visited = BTreeSet::new();
    loop {
        let (local, parent) = transforms.get(id).ok()?;
        if let Some(local) = local {
            affine = local.affine() * affine;
        }
        let Some(parent) = parent else {
            let d = affine.matrix3.determinant();
            return (affine.is_finite()
                && d.is_finite()
                && d != 0.
                && affine.inverse().is_finite())
            .then_some(d < 0.);
        };
        if !visited.insert(id) {
            return None;
        }
        id = parent.parent();
    }
}
impl Regions {
    pub(super) fn retire(&mut self, commands: &mut Commands) {
        for proxies in self.proxies.values() {
            for &id in proxies.values() {
                commands.entity(id).try_despawn();
            }
        }
        self.proxies.clear();
        self.errors.clear();
    }
    pub(super) fn error(&self, c: GridChunkCoord) -> Option<MultiMesh3dInstancesError> {
        self.errors.get(&region(c, self.edge)).copied()
    }

    pub(super) fn replace(&mut self, c: GridChunkCoord, instances: Vec<GridKitInstance>) {
        let r = region(c, self.edge);
        if instances.is_empty() {
            if self.chunks.remove(&(r, c)).is_none() {
                return;
            }
        } else {
            if self.chunks.get(&(r, c)) == Some(&instances) {
                return;
            }
            self.chunks.insert((r, c), instances);
        }
        self.dirty.insert(r);
    }
    // Group only the changed regions. A single edit must not scan every
    // loaded chunk or invalidate picks in unrelated regions.
    fn batches(&self, r: Region, map: &GridMap3d, parent: bool) -> BTreeMap<Key, Batch> {
        let mut buckets = BTreeMap::<Key, Batch>::new();
        let lo = GridChunkCoord::new(i32::MIN, i32::MIN, i32::MIN);
        let hi = GridChunkCoord::new(i32::MAX, i32::MAX, i32::MAX);
        for (&(_, c), pieces) in self.chunks.range((r, lo)..=(r, hi)) {
            let offset =
                region_origin(map, std::array::from_fn(|i| i64::from(c.array()[i]) - r[i]));

            for piece in pieces {
                let key = Key {
                    mesh: piece.mesh,
                    reflected: parent ^ piece.reflected,
                    cast_shadow: piece.cast_shadow,
                    double_sided: piece.double_sided,
                };
                let batch = buckets.entry(key).or_default();
                let mut transform = piece.local_transform;
                transform.translation = (Vec3::from(transform.translation) + offset).into();
                batch.margin = batch
                    .margin
                    .max(piece.visual_bounds_overshoot.max_element());
                batch.anchors.push(piece.anchor);
                batch.records.push(MultiMesh3dInstance {
                    transform,
                    custom: Vec4::X * piece.ambient_ao,
                    ..Default::default()
                });
            }
        }
        buckets
    }

    pub(super) fn flush(
        &mut self,
        commands: &mut Commands,
        owner: Entity,
        map: &GridMap3d,
        edge: u32,
        transforms: &Transforms,
        proxies: &mut Proxies,
    ) {
        // Reserve eight fractional bits for pivots and two bits for the
        // combined axial basis and rounding at a region boundary.
        const MAX_EDGE: u32 = (1 << (f32::MANTISSA_DIGITS - 8 - 2)) / CHUNK_SIZE;
        let edge = edge.clamp(1, MAX_EDGE);
        if self.chunks.is_empty() && self.proxies.is_empty() {
            self.edge = edge;
            self.dirty.clear();
            self.errors.clear();
            return;
        }
        let parity = parent_parity(owner, transforms);
        if edge != self.edge || parity != self.parity {
            self.retire(commands);
            self.parity = parity;
            if edge != self.edge {
                self.edge = edge;
                self.chunks = std::mem::take(&mut self.chunks)
                    .into_iter()
                    .map(|((_, c), v)| ((region(c, edge), c), v))
                    .collect();
            }
            self.dirty = self.chunks.keys().map(|&(r, _)| r).collect();
        }
        let Some(parent) = parity else { return };
        for r in std::mem::take(&mut self.dirty) {
            self.errors.remove(&r);
            let mut old = self.proxies.remove(&r).unwrap_or_default();
            let origin = region_origin(map, r);
            if !origin.is_finite() {
                self.errors
                    .insert(r, MultiMesh3dInstancesError::InvalidInstance(0));
                for id in old.into_values() {
                    commands.entity(id).try_despawn();
                }
                continue;
            }
            for (key, batch) in self.batches(r, map, parent) {
                if let Some(&id) = old.get(&key)
                    && let Ok((mut multi, mut picks)) = proxies.get_mut(id)
                    && multi.mesh.product_ref() == Some(key.mesh)
                    && picks.anchors == batch.anchors
                    && multi.displacement_margin == batch.margin
                    && multi.instances.as_slice().len() == batch.records.len()
                    && multi
                        .instances
                        .as_slice()
                        .iter()
                        .zip(&batch.records)
                        .all(|(a, b)| {
                            a.transform == b.transform && a.bounds == b.bounds && a.color == b.color
                        })
                {
                    let result = multi.instances.edit_batch(|edits| {
                        for (i, record) in batch.records.iter().enumerate() {
                            edits.update(i, |slot| slot.custom = record.custom);
                        }
                    });
                    match result {
                        Ok(()) => picks.instances_revision = multi.instances.revision(),
                        Err(error) => {
                            self.errors.insert(r, error);
                        }
                    }
                    old.remove(&key);
                    self.proxies.entry(r).or_default().insert(key, id);
                    continue;
                }
                let instances = match MultiMesh3dInstances::new(batch.records) {
                    Ok(records) => records,
                    Err(error) => {
                        self.errors.insert(r, error);
                        continue;
                    }
                };
                let mut proxy = if let Some(id) = old.remove(&key) {
                    commands.entity(id)
                } else {
                    commands.spawn((GridMapRenderProxy, ChildOf(owner)))
                };
                let picks = GridKitPickMap {
                    proxy: proxy.id(),
                    instances_revision: instances.revision(),
                    effective_reflected: key.reflected,
                    anchors: batch.anchors,
                };
                let mut multi = MultiMesh3d::new(key.mesh, instances)
                    .with_cast_shadows(key.cast_shadow)
                    .with_displacement_margin(batch.margin);
                multi.material = Some(
                    StandardMaterial::default()
                        .double_sided(key.double_sided)
                        .instance_custom_x_as_ao(true)
                        .0,
                );
                proxy.insert((multi, picks, Transform::from_translation(origin)));
                self.proxies.entry(r).or_default().insert(key, proxy.id());
            }
            for id in old.into_values() {
                commands.entity(id).try_despawn();
            }
        }
    }
}
