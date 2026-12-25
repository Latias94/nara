use nara_asset_formats::model::MeshAuxVertex;
use nara_core::{Affine3A, Mat4, Vec2, Vec3};
use nara_geometry_gen::{
    MeshBuilder3d, NormalWeighting3d, UvProjection, deform_positions, quad, uv_project,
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
