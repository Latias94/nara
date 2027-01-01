use nara_asset::model::MeshTopology;
use nara_core::{Vec2, Vec3};

use nara_render_3d::geometry::*;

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
        for &[a, b, c] in indices.as_chunks::<3>().0 {
            let edge1 = positions[b] - positions[a];
            let edge2 = positions[c] - positions[a];
            let normal = normals[a] + normals[b] + normals[c];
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
        Err(GeometryGenError::DegenerateTriangle(_))
    ));

    let sphere = sphere(1.0, 8, 8).unwrap();
    assert_eq!(capsule(1.0, 0.0, 8, 4).unwrap(), sphere);
    let positions = sphere.positions();
    let uvs = sphere.attributes().tex_coords_0.as_ref().unwrap();
    // 8 north-pole fan vertices + 7 interior rings of 9 seam-duplicated vertices + 8 south-pole vertices.
    assert_eq!(positions.len(), 8 + 7 * 9 + 8);
    assert!(positions[..8].iter().all(|&p| p == Vec3::Y));
    assert!(positions[71..].iter().all(|&p| p == Vec3::NEG_Y));
    for (ring_pos, ring_uv) in positions[8..71]
        .as_chunks::<9>()
        .0
        .iter()
        .zip(uvs[8..71].as_chunks::<9>().0.iter())
    {
        assert_eq!(ring_pos[0], ring_pos[8]);
        assert_eq!(ring_uv[0].x, 0.0);
        assert_eq!(ring_uv[8].x, 1.0);
        assert_eq!(ring_uv[0].y, ring_uv[8].y);
    }
}

#[test]
fn added_primitives_have_outward_winding_and_uv_aligned_tangent_frames() {
    for (mesh, half_extent, triangles) in [
        (
            quad(Vec2::new(4.0, 2.0)).unwrap(),
            Vec3::new(2.0, 1.0, 0.0),
            2,
        ),
        (
            cylinder(2.0, 6.0, 16).unwrap(),
            Vec3::new(2.0, 3.0, 2.0),
            64,
        ),
        (cone(2.0, 6.0, 16).unwrap(), Vec3::new(2.0, 3.0, 2.0), 32),
        (
            torus(3.0, 1.0, 16, 8).unwrap(),
            Vec3::new(4.0, 1.0, 4.0),
            256,
        ),
        (icosphere(2.0, 2).unwrap(), Vec3::splat(2.0), 320),
    ] {
        assert_eq!(mesh.topology(), MeshTopology::TriangleList);
        assert!(mesh.bounds().min().abs_diff_eq(-half_extent, 1e-6));
        assert!(mesh.bounds().max().abs_diff_eq(half_extent, 1e-6));
        assert_eq!(mesh.indices().len(), triangles * 3);
        let positions = mesh.positions();
        let attrs = mesh.attributes();
        let normals = attrs.normals.as_ref().unwrap();
        let tangents = attrs.tangents.as_ref().unwrap();
        let uvs = attrs.tex_coords_0.as_ref().unwrap();
        for ((normal, tangent), uv) in normals.iter().zip(tangents).zip(uvs) {
            assert!((normal.length_squared() - 1.0).abs() < 1e-6);
            assert!((tangent.truncate().length_squared() - 1.0).abs() < 1e-6);
            assert!(normal.dot(tangent.truncate()).abs() < 1e-6);
            assert!(uv.cmpge(Vec2::ZERO).all() && uv.cmple(Vec2::ONE).all());
        }
        let indices: Vec<_> = mesh.indices().iter().map(|index| index as usize).collect();
        for &[a, b, c] in indices.as_chunks::<3>().0 {
            let edge1 = positions[b] - positions[a];
            let edge2 = positions[c] - positions[a];
            let normal = normals[a] + normals[b] + normals[c];
            assert!(edge1.cross(edge2).dot(normal) > 0.0);
            let uv1 = uvs[b] - uvs[a];
            let uv2 = uvs[c] - uvs[a];
            let uv_area = uv1.perp_dot(uv2);
            assert!(uv_area.abs() > 0.0);
            let texture_u = (edge1 * uv2.y - edge2 * uv1.y) / uv_area;
            for corner in [a, b, c] {
                assert_eq!(tangents[corner].w, uv_area.signum());
                assert!(tangents[corner].truncate().dot(texture_u) > 0.0);
            }
        }
    }
}

#[test]
fn added_primitives_validate_dimensions_and_tessellation_before_allocating() {
    assert!(quad(Vec2::new(1.0, f32::NAN)).is_err());
    assert!(cylinder(1.0, -1.0, 8).is_err());
    assert!(cone(1.0, 1.0, 2).is_err());
    assert!(torus(1.0, 1.0, 8, 8).is_err());
    assert!(torus(2.0, 1.0, 8, 2).is_err());
    assert!(icosphere(0.0, 0).is_err());
    for invalid in [
        cylinder(1.0, 1.0, u32::MAX),
        cone(1.0, 1.0, u32::MAX),
        torus(2.0, 1.0, u32::MAX, u32::MAX),
        icosphere(1.0, 8),
        icosphere(1.0, 31),
        icosphere(1.0, u32::MAX),
    ] {
        assert!(matches!(invalid, Err(GeometryGenError::TessellationLimit)));
    }
}

#[test]
fn torus_wraps_and_icosphere_atlas_preserves_spherical_positions() {
    let torus = torus(3.0, 1.0, 8, 4).unwrap();
    let positions = torus.positions();
    let uvs = torus.attributes().tex_coords_0.as_ref().unwrap();
    for (ring, uv) in positions
        .as_chunks::<9>()
        .0
        .iter()
        .zip(uvs.as_chunks::<9>().0.iter())
    {
        assert_eq!(ring[0], ring[8]);
        assert_eq!(uv[0].x, 0.0);
        assert_eq!(uv[8].x, 1.0);
    }
    assert_eq!(positions[..9], positions[36..]);
    assert!(uvs[..9].iter().all(|uv| uv.y == 0.0));
    assert!(uvs[36..].iter().all(|uv| uv.y == 1.0));

    let ico = icosphere(3.0, 1).unwrap();
    for &position in ico.positions() {
        assert!((position.length() - 3.0).abs() <= 1e-6);
    }
    let uvs = ico.attributes().tex_coords_0.as_ref().unwrap();
    assert_eq!(uvs.len(), 20 * 6);
    assert_eq!(uvs[0], Vec2::new(0.1, 0.0));
    assert_eq!(uvs[6], Vec2::new(0.3, 0.0));

    let quad = quad(Vec2::splat(2.0)).unwrap();
    let uvs = quad.attributes().tex_coords_0.as_ref().unwrap();
    for (position, uv) in quad.positions().iter().zip(uvs) {
        assert_eq!(*uv, (Vec2::new(position.x, -position.y) + Vec2::ONE) * 0.5);
    }
}
