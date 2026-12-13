use nara_core::Vec3;
use rapier3d::{
    math::Vector,
    parry::shape::{HeightField, TypedShape},
};

use crate::{Collider3d, PhysicsError3d, PhysicsPose3d, scene_vector};

/// Indexed world-space surface of a collider. Curved shapes use a fixed tessellation.
#[derive(Clone, Debug, PartialEq)]
pub struct ColliderMesh3d {
    pub vertices: Vec<Vec3>,
    pub triangles: Vec<[u32; 3]>,
}

impl Collider3d {
    /// Tessellates the collider at a physics world pose for baking and visualization.
    pub fn triangulate(&self, pose: PhysicsPose3d) -> Result<ColliderMesh3d, PhysicsError3d> {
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
            TypedShape::HeightField(shape) => indexed_heightfield(shape),
            _ => return Err(PhysicsError3d::InvalidCollider),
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

fn indexed_heightfield(shape: &HeightField) -> (Vec<Vector>, Vec<[u32; 3]>) {
    let heights = shape.heights();
    let mut vertices = Vec::with_capacity(heights.nrows() * heights.ncols());
    let mut triangles = Vec::with_capacity(2 * shape.nrows() * shape.ncols());
    // Parry numbers grid vertices down each column and supplies the diagonal and winding per cell.
    for column in 0..heights.ncols() {
        let x = shape.x_at(column);
        for row in 0..heights.nrows() {
            vertices.push(Vector::new(
                x,
                heights[(row, column)] * shape.scale().y,
                shape.z_at(row),
            ));
            let (left, right) = shape.triangles_vids_at(row, column);
            triangles.extend(left);
            triangles.extend(right);
        }
    }
    (vertices, triangles)
}

#[cfg(test)]
mod tests {
    use nara_core::Quat;

    use super::*;

    #[test]
    fn heightfield_shares_grid_vertices_and_matches_parry_triangle_winding() {
        let (rows, columns) = (3, 5);
        let collider = Collider3d::Heightfield {
            rows,
            columns,
            heights: (0..rows * columns).map(|i| (i * i % 11) as f32).collect(),
            scale: Vec3::new(7.0, 0.5, 3.0),
        };
        let translation = Vec3::new(4.0, -2.0, 6.0);
        let mesh = collider
            .triangulate(PhysicsPose3d::new(translation, Quat::IDENTITY))
            .unwrap();
        assert_eq!(mesh.vertices.len(), rows * columns);
        assert_eq!(mesh.triangles.len(), 2 * (rows - 1) * (columns - 1));

        let native = collider.native_shape().unwrap();
        let field = native.as_heightfield().unwrap();
        for (indices, expected) in mesh.triangles.iter().zip(field.triangles()) {
            assert_eq!(
                indices.map(|i| mesh.vertices[i as usize]),
                [expected.a, expected.b, expected.c].map(|v| translation + scene_vector(v))
            );
        }
    }
}
