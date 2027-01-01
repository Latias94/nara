use std::collections::BTreeMap;

use nara_asset_formats::model::{MeshAsset, MeshAttributes, MeshAuxVertex};
use nara_core::spline::{CatmullRomKind, Spline3d};
use nara_core::{Affine3A, Vec2, Vec3, Vec4};
use nara_geometry_gen::{
    self as geometry, EllipsoidNormalProxy3d, GeometryGenError, MeshBuilder3d, NormalWeighting3d,
};

#[test]
fn primitives_and_tapered_sweeps_are_closed_with_outward_finite_normals() {
    let spline = Spline3d::try_catmull_rom(
        [Vec3::ZERO, Vec3::Y, Vec3::Y * 3.0],
        CatmullRomKind::Centripetal,
        false,
    )
    .unwrap();
    let profile = [
        Vec2::new(0.0, -1.0),
        Vec2::new(0.8, -1.0),
        Vec2::new(0.5, 1.0),
        Vec2::new(0.0, 1.0),
    ];
    let outline = [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::new(0.5, 0.5), Vec2::Y];
    let bevel = || geometry::beveled_box(Vec3::new(3.0, 2.0, 4.0), 0.35).unwrap();
    assert_eq!(bevel(), bevel());
    assert_eq!(bevel().indices().len(), 132);
    assert!(geometry::beveled_box(Vec3::ONE, 0.5).is_err());
    assert!(geometry::beveled_box(Vec3::ONE, f32::NAN).is_err());
    for mesh in [
        bevel(),
        geometry::cuboid(Vec3::ONE).unwrap(),
        geometry::cylinder(1.0, 2.0, 16).unwrap(),
        geometry::cone(1.0, 2.0, 16).unwrap(),
        geometry::sphere(1.0, 16, 8).unwrap(),
        geometry::ellipsoid(Vec3::new(2.0, 0.5, 1.0), 16, 8).unwrap(),
        geometry::lathe(&profile, 16).unwrap(),
        geometry::extrude(&outline, 2.0).unwrap(),
        geometry::tapered_tube_along_spline(&spline, [0.8, 0.25], 8, 16, true).unwrap(),
    ] {
        check_normals_and_tangents(&mesh);
        let mut edges = BTreeMap::new();
        for triangle in mesh.draw_triangles() {
            let positions = triangle.map(|index| mesh.positions()[index as usize]);
            let keys = positions.map(|position| {
                position
                    .to_array()
                    .map(|x| if x == 0.0 { 0 } else { x.to_bits() })
            });
            for (first, second) in [(0, 1), (1, 2), (2, 0)] {
                let (key, forward) = if keys[first] < keys[second] {
                    ([keys[first], keys[second]], true)
                } else {
                    ([keys[second], keys[first]], false)
                };
                let counts = edges.entry(key).or_insert([0, 0]);
                counts[usize::from(forward)] += 1;
            }
        }
        assert!(
            edges.values().all(|counts| *counts == [1, 1]),
            "{} indices",
            mesh.indices().len()
        );
    }
}

fn check_normals_and_tangents(mesh: &MeshAsset) {
    let normals = mesh.attributes().normals.as_ref().unwrap();
    let tangents = mesh.attributes().tangents.as_ref().unwrap();
    for (&normal, tangent) in normals.iter().zip(tangents) {
        assert!(normal.is_normalized() && tangent.truncate().is_normalized());
        assert!(tangent.w.abs() == 1.0 && tangent.truncate().dot(normal).abs() < 1e-5);
    }
    for triangle in mesh.draw_triangles() {
        let [a, b, c] = triangle.map(|index| mesh.positions()[index as usize]);
        let area = (b - a).cross(c - a);
        assert!(area.is_finite() && area.length_squared() > 0.0);
        let [a, b, c] = triangle.map(|index| normals[index as usize]);
        assert!(area.dot(a + b + c) > 0.0);
    }
}

#[test]
fn vertex_edits_preserve_secondary_uvs_and_auxiliary_rows() {
    let base = geometry::quad(Vec2::ONE).unwrap();
    let mut builder = MeshBuilder3d::from_mesh(&base).unwrap();
    builder
        .set_vertex_colors(|index, _| Vec4::new(0.5, 0.0, 0.0, index as f32 / 4.0))
        .set_uv0(|_, position| Vec2::new(position.y, position.x) + Vec2::splat(0.5))
        .set_uv1(|_, position| position.truncate() * 0.5 + Vec2::splat(0.5))
        .set_auxiliary(|index, _, normal, uv0, row| {
            assert_eq!(normal, Vec3::Z);
            assert_eq!(row.geo_normal, normal.to_array());
            MeshAuxVertex {
                cluster_id: index as u32,
                wind_tip_weight: uv0.x,
                ..row
            }
        });
    let mesh = builder.build().unwrap();
    let attributes = mesh.attributes();
    for (index, &position) in mesh.positions().iter().enumerate() {
        let uv0 = attributes.tex_coords_0.as_ref().unwrap()[index];
        let uv1 = attributes.tex_coords_1.as_ref().unwrap()[index];
        let color = attributes.colors.as_ref().unwrap()[index];
        let tangent = attributes.tangents.as_ref().unwrap()[index];
        let aux = mesh.aux().unwrap()[index];
        assert_eq!(uv0, Vec2::new(position.y, position.x) + Vec2::splat(0.5));
        assert_eq!(uv1, position.truncate() * 0.5 + Vec2::splat(0.5));
        assert_eq!(color, Vec4::new(0.5, 0.0, 0.0, index as f32 / 4.0));
        assert_eq!(tangent, Vec3::Y.extend(-1.0));
        assert_eq!(aux.cluster_id, index as u32);
        assert_eq!(aux.wind_tip_weight, uv0.x);
    }
}

#[test]
fn crease_angle_splits_connected_fans_for_both_normal_weights() {
    let base = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z],
        vec![0, 1, 2, 1, 0, 3],
        MeshAttributes::default(),
    )
    .unwrap();
    for weighting in [NormalWeighting3d::Angle, NormalWeighting3d::Area] {
        for (angle, vertices) in [(45.0_f32, 6), (100.0, 4)] {
            let mut builder = MeshBuilder3d::from_mesh(&base).unwrap();
            builder
                .recompute_normals(weighting, angle.to_radians())
                .unwrap();
            let mesh = builder.build().unwrap();
            assert_eq!(mesh.positions().len(), vertices);
            let origins = mesh
                .positions()
                .iter()
                .zip(mesh.attributes().normals.as_ref().unwrap())
                .filter_map(|(&position, &normal)| (position == Vec3::ZERO).then_some(normal))
                .collect::<Vec<_>>();
            if vertices == 6 {
                assert_eq!(origins, [Vec3::Z, Vec3::Y]);
            } else {
                assert!(origins[0].abs_diff_eq((Vec3::Y + Vec3::Z).normalize(), 1e-6));
            }
            check_normals_and_tangents(&mesh);
        }
    }
}

#[test]
fn transfer_preserves_geometric_normals_and_makes_blend_independent_of_edits() {
    let base = geometry::quad(Vec2::ONE).unwrap();
    let proxy = geometry::plane(Vec2::splat(10.0)).unwrap();
    let ellipsoids = [EllipsoidNormalProxy3d {
        center: Vec3::NEG_Y,
        radii: Vec3::new(2.0, 1.0, 3.0),
    }];
    let transfer = |steps: &[f32]| {
        let mut builder = MeshBuilder3d::from_mesh(&base).unwrap();
        for &blend in steps {
            builder
                .transfer_normals_from_proxy_mesh(&proxy, blend)
                .unwrap();
        }
        builder.build().unwrap()
    };
    let mixed = transfer(&[0.5]);
    assert_eq!(mixed, transfer(&[1.0, 0.25, 0.5]));
    let original = base.attributes().normals.as_ref().unwrap();
    assert_eq!(
        transfer(&[0.0]).attributes().normals.as_ref().unwrap(),
        original
    );
    assert_eq!(
        transfer(&[1.0, 0.0]).attributes().normals.as_ref().unwrap(),
        original
    );
    let full = transfer(&[1.0]);
    assert!(
        full.attributes()
            .normals
            .as_ref()
            .unwrap()
            .iter()
            .all(|&n| n == Vec3::Y)
    );
    for (&normal, aux) in mixed
        .attributes()
        .normals
        .as_ref()
        .unwrap()
        .iter()
        .zip(mixed.aux().unwrap())
    {
        assert!(normal.abs_diff_eq((Vec3::Y + Vec3::Z).normalize(), 1e-6));
        assert_eq!(aux.geo_normal, Vec3::Z.to_array());
    }

    let mut builder = MeshBuilder3d::from_mesh(&base).unwrap();
    builder.set_auxiliary(|_, _, _, _, aux| MeshAuxVertex {
        cluster_id: u32::MAX,
        wind_tip_weight: 0.75,
        ..aux
    });
    builder
        .transfer_normals_from_ellipsoids(&ellipsoids, 1.0)
        .unwrap();
    let mesh = builder.build().unwrap();
    for ((&position, normal), aux) in mesh
        .positions()
        .iter()
        .zip(mesh.attributes().normals.as_ref().unwrap())
        .zip(mesh.aux().unwrap())
    {
        let radii = ellipsoids[0].radii;
        let expected = ((position - ellipsoids[0].center) / (radii * radii)).normalize();
        assert!(normal.abs_diff_eq(expected, 1e-6));
        assert_eq!(
            (aux.cluster_id, aux.wind_tip_weight, aux.geo_normal),
            (u32::MAX, 0.75, Vec3::Z.to_array())
        );
    }
}

#[test]
fn welding_preserves_material_normal_and_uv_seams_and_rejects_collapse() {
    let quad = geometry::quad(Vec2::ONE).unwrap();
    let base = quad.attributes();
    let variant = |attributes| {
        MeshAsset::new(
            quad.positions().to_vec(),
            quad.indices().iter().collect(),
            attributes,
        )
        .unwrap()
    };
    let uv = variant(MeshAttributes {
        tex_coords_0: base
            .tex_coords_0
            .as_ref()
            .map(|uv| uv.iter().map(|point| *point + Vec2::ONE).collect()),
        ..base.clone()
    });
    let normal = variant(MeshAttributes {
        normals: Some(vec![Vec3::NEG_Z; 4]),
        ..base.clone()
    });
    let mut kit = MeshBuilder3d::from_mesh(&quad).unwrap();
    kit.add_mesh(&quad, Affine3A::from_translation(Vec3::X * 0.001), 0)
        .unwrap()
        .add_mesh(&quad, Affine3A::IDENTITY, 4)
        .unwrap()
        .add_mesh(&uv, Affine3A::IDENTITY, 0)
        .unwrap()
        .add_mesh(&normal, Affine3A::IDENTITY, 0)
        .unwrap();
    assert_eq!(kit.weld_vertices(0.01).unwrap(), 4);
    assert_eq!(kit.weld_vertices(0.01).unwrap(), 0);
    let built = kit.build_with_material_groups().unwrap();
    assert_eq!(built.mesh.positions().len(), 16);
    assert_eq!(built.material_groups, [0, 4]);
    assert_eq!(&built.mesh.positions()[..4], quad.positions());

    let narrow = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X * 0.001, Vec3::Y],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    let mut builder = MeshBuilder3d::from_mesh(&narrow).unwrap();
    assert!(matches!(
        builder.weld_vertices(0.01),
        Err(GeometryGenError::DegenerateTriangle(0))
    ));
    assert_eq!(builder.build().unwrap().positions(), narrow.positions());
}

#[test]
fn card_clusters_compose_reflections_ao_and_uv_atlas_without_losing_base_uvs() {
    let quad = geometry::quad(Vec2::ONE).unwrap();
    let card = geometry::double_sided_card(Vec2::ONE).unwrap();
    assert_eq!(card.draw_triangles().count(), 4);
    check_normals_and_tangents(&card);
    let build = || {
        let mut cluster = MeshBuilder3d::from_mesh(&quad).unwrap();
        cluster
            .add_mesh(
                &quad,
                Affine3A::from_scale_rotation_translation(
                    Vec3::new(-1.0, 1.0, 1.0),
                    nara_core::Quat::IDENTITY,
                    Vec3::Z * 0.25,
                ),
                3,
            )
            .unwrap();
        cluster
            .bake_vertex_ao(1.0)
            .unwrap()
            .pack_uv_atlas(64, 2)
            .unwrap();
        cluster.build_with_material_groups().unwrap()
    };
    let kit = build();
    assert_eq!(kit, build());
    assert_eq!(kit.material_groups, [0, 3]);
    let source_uvs = quad.attributes().tex_coords_0.as_ref().unwrap();
    let packed_uvs = kit.mesh.attributes().tex_coords_0.as_ref().unwrap();
    for (index, (&position, uv)) in kit.mesh.positions().iter().zip(packed_uvs).enumerate() {
        let source = if index < 4 {
            position
        } else {
            Vec3::new(-position.x, position.y, position.z - 0.25)
        };
        let original = quad
            .positions()
            .iter()
            .position(|&candidate| candidate == source)
            .unwrap();
        assert_eq!(*uv, source_uvs[original]);
    }
    let colors = kit.mesh.attributes().colors.as_ref().unwrap();
    assert!(
        colors[..4]
            .iter()
            .all(|color| (color.w - 0.4375).abs() < 1e-6)
    );
    assert!(
        colors[4..]
            .iter()
            .all(|color| *color == nara_core::Vec4::ONE)
    );
    let atlas = kit.mesh.attributes().tex_coords_1.as_ref().unwrap();
    let bounds = |chart: &[Vec2]| {
        chart
            .iter()
            .copied()
            .fold((Vec2::ONE, Vec2::ZERO), |(min, max), uv| {
                (min.min(uv), max.max(uv))
            })
    };
    let (min0, max0) = bounds(&atlas[..4]);
    let (min1, max1) = bounds(&atlas[4..]);
    assert!(max0.x < min1.x || max0.y < min1.y || max1.x < min0.x || max1.y < min0.y);
    assert!(min0.min(min1).min_element() > 0.0 && max0.max(max1).max_element() < 1.0);
    check_normals_and_tangents(&kit.mesh);
}
