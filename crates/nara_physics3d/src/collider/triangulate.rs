use nara_core::Vec3;
#[cfg(feature = "rapier")]
use rapier3d::{
    math::Vector,
    parry::shape::{HeightField, TypedShape},
};

#[cfg(feature = "rapier")]
use crate::scene_vector;
use crate::{Collider3d, PhysicsError3d, PhysicsPose3d};

/// Indexed world-space surface of a collider. Curved shapes use a fixed tessellation.
#[derive(Clone, Debug, PartialEq)]
pub struct ColliderMesh3d {
    pub vertices: Vec<Vec3>,
    pub triangles: Vec<[u32; 3]>,
}

impl Collider3d {
    /// Tessellates the collider at a physics world pose for baking and visualization.
    pub fn triangulate(&self, pose: PhysicsPose3d) -> Result<ColliderMesh3d, PhysicsError3d> {
        #[cfg(feature = "rapier")]
        {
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
        #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
        {
            triangulate_baryx(self, pose)
        }
    }
}

#[cfg(feature = "rapier")]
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

#[cfg(all(not(feature = "rapier"), feature = "baryx"))]
fn triangulate_baryx(
    collider: &Collider3d,
    pose: PhysicsPose3d,
) -> Result<ColliderMesh3d, PhysicsError3d> {
    use std::f32::consts::{PI, TAU};

    use crate::backend::baryx::{BaryxShape3d, from_bx_vec3, to_bx_tf3};

    let valid_pose = pose.validated()?;
    let bx = BaryxShape3d::from_collider(collider)?;
    bx.validate_pose(to_bx_tf3(valid_pose)?)?;

    let (local_verts, triangles) = match collider {
        Collider3d::Cuboid { half_extents: h } => {
            let verts = vec![
                Vec3::new(-h.x, -h.y, -h.z),
                Vec3::new(h.x, -h.y, -h.z),
                Vec3::new(h.x, h.y, -h.z),
                Vec3::new(-h.x, h.y, -h.z),
                Vec3::new(-h.x, -h.y, h.z),
                Vec3::new(h.x, -h.y, h.z),
                Vec3::new(h.x, h.y, h.z),
                Vec3::new(-h.x, h.y, h.z),
            ];
            let tris = vec![
                [0, 2, 1],
                [0, 3, 2],
                [4, 5, 6],
                [4, 6, 7],
                [0, 1, 5],
                [0, 5, 4],
                [2, 3, 7],
                [2, 7, 6],
                [0, 4, 7],
                [0, 7, 3],
                [1, 2, 6],
                [1, 6, 5],
            ];
            (verts, tris)
        }
        Collider3d::Sphere { radius } => {
            let (ntheta, nphi) = (16usize, 12usize);
            let mut verts = Vec::with_capacity((nphi + 1) * ntheta);
            let mut tris = Vec::with_capacity(nphi * ntheta * 2);
            for j in 0..=nphi {
                let phi = PI * j as f32 / nphi as f32;
                let (sin_p, cos_p) = phi.sin_cos();
                for i in 0..ntheta {
                    let theta = TAU * i as f32 / ntheta as f32;
                    let (sin_t, cos_t) = theta.sin_cos();
                    verts.push(Vec3::new(
                        radius * sin_p * cos_t,
                        radius * cos_p,
                        radius * sin_p * sin_t,
                    ));
                }
            }
            for j in 0..nphi {
                for i in 0..ntheta {
                    let next = (i + 1) % ntheta;
                    let a = (j * ntheta + i) as u32;
                    let b = (j * ntheta + next) as u32;
                    let c = ((j + 1) * ntheta + i) as u32;
                    let d = ((j + 1) * ntheta + next) as u32;
                    if j > 0 {
                        tris.push([a, b, d]);
                    }
                    if j + 1 < nphi {
                        tris.push([a, d, c]);
                    }
                }
            }
            (verts, tris)
        }
        Collider3d::CapsuleY {
            half_height,
            radius,
        } => {
            let (ntheta, nhemi) = (16usize, 6usize);
            let mut verts = Vec::new();
            let mut tris = Vec::new();
            // Upper hemisphere (+Y pole to +half_height)
            for j in 0..=nhemi {
                let phi = (PI * 0.5) * j as f32 / nhemi as f32;
                let (sin_p, cos_p) = phi.sin_cos();
                for i in 0..ntheta {
                    let theta = TAU * i as f32 / ntheta as f32;
                    let (sin_t, cos_t) = theta.sin_cos();
                    verts.push(Vec3::new(
                        radius * sin_p * cos_t,
                        half_height + radius * cos_p,
                        radius * sin_p * sin_t,
                    ));
                }
            }
            // Lower hemisphere (-half_height to -Y pole)
            for j in 0..=nhemi {
                let phi = PI * 0.5 + (PI * 0.5) * j as f32 / nhemi as f32;
                let (sin_p, cos_p) = phi.sin_cos();
                for i in 0..ntheta {
                    let theta = TAU * i as f32 / ntheta as f32;
                    let (sin_t, cos_t) = theta.sin_cos();
                    verts.push(Vec3::new(
                        radius * sin_p * cos_t,
                        -half_height + radius * cos_p,
                        radius * sin_p * sin_t,
                    ));
                }
            }
            let rings = 2 * nhemi + 1;
            for j in 0..rings {
                for i in 0..ntheta {
                    let next = (i + 1) % ntheta;
                    let a = (j * ntheta + i) as u32;
                    let b = (j * ntheta + next) as u32;
                    let c = ((j + 1) * ntheta + i) as u32;
                    let d = ((j + 1) * ntheta + next) as u32;
                    if j > 0 {
                        tris.push([a, b, d]);
                    }
                    if j + 1 < rings {
                        tris.push([a, d, c]);
                    }
                }
            }
            (verts, tris)
        }
        Collider3d::CylinderY {
            half_height,
            radius,
        } => {
            let n = 16usize;
            let mut verts = Vec::with_capacity(2 * n + 2);
            let mut tris = Vec::with_capacity(4 * n);
            let top_center = 0u32;
            let bot_center = 1u32;
            verts.push(Vec3::new(0.0, *half_height, 0.0));
            verts.push(Vec3::new(0.0, -*half_height, 0.0));
            for i in 0..n {
                let theta = TAU * i as f32 / n as f32;
                let (sin_t, cos_t) = theta.sin_cos();
                verts.push(Vec3::new(radius * cos_t, *half_height, radius * sin_t));
                verts.push(Vec3::new(radius * cos_t, -*half_height, radius * sin_t));
            }
            for i in 0..n {
                let next = (i + 1) % n;
                let t0 = 2 + (i * 2) as u32;
                let b0 = t0 + 1;
                let t1 = 2 + (next * 2) as u32;
                let b1 = t1 + 1;
                tris.push([top_center, t1, t0]);
                tris.push([bot_center, b0, b1]);
                tris.push([t0, t1, b1]);
                tris.push([t0, b1, b0]);
            }
            (verts, tris)
        }
        Collider3d::ConvexHull { .. } => {
            let baryx_3d::Shape3d::ConvexHull(hull) = &bx.shape else {
                return Err(PhysicsError3d::InvalidCollider);
            };
            let verts: Vec<Vec3> = hull.vertices().iter().copied().map(from_bx_vec3).collect();
            let mut tris = Vec::new();
            for face_idx in 0..hull.faces().len() {
                let loop_ids: Vec<u32> =
                    hull.face_vertex_indices(face_idx).map(u32::from).collect();
                for k in 1..loop_ids.len().saturating_sub(1) {
                    tris.push([loop_ids[0], loop_ids[k], loop_ids[k + 1]]);
                }
            }
            (verts, tris)
        }
        Collider3d::TriMesh { vertices, indices } => (vertices.to_vec(), indices.to_vec()),
        Collider3d::Heightfield {
            holes,
            rows,
            columns,
            heights,
            scale,
        } => {
            let mut verts = Vec::with_capacity(rows * columns);
            let mut tris = Vec::with_capacity(2 * (rows - 1) * (columns - 1));
            for col in 0..*columns {
                let x = -0.5 * scale.x + scale.x * col as f32 / (*columns - 1) as f32;
                for row in 0..*rows {
                    let z = -0.5 * scale.z + scale.z * row as f32 / (*rows - 1) as f32;
                    verts.push(Vec3::new(x, heights[row * columns + col] * scale.y, z));
                }
            }
            for col in 0..(columns - 1) {
                for row in 0..(rows - 1) {
                    let i = row * (columns - 1) + col;
                    if holes
                        .as_ref()
                        .is_some_and(|mask| mask[i / 8] & (1 << (i % 8)) != 0)
                    {
                        continue;
                    }
                    let v00 = (col * rows + row) as u32;
                    let v01 = (col * rows + row + 1) as u32;
                    let v10 = ((col + 1) * rows + row) as u32;
                    let v11 = ((col + 1) * rows + row + 1) as u32;
                    tris.push([v00, v01, v11]);
                    tris.push([v00, v11, v10]);
                }
            }
            (verts, tris)
        }
    };

    let vertices = local_verts
        .into_iter()
        .map(|point| valid_pose.translation + valid_pose.rotation * point)
        .collect();
    Ok(ColliderMesh3d {
        vertices,
        triangles,
    })
}

#[cfg(test)]
mod tests {
    use nara_core::Quat;

    use super::*;

    #[test]
    fn carved_cells_omit_both_triangles_and_reject_truncated_masks() {
        let shape = |mask: &[u8]| Collider3d::Heightfield {
            rows: 4,
            columns: 5,
            scale: Vec3::new(4., 1., 3.),
            heights: std::sync::Arc::from([0.; 20]),
            holes: Some(mask.into()),
        };
        let pose = PhysicsPose3d::new(Vec3::ZERO, Quat::IDENTITY);
        let mesh = shape(&[0, 2]).triangulate(pose).unwrap();
        assert_eq!(mesh.triangles.len(), 22);
        for triangle in mesh.triangles {
            let center = triangle
                .into_iter()
                .map(|i| mesh.vertices[i as usize])
                .sum::<Vec3>()
                / 3.;
            assert!(!((-1.0..0.).contains(&center.x) && center.z > 0.5));
        }
        assert!(matches!(
            shape(&[0]).triangulate(pose),
            Err(PhysicsError3d::InvalidCollider)
        ));
    }

    #[test]
    fn heightfield_shares_grid_vertices_and_matches_parry_triangle_winding() {
        let (rows, columns) = (3, 5);
        let collider = Collider3d::Heightfield {
            holes: None,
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

        #[cfg(feature = "rapier")]
        {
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
}
