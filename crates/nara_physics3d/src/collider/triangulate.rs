use nara_core::Vec3;
use rapier3d::parry::shape::TypedShape;

use crate::{Collider3d, PhysicsError, PhysicsPose3d, scene_vector};

/// Indexed world-space surface of a collider. Curved shapes use a fixed tessellation.
#[derive(Clone, Debug, PartialEq)]
pub struct ColliderMesh3d {
    pub vertices: Vec<Vec3>,
    pub triangles: Vec<[u32; 3]>,
}

impl Collider3d {
    /// Tessellates the collider at a physics world pose for baking and visualization.
    pub fn triangulate(&self, pose: PhysicsPose3d) -> Result<ColliderMesh3d, PhysicsError> {
        let pose = pose.native()?;
        let shape = self.native_shape()?;
        super::validate_shape_pose(&shape, &pose)?;
        let (vertices, triangles) = match shape.as_typed_shape() {
            TypedShape::Cuboid(shape) => shape.to_trimesh(),
            TypedShape::Ball(shape) => shape.to_trimesh(16, 12),
            TypedShape::Capsule(shape) => shape.to_trimesh(16, 12),
            TypedShape::Cylinder(shape) => shape.to_trimesh(16),
            TypedShape::ConvexPolyhedron(shape) => shape.to_trimesh(),
            TypedShape::TriMesh(shape) => (shape.vertices().to_vec(), shape.indices().to_vec()),
            TypedShape::HeightField(shape) => shape.to_trimesh(),
            _ => return Err(PhysicsError::InvalidCollider),
        };
        let vertices = vertices
            .into_iter()
            .map(|point| scene_vector(pose.translation + pose.rotation * point))
            .collect();
        Ok(ColliderMesh3d {
            vertices,
            triangles,
        })
    }
}
