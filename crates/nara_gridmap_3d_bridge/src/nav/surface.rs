use super::*;
use nara_nav::{NavMesh3dAsset, NavMeshTile3d, hodox::identity::WallClearanceConvention};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub translation: [f64; 3],
    pub size: Vec3,
    pub topology: GridTopology,
}
impl Frame {
    fn point(self, base: GridCellCoord, local: Vec3) -> [f64; 3] {
        if self.topology.is_hex() {
            let offset = self.topology.local_origin(base, self.size).unwrap();
            return std::array::from_fn(|i| self.translation[i] + offset[i] + f64::from(local[i]));
        }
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
        if self.topology.is_hex() {
            // Both axial basis vectors are monotone in XZ. Include the cap overhang.
            let last = base
                .checked_add([CHUNK_SIZE as i32 - 1, 0, CHUNK_SIZE as i32 - 1])
                .unwrap();
            let mut min = Vec2::INFINITY;
            let mut max = Vec2::NEG_INFINITY;
            for cell in [base, last] {
                for corner in self
                    .topology
                    .hex_corners(cell, self.size, HexFace::PosY)
                    .unwrap()
                {
                    let point = xz(std::array::from_fn(|i| self.translation[i] + corner[i]));
                    min = min.min(point);
                    max = max.max(point);
                }
            }
            return NavTileBounds { min, max };
        }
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
    Ok((first, last))
}

// Charge the whole publication, including overlapping old and new extents.
// Byte estimates include vector growth, weld nodes, source coordinates and
// the indexed mesh. Per-chunk scratch is separately bounded by the baker.
const VERTEX_BYTES: usize = 2 * size_of::<Vec3>() + 4 * size_of::<([u32; 3], u32)>() + 24;
const TRIANGLE_BYTES: usize = 4 * size_of::<[u32; 3]>() + 128;
const TILE_BYTES: usize = 4 * size_of::<(NavTileCoord, Surface, NavMeshTile3d)>();

pub(super) struct BatchBudget {
    visits: u64,
    tiles: usize,
    tile_visits: usize,
    vertices: usize,
    triangles: usize,
    bytes: usize,
}
impl Default for BatchBudget {
    fn default() -> Self {
        Self {
            visits: 1 << 20,
            tiles: 1 << 16,
            tile_visits: 1 << 24,
            vertices: 1 << 21,
            triangles: 1 << 20,
            bytes: 256 << 20,
        }
    }
}
fn charge(remaining: &mut usize, count: usize) -> Result<(), NavTileError> {
    *remaining = remaining.checked_sub(count).ok_or(NavTileError::TooLarge)?;
    Ok(())
}
impl BatchBudget {
    fn range(&mut self, (first, last): (NavTileCoord, NavTileCoord)) -> Result<(), NavTileError> {
        let width = u64::from(last.x.abs_diff(first.x)) + 1;
        let depth = u64::from(last.z.abs_diff(first.z)) + 1;
        self.visits = width
            .checked_mul(depth)
            .and_then(|n| self.visits.checked_sub(n))
            .ok_or(NavTileError::TooLarge)?;
        Ok(())
    }

    pub(super) fn affected_tiles(
        &mut self,
        config: NavTileConfig,
        bounds: impl Iterator<Item = NavTileBounds> + Clone,
    ) -> Result<BTreeSet<NavTileCoord>, NavTileError> {
        let ranges = bounds.map(|b| tile_range(config, b.expanded(config.tile_border)));
        // First pass allocates nothing, even for many widely separated chunks.
        for range in ranges.clone() {
            self.range(range?)?;
        }
        let mut affected = BTreeSet::new();
        for range in ranges {
            let (first, last) = range?;
            for x in first.x..=last.x {
                for z in first.z..=last.z {
                    let coord = NavTileCoord::new(x, z);
                    if !affected.contains(&coord) {
                        charge(&mut self.tiles, 1)?;
                        charge(&mut self.bytes, TILE_BYTES)?;
                        affected.insert(coord);
                    }
                }
            }
        }
        Ok(affected)
    }
}

#[derive(Default)]
struct Surface {
    vertices: Vec<Vec3>,
    triangles: Vec<[u32; 3]>,
    weld: BTreeMap<[u32; 3], u32>,
}
impl Surface {
    fn push(&mut self, points: [Vec3; 3], budget: &mut BatchBudget) -> Result<(), NavTileError> {
        let [a, b, c] = points.map(Vec3::as_dvec3);
        if (b - a).cross(c - a).y.abs() <= f64::from(f32::MIN_POSITIVE) {
            return Ok(());
        }
        charge(&mut budget.triangles, 1)?;
        charge(&mut budget.bytes, TRIANGLE_BYTES)?;
        let mut triangle = [0; 3];
        for (index, point) in triangle.iter_mut().zip(points) {
            let key = point
                .to_array()
                .map(|v| if v == 0. { 0 } else { v.to_bits() });
            *index = match self.weld.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    charge(&mut budget.vertices, 1)?;
                    charge(&mut budget.bytes, VERTEX_BYTES)?;
                    let next =
                        u32::try_from(self.vertices.len()).map_err(|_| NavTileError::TooLarge)?;
                    self.vertices.push(point);
                    *entry.insert(next)
                }
            };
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
    mut budget: BatchBudget,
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
        let mut intersects = false;
        for coord in affected.range(first..=last) {
            charge(&mut budget.tile_visits, 1)?;
            if (first.z..=last.z).contains(&coord.z) {
                intersects = true;
                break;
            }
        }
        if !intersects {
            continue;
        }
        let snapshot = map.snapshot(chunk)?;
        if snapshot.token != *token {
            return Err(GridMapNavError::Stale);
        }
        let product = if frame.topology.is_hex() {
            bake_hex_chunk(&snapshot)?
        } else {
            bake_chunk(&snapshot)?
        }
        .walkable_surface;
        let base = chunk.origin().unwrap();
        for face in product.indices {
            let local = face.map(|i| product.vertices[i as usize]);
            let [a, b, c] = local.map(Vec3::as_dvec3);
            let normal = (b - a).cross(c - a);
            if normal.y <= 0. || normal.y + 1e-12 * normal.length() < slope * normal.length() {
                continue;
            }
            // Each input triangle belongs to exactly one cell, including sloped tops and treads.
            let mut center = (a + b + c) / 3.;
            center.y -= 1e-6 * f64::from(frame.size.y);
            let cell = frame
                .topology
                .cell_at_local(center.to_array(), frame.size)
                .ok_or(GridMap3dError::CoordinateOverflow)?;
            let p = base
                .checked_add(cell.array())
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
                charge(&mut budget.tile_visits, 1)?;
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
                        .push([local(0), local(i - 1), local(i)], &mut budget)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_old_and_new_ranges_share_one_visit_limit() {
        let range = (NavTileCoord::default(), NavTileCoord::new(999, 999));
        let mut budget = BatchBudget::default();
        budget.range(range).unwrap();
        assert!(matches!(budget.range(range), Err(NavTileError::TooLarge)));
        let extremes = (
            NavTileCoord::new(i32::MIN, i32::MIN),
            NavTileCoord::new(i32::MAX, i32::MAX),
        );
        assert!(matches!(
            BatchBudget::default().range(extremes),
            Err(NavTileError::TooLarge)
        ));
    }

    #[test]
    fn independent_surfaces_share_vertex_triangle_and_byte_limits() {
        for mut budget in [
            BatchBudget {
                vertices: 5,
                ..Default::default()
            },
            BatchBudget {
                triangles: 1,
                ..Default::default()
            },
            BatchBudget {
                bytes: VERTEX_BYTES * 3 + TRIANGLE_BYTES,
                ..Default::default()
            },
        ] {
            let triangle = [Vec3::ZERO, Vec3::Z, Vec3::X];
            Surface::default().push(triangle, &mut budget).unwrap();
            assert!(matches!(
                Surface::default().push(triangle, &mut budget),
                Err(NavTileError::TooLarge)
            ));
        }
    }
}
