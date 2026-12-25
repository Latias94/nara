use nara_core::Vec4;
use nara_reflect::Schema;
use nara_render_data_3d::{
    SurfaceAccumulation3d, SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d,
    SurfaceAccumulationWarmSource3d, Terrain3dSource, TerrainLayer3d, TerrainMaterialSet3d,
    TerrainMaterialSplat3d, TerrainSettings3d, TerrainSplatTexel3d, builtin_render_data_3d_schemas,
};

fn round_trip<T: Schema + PartialEq + std::fmt::Debug>(value: &T, registered: bool) {
    let schema = T::type_schema().unwrap();
    assert_eq!(schema.version.0, 1);
    assert_eq!(
        builtin_render_data_3d_schemas().unwrap().contains(&schema),
        registered
    );
    let encoded = value.encode_component().unwrap();
    assert_eq!(&T::decode_component((&encoded).into()).unwrap(), value);
    let bytes = value.encode_postcard().unwrap();
    assert_eq!(&T::decode_postcard(&bytes).unwrap(), value);
}

#[test]
fn surface_accumulation_components_round_trip_and_require_volume_transforms() {
    let accumulation = SurfaceAccumulation3d {
        cascade_extents_m: [48.0, 196.0, 0.0],
        melt_dry_seconds: Vec4::new(8.0, 5.0, 30.0, 2.0),
        ..Default::default()
    };
    round_trip(&accumulation, true);
    let shelter = SurfaceAccumulationShelter3d {
        sky_occlusion: 0.65,
        wind_drift_bleed: 0.2,
        ..Default::default()
    };
    let source = SurfaceAccumulationWarmSource3d {
        radius: 4.5,
        ..Default::default()
    };
    round_trip(&shelter, true);
    round_trip(&source, true);
    round_trip(
        &SurfaceAccumulationOverrides3d {
            snow_scale: 0.0,
            ..Default::default()
        },
        true,
    );
    let mut world = nara_ecs::World::new();
    assert!(
        world
            .spawn(shelter)
            .contains::<nara_scene::spatial::Transform>()
    );
    assert!(
        world
            .spawn(source)
            .contains::<nara_scene::spatial::Transform>()
    );
    for spans in [[0.0; 3], [32.0, 0.0, 128.0], [48.0, 32.0, 0.0]] {
        assert!(
            SurfaceAccumulation3d {
                cascade_extents_m: spans,
                ..accumulation
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        SurfaceAccumulation3d {
            accumulation_seconds: Vec4::ZERO,
            ..accumulation
        }
        .validate()
        .is_ok()
    );
    assert!(
        SurfaceAccumulation3d {
            accumulation_seconds: Vec4::new(0.0, -1.0, 0.0, 0.0),
            ..accumulation
        }
        .validate()
        .is_err()
    );
}

#[test]
fn indexed_terrain_material_set_round_trips_with_source_and_checks_palette_bounds() {
    let splat = TerrainMaterialSplat3d::try_new(
        2,
        1,
        [
            TerrainSplatTexel3d {
                indices: [0, 4, 9, 15],
                weights: [24, 10, 51, 100],
            },
            TerrainSplatTexel3d {
                indices: [15, 9, 6, 4],
                weights: [1, 0, 30, 5],
            },
        ],
    )
    .unwrap();
    assert_eq!(splat.texels.0[..2], [0x0f09_0400, 0x6433_0a18]);
    let mut set = TerrainMaterialSet3d {
        layers: vec![TerrainLayer3d::default(); 16],
        height_blend_sharpness: 6.0,
        splat: Some(splat),
    };
    set.layers[15].height_blend_bias = 0.35;
    set.layers[15].litter_receptivity = 0.7;
    round_trip(&set, false);
    round_trip(
        &Terrain3dSource {
            heightfield: None,
            settings: TerrainSettings3d::default().with_material_set(set.clone()),
        },
        true,
    );

    set.layers.pop();
    assert!(set.validate().is_err());
    set.layers.resize(17, TerrainLayer3d::default());
    assert!(set.validate().is_err());
    set.layers.pop();
    set.splat.as_mut().unwrap().rows = 3;
    assert!(set.validate().is_err());
}

#[test]
fn terrain_splat_constructor_requires_exactly_one_bounded_grid() {
    use std::cell::Cell;

    let sample = TerrainSplatTexel3d {
        indices: [0, 255, 255, 255],
        weights: [255, 0, 0, 0],
    };
    let limit = TerrainMaterialSplat3d::MAX_TEXELS;
    let splat =
        TerrainMaterialSplat3d::try_new(128, 256, std::iter::repeat_n(sample, limit as usize))
            .unwrap();
    assert_eq!(splat.texels.0.len(), limit as usize * 2);
    assert!(splat.validate(1).is_ok());

    for (columns, rows) in [(0, 1), (1, 0), (limit + 1, 1), (u32::MAX, 2)] {
        let samples = std::iter::from_fn(|| panic!("dimensions must be checked first"));
        assert!(TerrainMaterialSplat3d::try_new(columns, rows, samples).is_err());
    }
    assert!(TerrainMaterialSplat3d::try_new(2, 1, [sample]).is_err());
    let reads = Cell::new(0);
    let samples = std::iter::repeat(sample).inspect(|_| reads.set(reads.get() + 1));
    assert!(TerrainMaterialSplat3d::try_new(2, 1, samples).is_err());
    assert_eq!(reads.get(), 3);
}
