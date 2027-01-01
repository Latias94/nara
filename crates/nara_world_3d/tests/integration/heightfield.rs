use std::sync::Arc;

use nara_core::{Quat, Vec2, Vec3};
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{Heightfield3dAsset, HeightfieldError};

fn field() -> Heightfield3dAsset {
    Heightfield3dAsset::new(
        2,
        2,
        Vec2::new(4.0, 2.0),
        2.0,
        Arc::from([0.0, 2.0, 1.0, 9.0]),
    )
    .unwrap()
}

#[test]
fn nter_v1_round_trips_both_payloads_and_keeps_runtime_revisions_distinct() {
    let base = field();
    let weights = [
        [128, 0, 0, 0],
        [0, 255, 0, 0],
        [0, 0, 255, 0],
        [0, 0, 0, 64],
    ];
    let weighted = base.clone().with_splat_weights(weights).unwrap();
    let different = base.clone().with_splat_weights([[0; 4]; 4]).unwrap();
    assert_eq!(base.id(), weighted.id());
    assert!(base.generation() < weighted.generation());
    assert!(weighted.generation() < different.generation());
    assert!(Arc::ptr_eq(base.heights(), weighted.heights()));
    for (flags, source) in [(0, base), (1, weighted)] {
        let cooked = source.encode_cooked().unwrap();
        assert_eq!(&cooked[..8], &[b'N', b'T', b'E', b'R', 1, 0, flags, 0]);
        assert_eq!(&cooked[8..16], &[2, 0, 0, 0, 2, 0, 0, 0]);
        let decoded = Heightfield3dAsset::from_cooked(&cooked).unwrap();
        assert_eq!(decoded.encode_cooked().unwrap(), cooked);
        assert_eq!((decoded.rows(), decoded.columns()), (2, 2));
        assert_eq!(decoded.size(), Vec2::new(4.0, 2.0));
        assert_eq!(decoded.height_scale(), 2.0);
        assert_eq!(&**decoded.heights(), &[0.0, 2.0, 1.0, 9.0]);
        assert!(decoded.id() > source.id());
        assert_eq!(
            decoded.splat_weights().map(|w| w.as_ref()),
            (flags == 1).then_some(weights.as_slice())
        );
    }
}

#[test]
fn nter_rejects_invalid_headers_payloads_and_unbounded_dimensions() {
    let good = field().encode_cooked().unwrap();
    let patch_u32 = |offset, word: u32| {
        let mut bytes = good.clone();
        bytes[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        bytes
    };
    let cases = [
        (patch_u32(0, 0), HeightfieldError::InvalidHeader),
        (patch_u32(4, 0), HeightfieldError::UnsupportedVersion(0)),
        (patch_u32(4, 2), HeightfieldError::UnsupportedVersion(2)),
        (
            patch_u32(4, 1 | (2 << 16)),
            HeightfieldError::UnknownFlags(2),
        ),
        (patch_u32(8, u32::MAX), HeightfieldError::InvalidDimensions),
        (patch_u32(12, 1), HeightfieldError::InvalidDimensions),
        (
            patch_u32(16, f32::INFINITY.to_bits()),
            HeightfieldError::InvalidScale,
        ),
        (
            patch_u32(20, (-3.0_f32).to_bits()),
            HeightfieldError::InvalidScale,
        ),
        (patch_u32(24, 0), HeightfieldError::InvalidScale),
        (
            patch_u32(28, f32::NAN.to_bits()),
            HeightfieldError::InvalidHeight(0),
        ),
        (
            patch_u32(28, f32::MAX.to_bits()),
            HeightfieldError::InvalidHeight(0),
        ),
        (
            patch_u32(4, 1 | (1 << 16)),
            HeightfieldError::ByteCount {
                expected: 60,
                actual: 44,
            },
        ),
    ];
    for (bytes, expected) in cases {
        assert_eq!(
            Heightfield3dAsset::from_cooked(&bytes).unwrap_err(),
            expected
        );
    }
    for len in 0..good.len() {
        assert!(Heightfield3dAsset::from_cooked(&good[..len]).is_err());
    }
    let mut trailing = good;
    trailing.push(0);
    assert!(matches!(
        Heightfield3dAsset::from_cooked(&trailing),
        Err(HeightfieldError::ByteCount { .. })
    ));
    assert_eq!(
        Heightfield3dAsset::from_fn(usize::MAX, 2, Vec2::ONE, 1.0, |_, _| unreachable!())
            .unwrap_err(),
        HeightfieldError::InvalidDimensions
    );
    assert_eq!(
        field().with_splat_weights([[0; 4]; 3]).unwrap_err(),
        HeightfieldError::SampleCount {
            expected: 4,
            actual: 3
        }
    );
}

#[test]
fn sample_height_and_normal_use_the_two_rapier_triangles_on_a_noncoplanar_cell() {
    let field = field();
    let cases = [
        (-1.0, -0.5, 1.5, Vec3::new(-1.0, 1.0, -1.0)),
        (1.0, 0.5, 10.5, Vec3::new(-4.0, 1.0, -7.0)),
        (0.0, 0.0, 3.0, Vec3::new(-1.0, 1.0, -1.0)),
        (-2.0, -1.0, 0.0, Vec3::new(-1.0, 1.0, -1.0)),
        (2.0, 1.0, 18.0, Vec3::new(-4.0, 1.0, -7.0)),
    ];
    for (x, z, height, normal) in cases {
        assert_eq!(field.sample_height(x, z), Some(height));
        let actual = field.sample_normal(x, z).unwrap();
        assert!(actual.abs_diff_eq(normal.normalize(), 1e-6), "{actual}");
        assert!(actual.y > 0.0);
    }
    assert_eq!(field.sample_height(2.001, 0.0), None);
    assert_eq!(field.sample_normal(0.0, f32::NAN), None);

    let rectangular =
        Heightfield3dAsset::from_fn(3, 4, Vec2::new(6.0, 2.0), 0.5, |x, z| x + 10.0 * z).unwrap();
    assert_eq!(
        &**rectangular.heights(),
        &[-13., -11., -9., -7., -3., -1., 1., 3., 7., 9., 11., 13.]
    );
    assert!((rectangular.sample_height(0.7, -0.35).unwrap() + 1.4).abs() < 1e-6);
}

#[test]
fn normalized_splats_and_world_queries_follow_the_centered_local_axes() {
    let field = field()
        .with_splat_weights([[0; 4], [0, 200, 0, 0], [0, 0, 100, 0], [0, 0, 0, 100]])
        .unwrap();
    let base = [1., 0., 0., 0.];
    assert_eq!(field.sample_splat(0.0, 0.0), [0.0, 0.5, 0.25, 0.25]);
    assert_eq!(field.sample_splat(-2.0, -1.0), base);
    assert_eq!(field.sample_splat(0.0, 1.1), base);

    let rotation = Quat::from_rotation_z(0.4) * Quat::from_rotation_y(-0.3);
    let scale = Vec3::new(2.0, 3.0, 0.5);
    let transform = GlobalTransform::from_transform(
        Transform::from_xyz(15.0, 4.0, -2.0)
            .with_rotation(rotation)
            .with_scale(scale),
    );
    let position = transform.transform_point(Vec3::new(-1.0, 4.0, -0.5));
    let expected = transform.transform_point(Vec3::new(-1.0, 1.5, -0.5));
    let world = field.sample_surface_world(transform, position).unwrap();
    assert!(world.abs_diff_eq(expected, 1e-5));
    assert_eq!(
        field.sample_height_world(transform, position),
        Some(world.y)
    );
    let expected_normal = (rotation * (Vec3::new(-1.0, 1.0, -1.0) / scale)).normalize();
    assert!(
        field
            .sample_normal_world(transform, position)
            .unwrap()
            .abs_diff_eq(expected_normal, 1e-6)
    );
    let center = transform.transform_point(Vec3::ZERO);
    assert_eq!(
        field.sample_splat_world(transform, center),
        [0.0, 0.5, 0.25, 0.25]
    );
    let singular = GlobalTransform::from_transform(Transform::from_scale(Vec3::new(0.0, 1.0, 1.0)));
    assert_eq!(field.sample_height_world(singular, position), None);
}

#[test]
fn streamed_l_shape_preserves_the_missing_corner_and_retires_scatter() {
    use nara_app::App;
    use nara_render_data_3d::MultiMesh3d;
    use nara_scene::spatial::SpatialPlugin;
    use nara_world_3d::{
        BiomeScatter3d, BiomeSpeciesRule3d, Terrain3d, WorldStreamingDiagnostics,
        WorldStreamingRuntimePlugin,
    };
    use std::time::Duration;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, WorldStreamingRuntimePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let flat =
        |size| Terrain3d::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(size), 0.).unwrap());
    let mut vista = flat(36.);
    vista.settings.is_vista = true;
    let vista = world.spawn(vista).id();
    let [a, _, _] = [(0., 0.), (8., 0.), (0., 8.)]
        .map(|(x, z)| world.spawn((flat(8.), Transform::from_xyz(x, 0., z))).id());
    world.entity_mut(a).insert(BiomeScatter3d {
        seed: 73,
        species: vec![BiomeSpeciesRule3d {
            mesh: Some(nara_asset::AssetProductRef::primary(
                nara_core::AssetId::try_from_bytes([1; 16]).unwrap(),
            )),
            ..Default::default()
        }],
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world();
    let d = w.resource::<WorldStreamingDiagnostics>();
    assert_eq!(
        (
            d.active_terrain_tiles,
            d.active_vista_cutouts,
            d.stitched_apron_edges
        ),
        (3, 2, 2)
    );
    let cuts = &w
        .get::<Terrain3d>(vista)
        .unwrap()
        .settings
        .vista_cutout_rects;
    for z in -5..=12 {
        for x in -5..=12 {
            let expected = (-4..12).contains(&x) && (-4..12).contains(&z) && (x < 4 || z < 4);
            assert_eq!(
                cuts.iter().any(|r| r.contains([x as f64, z as f64])),
                expected
            );
        }
    }
    let batch = w
        .iter_entities()
        .find(|e| e.contains::<MultiMesh3d>())
        .unwrap()
        .id();
    assert!(
        !w.get::<MultiMesh3d>(batch)
            .unwrap()
            .visible_instances()
            .is_empty()
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<MultiMesh3d>(batch).is_some());
    app.world_mut().unwrap().despawn(a);
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world();
    assert!(w.get::<MultiMesh3d>(batch).is_none());
    let d = w.resource::<WorldStreamingDiagnostics>();
    assert_eq!(
        (
            d.active_terrain_tiles,
            d.active_vista_cutouts,
            d.stitched_apron_edges
        ),
        (2, 2, 0)
    );
}

#[test]
fn vista_compacts_a_rounded_grid_and_reports_disjoint_overflow() {
    use nara_app::App;
    use nara_scene::spatial::SpatialPlugin;
    use nara_world_3d::{Terrain3d, WorldStreamingDiagnostics, WorldStreamingRuntimePlugin};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, WorldStreamingRuntimePlugin))
        .unwrap();
    let w = app.world_mut().unwrap();
    let mut vista = Terrain3d::new(Heightfield3dAsset::flat(3, 3, Vec2::splat(500.), 0.).unwrap());
    vista.settings.is_vista = true;
    w.spawn(vista);
    let tile = Terrain3d::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(4.), 0.).unwrap());
    for i in 0..16 {
        w.spawn((
            tile.clone(),
            Transform::from_xyz((i % 4) as f32 * 4.00001, 0., (i / 4) as f32 * 4.),
        ));
    }
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldStreamingDiagnostics>()
            .active_vista_cutouts,
        1
    );
    for i in 0..17 {
        app.world_mut()
            .unwrap()
            .spawn((tile.clone(), Transform::from_xyz(i as f32 * 8., 0., 30.)));
    }
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let d = app.world().resource::<WorldStreamingDiagnostics>();
    assert_eq!(
        (d.active_vista_cutouts, d.approximated_vista_cutouts),
        (16, 2)
    );
}

#[test]
fn indexed_scatter_tracks_water_lods_wind_and_exempt_roots() {
    use nara_app::App;
    use nara_render_data_3d::MultiMesh3d;
    use nara_scene::{
        EnvironmentFrame3d,
        spatial::{OriginExempt, SpatialPlugin, WorldOriginOffset3d},
    };
    use nara_world_3d::{
        BiomeScatter3d, BiomeSpeciesRule3d, HydrologyField3d, River3d, SplatRule3d, Terrain3d,
        TerrainMaterialSplat3d, TerrainSplatTexel3d, WorldStreamingRuntimePlugin,
    };
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, WorldStreamingRuntimePlugin))
        .unwrap();
    let w = app.world_mut().unwrap();
    w.resource_mut::<WorldOriginOffset3d>().accumulated_offset = [16384., 0., 0.];
    let mut tile = Terrain3d::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(2.), 0.).unwrap());
    tile.settings.material_splat = Some(
        TerrainMaterialSplat3d::try_new(
            1,
            1,
            [TerrainSplatTexel3d {
                indices: [1, 0, 0, 0],
                weights: [255, 0, 0, 0],
            }],
        )
        .unwrap(),
    );
    let mesh = |b| {
        Some(nara_asset::AssetProductRef::primary(
            nara_core::AssetId::try_from_bytes([b; 16]).unwrap(),
        ))
    };
    let mut species = BiomeSpeciesRule3d {
        mesh: mesh(1),
        lod1: mesh(2),
        lod2: mesh(3),
        impostor: mesh(4),
        impostor_material: mesh(5),
        splat: Some(SplatRule3d {
            channel: 1,
            min_weight: 0.9,
        }),
        inside_water: Some(false),
        cell_size: 0.5,
        min_spacing: 0.,
        ..Default::default()
    };
    species.wind.sway = 0.5;
    species.wind.flutter = 0.25;
    w.spawn((
        tile,
        OriginExempt,
        Transform::from_xyz(0., 0., 4.),
        BiomeScatter3d {
            seed: 73,
            species: vec![species],
        },
    ));
    let batch = |app: &App| {
        app.world()
            .iter_entities()
            .find(|e| e.contains::<MultiMesh3d>())
            .map(|e| e.id())
    };
    let tick = |app: &mut App| app.update_with_delta(std::time::Duration::ZERO).unwrap();
    tick(&mut app);
    let e = batch(&app).unwrap();
    let b = app.world().get::<MultiMesh3d>(e).unwrap();
    assert_eq!(
        b.lods.iter().map(|l| l.min_distance).collect::<Vec<_>>(),
        [32., 64., 128.]
    );
    assert!(b.lods[2].material.is_some());
    assert_eq!((b.lod_transition_width, b.displacement_margin), (4., 0.75));
    assert_eq!(
        app.world().get::<Transform>(e).unwrap().translation,
        Vec3::Z * 4.
    );
    assert!(app.world().get::<OriginExempt>(e).is_some());
    let river = River3d::default();
    let mut water = HydrologyField3d::default();
    water.rebuild([&river], [], EnvironmentFrame3d::default());
    app.world_mut().unwrap().insert_resource(water);
    tick(&mut app);
    assert!(batch(&app).is_none());
    app.world_mut()
        .unwrap()
        .resource_mut::<HydrologyField3d>()
        .rebuild([], [], EnvironmentFrame3d::default());
    tick(&mut app);
    assert!(batch(&app).is_some());
    app.world_mut()
        .unwrap()
        .resource_mut::<HydrologyField3d>()
        .rebuild([&river], [], EnvironmentFrame3d::default());
    tick(&mut app);
    assert!(batch(&app).is_none());
    app.world_mut()
        .unwrap()
        .remove_resource::<HydrologyField3d>();
    tick(&mut app);
    assert!(batch(&app).is_some());
}
