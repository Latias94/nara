use super::*;
use nara_nav::{NavMesh3dAsset, NavMeshTile3d, hodox::identity::WallClearanceConvention};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub translation: [f64; 3],
    pub size: Vec3,
}
impl Frame {
    fn point(self, base: GridCellCoord, local: Vec3) -> [f64; 3] {
        // Reconstruct lattice boundaries before scaling to keep opposing chunk edges identical.
        std::array::from_fn(|i| {
            let cell = f64::from(local[i]) / f64::from(self.size[i]);
            let cell = if (cell - cell.round()).abs() < 1e-6 {
                cell.round()
            } else {
                cell
            };
            self.translation[i] + (f64::from(base.array()[i]) + cell) * f64::from(self.size[i])
        })
    }
    pub fn bounds(self, c: GridChunkCoord) -> NavTileBounds {
        let base = c.origin().unwrap();
        let xz = |[x, _, z]: [f64; 3]| Vec2::new(x as f32, z as f32);
        NavTileBounds {
            min: xz(self.point(base, Vec3::ZERO)),
            max: xz(self.point(base, self.size * CHUNK_SIZE as f32)),
        }
    }
}

fn tile_range(
    config: NavTileConfig,
    bounds: NavTileBounds,
) -> Result<(NavTileCoord, NavTileCoord), NavTileError> {
    let first = config.coord_at(bounds.min).ok_or(NavTileError::TooLarge)?;
    let last = config.coord_at(bounds.max).ok_or(NavTileError::TooLarge)?;
    let width = u64::from(last.x.abs_diff(first.x)) + 1;
    let depth = u64::from(last.z.abs_diff(first.z)) + 1;
    if width.saturating_mul(depth) > 1 << 20 {
        return Err(NavTileError::TooLarge);
    }
    Ok((first, last))
}

pub(super) fn affected_tiles(
    config: NavTileConfig,
    bounds: NavTileBounds,
    tiles: &mut BTreeSet<NavTileCoord>,
) -> Result<(), NavTileError> {
    let (first, last) = tile_range(config, bounds.expanded(config.tile_border))?;
    for x in first.x..=last.x {
        for z in first.z..=last.z {
            tiles.insert(NavTileCoord::new(x, z));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Surface {
    vertices: Vec<Vec3>,
    triangles: Vec<[u32; 3]>,
    weld: BTreeMap<[u32; 3], u32>,
}
impl Surface {
    fn push(&mut self, points: [Vec3; 3]) -> Result<(), NavTileError> {
        let [a, b, c] = points.map(Vec3::as_dvec3);
        if (b - a).cross(c - a).y.abs() <= f64::from(f32::MIN_POSITIVE) {
            return Ok(());
        }
        let mut triangle = [0; 3];
        for (index, point) in triangle.iter_mut().zip(points) {
            let key = point
                .to_array()
                .map(|v| if v == 0. { 0 } else { v.to_bits() });
            let next = u32::try_from(self.vertices.len()).map_err(|_| NavTileError::TooLarge)?;
            *index = *self.weld.entry(key).or_insert_with(|| {
                self.vertices.push(point);
                next
            });
        }
        self.triangles.push(triangle);
        Ok(())
    }
}

pub(super) fn build_tiles(
    next: &GridMapTacticalState,
    map: &GridMap3d,
    config: NavTileConfig,
    affected: &BTreeSet<NavTileCoord>,
    origin: WorldOriginOffset3d,
) -> Result<Vec<(NavTileCoord, NavMeshTile3d)>, GridMapNavError> {
    let frame = next.frame.unwrap();
    let profile = next.config.agent_profile;
    let mut surfaces = BTreeMap::<NavTileCoord, Surface>::new();
    let slope = profile
        .max_slope_rad()
        .min(std::f64::consts::FRAC_PI_2)
        .cos();
    for (&chunk, token) in &next.tokens {
        // Include all Y layers and every contributor to a partially replaced tile.
        let (first, last) = tile_range(config, frame.bounds(chunk))?;
        if !affected
            .range(first..=last)
            .any(|c| (first.z..=last.z).contains(&c.z))
        {
            continue;
        }
        let snapshot = map.snapshot(chunk)?;
        if snapshot.token != *token {
            return Err(GridMapNavError::Stale);
        }
        let product = bake_chunk(&snapshot)?.walkable_surface;
        let base = chunk.origin().unwrap();
        for face in product.indices {
            let local = face.map(|i| product.vertices[i as usize]);
            let [a, b, c] = local.map(Vec3::as_dvec3);
            let normal = (b - a).cross(c - a);
            if normal.y <= 0. || normal.y + 1e-12 * normal.length() < slope * normal.length() {
                continue;
            }
            // Each input triangle belongs to exactly one cell, including sloped tops and treads.
            let center = (a + b + c) / 3. / frame.size.as_dvec3();
            let p = base
                .checked_add([
                    center.x.floor() as i32,
                    (center.y - 1e-6).floor() as i32,
                    center.z.floor() as i32,
                ])
                .ok_or(GridMap3dError::CoordinateOverflow)?;
            if !next.graph.column(p.into()).is_some_and(|col| {
                col.floors.iter().any(|s| {
                    s.walkable
                        && (s.floor_substeps - 1).div_euclid(TACTICAL_SUBSTEPS_PER_CELL)
                            == i64::from(p.y)
                })
            }) {
                continue;
            }
            let points = local.map(|v| frame.point(base, v).into());
            config.visit_triangle_tiles(points, |coord| {
                if !affected.contains(&coord) {
                    return Ok(());
                }
                let bounds = config
                    .tile_bounds(coord)
                    .ok_or(NavTileError::InvalidBounds(coord))?;
                let polygon = bounds.clip_triangle(points);
                let local = |i: usize| origin.world_f64_to_local(polygon[i].position().to_array());
                for i in 2..polygon.len() {
                    surfaces
                        .entry(coord)
                        .or_default()
                        .push([local(0), local(i - 1), local(i)])?;
                }
                Ok(())
            })?;
        }
    }
    let mut tiles = Vec::new();
    if surfaces.is_empty() {
        return Ok(tiles);
    }
    // The 3D facade exposes the product through the mesh accessor. Reuse its type without
    // importing a second backend. These un-eroded polygons describe physical boundaries.
    static TEMPLATE: std::sync::LazyLock<NavMesh3dAsset> = std::sync::LazyLock::new(|| {
        NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]])
            .expect("unit triangle is a valid profile template")
    });
    let mut product = TEMPLATE.profile_product();
    product.profile = profile;
    product.wall_clearance = WallClearanceConvention::SolidBoundary;
    for (coord, surface) in surfaces {
        if !surface.triangles.is_empty() {
            let mesh =
                NavMesh3dAsset::new_with_profile(surface.vertices, surface.triangles, product)
                    .map_err(NavTileError::from)?;
            tiles.push((coord, NavMeshTile3d::new(mesh)));
        }
    }
    Ok(tiles)
}
