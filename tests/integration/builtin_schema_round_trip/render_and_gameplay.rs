use nara_animation::prelude::*;
use nara_asset::{AssetProductRef, image::ImageExtent};
use nara_camera_rig::{CameraBrain, OrbitCamera3d, SpringArm3d, VirtualCamera};
use nara_core::{AssetId, Color, EntityUuid, Quat, Vec2, Vec3};
use nara_ecs::{Component, World};
use nara_reflect::{
    ComponentSchemaCatalog, ComponentValue, Schema, component_registry, validate_component_value,
};
use nara_render_data::*;
use nara_render_data_3d::*;
use nara_scene::WorldWind3d;
use nara_scene::{
    Easing,
    authoring::{SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity},
    cook::cook_scene,
    cooked::{CookedRegistry, CookedScene},
    spatial::Transform,
};

use super::app;

fn entity(index: u32) -> EntityUuid {
    format!("0193f990-1111-7000-8000-{index:012}")
        .parse()
        .unwrap()
}
fn heightfield() -> AssetId {
    "0193f990-1111-7000-8001-000000000001".parse().unwrap()
}
fn round_trip<T: Component + Schema + Default>(edited: T) {
    let schemas =
        nara_test_support::nara_cook::schema::scene_schemas(&ComponentSchemaCatalog::default())
            .unwrap();
    let schema = schemas
        .iter()
        .find(|schema| schema.id.as_str() == T::COMPONENT_ID)
        .unwrap();
    assert_eq!(schema.version.get(), 1);
    assert!(schema.group().is_some_and(|group| !group.is_empty()));
    let initial = T::default().encode_component().unwrap();
    assert_eq!(schema.authoring_initial_value(), Some(&initial));
    let expected = edited.encode_component().unwrap();
    assert_ne!(expected, initial);
    validate_component_value(schema, &initial).unwrap();
    validate_component_value(schema, &expected).unwrap();

    let mut document = SceneDocument::new("0193f990-1111-7000-8002-000000000001".parse().unwrap());
    document.assets.insert(
        "terrain".into(),
        SceneAssetRecord {
            id: heightfield(),
            hint: nara_core::vfs::VfsPath::new("fixture.heightfield.ron").unwrap(),
        },
    );
    for index in 1..=6 {
        document
            .entities
            .push(SceneEntity::new(entity(index), format!("Entity {index}")));
    }
    document.entities[0].set(&T::default()).unwrap();
    document.entities[1].set(&edited).unwrap();
    let ron = document.to_ron_with(&schemas).unwrap();
    let parsed = SceneDocument::parse_with(&ron, &schemas).unwrap();
    assert_eq!(
        parsed.entities[0]
            .typed::<T>()
            .unwrap()
            .unwrap()
            .encode_component()
            .unwrap(),
        initial
    );
    assert_eq!(
        parsed.entities[1]
            .typed::<T>()
            .unwrap()
            .unwrap()
            .encode_component()
            .unwrap(),
        expected
    );
    let catalog = ComponentSchemaCatalog::from_components(schemas.clone()).unwrap();
    let output = cook_scene(&parsed, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    if !nara_scene::authoring::builtin_component_schemas()
        .unwrap()
        .iter()
        .any(|builtin| builtin.id() == schema.id())
    {
        registry.register::<T>().unwrap();
    }
    let mut world = World::new();
    let entities = CookedScene::parse(&output.bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let mut exported = parsed;
    for (index, value) in [(1, &initial), (2, &expected)] {
        let actual = world.get::<T>(entities[&entity(index)]).unwrap();
        assert_eq!(&actual.encode_component().unwrap(), value);
        let mut row = SceneEntity::new(entity(index), "Exported");
        row.set(actual).unwrap();
        exported.entities[index as usize - 1] = row;
    }
    let parsed =
        SceneDocument::parse_with(&exported.to_ron_with(&schemas).unwrap(), &schemas).unwrap();
    for (row, value) in parsed.entities.iter().zip([initial, expected]) {
        assert_eq!(
            row.typed::<T>()
                .unwrap()
                .unwrap()
                .encode_component()
                .unwrap(),
            value
        );
    }
}

#[test]
fn wave_11d_2d_rigs_and_emitters_round_trip_through_scene_cook() {
    round_trip(Skeleton2d {
        joints: vec![entity(4).into(), entity(3).into()],
    });
    round_trip(Bone2d::new(nara_core::Affine2::from_angle_translation(
        0.45,
        Vec2::new(-2.0, 0.5),
    )));
    round_trip(MeshSkin2d {
        skeleton: Some(entity(5).into()),
        normal_map: Some(AssetProductRef::primary(heightfield()).into()),
        normal_scale: 0.75,
    });
    round_trip(GpuParticleEmitter2d {
        max_particles: 65_001,
        shape: GpuParticleSpawnShape2d::Circle {
            radius: 3.0,
            ring_only: true,
        },
        seed: 99,
        layers: RenderLayerMask::layer(63),
        texture: Some(AssetProductRef::primary(heightfield()).into()),
        layer: -3,
        local_space: true,
        ..Default::default()
    });
}

#[test]
fn colored_outline_and_uuid_camera_targets_round_trip_through_scene_cook() {
    round_trip(Outline3d::OCCLUDED.with_color(Color::rgb(0.1, 0.8, 0.4)));
    round_trip(OrbitCamera3d::default().with_target(entity(4)));
    round_trip(SpringArm3d::default().with_target(entity(5)));
}

#[test]
fn terrain_source_requires_one_to_sixteen_layers() {
    for count in [0, 17] {
        let source = Terrain3dSource {
            settings: TerrainSettings3d {
                layers: vec![TerrainLayer3d::default(); count],
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(source.encode_component().is_err());
        assert!(source.encode_postcard().is_err());
    }
    for count in [1, 4, 16] {
        let source = Terrain3dSource {
            settings: TerrainSettings3d {
                layers: vec![TerrainLayer3d::default(); count],
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(source.encode_component().is_ok());
        assert!(source.encode_postcard().is_ok());
    }
}

#[test]
fn water_reflection_strength_schema_limits_authored_values() {
    assert_eq!(Water3d::default().ssr_strength, 0.65);
    let schema = Water3d::type_schema().unwrap();
    for strength in [0.0, 1.0] {
        let water = Water3d {
            ssr_strength: strength,
            ..Water3d::default()
        };
        validate_component_value(&schema, &water.encode_component().unwrap()).unwrap();
    }
    for strength in [-0.01, 1.01] {
        let water = Water3d {
            ssr_strength: strength,
            ..Water3d::default()
        };
        let error = water
            .encode_component()
            .and_then(|value| validate_component_value(&schema, &value));
        assert!(error.is_err(), "out-of-range SSR strength {strength}");
    }
}

fn assert_invalid_baked_lighting<T: Schema>(value: ComponentValue, field: &str, reason: &str) {
    let schema = T::type_schema().unwrap();
    assert!(schema.has_value_validator());
    let error = validate_component_value(&schema, &value)
        .unwrap_err()
        .to_string();
    assert!(error.contains(field) && error.contains(reason), "{error}");

    let mut document = SceneDocument::new("0193f990-1111-7000-8002-000000000003".parse().unwrap());
    let mut row = SceneEntity::new(entity(1), "Baked lighting");
    row.components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), value),
    );
    document.entities.push(row);
    let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let error = cook_scene(&document, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(T::COMPONENT_ID) && error.contains(field) && error.contains(reason),
        "{error}"
    );
}

#[test]
fn cook_rejects_malformed_lightmap_atlas_data_with_field_context() {
    let atlas = |width, height, pages: Vec<Vec<u16>>| {
        ComponentValue::map([(
            "data",
            ComponentValue::map([
                ("width", ComponentValue::U64(width)),
                ("height", ComponentValue::U64(height)),
                (
                    "pages",
                    ComponentValue::List(
                        pages.into_iter().map(ComponentValue::PackedU16).collect(),
                    ),
                ),
            ]),
        )])
    };
    let white = vec![0x3c00; 4];
    for (value, field, reason) in [
        (atlas(0, 1, vec![white.clone()]), "data.width", "extent"),
        (atlas(1, 0, vec![white.clone()]), "data.height", "extent"),
        (atlas(1, 1, vec![]), "data.pages", "1 to 256"),
        (atlas(1, 1, vec![white; 257]), "data.pages", "1 to 256"),
        (
            atlas(1, 1, vec![vec![0x3c00; 5]]),
            "data.pages[0]",
            "channels",
        ),
        (
            atlas(1, 1, vec![vec![0x7c00, 0, 0, 0x3c00]]),
            "data.pages[0]",
            "finite",
        ),
    ] {
        assert_invalid_baked_lighting::<LightmapAtlas3d>(value, field, reason);
    }
}

#[test]
fn cook_rejects_wrong_length_and_nonfinite_irradiance_coefficients() {
    for (coefficients, reason) in [
        (vec![0.0; 26], "27 finite"),
        (vec![f32::NAN; 27], "NonFinitePackedFloat"),
    ] {
        assert_invalid_baked_lighting::<IrradianceProbe3d>(
            ComponentValue::map([("sh", ComponentValue::PackedF32(coefficients))]),
            "sh",
            reason,
        );
    }
}

#[test]
fn registers_all_wave10d_components_with_native_and_reflection_catalogs() {
    let schemas =
        nara_test_support::nara_cook::schema::scene_schemas(&ComponentSchemaCatalog::default())
            .unwrap();
    let mut app = app();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let reflected = component_registry(app.world()).unwrap();
    // Native loading goes through the actual ScenePlugin registration, including required components.
    let mut document = SceneDocument::new("0193f990-1111-7000-8002-000000000002".parse().unwrap());
    let mut row = SceneEntity::new(entity(1), "Wave settings");
    macro_rules! defaults { ($($component:ty),+ $(,)?) => { $(row.set(&<$component>::default()).unwrap();)+ }; }
    defaults!(
        AtmosphericSky3d,
        DayNightCycle3d,
        AutoExposure3d,
        WorldWind3d,
        GpuParticleEmitter3d,
        LightmapAtlas3d,
        IrradianceProbe3d,
        VirtualCamera,
        CameraBrain,
        TwoBoneIk3d,
        LookAtIk3d,
        BoneSocket,
        Water3d,
        VolumetricClouds3d,
        VolumetricGodrays3d,
        VolumetricFog3d,
        FogVolume3d,
        TaaSettings,
        MotionBlurSettings,
        DepthOfFieldSettings,
        SsrSettings,
        WorldInteractor3d,
        WaterFloater3d,
        Terrain3dSource,
        FoliageField3dSource
    );
    for id in row.components.keys() {
        let schema = schemas.iter().find(|schema| schema.id() == id).unwrap();
        assert!(reflected.components().contains(schema), "{id}");
    }
    document.entities.push(row);
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    let output = cook_scene(&document, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let asset = nara_scene::SceneAsset::from_cooked(output.bytes).unwrap();
    let outcome = nara_scene::instantiate_scene_asset_sync(
        app.world_mut().unwrap(),
        heightfield(),
        &asset,
        Default::default(),
    )
    .unwrap();
    let world = app.world();
    let live = world
        .resource::<nara_scene::SceneManager>()
        .entities(outcome.instance)
        .unwrap()[&entity(1)];
    assert!(world.get::<CameraBrain>(live).is_some());
    assert!(world.get::<WaterFloater3d>(live).is_some());
    assert!(world.get::<VolumetricFog3d>(live).is_some());
    assert!(world.get::<FogVolume3d>(live).is_some());
    assert!(world.get::<TaaSettings>(live).is_some());
    assert!(world.get::<MotionBlurSettings>(live).is_some());
    assert!(world.get::<DepthOfFieldSettings>(live).is_some());
    assert!(world.get::<SsrSettings>(live).is_some());
}

#[test]
fn temporal_camera_and_froxel_components_round_trip_through_scene_codecs() {
    round_trip(TaaSettings {
        blend_factor: 0.72,
        ..Default::default()
    });
    round_trip(MotionBlurSettings {
        sample_count: 16,
        ..Default::default()
    });
    round_trip(DepthOfFieldSettings {
        focus_distance: 12.0,
        tilt_angle_radians: 0.25,
        focus_band_height: 0.35,
        focus_band_center_y: 0.45,
        near_blur_scale: 1.25,
        far_blur_scale: 0.85,
        ..Default::default()
    });
    round_trip(CameraOcclusionFade3d {
        fade_opacity: 0.3,
        affect_shadows: true,
        ..Default::default()
    });
    round_trip(SsrSettings {
        max_steps: 32,
        ..Default::default()
    });
    round_trip(VolumetricFog3d {
        grid_dimensions: FogGridDimensions([39, 30, 24]),
        ..Default::default()
    });
    round_trip(FogVolume3d {
        shape: FogVolumeShape3d::Ellipsoid,
        blend_mode: FogVolumeBlend3d::Override,
        anisotropy_override: Some(0.45),
        ..Default::default()
    });
}

macro_rules! schema_test {
    ($name:ident, $component:expr) => {
        #[test]
        fn $name() {
            round_trip($component);
        }
    };
}
schema_test!(
    atmosphere,
    AtmosphericSky3d {
        turbidity: 2.5,
        cirrus_coverage: 0.7,
        ..AtmosphericSky3d::sunset()
    }
);
schema_test!(
    day_night,
    DayNightCycle3d {
        paused: true,
        latitude_deg: -22.0,
        time_of_day_hours: 18.0,
        ..Default::default()
    }
);
schema_test!(
    auto_exposure,
    AutoExposure3d {
        max_ev: 5.0,
        adaptation_speed_down: 2.0,
        ..Default::default()
    }
);
schema_test!(
    wind,
    WorldWind3d {
        direction: Vec2::Y,
        speed: 13.0,
        ..Default::default()
    }
);
schema_test!(
    gpu_particles,
    GpuParticleEmitter3d {
        max_particles: 42,
        lifetime_range: Vec2::new(0.3, 4.0),
        spawn_shape: GpuParticleSpawnShape3d::Ring {
            inner_radius: 1.0,
            outer_radius: 3.0
        },
        blend: VfxBlendMode::Additive,
        ..Default::default()
    }
);
schema_test!(
    lightmap,
    LightmapAtlas3d::from_hdr_pixels(
        ImageExtent::new(2, 1),
        vec![vec![[0.1, 1.0, 4.0, 1.0]; 2], vec![[3.0, 0.5, 0.0, 1.0]; 2]]
    )
    .unwrap()
);
schema_test!(
    irradiance_probe,
    IrradianceProbe3d::new(
        Vec3::new(2.0, 3.0, 4.0),
        IrradianceSh3d::from_hemisphere(Color::WHITE, Color::rgb(0.1, 0.2, 0.3))
    )
);
schema_test!(
    virtual_camera,
    VirtualCamera {
        priority: 4,
        channel: 3,
        projection: Some(CameraProjection::Orthographic {
            height: 8.0,
            zoom: 1.,
            near: 0.0,
            far: 50.0
        }),
        blend_duration: 0.75,
        blend_easing: Easing::QuadInOut,
        ..VirtualCamera::pbr_3d()
    }
);
schema_test!(
    camera_brain,
    CameraBrain::new(3).with_default_blend(0.8, Easing::SineOut)
);
schema_test!(
    two_bone,
    TwoBoneIk3d {
        root: entity(3).into(),
        mid: entity(4).into(),
        tip: entity(5).into(),
        target_entity: Some(entity(6).into()),
        pole: Some(IkPole3d::Entity(entity(6).into())),
        align_tip_rotation: Some(Quat::from_rotation_y(0.3)),
        weight: 0.8,
        ..Default::default()
    }
);
schema_test!(
    look_at,
    LookAtIk3d {
        target_entity: Some(entity(3).into()),
        target_offset: Vec3::Y,
        max_angular_speed_rad_per_sec: Some(3.0),
        ..Default::default()
    }
);
schema_test!(
    bone_socket,
    BoneSocket {
        local_offset: Transform::from_xyz(1.0, 2.0, 3.0),
        inherit_scale: true,
        ..BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: entity(3).into(),
            bone_name: "Grip".into()
        })
    }
);
schema_test!(
    water,
    Water3d {
        wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            resolution: 64,
            seed: 9,
            wind_direction: Vec2::Y,
            ..Default::default()
        }),
        render_layers: RenderLayers::layer(4),
        infinite_ocean: true,
        ssr_strength: 0.9,
        ..Default::default()
    }
);
schema_test!(
    clouds,
    VolumetricClouds3d {
        enabled: false,
        ..Default::default()
    }
);
schema_test!(
    godrays,
    VolumetricGodrays3d {
        density: 0.08,
        tint: Color::rgb(1.0, 0.6, 0.2),
        ..Default::default()
    }
);
schema_test!(
    interactor,
    WorldInteractor3d {
        shape: InteractorShape3d::Capsule {
            half_height: 1.2,
            radius: 0.4,
            axis: Vec3::Z
        },
        velocity_override: Some(Vec3::X),
        ..Default::default()
    }
);
schema_test!(
    floater,
    WaterFloater3d {
        fluid_density: WaterFloater3d::SEAWATER_DENSITY,
        linear_drag: 0.75,
        quadratic_drag: 0.65,
        angular_drag: 1.8,
        ..WaterFloater3d::box_pontoons(Vec3::ONE, -0.5, 0.35)
    }
);
// Water-2A
schema_test!(
    water_lens,
    nara_render_data_3d::WaterLensSettings3d {
        enabled: true,
        meniscus_enabled: true,
        meniscus_thickness_px: 16.0,
        meniscus_refraction: 0.5,
        meniscus_chromatic_aberration: 0.4,
        meniscus_lip_highlight: 1.25,
        wet_lens_enabled: true,
        wet_lens_intensity: 0.9,
        wet_lens_duration_s: 5.0,
        wet_lens_refraction: 0.4,
        wet_lens_rivulet_speed: 1.1,
        center_clear_radius: 0.3,
    }
);

#[test]
fn builtin_schema_round_trip_water_floater_covers_all_models_and_rejects_invalid_hull() {
    use nara_core::UVec3;
    use nara_reflect::{ComponentCodecError, ComponentValue, Schema};
    use nara_world_3d::{BuoyancyModel3d, BuoyancyProbe3d, HydrostaticHull3d};

    let variants = [
        WaterFloater3d {
            fluid_density: WaterFloater3d::FRESH_WATER_DENSITY,
            linear_drag: 0.4,
            quadratic_drag: 0.3,
            angular_drag: 1.2,
            ..WaterFloater3d::from_probes(vec![BuoyancyProbe3d {
                offset: Vec3::new(0.2, -0.3, 0.4),
                volume: 0.15,
                draft: 0.5,
            }])
        },
        WaterFloater3d {
            fluid_density: WaterFloater3d::SEAWATER_DENSITY,
            ..WaterFloater3d::box_pontoons(Vec3::new(1.0, 0.4, 2.0), -0.25, 0.3)
        },
        WaterFloater3d {
            fluid_density: WaterFloater3d::SEAWATER_DENSITY,
            ..WaterFloater3d::from_hull(HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap())
        },
    ];
    for expected in variants {
        let encoded = expected.encode_component().unwrap();
        let decoded = WaterFloater3d::decode_component((&encoded).into()).unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(decoded.encode_component().unwrap(), encoded);
    }

    // Mutate an encoded HydrostaticHull payload into an open-boundary hull and verify decode rejects it.
    let valid_hull =
        WaterFloater3d::from_hull(HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap());
    let mut encoded = valid_hull.encode_component().unwrap();
    if let ComponentValue::Map(fields) = &mut encoded
        && let Some(ComponentValue::Map(model_map)) = fields.get_mut("model")
        && let Some(ComponentValue::Map(hull_fields)) = model_map.get_mut("HydrostaticHull")
        && let Some(ComponentValue::List(tris)) = hull_fields.get_mut("triangles")
    {
        tris.pop();
    } else {
        panic!("unexpected encoded WaterFloater3d structure: {encoded:?}");
    }
    assert!(
        matches!(
            WaterFloater3d::decode_component((&encoded).into()),
            Err(ComponentCodecError::InvalidField { ref field, .. }) if field == "model"
        ),
        "invalid open-boundary HydrostaticHull must fail schema decode"
    );

    // Also verify invalid hulls (inward-wound, duplicate shell, bowtie vertex join, and inverted
    // disconnected sub-shell) fail BOTH encode AND decode through WaterFloater3d schema validation.
    let unit_box = HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap();
    let small_box = HydrostaticHull3d::from_box(Vec3::splat(0.25)).unwrap();

    // 1. Inward-wound shell
    let mut inward = unit_box.clone();
    for tri in &mut inward.triangles {
        *tri = UVec3::new(tri.x, tri.z, tri.y);
    }

    // 2. Duplicate shell with independent indices
    let mut dup_verts = unit_box.vertices.clone();
    dup_verts.extend(unit_box.vertices.iter().copied());
    let mut dup_tris = unit_box.triangles.clone();
    dup_tris.extend(unit_box.triangles.iter().map(|t| *t + UVec3::splat(8)));
    let dup_shell = HydrostaticHull3d {
        vertices: dup_verts,
        triangles: dup_tris,
    };

    // 3. Bowtie single-vertex join between two closed boxes
    let mut bowtie_verts = unit_box.vertices.clone();
    let mut map = [0u32; 8];
    map[0] = 6;
    for (i, &v) in unit_box.vertices.iter().enumerate().skip(1) {
        map[i] = bowtie_verts.len() as u32;
        bowtie_verts.push(v + Vec3::ONE);
    }
    let mut bowtie_tris = unit_box.triangles.clone();
    bowtie_tris.extend(
        unit_box
            .triangles
            .iter()
            .map(|t| UVec3::new(map[t.x as usize], map[t.y as usize], map[t.z as usize])),
    );
    let bowtie = HydrostaticHull3d {
        vertices: bowtie_verts,
        triangles: bowtie_tris,
    };

    // 4. Disconnected sub-shell where smaller shell is inverted (net volume still positive +0.875)
    let mut mixed_verts = unit_box.vertices.clone();
    let base = mixed_verts.len() as u32;
    mixed_verts.extend(small_box.vertices.iter().map(|&v| v + Vec3::X * 3.0));
    let mut mixed_tris = unit_box.triangles.clone();
    mixed_tris.extend(
        small_box
            .triangles
            .iter()
            .map(|t| UVec3::new(base + t.x, base + t.z, base + t.y)),
    );
    let inverted_subshell = HydrostaticHull3d {
        vertices: mixed_verts,
        triangles: mixed_tris,
    };

    let encode_raw_hull = |hull: &HydrostaticHull3d| {
        let mut payload = valid_hull.encode_component().unwrap();
        let ComponentValue::Map(fields) = &mut payload else {
            unreachable!()
        };
        let Some(ComponentValue::Map(model_map)) = fields.get_mut("model") else {
            unreachable!()
        };
        model_map.insert(
            "HydrostaticHull".into(),
            nara_reflect::SchemaValue::encode(hull).unwrap(),
        );
        payload
    };

    for (label, invalid_hull) in [
        ("inward", inward),
        ("duplicate_shell", dup_shell),
        ("bowtie_vertex", bowtie),
        ("inverted_subshell", inverted_subshell),
    ] {
        let raw_payload = encode_raw_hull(&invalid_hull);
        assert!(
            matches!(
                WaterFloater3d::decode_component((&raw_payload).into()),
                Err(ComponentCodecError::InvalidField { ref field, .. }) if field == "model"
            ),
            "{label} hull must fail schema decode"
        );
        let bad = WaterFloater3d {
            model: BuoyancyModel3d::HydrostaticHull(invalid_hull),
            ..Default::default()
        };
        assert!(
            bad.encode_component().is_err(),
            "{label} hull must fail encode"
        );
    }
}
schema_test!(
    terrain_source,
    Terrain3dSource {
        heightfield: Some(AssetProductRef::primary(heightfield())),
        settings: TerrainSettings3d {
            layers: vec![
                TerrainLayer3d {
                    roughness: 0.3,
                    albedo_texture: Some(
                        AssetProductRef::named(heightfield(), "base-color")
                            .unwrap()
                            .into(),
                    ),
                    normal_texture: Some(
                        AssetProductRef::named(heightfield(), "normal")
                            .unwrap()
                            .into(),
                    ),
                    ao_roughness_height_texture: Some(
                        AssetProductRef::named(heightfield(), "roughness-ao")
                            .unwrap()
                            .into(),
                    ),
                    uv_scale: 0.4,
                    triplanar_blend_sharpness: 6.0,
                    ..Default::default()
                };
                4
            ],
            slope_layer: Some(2),
            lod_rings: 6,
            render_layers: RenderLayers::layer(7),
            ..Default::default()
        },
    }
);
schema_test!(
    foliage_source,
    FoliageField3dSource {
        heightfield: Some(AssetProductRef::primary(heightfield())),
        settings: FoliageSettings3d {
            splat_channel: Some(2),
            seed: 221,
            wind_direction: Vec2::X,
            max_blades: 505,
            ..Default::default()
        },
    }
);
