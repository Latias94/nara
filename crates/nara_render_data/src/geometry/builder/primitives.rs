use std::sync::Arc;

use nara_asset::model::MeshAsset;
use nara_core::{Affine3A, Vec2, Vec3};

use super::{MeshBuilder3d, MeshBuilderError};
use crate::geometry::{self, MeshBuilder, PrimitiveMeshError};

/// An ellipsoid centered on the origin with analytic normals and a wrapped UV seam.
pub fn ellipsoid(
    radii: Vec3,
    sectors: u32,
    stacks: u32,
) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    if !radii.is_finite() || radii.min_element() <= 0.0 {
        return Err(MeshBuilderError::InvalidInput("ellipsoid radii"));
    }
    let sphere = geometry::sphere(1.0, sectors, stacks)?;
    let mut builder = MeshBuilder3d::new();
    builder.add_mesh(&sphere, Affine3A::from_scale(radii), 0)?;
    builder.build().map(Arc::new)
}

/// An XY card with separate front and back normals. Merge multiple transformed cards to form a
/// cluster, optionally setting its vertex cluster IDs and bend weights with `set_auxiliary`.
pub fn double_sided_card(size: Vec2) -> Result<Arc<MeshAsset>, MeshBuilderError> {
    let front = geometry::quad(size)?;
    let mut builder = MeshBuilder3d::from_mesh(&front)?;
    builder.add_mesh(&front, Affine3A::from_scale(Vec3::new(1.0, 1.0, -1.0)), 0)?;
    builder.build().map(Arc::new)
}

/// A closed box with flat face, edge chamfer, and corner facets. `bevel` is the cutback along
/// each axis and must be smaller than every half extent. Zero produces an unbeveled box.
pub fn beveled_box(size: Vec3, bevel: f32) -> Result<Arc<MeshAsset>, PrimitiveMeshError> {
    if bevel == 0.0 {
        return geometry::cuboid(size);
    }
    let half = size * 0.5;
    let inset = half - Vec3::splat(bevel);
    if !half.is_finite()
        || !bevel.is_finite()
        || bevel <= 0.0
        || inset.min_element() <= 0.0
        || !(inset.cmplt(half)).all()
    {
        return Err(PrimitiveMeshError::InvalidDimension("box bevel"));
    }
    let axes = [Vec3::X, Vec3::Y, Vec3::Z];
    let mut mesh = MeshBuilder::with_capacity(96, 132)?;
    for (axis, tangent) in [(0, 1), (1, 2), (2, 0)] {
        for sign in [-1.0, 1.0] {
            let normal = axes[axis] * sign;
            mesh.quad(half * normal, inset, normal, axes[tangent]);
        }
    }
    for (first, second, along) in [(0, 1, 2), (1, 2, 0), (2, 0, 1)] {
        for first_sign in [-1.0, 1.0] {
            for second_sign in [-1.0, 1.0] {
                let first_axis = axes[first] * first_sign;
                let second_axis = axes[second] * second_sign;
                let corner = (first_axis * half) + (second_axis * inset);
                let opposite = (first_axis * inset) + (second_axis * half);
                let extent = axes[along] * inset;
                let points = [
                    corner - extent,
                    opposite - extent,
                    opposite + extent,
                    corner + extent,
                ];
                facet(&mut mesh, &points, (first_axis + second_axis).normalize());
            }
        }
    }
    for sign_x in [-1.0, 1.0] {
        for sign_y in [-1.0, 1.0] {
            for sign_z in [-1.0, 1.0] {
                let sign = Vec3::new(sign_x, sign_y, sign_z);
                let points = [
                    sign * Vec3::new(half.x, inset.y, inset.z),
                    sign * Vec3::new(inset.x, half.y, inset.z),
                    sign * Vec3::new(inset.x, inset.y, half.z),
                ];
                facet(&mut mesh, &points, sign.normalize());
            }
        }
    }
    mesh.finish()
}

fn facet(mesh: &mut MeshBuilder, points: &[Vec3], normal: Vec3) {
    let first = mesh.positions.len() as u32;
    let axis = (points[1].as_dvec3() - points[0].as_dvec3())
        .normalize()
        .as_vec3();
    let area = (points[1].as_dvec3() - points[0].as_dvec3())
        .cross(points[2].as_dvec3() - points[0].as_dvec3());
    let positive = area.dot(normal.as_dvec3()) > 0.0;
    for (&point, uv) in points.iter().zip([Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]) {
        mesh.vertex_with_handedness(
            point,
            normal,
            axis.extend(if positive { 1.0 } else { -1.0 }),
            uv,
        );
    }
    for end in 2..points.len() as u32 {
        let mut triangle = [first, first + end - 1, first + end];
        if !positive {
            triangle.swap(1, 2);
        }
        mesh.indices.extend(triangle);
    }
}
