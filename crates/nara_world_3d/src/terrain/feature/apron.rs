//! Resident tile topology is independent of the frustum and the shadow pass.
use super::resources::{
    ShadowTile, append_coverage, append_shadows, axis_aligned, hash_coverage, relative_bounds,
};
use super::*;
use crate::gpu::Surface;
const MAX_SHADOW_CASTERS: usize = 32;
pub(super) type Tile = Surface<Arc<Terrain3d>>;

pub(super) use crate::TerrainTileGeometry as TileGeometry;

impl TileGeometry {
    pub(super) fn has_coverage(&self) -> bool {
        self.coverage[1] != 0 || self.coverage[2] != 0
    }

    pub(crate) fn samples(&self, terrain: &Terrain3d) -> Arc<[f32]> {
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

// Opposite sides share an axis, render layers, plane, tangential interval, and cell spacing
// within a small relative tolerance so non-dyadic offsets/scales never miss on 1-ULP rounding.
struct EdgeDesc {
    tile_index: usize,
    side: usize,
    axis: usize,
    render_layers: RenderLayers,
    plane: f64,
    tangent_center: f64,
    tangent_size: f64,
    tangent_samples: usize,
    cell: [f64; 2],
}

fn edge(tile_index: usize, tile: &Tile, anchor: [f64; 3], side: usize) -> Option<EdgeDesc> {
    let m = tile.world_from_local.matrix3;
    if tile.component.settings.is_vista
        || m.x_axis.y != 0.
        || m.x_axis.z != 0.
        || m.z_axis.x != 0.
        || m.z_axis.y != 0.
        || m.y_axis.x != 0.
        || m.y_axis.z != 0.
        || !m.is_finite()
        || m.y_axis.y <= 0.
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
    Some(EdgeDesc {
        tile_index,
        side,
        axis,
        render_layers: tile.component.settings.render_layers,
        plane,
        tangent_center: anchor[tangent * 2],
        tangent_size: size[tangent],
        tangent_samples: if axis == 0 { f.rows() } else { f.columns() },
        cell: [
            size[0] / (f.columns() - 1) as f64,
            size[1] / (f.rows() - 1) as f64,
        ],
    })
}

fn cells_match(a: &EdgeDesc, b: &EdgeDesc) -> bool {
    (0..2).all(|i| (a.cell[i] - b.cell[i]).abs() <= 1e-4 * a.cell[i].max(1e-6))
}

fn edges_match(a: &EdgeDesc, b: &EdgeDesc) -> bool {
    // pad copies one source sample per destination sample along the edge.
    if a.tile_index == b.tile_index
        || a.tangent_samples != b.tangent_samples
        || a.axis != b.axis
        || a.side != (b.side ^ 2)
        || a.render_layers != b.render_layers
    {
        return false;
    }
    let cell_ref = a.cell[0].max(a.cell[1]).max(1e-6);
    let pos_eps = 1e-3 * cell_ref;
    (a.plane - b.plane).abs() <= pos_eps
        && (a.tangent_center - b.tangent_center).abs() <= pos_eps
        && (a.tangent_size - b.tangent_size).abs() <= pos_eps
        && cells_match(a, b)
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
    refresh_tiles(world, cache, tiles, origin, None);
}

impl TileGeometry {
    /// Include neighbors without grass in the topology, but build only the requested
    /// height grids and omit terrain-only distant shadow directories.
    pub(crate) fn refresh_foliage(
        world: &World,
        cache: &mut HashMap<Entity, Self>,
        tiles: &[Tile],
        origin: [f64; 3],
        requested: &HashSet<Entity>,
    ) {
        refresh_tiles(world, cache, tiles, origin, Some(requested));
    }
}

fn refresh_tiles(
    world: &World,
    cache: &mut HashMap<Entity, TileGeometry>,
    tiles: &[Tile],
    origin: [f64; 3],
    foliage: Option<&HashSet<Entity>>,
) {
    let mut path = Vec::new();
    let mut low_edges = [Vec::<EdgeDesc>::new(), Vec::<EdgeDesc>::new()];
    let mut high_edges = [Vec::<EdgeDesc>::new(), Vec::<EdgeDesc>::new()];
    let mut neighbors = vec![[None; 4]; tiles.len()];
    let mut corners = vec![[None; 4]; tiles.len()];
    let mut resident = HashSet::with_capacity(tiles.len());
    for (i, tile) in tiles.iter().enumerate() {
        resident.insert(tile.entity);
        let geometry = cache.entry(tile.entity).or_default();
        geometry.locate(world, tile, origin, &mut path);
        for side in 0..4 {
            let Some(desc) = edge(i, tile, geometry.anchor, side) else {
                continue;
            };
            if side < 2 {
                low_edges[desc.axis].push(desc);
            } else {
                high_edges[desc.axis].push(desc);
            }
        }
    }
    for axis in 0..2 {
        low_edges[axis].sort_unstable_by(|a, b| a.plane.total_cmp(&b.plane));
        high_edges[axis].sort_unstable_by(|a, b| a.plane.total_cmp(&b.plane));
        for hi in &high_edges[axis] {
            let cell_ref = hi.cell[0].max(hi.cell[1]).max(1e-6);
            let pos_eps = 1e-3 * cell_ref;
            // Pitch changes can move the low end of this window backwards.
            let lo_start = low_edges[axis].partition_point(|lo| lo.plane < hi.plane - pos_eps);
            for lo in &low_edges[axis][lo_start..] {
                if lo.plane > hi.plane + pos_eps {
                    break;
                }
                if edges_match(hi, lo) {
                    neighbors[hi.tile_index][hi.side] = Some(lo.tile_index);
                    neighbors[lo.tile_index][lo.side] = Some(hi.tile_index);
                    continue;
                }
                // Match endpoints independently. A diagonal can be resident before
                // either of its two cardinal neighbors during a streaming update.
                if axis == 0
                    && hi.tile_index != lo.tile_index
                    && hi.render_layers == lo.render_layers
                    && cells_match(hi, lo)
                {
                    let delta = lo.tangent_center - hi.tangent_center;
                    if (delta.abs() - 0.5 * (hi.tangent_size + lo.tangent_size)).abs() <= pos_eps {
                        let corner = if delta > 0. { 3 } else { 1 };
                        corners[hi.tile_index][corner] = Some(lo.tile_index);
                        corners[lo.tile_index][corner ^ 3] = Some(hi.tile_index);
                    }
                }
            }
        }
    }
    cache.retain(|entity, _| resident.contains(entity));
    for ((tile, adjacent), corners) in tiles.iter().zip(&neighbors).zip(corners) {
        if foliage.is_some_and(|fields| !fields.contains(&tile.entity)) {
            let geometry = cache.get_mut(&tile.entity).unwrap();
            geometry.padded = None;
            geometry.revision = 0;
            continue;
        }
        let mut hash = DefaultHasher::new();
        let field = &tile.component.heightfield;
        field.id().hash(&mut hash);
        let y = cache[&tile.entity].anchor[1];
        let scale = f64::from(tile.world_from_local.matrix3.y_axis.y);
        let self_res = ring_resolution(tile.component.settings.ring_grid_resolution);
        let mut steps = [0.; 4];
        let mut half_grids = [0.; 4];
        let sources = std::array::from_fn(|side| {
            adjacent[side].map(|index| {
                let neighbor = &tiles[index];
                let field = &neighbor.component.heightfield;
                let offset = (cache[&neighbor.entity].anchor[1] - y) / scale;
                let factor = f64::from(neighbor.world_from_local.matrix3.y_axis.y) / scale;
                steps[side] = outer_step(tile).max(outer_step(neighbor)) as f32;
                let other_res = ring_resolution(neighbor.component.settings.ring_grid_resolution);
                half_grids[side] = self_res.min(other_res) as f32 * 0.5;
                (side, field.id(), offset.to_bits(), factor.to_bits()).hash(&mut hash);
                (field.as_ref(), offset, factor)
            })
        });
        let diagonals = std::array::from_fn(|corner| {
            let index = corners[corner]?;
            let other = &tiles[index];
            let offset = (cache[&other.entity].anchor[1] - y) / scale;
            let factor = f64::from(other.world_from_local.matrix3.y_axis.y) / scale;
            (
                corner,
                other.component.heightfield.id(),
                offset.to_bits(),
                factor.to_bits(),
            )
                .hash(&mut hash);
            Some((other.component.heightfield.as_ref(), offset, factor))
        });
        let anchor = cache[&tile.entity].anchor;
        let settings = &tile.component.settings;
        let covered = hash_coverage(&mut hash, tile, anchor, None);
        let mut shadows = Vec::new();
        let reach = finite(settings.far_shadow_max_distance, 0.).max(0.);
        if foliage.is_none() && settings.far_shadow_steps > 0 && reach > 0. && axis_aligned(tile) {
            let m = tile.world_from_local.matrix3;
            let half = field.size() * 0.5;
            let scale_xz = Vec2::new(m.x_axis.x, m.z_axis.z);
            let limit = half + Vec2::splat(reach) / scale_xz;
            let [dx, dz] = (limit * scale_xz).to_array().map(f64::from);
            let footprint = crate::WorldRectXz3d {
                min_x: anchor[0] - dx,
                max_x: anchor[0] + dx,
                min_z: anchor[2] - dz,
                max_z: anchor[2] + dz,
            };
            for other in tiles {
                if other.entity == tile.entity
                    || !axis_aligned(other)
                    || !other.component.settings.cast_shadows
                    || !settings
                        .render_layers
                        .intersects(other.component.settings.render_layers)
                {
                    continue;
                }
                let other_anchor = cache[&other.entity].anchor;
                let bounds = relative_bounds(tile, anchor, other, other_anchor);
                if bounds[0] > limit.x
                    || bounds[1] > limit.y
                    || bounds[2] < -limit.x
                    || bounds[3] < -limit.y
                {
                    continue;
                }
                let offset = ((other_anchor[1] - y) / scale) as f32;
                let factor = (f64::from(other.world_from_local.matrix3.y_axis.y) / scale) as f32;
                shadows.push(ShadowTile {
                    other,
                    bounds,
                    offset,
                    factor,
                    anchor: other_anchor,
                    limit: Some(footprint),
                });
            }
            // Bound fragment work. Prefer nearby detail, then greater overlap,
            // with a stable tie break independent of ECS iteration order.
            let rank = |s: &ShadowTile<'_>| {
                let [x, z, u, v] = s.bounds;
                let gap = Vec2::new(x.max(-u), z.max(-v)) - half;
                let overlap = (u.min(half.x) - x.max(-half.x)).max(0.)
                    * (v.min(half.y) - z.max(-half.y)).max(0.);
                (
                    s.other.component.settings.is_vista,
                    (gap.max(Vec2::ZERO) * scale_xz).length_squared().to_bits(),
                    std::cmp::Reverse(overlap.to_bits()),
                    s.other.entity,
                )
            };
            shadows.sort_unstable_by_key(rank);
            shadows.truncate(MAX_SHADOW_CASTERS);
            for s in &shadows {
                (
                    s.other.component.heightfield.id(),
                    s.other.component.settings.is_vista,
                    s.bounds.map(f32::to_bits),
                    s.offset.to_bits(),
                    s.factor.to_bits(),
                )
                    .hash(&mut hash);
                hash_coverage(&mut hash, s.other, s.anchor, s.limit);
            }
        }
        steps.map(f32::to_bits).hash(&mut hash);
        half_grids.map(f32::to_bits).hash(&mut hash);
        let revision = hash.finish();
        let geometry = cache.get_mut(&tile.entity).unwrap();
        if geometry.revision != revision {
            geometry.revision = revision;
            geometry.steps = steps;
            geometry.half_grids = half_grids;
            let padded = adjacent.iter().chain(&corners).any(Option::is_some);
            geometry.has_apron = padded;
            geometry.coverage = [0; 4];
            geometry.padded = (padded || covered || !shadows.is_empty()).then(|| {
                let mut words = if padded {
                    pad(field, sources, diagonals)
                        .into_iter()
                        .map(f32::to_bits)
                        .collect()
                } else {
                    bytemuck::cast_slice(field.heights()).to_vec()
                };
                geometry.coverage = append_coverage(&mut words, tile, anchor, None);
                if !shadows.is_empty() {
                    geometry.coverage[3] = append_shadows(&mut words, &shadows);
                }
                // The shared height cache accepts Arc<[f32]> and uploads its
                // bytes verbatim. Copy the packed words without float conversion.
                Arc::from(bytemuck::cast_slice::<u32, f32>(&words))
            });
        }
    }
}

// Only the renderer consumes this scaled, padded grid. Splats keep their logical stride.
fn pad(
    field: &crate::Heightfield3dAsset,
    neighbors: [Option<(&crate::Heightfield3dAsset, f64, f64)>; 4],
    diagonals: [Option<(&crate::Heightfield3dAsset, f64, f64)>; 4],
) -> Vec<f32> {
    let stride = field.columns() + 2;
    let mut samples = vec![0.; stride * (field.rows() + 2)];
    for (z, row) in field.heights().chunks_exact(field.columns()).enumerate() {
        for (x, &h) in row.iter().enumerate() {
            samples[(z + 1) * stride + x + 1] = h * field.height_scale();
        }
    }
    // Clamp open edges before replacing the matched ones.
    for row in 1..=field.rows() {
        let start = row * stride;
        samples[start] = samples[start + 1];
        samples[start + stride - 1] = samples[start + stride - 2];
    }
    samples.copy_within(stride..2 * stride, 0);
    samples.copy_within(
        field.rows() * stride..(field.rows() + 1) * stride,
        (field.rows() + 1) * stride,
    );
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
    for (corner, diagonal) in diagonals.into_iter().enumerate() {
        let east = corner & 1 != 0;
        let south = corner & 2 != 0;
        let x = if east { stride - 1 } else { 0 };
        let z = if south { field.rows() + 1 } else { 0 };
        let index = z * stride + x;
        samples[index] = if let Some((other, offset, factor)) = diagonal {
            let col = if east { 1 } else { other.columns() - 2 };
            let row = if south { 1 } else { other.rows() - 2 };
            (offset
                + factor
                    * f64::from(
                        other.heights()[row * other.columns() + col] * other.height_scale(),
                    )) as f32
        } else {
            let row = z.clamp(1, field.rows());
            let col = x.clamp(1, field.columns());
            0.5 * (samples[row * stride + x] + samples[z * stride + col])
        };
    }
    samples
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

#[test]
fn non_dyadic_offsets_scaled_tiles_match_and_disjoint_layers_stay_isolated() {
    use nara_scene::spatial::{DAffine3, SpatialAffineOverride};
    let mut world = World::new();
    let field = crate::Heightfield3dAsset::flat(65, 65, Vec2::splat(100.), 0.).unwrap();
    // Scaled by 0.3 -> world extent 30.0 (previously missed due to exact f64::to_bits).
    let make_scaled = |world: &mut World, x: f64, layers: RenderLayers| {
        let mut t = Terrain3d::new(field.clone());
        t.settings.render_layers = layers;
        let id = world.spawn_empty().id();
        let mut exact = DAffine3::from_scale(Vec3::splat(0.3).as_dvec3());
        exact.translation = [x, 0., 0.].into();
        world.entity_mut(id).insert(SpatialAffineOverride(exact));
        Surface::new(id, Arc::new(t), exact.as_affine3a()).unwrap()
    };
    let tiles = [
        make_scaled(&mut world, 16320.1, RenderLayers::layer(0)),
        make_scaled(&mut world, 16350.1, RenderLayers::layer(0)),
        make_scaled(&mut world, 16350.1, RenderLayers::layer(1)),
    ];
    let mut cache = HashMap::new();
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    assert!(cache[&tiles[0].entity].padded.is_some());
    assert!(cache[&tiles[1].entity].padded.is_some());
    assert!(cache[&tiles[0].entity].half_grids[2] > 0.);
    // Layer 1 tile at the exact same position must never stitch to layer 0 tile.
    assert!(cache[&tiles[2].entity].padded.is_none());
}

#[test]
fn four_tiles_stitch_every_edge_and_diagonal_in_scaled_height_space() {
    let mut world = World::new();
    let tiles = [(0., 0.), (2., 0.), (0., 2.), (2., 2.)].map(|(x, z)| {
        let y = x + 2. * z;
        let field = crate::Heightfield3dAsset::from_fn(3, 3, Vec2::splat(2.), 2., |u, v| {
            (100. + x + u + 10. * (z + v) - y) * 0.5
        })
        .unwrap();
        Surface::new(
            world.spawn_empty().id(),
            Arc::new(Terrain3d::new(field)),
            nara_core::Affine3A::from_translation(Vec3::new(x, y, z)),
        )
        .unwrap()
    });
    let mut cache = HashMap::new();
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    for tile in &tiles {
        let g = &cache[&tile.entity];
        let [x, y, z] = g.anchor.map(|v| v as f32);
        let padded = g.padded.as_ref().unwrap();
        for j in 0..5 {
            for i in 0..5 {
                let u = x + i as f32 - 2.;
                let v = z + j as f32 - 2.;
                if (-1.0..=3.0).contains(&u) && (-1.0..=3.0).contains(&v) {
                    assert_eq!(padded[j * 5 + i] + y, 100. + u + 10. * v);
                } else {
                    assert!(padded[j * 5 + i] > 70.);
                }
            }
        }
    }
    let [nw, _, _, se] = tiles;
    let diagonal = [nw, se];
    refresh(&world, &mut cache, &diagonal, [0.; 3]);
    assert_eq!(
        cache[&diagonal[0].entity].padded.as_ref().unwrap()[24],
        122.
    );
    refresh(&world, &mut cache, &diagonal[..1], [0.; 3]);
    assert!(!cache[&diagonal[0].entity].has_apron);
}

#[test]
fn shadow_directory_is_local_bounded_and_disabled_for_invalid_reach() {
    let mut world = World::new();
    let mut make = |x: f32, size: f32, vista| {
        let mut t =
            Terrain3d::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::splat(size), 0.).unwrap());
        t.settings.is_vista = vista;
        t.settings.far_shadow_steps = 0;
        Surface::new(
            world.spawn_empty().id(),
            Arc::new(t),
            nara_core::Affine3A::from_translation(Vec3::X * x),
        )
        .unwrap()
    };
    let mut tiles = vec![make(0., 10., false), make(0., 5000., true)];
    let extras = (0..40)
        .map(|i| make(i as f32, 1., false))
        .collect::<Vec<_>>();
    let id = tiles[0].entity;
    let mut cache = HashMap::new();
    for reach in [0., f32::NAN, f32::INFINITY, -1.] {
        let t = Arc::make_mut(&mut tiles[0].component);
        t.settings.far_shadow_steps = 32;
        t.settings.far_shadow_max_distance = reach;
        refresh(&world, &mut cache, &tiles, [0.; 3]);
        assert!(cache[&id].padded.is_none());
    }
    Arc::make_mut(&mut tiles[0].component)
        .settings
        .far_shadow_max_distance = 50.;
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    let old = cache[&id].padded.clone().unwrap();
    let rect = |x| crate::WorldRectXz3d {
        min_x: x,
        max_x: x + 1.,
        min_z: 0.,
        max_z: 1.,
    };
    Arc::make_mut(&mut tiles[1].component)
        .settings
        .vista_cutout_rects
        .push(rect(1500.));
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    assert!(Arc::ptr_eq(&old, cache[&id].padded.as_ref().unwrap()));
    Arc::make_mut(&mut tiles[1].component)
        .settings
        .vista_cutout_rects
        .push(rect(20.));
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    assert!(!Arc::ptr_eq(&old, cache[&id].padded.as_ref().unwrap()));
    tiles.extend(extras);
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    let g = &cache[&id];
    let words: &[u32] = bytemuck::cast_slice(g.padded.as_ref().unwrap());
    assert_eq!(words[g.coverage[3] as usize] as usize, MAX_SHADOW_CASTERS);
}

#[test]
fn coarse_match_survives_a_narrower_preceding_edge_window() {
    let mut world = World::new();
    let mut tile = |x, z, size| {
        Surface::new(
            world.spawn_empty().id(),
            Arc::new(Terrain3d::new(
                crate::Heightfield3dAsset::flat(3, 3, Vec2::splat(size), 0.).unwrap(),
            )),
            nara_core::Affine3A::from_translation(Vec3::new(x, 0., z)),
        )
        .unwrap()
    };
    let tiles = [
        tile(-0.5001, 100., 1.),
        tile(-10., 0., 20.),
        tile(9.995, 0., 20.),
    ];
    let mut cache = HashMap::new();
    refresh(&world, &mut cache, &tiles, [0.; 3]);
    assert!(cache[&tiles[1].entity].steps[2] > 0.);
    assert!(cache[&tiles[2].entity].steps[0] > 0.);
}

#[test]
fn high_aspect_tiles_require_equal_tangent_counts_and_per_axis_spacing() {
    let mut world = World::new();
    let mut make = |rows, columns, size, offset| {
        let field = crate::Heightfield3dAsset::flat(rows, columns, size, 0.).unwrap();
        Surface::new(
            world.spawn_empty().id(),
            Arc::new(Terrain3d::new(field)),
            nara_core::Affine3A::from_translation(offset),
        )
        .unwrap()
    };
    let wide = Vec2::new(1000., 10.);
    let tall = Vec2::new(10., 1000.);
    let pairs = [
        [
            make(11, 2, wide, Vec3::ZERO),
            make(12, 2, wide, Vec3::X * 1000.),
        ],
        [
            make(2, 11, tall, Vec3::ZERO),
            make(2, 12, tall, Vec3::Z * 1000.),
        ],
        [
            make(11, 2, wide, Vec3::ZERO),
            make(11, 2, Vec2::new(1000., 10.1), Vec3::X * 1000.),
        ],
        // Both pitches agree within tolerance, but the copy lengths still differ.
        [
            make(10002, 2, wide, Vec3::ZERO),
            make(10003, 2, wide, Vec3::X * 1000.),
        ],
    ];
    for tiles in pairs {
        let mut cache = HashMap::new();
        refresh(&world, &mut cache, &tiles, [0.; 3]);
        for tile in &tiles {
            let geometry = &cache[&tile.entity];
            assert!(!geometry.has_apron);
            assert_eq!(geometry.steps, [0.; 4]);
        }
    }
}
