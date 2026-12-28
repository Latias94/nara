use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use glam::{DVec3, Vec3Swizzles};
use hodox_bake::rerecast::{Aabb3d, AreaType, CompactHeightfield, ConfigBuilder, TriMesh};
use nara_core::Vec3;
use nara_nav::{
    MAX_NAV_MESH_ROWS as MAX_ROWS, NavMeshTile3d, NavTileBakeError, NavTileBakeRequest,
    NavTileBaker, NavTileConfig, NavTileCoord, NavTileError, NavTileObstacle, TiledNavMesh3d,
};
use rstar::{AABB, RTree, RTreeObject};

use super::{NavBake3dGeometry, NavBake3dSettings, NavBakeError, build_polygons, polygon_asset};

type TriangleIndex = RTree<BakedTriangleBounds>;

#[derive(Clone, Debug)]
struct BakedTriangleBounds {
    envelope: AABB<[f32; 2]>,
    index: usize,
}

impl RTreeObject for BakedTriangleBounds {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// Recast adapter for immutable world-space geometry. Populate [`NavBake3dGeometry`] with indexed
/// triangles, heightfields, static colliders, or authored meshes before building its spatial index.
#[derive(Clone, Debug)]
pub struct RerecastTileBaker {
    geometry: Arc<NavBake3dGeometry>,
    triangles: Arc<TriangleIndex>,
    settings: NavBake3dSettings,
    cell_size: f32,
    fingerprint: [u8; 32],
}

impl RerecastTileBaker {
    pub fn new(
        geometry: NavBake3dGeometry,
        settings: NavBake3dSettings,
    ) -> Result<Self, NavBakeError> {
        let default_fraction = ConfigBuilder::default().cell_size_fraction;
        let cell_size = settings.sampling_radius() / default_fraction;
        let triangles = RTree::bulk_load(
            geometry
                .indices
                .iter()
                .enumerate()
                .map(|(id, indices)| {
                    let [a, b, c] = indices
                        .to_array()
                        .map(|index| geometry.vertices[index as usize]);
                    let min = a.min(b).min(c);
                    let max = a.max(b).max(c);
                    BakedTriangleBounds {
                        envelope: AABB::from_corners([min.x, min.z], [max.x, max.z]),
                        index: id,
                    }
                })
                .collect(),
        );
        if cell_size <= 0.0 || !cell_size.recip().is_finite() {
            return Err(NavBakeError::InvalidSettings);
        }
        let fingerprint = baker_fingerprint(&geometry, settings);
        Ok(Self {
            geometry: Arc::new(geometry),
            triangles: Arc::new(triangles),
            settings,
            cell_size,
            fingerprint,
        })
    }

    /// Bakes the initial sparse grid and binds this source to it. The tiled plugin reuses its
    /// voxel alignment, authored regions, and area costs for subsequent bakes.
    pub fn bake_initial(&self, config: NavTileConfig) -> Result<TiledNavMesh3d, NavTileBakeError> {
        let mut grid = TiledNavMesh3d::new_with_profile(config, self.settings.profile()?)?
            .with_baker(self.clone());
        self.check_border(config.tile_border)?;
        let mut coords = BTreeSet::new();
        for face in &self.geometry.indices {
            let points = face
                .to_array()
                .map(|index| Vec3::from(self.geometry.vertices[index as usize]).as_dvec3());
            config.visit_triangle_tiles(points, |coord| {
                coords.insert(coord);
                if coords.len() > MAX_ROWS {
                    Err(NavTileError::TooLarge)
                } else {
                    Ok(())
                }
            })?;
        }
        for coord in coords {
            let bounds = config
                .tile_bounds(coord)
                .ok_or(NavTileError::InvalidBounds(coord))?;
            let request = NavTileBakeRequest {
                bounds,
                border_margin: config.tile_border,
                obstacles: Vec::new(),
                generation: 1,
            };
            if let Some(tile) = self.bake(coord, request)? {
                grid.insert_tile(coord, tile)?;
            }
        }
        Ok(grid)
    }

    fn check_border(&self, border: f32) -> Result<(), NavBakeError> {
        let minimum = (self.settings.agent_radius / self.cell_size).ceil() * self.cell_size
            + self.cell_size * 2.0;
        if border.is_finite() && border >= minimum {
            Ok(())
        } else {
            Err(NavBakeError::TileBorder { minimum })
        }
    }

    fn bake_tile(
        &self,
        request: &NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        self.check_border(request.border_margin)?;
        let bounds = request.expanded_bounds();
        if !bounds.min.is_finite() || !bounds.max.is_finite() || !bounds.min.cmplt(bounds.max).all()
        {
            return Err(NavBakeError::InvalidGeometry.into());
        }
        let envelope = AABB::from_corners(bounds.min.to_array(), bounds.max.to_array());
        let mut source: Vec<_> = self
            .triangles
            .locate_in_envelope_intersecting(envelope)
            .map(|triangle| triangle.index)
            .collect();
        source.sort_unstable();
        let mut mesh = TriMesh::default();
        let mut vertices = HashMap::new();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for id in source {
            let face = self.geometry.indices[id].to_array();
            let points =
                face.map(|index| Vec3::from(self.geometry.vertices[index as usize]).as_dvec3());
            let polygon = bounds.clip_triangle(points);
            for index in 2..polygon.len() {
                let corners = [polygon[0], polygon[index - 1], polygon[index]];
                let positions = corners.map(|corner| corner.position().as_vec3());
                let [a, b, c] = positions.map(Vec3::as_dvec3);
                if (b - a).cross(c - a).length_squared() == 0.0 {
                    continue;
                }
                min_y = min_y.min(a.y as f32).min(b.y as f32).min(c.y as f32);
                max_y = max_y.max(a.y as f32).max(b.y as f32).max(c.y as f32);
                let indices = std::array::from_fn(|corner| {
                    *vertices
                        .entry(corners[corner].vertex_key(face, id))
                        .or_insert_with(|| {
                            let index = mesh.vertices.len() as u32;
                            mesh.vertices.push(positions[corner].to_array().into());
                            index
                        })
                });
                if mesh.vertices.len() > MAX_ROWS || mesh.indices.len() == MAX_ROWS {
                    return Err(NavBakeError::TooLarge.into());
                }
                mesh.indices.push(indices.into());
                mesh.area_types.push(AreaType::NOT_WALKABLE);
            }
        }
        if mesh.indices.is_empty() {
            return Ok(None);
        }
        // Align each tile's local height range to the same world voxel grid.
        let cell = f64::from(self.cell_size);
        let min = (bounds.min.as_dvec2() / cell).floor() * cell;
        let max = (bounds.max.as_dvec2() / cell).ceil() * cell;
        let config = self.settings.config(
            Aabb3d {
                min: [min.x as f32, min_y, min.y as f32].into(),
                max: [max.x as f32, max_y, max.y as f32].into(),
            },
            true,
        )?;
        mesh.mark_walkable_triangles(config.walkable_slope_angle);
        let regions = self
            .geometry
            .areas
            .regions
            .iter()
            .enumerate()
            .filter(|(_, region)| {
                let lower = Vec3::from_array(region.min);
                let upper = Vec3::from_array(region.max);
                lower.xz().cmple(bounds.max).all() && upper.xz().cmpge(bounds.min).all()
            })
            .map(|(index, region)| region.volume(index))
            .collect::<Result<Vec<_>, _>>()?;
        let polygons = build_polygons(mesh, config, &regions, |field| {
            carve_spans(field, &request.obstacles)
        })?;
        match polygon_asset(polygons, self.geometry.areas.costs, self.settings) {
            Ok(mesh) => Ok(NavMeshTile3d::from_clipped_mesh(&mesh, request.bounds)?),
            Err(NavBakeError::Empty) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

impl NavTileBaker for RerecastTileBaker {
    fn bake(
        &self,
        _coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        self.bake_tile(&request)
    }

    fn obstacle_clearance_height(&self) -> f32 {
        self.settings.agent_height
    }

    fn fingerprint(&self) -> Option<[u8; 32]> {
        Some(self.fingerprint)
    }
}

fn baker_fingerprint(geometry: &NavBake3dGeometry, settings: NavBake3dSettings) -> [u8; 32] {
    fn floats(bytes: &mut Vec<u8>, values: impl IntoIterator<Item = f32>) {
        for value in values {
            let value = if value == 0.0 { 0.0 } else { value };
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }

    let NavBake3dSettings {
        agent_radius,
        agent_height,
        max_slope_degrees,
        max_step_height,
    } = settings;
    let mut bytes = b"nara.nav.rerecast-tile-baker.v1".to_vec();
    floats(
        &mut bytes,
        [
            agent_radius,
            agent_height,
            max_slope_degrees,
            max_step_height,
        ],
    );
    bytes.extend_from_slice(&(geometry.vertices.len() as u64).to_le_bytes());
    floats(
        &mut bytes,
        geometry
            .vertices
            .iter()
            .flat_map(|vertex| vertex.to_array()),
    );
    bytes.extend_from_slice(&(geometry.indices.len() as u64).to_le_bytes());
    for index in geometry.indices.iter().flat_map(|face| face.to_array()) {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    floats(&mut bytes, geometry.areas.costs);
    bytes.extend_from_slice(&(geometry.areas.regions.len() as u64).to_le_bytes());
    for region in &geometry.areas.regions {
        floats(&mut bytes, region.min.into_iter().chain(region.max));
        bytes.push(region.area);
    }
    nara_asset::source::content_digest(&bytes)
}

fn carve_spans(field: &mut CompactHeightfield, obstacles: &[NavTileObstacle]) {
    let width = usize::from(field.width);
    let origin = Vec3::from_array(field.aabb.min.to_array()).as_dvec3();
    let height = f64::from(field.cell_height);
    let cell = f64::from(field.cell_size);
    let headroom = f64::from(field.walkable_height) * height;
    for &obstacle in obstacles.iter().filter(|obstacle| obstacle.carve) {
        let intersects = obstacle.box_intersector();
        let min = obstacle.min.as_dvec3();
        let max = obstacle.max.as_dvec3();
        let columns = |axis, count| {
            let start: f64 = (min[axis] - origin[axis]) / cell;
            let end: f64 = (max[axis] - origin[axis]) / cell;
            (start.ceil() as i32).saturating_sub(1).max(0)..=(end.floor() as i32).min(count - 1)
        };
        let x = columns(0, i32::from(field.width));
        let z = columns(2, i32::from(field.height));
        for row in z {
            for column in x.clone() {
                let world_x = origin.x + f64::from(column) * cell;
                let world_z = origin.z + f64::from(row) * cell;
                for index in field.cells[row as usize * width + column as usize].index_range() {
                    let y = origin.y + f64::from(field.spans[index].y) * height;
                    let lower = DVec3::new(world_x, y - height, world_z);
                    let upper = DVec3::new(world_x + cell, y + headroom, world_z + cell);
                    if field.areas[index].is_walkable()
                        && lower.y <= max.y
                        && upper.y >= min.y
                        && intersects(lower, upper)
                    {
                        field.areas[index] = AreaType::NOT_WALKABLE;
                    }
                }
            }
        }
    }
}
