use super::*;
use crate::{
    AerialPerspectiveSettings3d, HydrologyWaterBody3d, River3d, TerrainSettings3d, VolumetricFog3d,
    Water3d,
};
use nara_core::{Affine3A, Vec2};
use nara_scene::EnvironmentFrame3d;

fn rect(x: f64, z: f64, side: f64) -> WorldRectXz3d {
    WorldRectXz3d {
        min_x: x,
        min_z: z,
        max_x: x + side,
        max_z: z + side,
    }
}
fn biome() -> BiomeScatter3d {
    BiomeScatter3d {
        seed: 73,
        species: vec![
            BiomeSpeciesRule3d {
                species_id: "shrub".into(),
                min_spacing: 0.5,
                cell_size: 0.45,
                ..Default::default()
            },
            BiomeSpeciesRule3d {
                species_id: "tree".into(),
                priority: 1,
                min_spacing: 4.0,
                cell_size: 0.5,
                density: 0.0025,
                cross_species_exclusion: 6.0,
                wind: SpeciesWind3d {
                    sway: 1.0,
                    flutter: 0.1,
                    unscaled_height: 5.0,
                },
                scale: ScalarRange3d { min: 2.0, max: 3.0 },
                ..Default::default()
            },
        ],
    }
}

#[test]
fn a6_world_halos_and_half_open_ownership_survive_repartition_and_permutation() {
    let mut recipe = biome();
    let terrain = Heightfield3dAsset::flat(3, 3, Vec2::splat(128.0), 0.0).unwrap();
    let water = HydrologyField3d::default();
    let solve = |recipe: &BiomeScatter3d, n: i32| {
        let mut all = Vec::new();
        let side = 36.0 / f64::from(n);
        for x in 0..n {
            for z in 0..n {
                all.extend(
                    recipe
                        .solve(
                            rect(
                                -18.0 + f64::from(x) * side,
                                -18.0 + f64::from(z) * side,
                                side,
                            ),
                            &terrain,
                            &water,
                        )
                        .unwrap(),
                );
            }
        }
        all.sort_by_key(|p| (p.species_hash, p.cell_ix, p.cell_iz));
        all
    };
    let original = solve(&recipe, 1);
    assert_eq!(original, solve(&recipe, 2));
    recipe.species.reverse();
    assert_eq!(original, solve(&recipe, 1));
    assert_eq!(original, solve(&recipe, 3));
    let tree = recipe.species[0].stable_hash();
    let (trees, shrubs): (Vec<&BiomePlacement3d>, Vec<&BiomePlacement3d>) =
        original.iter().partition(|p| p.species_hash == tree);
    assert!(!trees.is_empty() && !shrubs.is_empty());
    let d = |a: &BiomePlacement3d, b: &BiomePlacement3d| {
        (a.position[0] - b.position[0]).hypot(a.position[2] - b.position[2])
    };
    for t in &trees {
        assert_eq!(t.custom.w, 5.0);
        assert!(shrubs.iter().all(|s| d(t, s) >= 6.0));
    }
    recipe.species.remove(0);
    let alone = solve(&recipe, 1);
    // An actual shrub across x=0 is removed by a tree on the other side.
    assert!(trees.iter().any(|t| {
        alone
            .iter()
            .any(|s| s.position[0] * t.position[0] < 0.0 && d(t, s) < 6.0 && !original.contains(s))
    }));
    let boundary = alone[0].position;
    let mut left = rect(-18.0, -18.0, 36.0);
    left.max_x = boundary[0];
    let right = WorldRectXz3d {
        min_x: boundary[0],
        max_x: 18.0,
        ..left
    };
    assert!(
        !recipe
            .solve(left, &terrain, &water)
            .unwrap()
            .contains(&alone[0])
    );
    assert!(
        recipe
            .solve(right, &terrain, &water)
            .unwrap()
            .contains(&alone[0])
    );
}

fn body(y: f32, seconds: f64) -> HydrologyWaterBody3d {
    HydrologyWaterBody3d {
        water: Water3d {
            size: Vec2::splat(10.0),
            wave_amplitude: 2.0,
            ..Default::default()
        },
        world_from_local: Affine3A::from_translation(Vec3::Y * y),
        origin_offset: [0.0; 3],
        seconds,
        wind: None,
    }
}
#[test]
fn a7_static_shorelines_ignore_load_order_wave_phase_and_bed_depth() {
    let mut water = HydrologyField3d::default();
    let terrain = Heightfield3dAsset::flat(2, 2, Vec2::splat(30.0), 1.75).unwrap();
    let mut recipe = biome();
    recipe.species.truncate(1);
    recipe.species[0].submersion = Some(ScalarRange3d {
        min: 0.24,
        max: 0.26,
    });
    let mut sets = Vec::new();
    for bodies in [
        [body(1.0, 0.0), body(2.0, 0.0)],
        [body(2.0, 13.0), body(1.0, 10.0)],
    ] {
        water.rebuild([], bodies, EnvironmentFrame3d::default());
        let s = water
            .distance_to_water_xz(Vec2::new(8.0, 9.0).as_dvec2())
            .unwrap();
        assert_eq!(
            (s.distance, s.water_surface_y, s.inside_water),
            (5.0, 2.0, false)
        );
        sets.push(
            recipe
                .solve(rect(-6.0, -6.0, 12.0), &terrain, &water)
                .unwrap(),
        );
    }
    assert!(!sets[0].is_empty());
    assert_eq!(sets[0], sets[1]);
    let mut river = River3d::default();
    for p in &mut river.points {
        p.position.y = 2.0;
        p.bed_depth = 29.0;
    }
    water.rebuild([&river], [], EnvironmentFrame3d::default());
    assert!(
        !water
            .distance_to_water_xz([0.0, -0.2])
            .unwrap()
            .inside_water
    );
    let s = water.distance_to_water_xz([0.0, 4.0]).unwrap();
    assert!(s.inside_water);
    assert_eq!((s.distance, s.submersion(1.75)), (2.0, 0.25));
    assert_eq!(
        water.distance_to_water_xz([5.0, 4.0]).unwrap().distance,
        3.0
    );
    assert_eq!(
        water.distance_to_water_xz([0.0, -4.0]).unwrap().distance,
        4.0
    );
}

#[test]
fn world_schema_round_trips_nested_products_ranges_and_settings() {
    fn value<T: SchemaValue + nara_reflect::PostcardField + PartialEq + std::fmt::Debug>(v: T) {
        let encoded = v.encode().unwrap();
        assert_eq!(T::decode((&encoded).into(), "value").unwrap(), v);
        assert_eq!(
            T::decode_value_postcard(&v.encode_value_postcard().unwrap()).unwrap(),
            v
        );
    }
    let mut b = biome();
    b.species[0].impostor = Some(AssetProductRef::from_bytes([5; 32]).unwrap());
    b.species[0].splat = Some(SplatRule3d {
        channel: 3,
        min_weight: 0.7,
    });
    b.species[0].impostor_manifest = Some(crate::OctahedralImpostorManifest {
        baker_version: crate::IMPOSTOR_BAKER_VERSION,
        config: crate::OctahedralImpostorBakeConfig::default(),
        center: Vec3::Y,
        radius: 2.0,
    });
    b.species[0].lod_distances = Some([8., 16., 48.]);
    b.species[0].lod_transition_width = Some(0.);
    value(b.species[0].clone());
    assert_eq!(
        BiomeScatter3d::decode_postcard(&b.encode_postcard().unwrap()).unwrap(),
        b
    );
    let t = TerrainSettings3d::default();
    assert!(t.cast_shadows && !t.is_vista && t.far_shadow_steps == 0);
    value(TerrainSettings3d {
        is_vista: true,
        cast_shadows: false,
        vista_cutout_rect: Some(rect(-1.25, -2.0, 3.0)),
        far_shadow_steps: 12,
        ..t
    });
    let f = VolumetricFog3d::default();
    assert!(!f.aerial_perspective.enabled);
    let f = VolumetricFog3d {
        aerial_perspective: AerialPerspectiveSettings3d {
            enabled: true,
            ..Default::default()
        },
        ..f
    };
    value(f.aerial_perspective);
    assert_eq!(
        VolumetricFog3d::decode_postcard(&f.encode_postcard().unwrap()).unwrap(),
        f
    );
}

#[test]
fn terrain_adapter_uses_the_source_triangle_normal_height_and_splat() {
    let field = Heightfield3dAsset::new(2, 2, Vec2::splat(10.0), 1.0, vec![0., 1., 2., 6.].into())
        .unwrap()
        .with_splat_weights(vec![[0, 0, 255, 0]; 4])
        .unwrap();
    for x in [-1.0, 0.0, 1.0] {
        let s = field.sample_terrain([x, 0.0]).unwrap();
        assert_eq!(
            s.ground_y,
            f64::from(field.sample_height(x as f32, 0.0).unwrap())
        );
        assert_eq!(s.normal, field.sample_normal(x as f32, 0.0).unwrap());
        assert_eq!(s.splat, Vec4::Z);
    }
    let mut recipe = biome();
    recipe.species.truncate(1);
    recipe.species[0].splat = Some(SplatRule3d {
        channel: 1,
        min_weight: 0.1,
    });
    let solve =
        |r: &BiomeScatter3d| r.solve(rect(-3.0, -3.0, 6.0), &field, &HydrologyField3d::default());
    assert!(solve(&recipe).unwrap().is_empty());
    recipe.species[0].splat.as_mut().unwrap().channel = 2;
    assert!(!solve(&recipe).unwrap().is_empty());
    recipe.species.push(recipe.species[0].clone());
    assert!(solve(&recipe).is_err());
}

#[test]
fn hydrology_proximity_ranks_inside_over_outside_and_handles_sharp_river_bends() {
    let mut water = HydrologyField3d::default();
    let ocean = HydrologyWaterBody3d {
        water: Water3d {
            infinite_ocean: true,
            ..Default::default()
        },
        world_from_local: Affine3A::IDENTITY,
        origin_offset: [0.0; 3],
        seconds: 0.0,
        wind: None,
    };
    let pond = HydrologyWaterBody3d {
        water: Water3d {
            size: Vec2::splat(10.0),
            infinite_ocean: false,
            ..Default::default()
        },
        world_from_local: Affine3A::from_translation(Vec3::new(0.0, 5.0, 0.0)),
        origin_offset: [0.0; 3],
        seconds: 0.0,
        wind: None,
    };
    water.rebuild([], [ocean, pond], EnvironmentFrame3d::default());
    // Inside ocean only: must report inside_water=true (ocean) instead of closer dry pond edge.
    let offshore = water.distance_to_water_xz([50.0, 0.0]).unwrap();
    assert!(offshore.inside_water);
    assert_eq!(offshore.water_surface_y, 0.0);
    assert!(offshore.distance.is_infinite());
    // Inside both pond and ocean: higher water surface (pond y=5) wins.
    let in_pond = water.distance_to_water_xz([0.0, 0.0]).unwrap();
    assert!(in_pond.inside_water);
    assert_eq!(in_pond.water_surface_y, 5.0);
    assert_eq!(in_pond.distance, 5.0);

    // 90-degree bend and 180-degree hairpin must keep distance consistent with inside_water.
    use crate::RiverControlPoint3d;
    let bend = River3d {
        points: vec![
            RiverControlPoint3d {
                position: Vec3::new(0.0, 1.0, 0.0),
                half_width: 2.0,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::new(0.0, 1.0, 10.0),
                half_width: 2.0,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::new(10.0, 1.0, 10.0),
                half_width: 2.0,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    water.rebuild([&bend], [], EnvironmentFrame3d::default());
    let outer_corner = water.distance_to_water_xz([-1.5, 11.5]).unwrap();
    assert!(!outer_corner.inside_water);
    assert!((outer_corner.distance - (1.5_f64.hypot(1.5) - 2.0)).abs() < 1e-6);
    let inside_bend = water.distance_to_water_xz([-1.0, 11.0]).unwrap();
    assert!(inside_bend.inside_water);
    assert!((inside_bend.distance - (2.0 - 1.0_f64.hypot(1.0))).abs() < 1e-6);

    let hairpin = River3d {
        points: vec![
            RiverControlPoint3d {
                position: Vec3::new(0.0, 1.0, 0.0),
                half_width: 2.0,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::new(0.0, 1.0, 10.0),
                half_width: 2.0,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::new(0.0, 1.0, 0.0),
                half_width: 2.0,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    water.rebuild([&hairpin], [], EnvironmentFrame3d::default());
    let tip_out = water.distance_to_water_xz([0.0, 13.0]).unwrap();
    assert!(!tip_out.inside_water && (tip_out.distance - 1.0).abs() < 1e-6);
    let tip_in = water.distance_to_water_xz([0.0, 11.0]).unwrap();
    assert!(tip_in.inside_water && (tip_in.distance - 1.0).abs() < 1e-6);
}

#[test]
fn biome_scatter_extreme_coords_and_decimal_cell_size_stay_chunk_invariant() {
    struct FlatTerrain;
    impl BiomeTerrainSampler3d for FlatTerrain {
        fn sample_terrain(&self, _point_xz: [f64; 2]) -> Option<BiomeTerrainSample3d> {
            Some(BiomeTerrainSample3d {
                ground_y: 0.0,
                normal: Vec3::Y,
                splat: Vec4::ONE,
            })
        }
    }
    let water = HydrologyField3d::default();
    let recipe = BiomeScatter3d {
        seed: 99,
        species: vec![BiomeSpeciesRule3d {
            species_id: "grass".into(),
            cell_size: 0.1,
            min_spacing: 0.25,
            density: 1.0,
            ..Default::default()
        }],
    };
    let full = recipe
        .solve(rect(0.0, 0.0, 1.0), &FlatTerrain, &water)
        .unwrap();
    let mut split = recipe
        .solve(rect(0.0, 0.0, 0.5), &FlatTerrain, &water)
        .unwrap();
    split.extend(
        recipe
            .solve(rect(0.5, 0.0, 0.5), &FlatTerrain, &water)
            .unwrap(),
    );
    split.extend(
        recipe
            .solve(rect(0.0, 0.5, 0.5), &FlatTerrain, &water)
            .unwrap(),
    );
    split.extend(
        recipe
            .solve(rect(0.5, 0.5, 0.5), &FlatTerrain, &water)
            .unwrap(),
    );
    let mut full_sorted = full;
    full_sorted.sort_by_key(|p| (p.species_hash, p.cell_ix, p.cell_iz));
    split.sort_by_key(|p| (p.species_hash, p.cell_ix, p.cell_iz));
    assert_eq!(full_sorted, split);

    // Extreme coordinate offset near 2^40 must never spill out of its cell or lose invariance.
    let base = f64::from(1u32 << 20) * f64::from(1u32 << 20);
    let far = BiomeScatter3d {
        seed: 7,
        species: vec![BiomeSpeciesRule3d {
            species_id: "rock".into(),
            cell_size: 1.0,
            min_spacing: 1.5,
            density: 1.0,
            ..Default::default()
        }],
    };
    let whole = far
        .solve(rect(base, base, 8.0), &FlatTerrain, &water)
        .unwrap();
    let mut halves = far
        .solve(
            WorldRectXz3d {
                min_x: base,
                min_z: base,
                max_x: base + 4.0,
                max_z: base + 8.0,
            },
            &FlatTerrain,
            &water,
        )
        .unwrap();
    halves.extend(
        far.solve(
            WorldRectXz3d {
                min_x: base + 4.0,
                min_z: base,
                max_x: base + 8.0,
                max_z: base + 8.0,
            },
            &FlatTerrain,
            &water,
        )
        .unwrap(),
    );
    let mut whole_sorted = whole;
    whole_sorted.sort_by_key(|p| (p.species_hash, p.cell_ix, p.cell_iz));
    halves.sort_by_key(|p| (p.species_hash, p.cell_ix, p.cell_iz));
    assert_eq!(whole_sorted, halves);
}

#[test]
fn omitted_v1_schema_fields_decode_with_defaults() {
    use nara_reflect::{ComponentValue, ComponentValueRef, Schema};
    let mut species = BiomeSpeciesRule3d::default().encode().unwrap();
    if let ComponentValue::Map(ref mut entries) = species {
        entries.remove("lod_distances");
        entries.remove("lod_transition_width");
    }
    let decoded = BiomeSpeciesRule3d::decode((&species).into(), "species").unwrap();
    assert_eq!(decoded, BiomeSpeciesRule3d::default());

    let mut terrain_val = TerrainSettings3d::default().encode().unwrap();
    if let ComponentValue::Map(ref mut entries) = terrain_val {
        for added in [
            "is_vista",
            "cast_shadows",
            "vista_cutout_rect",
            "far_shadow_steps",
            "triplanar_slope_start",
            "triplanar_slope_end",
        ] {
            entries.remove(added);
        }
    }
    let terrain =
        TerrainSettings3d::decode(ComponentValueRef::from(&terrain_val), "settings").unwrap();
    assert_eq!(terrain, TerrainSettings3d::default());

    let mut fog_val = VolumetricFog3d::default().encode_component().unwrap();
    if let ComponentValue::Map(ref mut entries) = fog_val {
        entries.remove("aerial_perspective");
    }
    let fog = VolumetricFog3d::decode_component(ComponentValueRef::from(&fog_val)).unwrap();
    assert_eq!(
        fog.aerial_perspective,
        AerialPerspectiveSettings3d::default()
    );
}

#[test]
fn invalid_biome_lod_bands_are_rejected_before_cooking() {
    let mut b = biome();
    for distances in [
        [0., 1., 2.],
        [2., 1., 3.],
        [1., 2., 2.],
        [1., f32::NAN, 3.],
        [1., 2., f32::INFINITY],
    ] {
        b.species[0].lod_distances = Some(distances);
        assert!(b.validate().is_err());
    }
    b.species[0].lod_distances = None;
    for width in [-1., f32::NAN, f32::INFINITY] {
        b.species[0].lod_transition_width = Some(width);
        assert!(b.validate().is_err());
    }
}
