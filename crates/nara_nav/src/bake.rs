//! Authoring and optional runtime baking with Recast.

mod source;

pub use source::register_nav_importers;

use std::collections::BTreeMap;

use glam::Vec3A;
use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::{Affine3A, UVec3, Vec3};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use rerecast::{AreaType, ConfigBuilder, DetailNavmesh, HeightfieldBuilder, TriMesh};
use serde::{Deserialize, Serialize};

use crate::{NavMeshAsset, NavMeshError};

const MAX_SOURCE_ROWS: usize = 1 << 19;
const MAX_COLUMNS: u32 = 1 << 20;

/// Agent envelope used to select, erode, and connect the walkable surface.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NavBakeSettings {
    pub agent_radius: f32,
    pub agent_height: f32,
    /// Maximum slope in degrees from horizontal, in `(0, 90)`.
    pub max_slope_degrees: f32,
    pub max_step_height: f32,
}

impl Default for NavBakeSettings {
    fn default() -> Self {
        Self {
            agent_radius: 0.3,
            agent_height: 1.75,
            max_slope_degrees: 45.0,
            max_step_height: 0.35,
        }
    }
}

/// Triangle input from static level geometry. Mesh winding is counterclockwise outwards.
#[derive(Clone, Debug, Default)]
pub struct NavBakeGeometry {
    vertices: Vec<Vec3A>,
    indices: Vec<UVec3>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavBakeError {
    #[error(
        "navigation baking requires finite agent dimensions, positive radius and height, and a slope in (0, 90) degrees"
    )]
    InvalidSettings,
    #[error("navigation baking input has invalid coordinates, indices, or transform")]
    InvalidGeometry,
    #[error("navigation baking input exceeds its triangle, vertex or voxel limits")]
    TooLarge,
    #[error("navigation baking found no walkable triangles")]
    Empty,
    #[error("navigation baking failed during {step}: {source}")]
    Recast {
        step: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error(transparent)]
    Collider(#[from] nara_physics3d::PhysicsError),
    #[error(transparent)]
    Asset(#[from] NavMeshError),
}

impl NavBakeGeometry {
    /// Appends the vertices and triangle list of a static render mesh, applying its world affine.
    pub fn extend_mesh(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        if mesh.topology() != MeshTopology::TriangleList {
            return Err(NavBakeError::InvalidGeometry);
        }
        let mut indices = mesh.indices().iter();
        let triangles =
            std::iter::from_fn(|| Some([indices.next()?, indices.next()?, indices.next()?]));
        self.append(mesh.positions(), triangles, transform)
    }

    /// Appends a static collider at its committed physics pose. Use the non-sensor static subset
    /// of `PhysicsWorld3d::colliders()` to bake runtime level geometry.
    pub fn extend_collider(
        &mut self,
        collider: &Collider3d,
        pose: PhysicsPose3d,
    ) -> Result<(), NavBakeError> {
        let mesh = collider.triangulate(pose)?;
        self.extend_triangles(&mesh.vertices, &mesh.triangles, Affine3A::IDENTITY)
    }

    /// Appends an indexed triangle list. A reflected transform preserves the source winding.
    pub fn extend_triangles(
        &mut self,
        vertices: &[Vec3],
        triangles: &[[u32; 3]],
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        self.append(vertices, triangles.iter().copied(), transform)
    }

    fn append(
        &mut self,
        vertices: &[Vec3],
        triangles: impl IntoIterator<Item = [u32; 3]>,
        transform: Affine3A,
    ) -> Result<(), NavBakeError> {
        use NavBakeError::{InvalidGeometry, TooLarge};
        let determinant = transform.matrix3.determinant();
        if !transform.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return Err(InvalidGeometry);
        }
        if self.vertices.len().saturating_add(vertices.len()) > MAX_SOURCE_ROWS {
            return Err(TooLarge);
        }
        let offset = self.vertices.len() as u32;
        let world = vertices
            .iter()
            .map(|&vertex| {
                let vertex = transform.transform_point3a(vertex.into());
                vertex.is_finite().then_some(vertex).ok_or(InvalidGeometry)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut staged = Vec::new();
        for mut triangle in triangles {
            let [Some(&a), Some(&b), Some(&c)] = triangle.map(|index| world.get(index as usize))
            else {
                return Err(InvalidGeometry);
            };
            let normal = (b - a).cross(c - a);
            if !normal.is_finite() || !normal.length_squared().is_finite() {
                return Err(InvalidGeometry);
            }
            if normal.length_squared() == 0.0 {
                continue;
            }
            if self.indices.len() + staged.len() == MAX_SOURCE_ROWS {
                return Err(TooLarge);
            }
            if determinant < 0.0 {
                triangle.swap(1, 2);
            }
            staged.push(UVec3::from_array(triangle) + UVec3::splat(offset));
        }
        if !staged.is_empty() {
            self.vertices.extend(world);
            self.indices.extend(staged);
        }
        Ok(())
    }

    /// Generates an NNAV-ready walkable surface. Run this on a worker for large dynamic bakes.
    pub fn bake(self, settings: NavBakeSettings) -> Result<NavMeshAsset, NavBakeError> {
        if self.indices.is_empty() {
            return Err(NavBakeError::Empty);
        }
        let mut mesh = TriMesh {
            area_types: vec![AreaType::NOT_WALKABLE; self.indices.len()],
            vertices: self.vertices,
            indices: self.indices,
        };
        let mut bounds = mesh.compute_aabb().ok_or(NavBakeError::Empty)?;
        let NavBakeSettings {
            agent_radius,
            agent_height,
            max_slope_degrees,
            max_step_height,
        } = settings;
        if ![
            agent_radius,
            agent_height,
            max_slope_degrees,
            max_step_height,
        ]
        .into_iter()
        .all(f32::is_finite)
            || agent_radius <= 0.0
            || agent_height <= 0.0
            || !(0.0 < max_slope_degrees && max_slope_degrees < 90.0)
            || max_step_height < 0.0
        {
            return Err(NavBakeError::InvalidSettings);
        }
        let cell_size = agent_radius / 3.0;
        let cell_height = agent_radius / 4.0;
        bounds.max.y += agent_height + cell_height;
        let size = bounds.max - bounds.min;
        let dimensions = [
            size.x / cell_size + 0.5,
            size.z / cell_size + 0.5,
            size.y / cell_height,
            agent_height / cell_height,
            max_step_height / cell_height + 1.0,
        ];
        if !dimensions
            .into_iter()
            .all(|value| value.is_finite() && value < f32::from(u16::MAX))
            || dimensions[0] < 2.0
            || dimensions[1] < 2.0
            || (dimensions[0] as u32) * (dimensions[1] as u32) > MAX_COLUMNS
        {
            return Err(NavBakeError::TooLarge);
        }
        let config = ConfigBuilder {
            aabb: bounds,
            agent_height,
            agent_radius,
            walkable_climb: max_step_height,
            walkable_slope_angle: max_slope_degrees.to_radians(),
            min_region_size: 4,
            merge_region_size: 16,
            ..Default::default()
        }
        .build();
        mesh.mark_walkable_triangles(config.walkable_slope_angle);
        let mut heightfield = HeightfieldBuilder {
            aabb: bounds,
            cell_size: config.cell_size,
            cell_height: config.cell_height,
        }
        .build()
        .map_err(recast("heightfield"))?;
        heightfield
            .rasterize_triangles(&mesh, config.walkable_climb)
            .map_err(recast("rasterization"))?;
        heightfield.filter_low_hanging_walkable_obstacles(config.walkable_climb);
        heightfield.filter_ledge_spans(config.walkable_height, config.walkable_climb);
        heightfield.filter_walkable_low_height_spans(config.walkable_height);
        let mut compact = heightfield
            .into_compact(config.walkable_height, config.walkable_climb)
            .map_err(recast("heightfield compaction"))?;
        compact.erode_walkable_area(config.walkable_radius);
        compact.build_distance_field();
        compact
            .build_regions(0, config.min_region_area, config.merge_region_area)
            .map_err(recast("regions"))?;
        let polygons = compact
            .build_contours(
                config.max_simplification_error,
                config.max_edge_len,
                config.contour_flags,
            )
            .into_polygon_mesh(config.max_vertices_per_polygon)
            .map_err(recast("polygons"))?;
        let surface = DetailNavmesh::new(
            &polygons,
            &compact,
            config.detail_sample_dist,
            config.detail_sample_max_error,
        )
        .map_err(recast("detail surface"))?;
        merge_detail(surface)
    }
}

fn recast<E: std::error::Error + Send + Sync + 'static>(
    step: &'static str,
) -> impl FnOnce(E) -> NavBakeError {
    move |source| NavBakeError::Recast {
        step,
        source: Box::new(source),
    }
}

fn merge_detail(detail: DetailNavmesh) -> Result<NavMeshAsset, NavBakeError> {
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    let mut lookup = BTreeMap::new();
    for part in &detail.meshes {
        let base = part.base_triangle_index as usize;
        for triangle in &detail.triangles[base..base + part.triangle_count as usize] {
            let points = triangle
                .map(|index| detail.vertices[part.base_vertex_index as usize + usize::from(index)]);
            let [a, b, c] = points;
            if (b - a).cross(c - a).y == 0.0 {
                continue;
            }
            triangles.push(points.map(|point| {
                let key = point
                    .to_array()
                    .map(|value| if value == 0.0 { 0 } else { value.to_bits() });
                *lookup.entry(key).or_insert_with(|| {
                    let index = vertices.len() as u32;
                    vertices.push(point);
                    index
                })
            }));
        }
    }
    if triangles.is_empty() {
        return Err(NavBakeError::Empty);
    }
    Ok(NavMeshAsset::new(vertices, triangles)?)
}

#[cfg(test)]
mod tests;
