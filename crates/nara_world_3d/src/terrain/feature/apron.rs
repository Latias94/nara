//! Resident tile topology is independent of the frustum and the shadow pass.
use super::*;
use crate::gpu::Surface;
type Tile = Surface<Arc<Terrain3d>>;

#[derive(Default)]
pub(super) struct TileGeometry {
    pub anchor: [f64; 3],
    pub revision: u64,
    pub steps: [f32; 4],
    padded: Option<Arc<[f32]>>,
    pose: Option<([f64; 3], [f32; 3])>,
}

impl TileGeometry {
    pub fn samples(&self, terrain: &Terrain3d) -> Arc<[f32]> {
        self.padded
            .as_ref()
            .unwrap_or_else(|| terrain.heightfield.heights())
            .clone()
    }

    fn locate(&mut self, world: &World, tile: &Tile, origin: [f64; 3], path: &mut Vec<Entity>) {
        use nara_scene::spatial::{affine_in_path, resolve_world_daffine};
        let offset = crate::coordinates::WorldCoordResolver::new(origin, tile.origin_exempt).offset;
        let local = tile.world_from_local.translation.to_array();
        // A presentation pose can override the simulation pose. Use the exact hierarchy
        // only when it describes the published transform used by this surface.
        if let Some(exact) = resolve_world_daffine(world, tile.entity, path)
            && affine_in_path(world, path).is_some_and(|pose| pose == tile.world_from_local)
            && (exact.translation != tile.world_from_local.translation.as_dvec3()
                || path.iter().any(|&e| {
                    world
                        .get::<nara_scene::spatial::SpatialAffineOverride>(e)
                        .is_some()
                }))
        {
            self.anchor = std::array::from_fn(|i| offset[i] + exact.translation[i]);
        } else {
            // TRS-only roots lose sub-cell residuals on a large rebase. Carry the
            // previous absolute coordinate across exactly that rounded translation.
            self.anchor = std::array::from_fn(|i| {
                if let Some((old, pose)) = self.pose
                    && (f64::from(pose[i]) + (old[i] - offset[i])) as f32 == local[i]
                {
                    self.anchor[i]
                } else {
                    offset[i] + f64::from(local[i])
                }
            });
        }
        self.pose = Some((offset, local));
    }
}

// Opposite sides share an axis, plane, tangential interval and cell spacing.
// Keep coordinates in f64 all the way through the edge lookup.
#[derive(Hash, PartialEq, Eq)]
struct Edge {
    axis: usize,
    coordinates: [u64; 5],
}

fn edge(tile: &Tile, anchor: [f64; 3], side: usize) -> Option<Edge> {
    let m = tile.world_from_local.matrix3;
    if tile.component.settings.is_vista
        || m.x_axis.y != 0.
        || m.x_axis.z != 0.
        || m.z_axis.x != 0.
        || m.z_axis.y != 0.
        || m.y_axis.x != 0.
        || m.y_axis.z != 0.
        || m.x_axis.x <= 0.
        || m.z_axis.z <= 0.
    {
        return None;
    }
    let f = &tile.component.heightfield;
    let axis = side % 2;
    let tangent = 1 - axis;
    let size = [
        f64::from(f.size().x) * f64::from(m.x_axis.x),
        f64::from(f.size().y) * f64::from(m.z_axis.z),
    ];
    let plane = anchor[axis * 2] + if side < 2 { -0.5 } else { 0.5 } * size[axis];
    let coordinates = [
        plane,
        anchor[tangent * 2],
        size[tangent],
        size[0] / (f.columns() - 1) as f64,
        size[1] / (f.rows() - 1) as f64,
    ];
    Some(Edge {
        axis,
        coordinates: coordinates.map(|v| if v == 0. { 0 } else { v.to_bits() }),
    })
}

fn outer_step(tile: &Tile) -> usize {
    let settings = &tile.component.settings;
    let resolution = ring_resolution(settings.ring_grid_resolution);
    let field = &tile.component.heightfield;
    // Extra requested rings beyond full footprint coverage are collapsed.
    1 << (effective_ring_count(field, resolution, 1) - 1)
}

pub(super) fn refresh(
    world: &World,
    cache: &mut HashMap<Entity, TileGeometry>,
    tiles: &[Tile],
    origin: [f64; 3],
) {
    let mut path = Vec::new();
    let mut edges = HashMap::<Edge, [Option<usize>; 2]>::new();
    let mut neighbors = vec![[None; 4]; tiles.len()];
    let mut resident = HashSet::with_capacity(tiles.len());
    for (i, tile) in tiles.iter().enumerate() {
        resident.insert(tile.entity);
        let geometry = cache.entry(tile.entity).or_default();
        geometry.locate(world, tile, origin, &mut path);
        for side in 0..4 {
            let Some(key) = edge(tile, geometry.anchor, side) else {
                continue;
            };
            let pair = edges.entry(key).or_default();
            pair[side / 2] = Some(i);
            if let Some(other) = pair[1 - side / 2] {
                neighbors[i][side] = Some(other);
                neighbors[other][side ^ 2] = Some(i);
            }
        }
    }
    cache.retain(|entity, _| resident.contains(entity));
    for (tile, adjacent) in tiles.iter().zip(neighbors) {
        let mut hash = DefaultHasher::new();
        let field = &tile.component.heightfield;
        field.id().hash(&mut hash);
        let y = cache[&tile.entity].anchor[1];
        let scale = f64::from(tile.world_from_local.matrix3.y_axis.y);
        let mut steps = [0.; 4];
        let sources = std::array::from_fn(|side| {
            adjacent[side].map(|index| {
                let neighbor = &tiles[index];
                let field = &neighbor.component.heightfield;
                let offset = (cache[&neighbor.entity].anchor[1] - y) / scale;
                let factor = f64::from(neighbor.world_from_local.matrix3.y_axis.y) / scale;
                steps[side] = outer_step(tile).max(outer_step(neighbor)) as f32;
                (side, field.id(), offset.to_bits(), factor.to_bits()).hash(&mut hash);
                (field.as_ref(), offset, factor)
            })
        });
        steps.map(f32::to_bits).hash(&mut hash);
        let revision = hash.finish();
        let geometry = cache.get_mut(&tile.entity).unwrap();
        if geometry.revision != revision {
            geometry.revision = revision;
            geometry.steps = steps;
            geometry.padded = adjacent
                .iter()
                .any(Option::is_some)
                .then(|| pad(field, sources));
        }
    }
}

// Only the renderer consumes this scaled, padded grid. Splats keep their logical stride.
fn pad(
    field: &crate::Heightfield3dAsset,
    neighbors: [Option<(&crate::Heightfield3dAsset, f64, f64)>; 4],
) -> Arc<[f32]> {
    let stride = field.columns() + 2;
    let mut samples = vec![0.; stride * (field.rows() + 2)];
    for (z, row) in field.heights().chunks_exact(field.columns()).enumerate() {
        for (x, &h) in row.iter().enumerate() {
            samples[(z + 1) * stride + x + 1] = h * field.height_scale();
        }
    }
    for (side, neighbor) in neighbors.into_iter().enumerate() {
        let Some((other, offset, factor)) = neighbor else {
            continue;
        };
        let cols = other.columns();
        let length = if side % 2 == 0 {
            field.rows()
        } else {
            field.columns()
        };
        for i in 0..length {
            let (dst, src) = match side {
                0 => ((i + 1) * stride, i * cols + cols - 2),
                1 => (i + 1, (other.rows() - 2) * cols + i),
                2 => ((i + 2) * stride - 1, i * cols + 1),
                _ => ((field.rows() + 1) * stride + i + 1, cols + i),
            };
            samples[dst] =
                (offset + factor * f64::from(other.heights()[src] * other.height_scale())) as f32;
        }
    }
    samples.into()
}

#[test]
fn aligned_tiles_share_central_differences_and_release_ghosts() {
    let mut world = World::new();
    let mut make = |x: f32, y: f32, resolution| {
        let field = crate::Heightfield3dAsset::from_fn(65, 65, Vec2::splat(64.), 1., |u, v| {
            (u + x).powi(2) + v - y
        })
        .unwrap();
        let mut t = Terrain3d::new(field);
        t.settings.ring_grid_resolution = resolution;
        Surface::new(
            world.spawn_empty().id(),
            Arc::new(t),
            nara_core::Affine3A::from_translation(Vec3::new(x, y, 0.)),
        )
        .unwrap()
    };
    let mut tiles = [make(0., 0., 16), make(64., 7., 64)];
    let mut cache = HashMap::new();
    refresh(&world, &mut cache, &tiles, [16384.123456, 0., -4096.333]);
    let [a, b] = tiles.each_ref().map(|tile| &cache[&tile.entity]);
    assert_eq!(a.steps[2], b.steps[0]);
    assert!(a.steps[2] > 1.);
    let left = a.padded.clone().unwrap();
    let right = b.padded.as_ref().unwrap();
    for row in 1..=65 {
        let x = row * 67;
        assert_eq!(left[x + 66] - left[x + 64], right[x + 2] - right[x]);
        assert_eq!(left[x + 66] - left[x + 64], 128.);
    }
    assert_eq!(tiles[0].component.sample_height(33., 0.), None);
    assert_eq!(tiles[0].component.heightfield.heights().len(), 65 * 65);
    refresh(&world, &mut cache, &tiles, [16384.123456, 0., -4096.333]);
    assert!(Arc::ptr_eq(
        &left,
        cache[&tiles[0].entity].padded.as_ref().unwrap()
    ));
    Arc::make_mut(&mut tiles[1].component).settings.is_vista = true;
    refresh(&world, &mut cache, &tiles, [16384.123456, 0., -4096.333]);
    assert!(cache.values().all(|g| g.padded.is_none()));
}

#[test]
fn exact_anchor_survives_a_sixteen_kilometre_rebase() {
    use nara_scene::spatial::{DAffine3, SpatialAffineOverride};
    let mut world = World::new();
    let id = world.spawn_empty().id();
    let terrain = Arc::new(Terrain3d::new(
        crate::Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.).unwrap(),
    ));
    let mut geometry = TileGeometry::default();
    let anchor = [16384.123456789, 17.125, -4096.123456789];
    for offset in [[0.; 3], [16384., 0., -4096.]] {
        let mut exact = DAffine3::IDENTITY;
        exact.translation = std::array::from_fn::<_, 3, _>(|i| anchor[i] - offset[i]).into();
        world.entity_mut(id).insert(SpatialAffineOverride(exact));
        let tile = Surface::new(id, terrain.clone(), exact.as_affine3a()).unwrap();
        geometry.locate(&world, &tile, offset, &mut Vec::new());
        assert_eq!(geometry.anchor, anchor);
    }
}
