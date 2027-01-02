use super::*;
use nara_core::{Vec3, Vec4, source::AssetProductRef};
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

fn region_chunks(r: Region) -> std::ops::RangeInclusive<(Region, GridChunkCoord)> {
    let lo = GridChunkCoord::new(i32::MIN, i32::MIN, i32::MIN);
    let hi = GridChunkCoord::new(i32::MAX, i32::MAX, i32::MAX);
    (r, lo)..=(r, hi)
}

pub(super) type Proxies<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut MultiMesh3d,
        &'static mut GridKitPickMap,
        &'static Transform,
    ),
>;

fn region_origin(map: &GridMap3d, chunks: Region) -> Vec3 {
    let base = chunks.map(|v| v * i64::from(CHUNK_SIZE));
    map.topology()
        .lattice_origin(base, map.cell_size())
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
fn parent_parity(id: Entity, transforms: &Transforms) -> Option<bool> {
    let affine = crate::transform::resolve(id, |id| transforms.get(id).ok(), |_, _| true)?;
    let d = affine.matrix3.determinant();
    (d.is_finite() && d != 0. && affine.inverse().is_finite()).then_some(d < 0.)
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
        for (&(_, c), pieces) in self.chunks.range(region_chunks(r)) {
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
            if self.chunks.range(region_chunks(r)).next().is_none() {
                for id in old.into_values() {
                    commands.entity(id).try_despawn();
                }
                continue;
            }
            let origin = region_origin(map, r);
            if !origin.is_finite() {
                self.errors
                    .insert(r, MultiMesh3dInstancesError::InvalidInstance(0));
                if !old.is_empty() {
                    self.proxies.insert(r, old);
                }
                continue;
            }
            for (key, batch) in self.batches(r, map, parent) {
                if let Some(&id) = old.get(&key)
                    && let Ok((mut multi, mut picks, transform)) = proxies.get_mut(id)
                    && transform.translation == origin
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
                    let changed: Vec<(usize, Vec4)> = multi
                        .instances
                        .as_slice()
                        .iter()
                        .zip(&batch.records)
                        .enumerate()
                        .filter_map(|(i, (slot, record))| {
                            (slot.custom.to_array().map(f32::to_bits)
                                != record.custom.to_array().map(f32::to_bits))
                            .then_some((i, record.custom))
                        })
                        .collect();
                    if !changed.is_empty() {
                        let result = multi.instances.edit_batch(|edits| {
                            for (i, custom) in changed {
                                edits.update(i, |slot| slot.custom = custom);
                            }
                        });
                        match result {
                            Ok(()) => picks.instances_revision = multi.instances.revision(),
                            Err(error) => {
                                self.errors.entry(r).or_insert(error);
                            }
                        }
                    }
                    old.remove(&key);
                    self.proxies.entry(r).or_default().insert(key, id);
                    continue;
                }
                let instances = match MultiMesh3dInstances::new(batch.records) {
                    Ok(records) => records,
                    Err(error) => {
                        self.errors.entry(r).or_insert(error);
                        if let Some(id) = old.remove(&key) {
                            self.proxies.entry(r).or_default().insert(key, id);
                        }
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

#[test]
fn clearing_the_last_kit_in_an_overflowing_region_retires_its_error() {
    use nara_ecs::World;
    use nara_gridmap_3d::{
        GridBlockShape, GridCellPalette, GridCellValue, GridMap3dPatch, GridPaletteEntry,
        GridTopology, PaletteId, VisualRepr,
    };
    let mut world = World::new();
    world.init_resource::<GridMapRenderHydrator>();
    let mut map = GridMap3d::new(
        Vec3::new(1e37, 1., 1.),
        GridTopology::Cube,
        GridCellPalette::new(),
    )
    .unwrap();
    let id = PaletteId::new(1).unwrap();
    let mut kit = GridPaletteEntry::new(id, "kit", GridBlockShape::Solid);
    kit.visual = VisualRepr::KitMesh {
        mesh: AssetProductRef::from_bytes([7; 32]).unwrap(),
        pivot_offset: Vec3::ZERO,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: false,
    };
    map.insert_palette_entry(kit).unwrap();
    // The chunk begins at -16 cells, but its four-chunk region begins at -64.
    let anchor = GridCellCoord::new(-16, 0, 0);
    let cell = GridCellValue::new(id);
    GridMap3dPatch::new()
        .set_cell(&map, anchor, cell)
        .unwrap()
        .set_cell(&map, GridCellCoord::default(), cell)
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let owner = world.spawn(map).id();
    world.run_system_cached(hydrate).unwrap();
    let cache = world.resource::<GridMapRenderHydrator>();
    assert_eq!(
        cache.kit_error(owner, anchor.chunk_coord()),
        Some(MultiMesh3dInstancesError::InvalidInstance(0))
    );
    let proxies = &cache.maps[&owner].regions.proxies;
    assert_eq!(proxies.len(), 1);
    let healthy = *proxies[&[0; 3]].values().next().unwrap();
    let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
    GridMap3dPatch::new()
        .clear_cell(&map, anchor)
        .unwrap()
        .apply(&mut map)
        .unwrap();
    world.run_system_cached(hydrate).unwrap();
    let cache = world.resource::<GridMapRenderHydrator>();
    assert_eq!(cache.kit_error(owner, anchor.chunk_coord()), None);
    let proxies = &cache.maps[&owner].regions.proxies;
    assert_eq!(proxies.len(), 1);
    assert_eq!(proxies[&[0; 3]].values().next(), Some(&healthy));
    assert!(world.get::<MultiMesh3d>(healthy).is_some());
}
