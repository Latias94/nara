use nara_core::{
    Affine3A, BoundingSphere, Mat4, Vec3, camera::rh::proj::directx::perspective_infinite_reverse,
};
use nara_render_data::{
    MeshletError, MeshletTable, build_meshlets, cull_meshlets, try_build_meshlets,
};
use nara_scene::spatial::Frustum;
fn clip() -> Mat4 {
    perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1., 0.1)
}
fn triangle(indices: &[u32]) -> MeshletTable {
    build_meshlets(&[Vec3::ZERO, Vec3::X, Vec3::Y], indices, 64)
}
#[test]
fn partition_is_deterministic_spatial_and_preserves_every_triangle() {
    let mut vertices = vec![];
    let mut indices = vec![];
    for i in 0..256u32 {
        let a = Vec3::X * ((i % 2) as f32 * 1000.) + Vec3::Y * (i as f32);
        vertices.extend([a, a + Vec3::X, a + Vec3::Y]);
        indices.extend([3 * i, 3 * i + 1, 3 * i + 2]);
    }
    let table = build_meshlets(&vertices, &indices, 64);
    table.validate(vertices.len()).unwrap();
    assert_eq!(table, build_meshlets(&vertices, &indices, 64));
    assert_eq!(table.meshlets.len(), 4);
    let mut ordered = table.indices.as_chunks::<3>().0.to_vec();
    ordered.sort();
    assert_eq!(ordered.as_flattened(), indices);
    for m in table.meshlets.iter() {
        assert_eq!(m.index_count, 64 * 3);
        assert!(m.radius < 65.);
        let ball = BoundingSphere::new(m.center, m.radius).unwrap();
        for &idx in &table.indices[m.first_index as usize..(m.first_index + m.index_count) as usize]
        {
            assert!(ball.contains(vertices[idx as usize]));
        }
    }
    let capped = build_meshlets(&vertices, &indices, 999);
    assert_eq!(capped.meshlets.len(), 3);
    assert_eq!(capped.meshlets[0].index_count, 372);
}
#[test]
fn tight_spheres_cover_obtuse_triangle_and_tetrahedron() {
    let t = build_meshlets(&[Vec3::NEG_X, Vec3::X, Vec3::Y * 0.1], &[0, 1, 2], 1);
    assert_eq!(t.meshlets[0].center, Vec3::ZERO);
    assert_eq!(t.meshlets[0].radius, 1.);
    let tetra = build_meshlets(
        &[
            Vec3::ONE,
            Vec3::new(-1., -1., 1.),
            Vec3::new(-1., 1., -1.),
            Vec3::new(1., -1., -1.),
        ],
        &[0, 1, 2, 0, 2, 3],
        2,
    );
    assert!(tetra.meshlets[0].center.length() < 1e-6);
    assert!((tetra.meshlets[0].radius - 3f32.sqrt()).abs() < 1e-6);
}
#[test]
fn invalid_topology_bounds_and_indices_are_rejected() {
    for (ids, limit) in [(&[0, 1][..], 1), (&[0, 1, 2], 0), (&[0, 1, 3], 1)] {
        assert_eq!(
            try_build_meshlets(&[Vec3::ZERO; 3], ids, limit),
            Err(MeshletError::InvalidMesh)
        );
    }
    assert!(try_build_meshlets(&[Vec3::NAN], &[0, 0, 0], 1).is_err());
    let mut table = triangle(&[0, 1, 2]);
    assert!(table.validate(2).is_err());
    std::sync::Arc::make_mut(&mut table.meshlets)[0].cone_cutoff = -0.1;
    assert_eq!(table.validate(3), Err(MeshletError::InvalidCluster(0)));
}
#[test]
fn normal_cone_requires_strict_backfaces_and_safe_similarity() {
    let clip = clip();
    let frustum = Frustum::from_clip_matrix(clip).unwrap();
    let front = triangle(&[0, 1, 2]);
    let back = triangle(&[0, 2, 1]);
    let mixed = triangle(&[0, 2, 1, 0, 1, 2]);
    assert_eq!(mixed.meshlets[0].cone_cutoff, 1.);
    let translation = Affine3A::from_translation(Vec3::NEG_Z * 4.);
    let cull = |table, scale, eye| {
        cull_meshlets(
            table,
            translation * Affine3A::from_scale(scale),
            eye,
            &frustum,
            0.,
            clip,
            128.,
        )
    };
    assert_eq!(cull(&front, Vec3::ONE, Vec3::ZERO).visible_meshlets, [0]);
    assert_eq!(cull(&back, Vec3::ONE, Vec3::ZERO).cone_culled, 1);
    assert_eq!(cull(&back, Vec3::splat(2.), Vec3::ZERO).cone_culled, 1);
    assert_eq!(cull(&mixed, Vec3::ONE, Vec3::ZERO).visible_meshlets, [0]);
    assert_eq!(
        cull(&back, Vec3::ONE, Vec3::NEG_Z * 4.).visible_meshlets,
        [0]
    );
    for scale in [
        Vec3::new(-1., 1., 1.),
        Vec3::new(2., 1., 1.),
        Vec3::new(1., 1., 0.),
    ] {
        assert_eq!(cull(&back, scale, Vec3::ZERO).visible_meshlets, [0]);
    }
}
#[test]
fn frustum_and_projected_feature_threshold_agree_with_scene() {
    let table = triangle(&[0, 1, 2]);
    let clip = clip();
    let frustum = Frustum::from_clip_matrix(clip).unwrap();
    for x in [-6., -5., 0., 4., 6.] {
        let offset = Vec3::new(x, 0., -4.);
        let m = table.meshlets[0];
        let sphere = BoundingSphere::new(m.center + offset, m.radius).unwrap();
        let result = cull_meshlets(
            &table,
            Affine3A::from_translation(offset),
            Vec3::ZERO,
            &frustum,
            0.,
            clip,
            128.,
        );
        assert_eq!(
            result.visible_meshlets.len() == 1,
            frustum.intersects_sphere(sphere)
        );
    }
    let tiny = Affine3A::from_translation(Vec3::NEG_Z * 1000.);
    assert_eq!(
        cull_meshlets(&table, tiny, Vec3::ZERO, &frustum, 1., clip, 128.).small_culled,
        1
    );
    assert_eq!(
        cull_meshlets(&table, tiny, Vec3::ZERO, &frustum, 0., clip, 128.).visible_meshlets,
        [0]
    );
    let ortho = Frustum::from_clip_matrix(Mat4::IDENTITY).unwrap();
    assert_eq!(
        cull_meshlets(
            &table,
            Affine3A::from_scale(Vec3::splat(0.001)),
            Vec3::ZERO,
            &ortho,
            1.,
            Mat4::IDENTITY,
            128.
        )
        .small_culled,
        1
    );
}

#[test]
fn oblique_orthographic_depth_and_mirrored_views_do_not_invert_cones() {
    let table = build_meshlets(&[Vec3::ZERO, Vec3::X + Vec3::Z, Vec3::Y], &[0, 1, 2], 1);
    let mut projection = Mat4::from_scale(Vec3::new(1., 1., 0.1));
    projection.x_axis.z = 0.2;
    let cull = |table, clip| {
        cull_meshlets(
            table,
            Affine3A::IDENTITY,
            Vec3::ZERO,
            &Frustum::from_clip_matrix(clip).unwrap(),
            0.,
            clip,
            128.,
        )
    };
    assert_eq!(cull(&table, projection).visible_meshlets, [0]);
    let back = triangle(&[0, 2, 1]);
    assert_eq!(cull(&back, projection).cone_culled, 1);
    projection.x_axis.x = -1.;
    assert_eq!(cull(&back, projection).visible_meshlets, [0]);
}
#[test]
fn large_world_frustum_edge_keeps_partially_visible_triangle() {
    let table = build_meshlets(
        &[
            Vec3::new(1.0011, 0., -1.002),
            Vec3::new(1.0031, 0., -1.002),
            Vec3::new(1.0021, 0.001, -1.002),
        ],
        &[0, 1, 2],
        1,
    );
    let eye = Vec3::X * 50000.;
    let vp = clip() * Mat4::from_translation(-eye);
    let result = cull_meshlets(
        &table,
        Affine3A::from_translation(eye),
        eye,
        &Frustum::from_clip_matrix(vp).unwrap(),
        0.,
        vp,
        128.,
    );
    assert_eq!(result.visible_meshlets, [0]);
}

#[test]
fn failed_face_reservation_returns_typed_capacity_error() {
    super::mesh2d::FAIL_NEXT_RESERVATION.with(|fail| {
        fail.set(true);
        let result = try_build_meshlets(&[Vec3::ZERO, Vec3::X, Vec3::Y], &[0, 1, 2], 1);
        assert!(!fail.replace(false));
        assert_eq!(result, Err(MeshletError::Capacity));
    });
}
