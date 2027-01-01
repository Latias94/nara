use nara_asset_formats::model::{MeshAsset, MeshAttributes, MeshAuxVertex};
use nara_core::{Affine3A, Mat4, Vec2, Vec3, Vec4};
use nara_geometry_gen::{
    MeshBuilder3d, NormalWeighting3d, UvProjection, deform_positions, parametric_grid, quad,
    uv_project,
};

fn labeled_quad(group: u32) -> MeshBuilder3d {
    let mut part = MeshBuilder3d::new();
    part.add_mesh(&quad(Vec2::ONE).unwrap(), Affine3A::IDENTITY, group)
        .unwrap()
        .set_uv1(|_, p| p.truncate() + Vec2::ONE)
        .set_auxiliary(|_, _, _, _, row| MeshAuxVertex {
            cluster_id: group,
            ..row
        });
    part
}

#[test]
fn procedural_and_imported_faces_keep_stable_groups_and_sparse_rows() {
    let mut mesh = labeled_quad(9);
    mesh.push_grid(1, 1, |x, y| {
        let uv = Vec2::new(x as f32, y as f32);
        (uv.extend(2.), Vec3::Z, uv)
    })
    .unwrap();
    mesh.append_mesh(&labeled_quad(2), Mat4::from_translation(Vec3::Z))
        .unwrap();
    mesh.merge(labeled_quad(9), Affine3A::from_translation(Vec3::Z * 3.))
        .unwrap();
    assert_eq!(mesh.face_groups(), &[9, 9, 0, 0, 2, 2, 9, 9]);
    let built = mesh.clone().build_with_material_groups().unwrap();
    assert_eq!(built.material_groups, [0, 2, 9]);
    assert_eq!(built.mesh, mesh.build().unwrap());
    let layers: Vec<_> = built
        .mesh
        .draw_triangles()
        .map(|tri| built.mesh.positions()[tri[0] as usize].z)
        .collect();
    assert_eq!(layers, [2., 2., 1., 1., 0., 0., 3., 3.]);
    let uv1 = built.mesh.attributes().tex_coords_1.as_ref().unwrap();
    let rows = built.mesh.aux().unwrap();
    for (i, p) in built.mesh.positions().iter().enumerate() {
        if p.z == 2. {
            assert_eq!(uv1[i], Vec2::ZERO);
            assert_eq!(rows[i].geo_normal, Vec3::Z.to_array());
        } else {
            assert_eq!(uv1[i], p.truncate() + Vec2::ONE);
            assert_eq!(rows[i].cluster_id, if p.z == 1. { 2 } else { 9 });
        }
    }
}

#[test]
fn topology_edits_keep_secondary_and_auxiliary_rows_aligned() {
    let mut mesh = labeled_quad(7);
    mesh.transform(Mat4::from_scale(Vec3::new(1., 1., -1.)))
        .unwrap();
    mesh.recompute_normals(NormalWeighting3d::Angle, 0.5)
        .unwrap();
    uv_project(&mut mesh, UvProjection::BoxTriplanar { scale: 2. }).unwrap();
    deform_positions(&mut mesh, |p, _, _| p + Vec3::Z, true).unwrap();
    mesh.recompute_flat_normals().unwrap();
    let built = mesh.build_with_material_groups().unwrap();
    assert_eq!(built.material_groups, [7]);
    for (i, p) in built.mesh.positions().iter().enumerate() {
        assert_eq!(
            built.mesh.attributes().tex_coords_1.as_ref().unwrap()[i],
            p.truncate() + Vec2::ONE
        );
        let row = built.mesh.aux().unwrap()[i];
        assert_eq!(row.cluster_id, 7);
        assert_eq!(row.geo_normal, Vec3::NEG_Z.to_array());
    }
}

#[test]
fn mirrored_uv_splits_copy_sparse_rows_and_weld_checks_them() {
    let mut part = labeled_quad(4);
    part.set_uv0(|_, p| Vec2::new(p.x, p.y * p.x));
    assert_eq!(part.vertices().len(), 6);
    let mut joined = part.clone();
    part.set_auxiliary(|_, _, _, _, row| MeshAuxVertex {
        cluster_id: 5,
        ..row
    });
    joined.merge(part, Affine3A::IDENTITY).unwrap();
    assert_eq!(joined.weld_vertices(0.01).unwrap(), 0);
    let mesh = joined.build().unwrap();
    for (i, p) in mesh.positions().iter().enumerate() {
        assert_eq!(
            mesh.attributes().tex_coords_1.as_ref().unwrap()[i],
            p.truncate() + Vec2::ONE
        );
        assert_eq!(mesh.aux().unwrap()[i].cluster_id, if i < 6 { 4 } else { 5 });
    }
}

#[test]
fn custom_imported_tangents_survive_procedural_append_push_and_weld() {
    let custom = Vec4::new(0.0, 1.0, 0.0, -1.0);
    let imported = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            tangents: Some(vec![custom; 3]),
            ..Default::default()
        },
    )
    .unwrap();
    let mut builder = MeshBuilder3d::from_mesh(&imported).unwrap();
    builder
        .push_grid(1, 1, |x, y| {
            let uv = Vec2::new(x as f32, y as f32);
            (uv.extend(2.0), Vec3::Z, uv)
        })
        .unwrap();
    let a = builder
        .push_vertex(Vec3::new(0.0, 0.0, 4.0), Vec3::Z, Vec2::ZERO, None)
        .unwrap();
    let b = builder
        .push_vertex(Vec3::new(1.0, 0.0, 4.0), Vec3::Z, Vec2::X, None)
        .unwrap();
    let c = builder
        .push_vertex(Vec3::new(0.0, 1.0, 4.0), Vec3::Z, Vec2::Y, None)
        .unwrap();
    builder.push_triangle(a, b, c).unwrap();
    // Welding with an overlapping procedural triangle at z=0 must NOT merge custom-tangent vertices
    // with newly pushed vertices whose tangent differs or is pending.
    let d = builder
        .push_vertex(Vec3::ZERO, Vec3::Z, Vec2::ZERO, None)
        .unwrap();
    let e = builder
        .push_vertex(Vec3::X, Vec3::Z, Vec2::X, None)
        .unwrap();
    let f = builder
        .push_vertex(Vec3::Y, Vec3::Z, Vec2::Y, None)
        .unwrap();
    builder.push_triangle(d, e, f).unwrap();
    assert_eq!(builder.weld_vertices(0.001).unwrap(), 0);
    let built = builder.build_with_material_groups().unwrap();
    let tangents = built.mesh.attributes().tangents.as_ref().unwrap();
    for &t in &tangents[..3] {
        assert_eq!(t, custom);
    }
    for &t in &tangents[3..] {
        assert!((t.truncate() - Vec3::X).length() < 1e-5);
        assert_eq!(t.w, 1.0);
    }
}

#[test]
fn welding_duplicate_periodic_meshes_preserves_seam_tangents_idempotently() {
    let sample = |u: f32, v: f32| {
        let base = match (u * 4.0).round() as i32 % 4 {
            0 => Vec3::X,
            1 => Vec3::Y + Vec3::Z,
            2 => Vec3::NEG_X,
            _ => Vec3::NEG_Y + Vec3::Z,
        };
        base + Vec3::Z * v
    };
    let mut single = parametric_grid(4, 1, true, false, sample).unwrap();
    single.recompute_tangents().unwrap();
    let single_mesh = single.clone().build().unwrap();
    let single_tangents = single_mesh.attributes().tangents.as_ref().unwrap();

    let mut doubled = single.clone();
    doubled.append_mesh(&single, Mat4::IDENTITY).unwrap();
    assert!(doubled.weld_vertices(0.001).unwrap() > 0);
    doubled.recompute_tangents().unwrap();
    let doubled_mesh = doubled.build().unwrap();
    let doubled_tangents = doubled_mesh.attributes().tangents.as_ref().unwrap();
    assert_eq!(doubled_tangents.len(), single_tangents.len());
    for (a, b) in single_tangents.iter().zip(doubled_tangents) {
        assert!(
            a.distance(*b) < 1e-5,
            "seam tangent drifted: {a:?} vs {b:?}"
        );
    }
}

#[test]
fn uneven_uv_density_uses_normalized_per_face_tangent_weighting() {
    let mesh = MeshAsset::new(
        vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(-1.0, 0.0, 0.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tex_coords_0: Some(vec![
                Vec2::new(0.0, 0.0),
                Vec2::new(1.0, 0.0),
                Vec2::new(0.0, 1.0),
                Vec2::new(-0.01, -1.0),
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let built = MeshBuilder3d::from_mesh(&mesh).unwrap().build().unwrap();
    let t0 = built.attributes().tangents.as_ref().unwrap()[0];
    // Face 0 has normalized tangent (1,0,0), face 1 has normalized (1,-1,0)/sqrt(2);
    // equal per-face normalization yields ~ -22.5 deg instead of being dominated (-44.7 deg) by 1/det.
    let expected = (Vec3::X + Vec3::new(1.0, -1.0, 0.0).normalize()).normalize();
    assert!(
        t0.truncate().distance(expected) < 1e-4,
        "expected {expected:?}, got {t0:?}"
    );
}

#[test]
fn uv_chart_sign_is_independent_of_transferred_normals_and_signed_zero() {
    for (uv, expected) in [(Vec2::Y, 1.), (Vec2::NEG_Y, -1.), (Vec2::new(1., -0.), 1.)] {
        let mut m = MeshBuilder3d::new();
        for (position, t) in [(Vec3::ZERO, Vec2::ZERO), (Vec3::X, Vec2::X), (Vec3::Y, uv)] {
            m.push_vertex(position, Vec3::NEG_Z, t, None).unwrap();
        }
        m.push_triangle(0, 1, 2).unwrap();
        m.recompute_tangents().unwrap();
        let built = m.build().unwrap();
        assert!(
            built
                .attributes()
                .tangents
                .as_ref()
                .unwrap()
                .iter()
                .all(|t| t.w == expected && t.truncate().is_normalized())
        );
    }
}

#[test]
fn weld_chooses_first_eligible_source_across_cells_and_charges_both() {
    let mut m = MeshBuilder3d::new();
    for x in [1.5, 0., 0.75] {
        m.push_vertex(Vec3::X * x, Vec3::Z, Vec2::ZERO, None)
            .unwrap();
    }
    for i in 0..3 {
        let y = i as f32 + 2.;
        let a = m
            .push_vertex(Vec3::Y * y, Vec3::Z, Vec2::X * y, None)
            .unwrap();
        let b = m
            .push_vertex(Vec3::ONE * y, Vec3::Z, Vec2::Y * y, None)
            .unwrap();
        m.push_triangle(i, a, b).unwrap();
    }
    let before = m.clone();
    assert!(m.weld_with_budget(1., 2).is_err());
    assert_eq!(m.vertices(), before.vertices());
    assert_eq!(m.indices(), before.indices());
    assert_eq!(m.weld_with_budget(1., 3).unwrap(), 1);
    assert_eq!(m.indices()[6], 0);
    assert_eq!(m.vertices()[0].position, Vec3::X * 1.5);
}
