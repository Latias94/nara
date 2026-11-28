use nara_asset::model::MeshTopology;

use super::*;

#[test]
fn primitives_have_outward_triangles_tangent_frames_and_expected_bounds() {
    let meshes = [
        (
            cuboid(Vec3::new(2.0, 4.0, 6.0)).unwrap(),
            Vec3::new(1.0, 2.0, 3.0),
        ),
        (
            plane(Vec2::new(4.0, 6.0)).unwrap(),
            Vec3::new(2.0, 0.0, 3.0),
        ),
        (sphere(2.0, 16, 8).unwrap(), Vec3::splat(2.0)),
        (capsule(2.0, 6.0, 16, 4).unwrap(), Vec3::new(2.0, 5.0, 2.0)),
    ];
    for (mesh, extent) in meshes {
        assert_eq!(mesh.topology(), MeshTopology::TriangleList);
        assert!(mesh.bounds().min().abs_diff_eq(-extent, 1e-6));
        assert!(mesh.bounds().max().abs_diff_eq(extent, 1e-6));
        let positions = mesh.positions();
        let attrs = mesh.attributes();
        let normals = attrs.normals.as_ref().unwrap();
        let tangents = attrs.tangents.as_ref().unwrap();
        let uvs = attrs.tex_coords_0.as_ref().unwrap();
        for ((normal, tangent), uv) in normals.iter().zip(tangents).zip(uvs) {
            assert!(normal.dot(tangent.truncate()).abs() <= 1e-6);
            assert!(uv.cmpge(Vec2::ZERO).all() && uv.cmple(Vec2::ONE).all());
        }
        let indices: Vec<_> = mesh.indices().iter().map(|index| index as usize).collect();
        for triangle in indices.chunks_exact(3) {
            let [a, b, c] = triangle else { unreachable!() };
            let edge1 = positions[*b] - positions[*a];
            let edge2 = positions[*c] - positions[*a];
            let normal = normals[*a] + normals[*b] + normals[*c];
            assert!(edge1.cross(edge2).dot(normal) > 0.0);
        }
    }
}

#[test]
fn rounded_primitives_reject_unusable_inputs_and_duplicate_the_uv_seam() {
    assert!(cuboid(Vec3::ZERO).is_err());
    assert!(plane(Vec2::new(1.0, f32::INFINITY)).is_err());
    assert!(sphere(-1.0, 8, 4).is_err());
    assert!(sphere(1.0, 2, 4).is_err());
    assert!(sphere(1.0, 8, 1).is_err());
    assert!(sphere(1.0, u32::MAX, u32::MAX).is_err());
    assert!(capsule(1.0, -1.0, 8, 4).is_err());
    assert!(capsule(1.0, f32::NAN, 8, 4).is_err());
    assert!(capsule(1.0, 1.0, 8, u32::MAX).is_err());
    assert!(matches!(
        sphere(f32::from_bits(1), 8, 8),
        Err(PrimitiveMeshError::CollapsedTriangle(_))
    ));

    let sphere = sphere(1.0, 8, 8).unwrap();
    assert_eq!(capsule(1.0, 0.0, 8, 4).unwrap(), sphere);
    let uvs = sphere.attributes().tex_coords_0.as_ref().unwrap();
    for (positions, uvs) in sphere.positions().chunks_exact(9).zip(uvs.chunks_exact(9)) {
        assert_eq!(positions[0], positions[8]);
        assert_eq!(uvs[0].x, 0.0);
        assert_eq!(uvs[8].x, 1.0);
        assert_eq!(uvs[0].y, uvs[8].y);
    }
}
