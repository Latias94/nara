use glam::Vec3Swizzles;
use nara_core::{Affine3A, Vec2, Vec3};
use rerecast::{Aabb3d, AreaType, CompactHeightfield, ConfigBuilder, TriMesh};
use rstar::{AABB, RTree, RTreeObject};

use crate::{
    NavMeshTile3d, NavObstacleShape3d, NavTileBakeError, NavTileBakeRequest, NavTileBaker,
    NavTileBounds, NavTileConfig, NavTileCoord, NavTileError, NavTileObstacle, TiledNavMesh3d,
    asset::MAX_ROWS, query::DEFAULT_AREA_COSTS, tiled::grid::clip_mesh,
};

use super::{NavBakeError, NavBakeGeometry, NavBakeSettings, build_polygons, polygon_asset};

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

/// Recast adapter for immutable world-space geometry. Populate [`NavBakeGeometry`] with indexed
/// triangles, heightfields, static colliders, or authored meshes before building its spatial index.
#[derive(Debug)]
pub struct RerecastTileBaker {
    geometry: NavBakeGeometry,
    triangles: TriangleIndex,
    settings: NavBakeSettings,
    min_y: f32,
    cell_size: f32,
}

impl RerecastTileBaker {
    pub fn new(geometry: NavBakeGeometry, settings: NavBakeSettings) -> Result<Self, NavBakeError> {
        let default_fraction = ConfigBuilder::default().cell_size_fraction;
        let cell_size = settings.agent_radius / default_fraction;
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
        let min_y = geometry
            .vertices
            .iter()
            .map(|vertex| vertex.y)
            .fold(f32::INFINITY, f32::min);
        if cell_size <= 0.0 || !cell_size.recip().is_finite() {
            return Err(NavBakeError::InvalidSettings);
        }
        Ok(Self {
            geometry,
            triangles,
            settings,
            min_y,
            cell_size,
        })
    }

    /// Bakes the initial sparse grid from the source geometry. Subsequent bakes use the same
    /// voxel alignment and can be dispatched through [`crate::TiledNavMesh3dPlugin`].
    pub fn bake_initial(&self, config: NavTileConfig) -> Result<TiledNavMesh3d, NavTileBakeError> {
        let mut grid = TiledNavMesh3d::new(config)?;
        self.check_border(config.tile_border)?;
        if self.triangles.size() == 0 {
            return Ok(grid);
        }
        let envelope = self.triangles.root().envelope();
        let min = Vec2::from_array(envelope.lower()).as_dvec2();
        let max = Vec2::from_array(envelope.upper()).as_dvec2();
        let range = config.overlapping(min, max).ok_or(NavTileError::TooLarge)?;
        if range.len() > MAX_ROWS as u64 {
            return Err(NavTileError::TooLarge.into());
        }
        for coord in range.iter() {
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
        let mut max_y = f32::NEG_INFINITY;
        for id in source {
            let points = self.geometry.indices[id]
                .to_array()
                .map(|index| Vec3::from(self.geometry.vertices[index as usize]));
            for [a, b, c] in clipped_triangles(points, bounds) {
                max_y = max_y.max(a.y).max(b.y).max(c.y);
                let base = mesh.vertices.len() as u32;
                for point in [a, b, c] {
                    if mesh.vertices.len() >= MAX_ROWS || mesh.indices.len() >= MAX_ROWS {
                        return Err(NavBakeError::TooLarge.into());
                    }
                    mesh.vertices.push(point.to_array().into());
                }
                mesh.indices.push([base, base + 1, base + 2].into());
                mesh.area_types.push(AreaType::NOT_WALKABLE);
            }
        }
        if mesh.indices.is_empty() {
            return Ok(None);
        }
        // World-aligned voxel planes and a shared Y origin keep independent tile bakes aligned.
        let cell = f64::from(self.cell_size);
        let min = (bounds.min.as_dvec2() / cell).floor() * cell;
        let max = (bounds.max.as_dvec2() / cell).ceil() * cell;
        let config = self.settings.config(Aabb3d {
            min: [min.x as f32, self.min_y, min.y as f32].into(),
            max: [max.x as f32, max_y, max.y as f32].into(),
        })?;
        mesh.mark_walkable_triangles(config.walkable_slope_angle);
        let obstacles: Vec<_> = request
            .obstacles
            .iter()
            .filter(|obstacle| obstacle.carve)
            .filter_map(Volume::new)
            .collect();
        let polygons = build_polygons(mesh, config, &[], |field| carve_spans(field, &obstacles))?;
        match polygon_asset(polygons, DEFAULT_AREA_COSTS, Vec::new()) {
            Ok(mesh) => Ok(clip_mesh(&mesh, request.bounds)?.map(NavMeshTile3d::new)),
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
}

fn clipped_triangles(points: [Vec3; 3], bounds: NavTileBounds) -> impl Iterator<Item = [Vec3; 3]> {
    let polygon = crate::tiled::grid::clip(points.map(Vec3::as_dvec3), bounds);
    (2..polygon.len()).filter_map(move |index| {
        let triangle =
            [polygon[0], polygon[index - 1], polygon[index]].map(|point| point.as_vec3());
        let [a, b, c] = triangle;
        ((b - a).cross(c - a).length_squared() > 0.0).then_some(triangle)
    })
}

struct Volume<'a> {
    obstacle: &'a NavTileObstacle,
    inverse: Affine3A,
    local_padding: Vec3,
}

impl<'a> Volume<'a> {
    fn new(obstacle: &'a NavTileObstacle) -> Option<Self> {
        let inverse = obstacle.world_transform.inverse();
        let local_padding = Vec3::from_array(std::array::from_fn(|axis| {
            obstacle.padding * inverse.matrix3.row(axis).length()
        }));
        (inverse.is_finite() && local_padding.is_finite()).then_some(Self {
            obstacle,
            inverse,
            local_padding,
        })
    }

    fn intersects_headroom(&self, lower: Vec3, upper: Vec3) -> bool {
        if !lower.xz().cmpge(self.obstacle.min.xz()).all()
            || !lower.xz().cmple(self.obstacle.max.xz()).all()
            || lower.y > self.obstacle.max.y
            || upper.y < self.obstacle.min.y
        {
            return false;
        }
        let start = self.inverse.transform_point3(lower);
        let delta = self.inverse.transform_vector3(upper - lower);
        match self.obstacle.shape {
            NavObstacleShape3d::Box { half_extents } => {
                box_interval(start, delta, half_extents + self.local_padding).is_some()
            }
            NavObstacleShape3d::Cylinder {
                radius,
                half_height,
            } => {
                let height = half_height + self.local_padding.y;
                let radius = radius + self.local_padding.xz().max_element();
                axis_interval(start.y, delta.y, height, [0.0, 1.0]).is_some_and(|[from, to]| {
                    let base = start.xz();
                    let step = delta.xz();
                    let t = if step.length_squared() == 0.0 {
                        from
                    } else {
                        (-base.dot(step) / step.length_squared()).clamp(from, to)
                    };
                    (base + step * t).length_squared() <= radius * radius
                })
            }
            NavObstacleShape3d::Sphere { radius } => {
                let radius = radius + self.local_padding.max_element();
                let length = delta.length_squared();
                let t = if length == 0.0 {
                    0.0
                } else {
                    (-start.dot(delta) / length).clamp(0.0, 1.0)
                };
                (start + delta * t).length_squared() <= radius * radius
            }
        }
    }
}

fn axis_interval(origin: f32, delta: f32, extent: f32, [lo, hi]: [f32; 2]) -> Option<[f32; 2]> {
    if delta == 0.0 {
        return (origin.abs() <= extent).then_some([lo, hi]);
    }
    let a = (-extent - origin) / delta;
    let b = (extent - origin) / delta;
    let interval = [lo.max(a.min(b)), hi.min(a.max(b))];
    (interval[0] <= interval[1]).then_some(interval)
}

fn box_interval(origin: Vec3, delta: Vec3, extent: Vec3) -> Option<[f32; 2]> {
    (0..3).try_fold([0.0, 1.0], |interval, axis| {
        axis_interval(origin[axis], delta[axis], extent[axis], interval)
    })
}

fn carve_spans(field: &mut CompactHeightfield, obstacles: &[Volume<'_>]) {
    let width = usize::from(field.width);
    let origin = Vec3::from_array(field.aabb.min.to_array());
    let voxel_count = f32::from(field.walkable_height);
    let headroom = voxel_count * field.cell_height;
    for volume in obstacles {
        let offset = |value: f32, start: f32| ((value - start) / field.cell_size).floor() as i32;
        let x = offset(volume.obstacle.min.x, origin.x).max(0)
            ..=offset(volume.obstacle.max.x, origin.x).min(i32::from(field.width) - 1);
        let z = offset(volume.obstacle.min.z, origin.z).max(0)
            ..=offset(volume.obstacle.max.z, origin.z).min(i32::from(field.height) - 1);
        for row in z {
            for column in x.clone() {
                let world_x = origin.x + (column as f32 + 0.5) * field.cell_size;
                let world_z = origin.z + (row as f32 + 0.5) * field.cell_size;
                for index in field.cells[row as usize * width + column as usize].index_range() {
                    let y = origin.y + f32::from(field.spans[index].y) * field.cell_height;
                    let lower = Vec3::new(world_x, y - field.cell_height, world_z);
                    let upper = Vec3::new(world_x, y + headroom, world_z);
                    if field.areas[index].is_walkable() && volume.intersects_headroom(lower, upper)
                    {
                        field.areas[index] = AreaType::NOT_WALKABLE;
                    }
                }
            }
        }
    }
}
