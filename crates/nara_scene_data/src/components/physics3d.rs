use std::sync::Arc;

use nara_asset::{AssetProductRef, model::MeshAsset};
use nara_core::Vec3;
use nara_ecs::Component;
use nara_physics::RigidBodyMode;
use nara_reflect::{ComponentCodecError, PackedF32, PackedU32, Schema};

use crate::spatial::Transform;

/// The motion authority of a 3D body. Use the same component in scenes and ECS.
#[derive(Component, Schema, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
#[require(Transform)]
#[schema(
    id = "nara.RigidBody3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    alias = "Rigid Body 3D"
)]
pub struct RigidBody3d {
    pub mode: RigidBodyMode,
}

#[allow(non_upper_case_globals)]
impl RigidBody3d {
    pub const Static: Self = Self::new(RigidBodyMode::Static);
    pub const Dynamic: Self = Self::new(RigidBodyMode::Dynamic);
    pub const KinematicPosition: Self = Self::new(RigidBodyMode::KinematicPosition);
    pub const KinematicVelocity: Self = Self::new(RigidBodyMode::KinematicVelocity);

    #[must_use]
    pub const fn new(mode: RigidBodyMode) -> Self {
        Self { mode }
    }
}

/// Detects intersections without generating contact forces.
#[derive(Component, Schema, Clone, Copy, Debug, Default)]
#[component(summary_tick)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Sensor3d",
    version = 1,
    alias = "Sensor 3D"
)]
pub struct Sensor3d;

/// A physics shape at the entity origin or a rest-pose shape generated from an imported mesh.
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Collider3dSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Collider 3D"
)]
pub struct Collider3dSource {
    #[schema(choices(
        "cuboid",
        "sphere",
        "capsule_y",
        "cylinder_y",
        "convex_hull",
        "trimesh",
        "heightfield",
        "mesh_bounds",
        "mesh_trimesh",
        "convex_hull_set"
    ))]
    pub shape: String,
    pub half_extents: Vec3,
    #[schema(range(min_exclusive = 0.0))]
    pub radius: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub half_height: f32,
    /// Convex hull or triangle vertices in local coordinates.
    pub vertices: Vec<Vec3>,
    /// Consecutive triangles of three indices for `trimesh`.
    pub indices: PackedU32,
    /// Width, height multiplier, and depth of a `heightfield`.
    pub heightfield_scale: Vec3,
    pub heightfield_rows: u32,
    pub heightfield_columns: u32,
    /// Samples in row-major order and increasing local +Z row order.
    pub heights: PackedF32,
    /// A mesh product for the mesh modes, or an NCVX product for `convex_hull_set`.
    pub mesh: Option<AssetProductRef>,
}

impl Default for Collider3dSource {
    fn default() -> Self {
        Self {
            shape: "cuboid".into(),
            half_extents: Vec3::splat(0.5),
            radius: 0.5,
            half_height: 0.5,
            vertices: Vec::new(),
            indices: PackedU32::default(),
            heightfield_scale: Vec3::ONE,
            heightfield_rows: 0,
            heightfield_columns: 0,
            heights: PackedF32::default(),
            mesh: None,
        }
    }
}

// Pick the longest baseline, then the largest triangle on that baseline.
// Testing the remaining heights is linear even for a large planar input.
fn spans_volume(vertices: &[Vec3]) -> bool {
    if vertices.len() < 4 || !vertices.iter().all(|p| p.is_finite()) {
        return false;
    }
    let origin = vertices[0].as_dvec3();
    let offsets = vertices.iter().map(|v| v.as_dvec3() - origin);
    let longest =
        |a: &glam::DVec3, b: &glam::DVec3| a.length_squared().total_cmp(&b.length_squared());
    let axis = offsets.clone().max_by(longest).unwrap();
    let normal = offsets
        .clone()
        .map(|v| axis.cross(v))
        .max_by(longest)
        .unwrap();
    let tolerance = 64.0 * f64::EPSILON * axis.length().powi(3);
    offsets.into_iter().any(|v| normal.dot(v).abs() > tolerance)
}

impl Collider3dSource {
    #[must_use]
    pub fn mesh_mode(&self) -> Option<MeshColliderMode> {
        match self.shape.as_str() {
            "mesh_bounds" => Some(MeshColliderMode::Bounds),
            "mesh_trimesh" => Some(MeshColliderMode::TriMesh),
            _ => None,
        }
    }

    #[must_use]
    pub fn convex_hull_product(&self) -> Option<AssetProductRef> {
        self.mesh.filter(|_| self.shape == "convex_hull_set")
    }

    /// Shared admission for inline source geometry and native physics triangle meshes.
    #[must_use]
    pub fn valid_trimesh(vertices: &[Vec3], triangles: &[[u32; 3]]) -> bool {
        !triangles.is_empty()
            && vertices.iter().all(|vertex| vertex.is_finite())
            && triangles.iter().all(|triangle| {
                let [Some(a), Some(b), Some(c)] =
                    triangle.map(|index| vertices.get(index as usize).copied())
                else {
                    return false;
                };
                let area_squared = (b - a).cross(c - a).length_squared();
                area_squared.is_finite() && area_squared > 0.0
            })
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let valid = match self.shape.as_str() {
            "cuboid" => positive_vector(self.half_extents),
            "sphere" => self.radius.is_finite() && self.radius > 0.0,
            "capsule_y" | "cylinder_y" => {
                self.radius.is_finite()
                    && self.radius > 0.0
                    && self.half_height.is_finite()
                    && self.half_height > 0.0
            }
            "convex_hull" => spans_volume(&self.vertices),
            "trimesh" => {
                let (triangles, remainder) = self.indices.0.as_chunks::<3>();
                remainder.is_empty() && Self::valid_trimesh(&self.vertices, triangles)
            }
            "heightfield" => {
                self.heightfield_rows >= 2
                    && self.heightfield_columns >= 2
                    && self
                        .heightfield_rows
                        .checked_mul(self.heightfield_columns)
                        .map(|count| count as usize)
                        == Some(self.heights.0.len())
                    && positive_vector(self.heightfield_scale)
                    && self
                        .heights
                        .0
                        .iter()
                        .all(|height| (height * self.heightfield_scale.y).is_finite())
            }
            "mesh_bounds" | "mesh_trimesh" | "convex_hull_set" => self.mesh.is_some(),
            _ => false,
        };
        if valid
            && self.mesh.is_some()
                == (self.mesh_mode().is_some() || self.shape == "convex_hull_set")
        {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "shape",
                "a valid 3D collider with matching geometry",
            ))
        }
    }
}

fn positive_vector(value: Vec3) -> bool {
    value.is_finite() && value.min_element() > 0.0
}

/// Shape selected when generating collision from a rest-pose mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshColliderMode {
    Bounds,
    TriMesh,
}

/// A request for physics to derive static collision from a shared mesh and its world scale.
#[derive(Component, Clone, Debug)]
#[component(summary_tick)]
#[require(Transform)]
pub struct MeshCollider3d {
    pub mesh: Arc<MeshAsset>,
    pub mode: MeshColliderMode,
}
