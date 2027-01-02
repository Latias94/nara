use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(all(feature = "world-3d", not(target_family = "wasm")))]
#[path = "builtin_schema_round_trip_planar.rs"]
mod planar_gpu;

use nara::{
    MinimalPlugins,
    animation::{RetargetRootMotion, RetargetTwist},
    asset::{
        AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        cooked::NpakArchive,
        model::MeshAsset,
        source::{MemoryAssetSource, asset_id_path},
    },
    audio::PlaybackState,
    prelude::*,
    reflect::{
        BitmaskPatch, ComponentCapability, ComponentFieldPath, ComponentSchema,
        ComponentSchemaCatalog, ComponentTypeId, ComponentValue, SchemaHash, SetPatch,
        component_registry,
    },
    render_core::RenderViewId,
    render_data::{
        BackBufferCopy2d, BackBufferSprite2d, BloomSettings, ChromaticAberrationSettings,
        ColorGradingSettings, DirectionalLight2d, Emissive2d, FilmGrainSettings, FxaaSettings,
        Gi2dSettings, HdrSettings, LensDistortionSettings, LightBlendMode2d, LightInfluence2d,
        LightMaskChannel2d, LightOccluderOptions2d, LightReceiver2d, LightSurface2d,
        LightTransmittance2d, LightZRange2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d,
        MaterialParameterOverrides, Msaa2d, ScreenFadeSettings, SdfShape2d, SelfShadow2d,
        SharpenSettings, SplineTerrain2d, SpriteMask2d, SpriteMaskReceiver2d,
        TilemapOccluderSource2d, VignetteSettings,
    },
    render_data_3d::{
        AmbientCubeGrid3d, BiomeScatter3d, CameraOcclusionFade3d, CloudWeatherMap3d, DdgiVolume3d,
        DetailLayer3d, FogVolume3d, FoliageField3dSource, GiDirtyRegion3d, GiEmissiveProxy3d,
        GpuParticleTrail3d, HeroCloudVolume3d, HullProfile3d, InkCreaseSettings3d,
        Lightmap3dSource, MotionVectors3d, OccludedSilhouette3d, OutlineSettings3d,
        PainterlySettings3d, ParticleInteractions3d, RenderDebugView3d, River3d, ShadowMobility3d,
        ShallowWaterDomain3d, ShallowWaterSource3d, SkinnedMultiMesh3d, SscsSettings, SsilSettings,
        SurfaceAccumulation3d, SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d,
        SurfaceAccumulationWarmSource3d, TacticalCutawayReceiver3d, TacticalCutawaySettings3d,
        TemporalJitter3d, Terrain3dSource, VolumetricClouds3d, VolumetricFog3d,
        VolumetricGodrays3d, Water3d, WaterExclusion3d, WaterFloater3d, WaterLensSettings3d,
        WaterWakeField3d, Waterfall3d, WorldInteractor3d,
    },
    render2d::sprite_render::SpriteRenderPlugin,
    render3d::{LodSettings3d, ShadowLodPolicy},
    scene::{
        authoring::{SceneComponent, SceneDocument, SceneEntity, builtin_component_schemas},
        cook::cook_scene,
    },
    ui::{Ui, UiSurfaceMode},
};
use nara_core::Mat4;
use nara_test_support::nara_cook::{
    delivery::cook_project, process::ProjectTrust, schema::builtin_subsystem_schemas,
};
use nara_test_support::nara_editor_core::{
    AggregateState, EditorCommand, EditorDocument, EditorRegistry, EditorSession, InspectorModel,
    InspectorPatch,
};
use nara_test_support::nara_manifest::ProjectManifest;

mod render_and_gameplay;
mod retired_spatial;
mod unified_spatial;

const SCENE: &str = "ab700000-6231-7000-8000-000000000001";
const LEFT: &str = "ab700000-6231-7000-8000-000000000002";
const RIGHT: &str = "ab700000-6231-7000-8000-000000000003";
const PANEL: &str = "ab700000-6231-7000-8000-000000000004";
const MUSIC: &str = "ab700000-6231-7000-8000-000000000005";
const MESH: &str = "ab700000-6231-7000-8000-000000000006";

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    app.add_plugins((
        RenderPlugin::default(),
        nara::render_core::image::ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    register_render_data_schemas(&mut app).unwrap();
    register_render_data_3d_schemas(&mut app).unwrap();
    app
}

fn registry() -> EditorRegistry {
    EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap()
}

fn new_schemas() -> Vec<ComponentSchema> {
    let mut schemas = builtin_subsystem_schemas().unwrap();
    schemas.push(Tags::type_schema().unwrap());
    schemas
}

#[test]
fn every_builtin_has_a_unique_catalog_entry_and_matching_postcard_default() {
    fn check_schema<T: Schema>(
        catalog: &ComponentSchemaCatalog,
        runtime: &ComponentSchemaCatalog,
    ) -> ComponentSchema {
        let direct = T::type_schema().unwrap();
        let normalized = ComponentSchemaCatalog::from_components([direct.clone()]).unwrap();
        let schema = &normalized.components()[0];
        let installed = |catalog: &ComponentSchemaCatalog| {
            catalog
                .components()
                .iter()
                .find(|entry| entry.id() == schema.id())
                .cloned()
        };
        assert_eq!(installed(catalog).as_ref(), Some(schema), "{}", schema.id());
        assert_eq!(installed(runtime).as_ref(), Some(schema), "{}", schema.id());
        assert!(schema.supports_postcard(), "{}", schema.id());
        let hash = schema.postcard_schema_hash();
        assert_eq!(hash, direct.postcard_schema_hash());
        assert_eq!(hash, SchemaHash::from_hex(&hash.to_hex()).unwrap());
        assert_ne!(hash.as_bytes(), &[0; 32]);
        schema.clone()
    }

    fn check_postcard<T: Schema>(schema: &ComponentSchema, native: T) -> ComponentValue {
        let value = native.encode_component().unwrap();
        let bytes = native.encode_postcard().unwrap();
        assert_eq!(
            schema.encode_postcard_value(&value).unwrap(),
            bytes,
            "{}",
            schema.id()
        );
        assert_eq!(
            T::decode_postcard(&bytes)
                .unwrap()
                .encode_component()
                .unwrap(),
            value
        );
        value
    }

    fn check_default<T: Default + Schema>(
        catalog: &ComponentSchemaCatalog,
        runtime: &ComponentSchemaCatalog,
    ) {
        let schema = check_schema::<T>(catalog, runtime);
        let value = check_postcard(&schema, T::default());
        assert_eq!(
            schema.authoring_initial_value(),
            Some(&value),
            "{}",
            schema.id()
        );
    }

    let app = app();
    let runtime = component_registry(app.world()).unwrap();
    let catalog = ComponentSchemaCatalog::from_components(new_schemas()).unwrap();
    check_postcard(
        &check_schema::<ShadowMobility3d>(&catalog, runtime),
        ShadowMobility3d::AnchoredDisplacement {
            max_displacement: 0.28,
        },
    );
    let ids: BTreeSet<_> = catalog
        .components()
        .iter()
        .map(|schema| schema.id().as_str())
        .collect();
    macro_rules! check_components {
        ($($component:ty),+ $(,)?) => {{
            $(check_default::<$component>(&catalog, runtime);)+
            assert_eq!(ids, BTreeSet::from([
                $(<$component>::COMPONENT_ID,)+
                RenderDebugView3d::COMPONENT_ID,
                Mesh2dSource::COMPONENT_ID,
                MultiMesh3d::COMPONENT_ID,
                AudioClipSource::COMPONENT_ID,
                SpringCollider3d::COMPONENT_ID,
                VehicleWheelState3d::COMPONENT_ID,
                RenderDebugView3d::COMPONENT_ID,
            ]));
        }};
    }
    check_components!(
        RenderLayers,
        CanvasGroup2d,
        ClipMask2d,
        BackBufferCopy2d,
        BackBufferSprite2d,
        SpriteMask2d,
        SpriteMaskReceiver2d,
        MultiMesh2d,
        AreaLight3d,
        LightCookie3d,
        ReflectionCapture3d,
        MaterialInstanceData3d,
        MaterialParameterOverrides,
        DetailLayer3d,
        NotShadowCaster,
        NotShadowReceiver,
        ShadowMobility3d,
        SkinnedMultiMesh3d,
        Unlit2d,
        Pickable2d,
        Pickable3d,
        DirectionalLight2d,
        PointLight2d,
        SpotLight2d,
        Lighting2d,
        Gi2dSettings,
        SdfShape2d,
        SplineTerrain2d,
        LightOccluder2d,
        LightInfluence2d,
        LightReceiver2d,
        LightOccluderOptions2d,
        LocalLightOptics2d,
        LightSurface2d,
        Emissive2d,
        LightingRaster2d,
        LightTransmittance2d,
        TilemapOccluderSource2d,
        ParallaxLayer2d,
        Trail2d,
        CameraConfiner,
        CameraFraming,
        CameraFollow,
        CameraShake,
        CameraBrain,
        VirtualCamera,
        AtmosphereVolume,
        AtmosphereSettings,
        ParticleEmitter2d,
        GpuParticleEmitter2d,
        Skeleton2d,
        Bone2d,
        MeshSkin2d,
        LodGroup3d,
        LodSettings3d,
        CameraOcclusionFade3d,
        TacticalCutawaySettings3d,
        TacticalCutawayReceiver3d,
        Outline3d,
        OccludedSilhouette3d,
        ProceduralSky,
        GtaoSettings,
        HdrSettings,
        SharpenSettings,
        BloomSettings,
        VignetteSettings,
        ScreenFadeSettings,
        FxaaSettings,
        ColorGradingSettings,
        LensDistortionSettings,
        ChromaticAberrationSettings,
        FilmGrainSettings,
        OutlineSettings3d,
        MotionVectors3d,
        TemporalJitter3d,
        DepthOfFieldSettings,
        MotionBlurSettings,
        SsrSettings,
        TaaSettings,
        TemporalUpscaler,
        PainterlySettings3d,
        InkCreaseSettings3d,
        VolumetricFog3d,
        FogVolume3d,
        EnvironmentSettings3d,
        FlyCamera3d,
        OrbitCamera3d,
        SpringArm3d,
        WorldUi3d,
        AtmosphericSky3d,
        DayNightCycle3d,
        AutoExposure3d,
        GpuParticleEmitter3d,
        GpuParticleTrail3d,
        ParticleInteractions3d,
        Water3d,
        WaterExclusion3d,
        WaterLensSettings3d,
        WaterWakeField3d,
        HullProfile3d,
        ShallowWaterDomain3d,
        ShallowWaterSource3d,
        Waterfall3d,
        River3d,
        SurfaceAccumulation3d,
        SurfaceAccumulationOverrides3d,
        SurfaceAccumulationShelter3d,
        SurfaceAccumulationWarmSource3d,
        VolumetricClouds3d,
        CloudWeatherMap3d,
        HeroCloudVolume3d,
        VolumetricGodrays3d,
        WorldInteractor3d,
        WaterFloater3d,
        Terrain3dSource,
        FoliageField3dSource,
        BiomeScatter3d,
        TelephotoRig,
        CameraLens,
        TwoBoneIk3d,
        LookAtIk3d,
        BoneSocket,
        FabrikIk3d,
        SpringBone3d,
        MotionWarp3d,
        HitReaction3d,
        NodeConstraint3d,
        AnimationRetargetMap,
        AudioOcclusionProbe3d,
        Lightmap3dSource,
        LightmapAtlas3d,
        IrradianceProbe3d,
        SsilSettings,
        SscsSettings,
        DdgiVolume3d,
        GiDirtyRegion3d,
        GiEmissiveProxy3d,
        AmbientCubeGrid3d,
        AudioStreamPlayer,
        AudioOcclusion,
        AudioOcclusion3d,
        PhysicsArea2d,
        OneWayCollider2d,
        CollisionGroups2d,
        PhysicsMaterial,
        Damping2d,
        GravityScale2d,
        LockedAxes2d,
        Ccd2d,
        Sensor2d,
        Dominance2d,
        MassProperties2d,
        Velocity2d,
        RigidBody2d,
        PhysicsArea3d,
        CollisionGroups3d,
        Damping3d,
        GravityScale3d,
        LockedAxes3d,
        Ccd3d,
        Dominance3d,
        MassProperties3d,
        Velocity3d,
        RaycastVehicle3d,
        VehicleWheel3d,
        VehicleInput3d,
        Tags,
    );
    assert_eq!(ids.len(), 173);
    check_postcard(
        &check_schema::<RenderDebugView3d>(&catalog, runtime),
        RenderDebugView3d::default(),
    );

    let scene_schemas = builtin_component_schemas().unwrap();
    for schema in catalog.components().iter().chain(&scene_schemas) {
        assert_eq!(schema.version().0, 1, "{}", schema.id());
    }
    let scene_schema = |id| {
        scene_schemas
            .iter()
            .find(|schema| schema.id().as_str() == id)
    };
    assert!(scene_schema("nara.Mesh3dSource").is_none());
    assert!(scene_schema("nara.StandardMaterialSource").is_none());
    let product = AssetProductRef::primary(MESH.parse().unwrap());
    check_postcard(
        &check_schema::<DetailLayer3d>(&catalog, runtime),
        DetailLayer3d {
            detail_uv_scale: 2.0,
            detail_normal_strength: 0.25,
            triplanar_scale: 3.0,
            albedo: Some(product.into()),
            ..Default::default()
        },
    );
    check_postcard(
        scene_schema(Mesh3d::COMPONENT_ID).unwrap(),
        Mesh3d::product(product),
    );
    check_postcard(
        scene_schema(StandardMaterial::COMPONENT_ID).unwrap(),
        StandardMaterial::product(product),
    );
    assert!(StandardMaterial::default().encode_postcard().is_err());

    let multi = check_schema::<MultiMesh3d>(&catalog, runtime);
    assert!(multi.authoring_initial_value().is_none());
    let mut native = MultiMesh3d::new(product, Default::default());
    native.material = Some(product.into());
    check_postcard(&multi, native);

    let collider = check_schema::<SpringCollider3d>(&catalog, runtime);
    assert!(collider.authoring_initial_value().is_none());
    check_postcard(
        &collider,
        SpringCollider3d::Sphere {
            offset: Vec3::X,
            radius: 0.5,
        },
    );

    let mesh = check_schema::<Mesh2dSource>(&catalog, runtime);
    assert!(mesh.authoring_initial_value().is_none());
    check_postcard(
        &mesh,
        Mesh2dSource {
            mesh: AssetProductRef::primary(MESH.parse().unwrap()),
            texture: None,
            tint: Color::WHITE,
            alpha_mode: AlphaMode::default(),
            z_order: 0.0,
        },
    );

    let wheel_state = check_schema::<VehicleWheelState3d>(&catalog, runtime);
    assert!(wheel_state.authoring_initial_value().is_none());
    let inspect = BTreeSet::from([ComponentCapability::Inspect]);
    assert_eq!(wheel_state.capabilities, inspect);
    assert_eq!(wheel_state.fields().len(), 6);
    for field in wheel_state.fields() {
        assert_eq!(field.capabilities, inspect, "{}", field.path());
    }
    check_postcard(&wheel_state, VehicleWheelState3d::default());

    let debug_view = check_schema::<RenderDebugView3d>(&catalog, runtime);
    assert!(debug_view.authoring_initial_value().is_none());
    check_postcard(&debug_view, RenderDebugView3d::default());

    let audio_clip = check_schema::<AudioClipSource>(&catalog, runtime);
    assert!(audio_clip.authoring_initial_value().is_none());
    check_postcard(
        &audio_clip,
        AudioClipSource {
            clip: MUSIC.parse().unwrap(),
            bus: AudioBusId::SFX.as_str().to_owned(),
            volume: 0.75,
            looping: true,
            autoplay: false,
            spatial: true,
        },
    );
}

#[test]
fn wave98a_companions_round_trip_ron_postcard_prefab_overrides_and_cook_references() {
    use nara::{
        reflect::SchemaValue,
        scene::{
            SceneAsset,
            authoring::{
                PrefabInstance,
                prefab::{PrefabOverridePath, encode_override_value},
            },
            cook::cook_prefab,
            cooked::{CookedPrefab, CookedScene},
        },
    };

    let image_source = MESH.parse().unwrap();
    let image = |name| AssetProductRef::named(image_source, name).unwrap();
    let [cookie, normal, specular, mask, replacement] =
        ["cookie", "normal", "specular", "mask", "replacement"].map(image);
    let mut row = SceneEntity::new(RIGHT.parse().unwrap(), "Lighting companions");
    row.set(&LightInfluence2d {
        light_mask: 0x8000_0001,
        shadow_cull_mask: 0x4000_0002,
        z_range: Some(LightZRange2d {
            min: -4.0,
            max: 9.0,
        }),
        blend_mode: LightBlendMode2d::Subtract,
        mix_weight: 0.75,
        order: -3,
        mask_channel: LightMaskChannel2d::G,
    })
    .unwrap();
    row.set(&LightReceiver2d {
        light_mask: 0x8000_0001,
        receives_shadows: false,
        height: 3.0,
    })
    .unwrap();
    row.set(&LightOccluderOptions2d {
        occluder_mask: 0x4000_0002,
        self_shadow: SelfShadow2d::Cast,
        trim_scale: 0.875,
        top: Some(8.0),
    })
    .unwrap();
    row.set(&LocalLightOptics2d {
        height: Some(12.0),
        falloff_exponent: 3.5,
        cookie: Some(cookie.into()),
        cookie_uv_scale: Vec2::new(-2.0, 0.5),
        cookie_uv_offset: Vec2::new(0.25, -0.125),
    })
    .unwrap();
    row.set(&LightSurface2d {
        normal_map: Some(normal.into()),
        normal_scale: 0.625,
        specular: Color::rgb(1.5, 0.5, 0.25),
        roughness: 0.125,
        specular_roughness_map: Some(specular.into()),
        mask_map: Some(mask.into()),
    })
    .unwrap();
    row.set(&Emissive2d {
        color: Color::rgba(0.25, 2.0, 4.0, 0.5),
        intensity: 5.0,
        mask_channel: LightMaskChannel2d::A,
        gi_strength: 0.5,
    })
    .unwrap();
    row.set(&LightingRaster2d {
        snap: LightingSnap2d::WorldTexel {
            size: 2.0,
            origin: Vec2::new(-8.0, 16.0),
        },
        msaa: Msaa2d::X4,
    })
    .unwrap();
    row.set(&LightTransmittance2d {
        opacity: 0.625,
        tint: Color::rgb(0.125, 0.5, 0.875),
        reference_thickness: 3.0,
    })
    .unwrap();

    fn check_postcard<T: Schema>(row: &SceneEntity) {
        let native = row.typed::<T>().unwrap().unwrap();
        let schema = T::type_schema().unwrap();
        assert_eq!(
            &schema
                .with_defaults(ComponentValue::Map(Default::default()))
                .unwrap(),
            schema.authoring_initial_value().unwrap()
        );
        let value = native.encode_component().unwrap();
        let bytes = native.encode_postcard().unwrap();
        let mut native_references = Vec::new();
        native
            .visit_postcard_references(&mut |reference| native_references.push(reference))
            .unwrap();
        let mut dynamic_references = Vec::new();
        assert_eq!(
            schema
                .encode_postcard_value_with_references(&value, |reference| {
                    dynamic_references.push(reference);
                })
                .unwrap(),
            bytes,
            "{}",
            T::COMPONENT_ID
        );
        assert_eq!(dynamic_references, native_references);
        assert_eq!(
            T::decode_postcard(&bytes)
                .unwrap()
                .encode_component()
                .unwrap(),
            value
        );
    }

    let catalog = ComponentSchemaCatalog::from_components(new_schemas()).unwrap();
    let prefab_id = PANEL.parse().unwrap();
    let mut prefab = SceneDocument::new(PANEL.parse().unwrap());
    prefab.entities.push(row.clone());
    let ron = prefab
        .to_ron_for_path(Path::new("lighting.prefab.ron"), catalog.components())
        .unwrap();
    let prefab = SceneDocument::parse_with(&ron, catalog.components()).unwrap();
    assert_eq!(prefab.entities.as_slice(), std::slice::from_ref(&row));
    let original = cook_prefab(prefab_id, &prefab, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected nested prefab")
    })
    .unwrap();
    let original_dependencies = BTreeSet::from([cookie, normal, specular, mask]);
    assert_eq!(
        original
            .asset_dependencies
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        original_dependencies
    );
    assert_eq!(
        CookedPrefab::parse(&original.bytes)
            .unwrap()
            .asset_dependencies(),
        original.asset_dependencies
    );

    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut instance = PrefabInstance::new(prefab_id);
    for (component, field, value) in [
        (
            LightInfluence2d::COMPONENT_ID,
            "z_range.min",
            (-2.0_f32).encode().unwrap(),
        ),
        (
            LightInfluence2d::COMPONENT_ID,
            "blend_mode",
            LightBlendMode2d::Mix.encode().unwrap(),
        ),
        (
            LightReceiver2d::COMPONENT_ID,
            "height",
            4.0_f32.encode().unwrap(),
        ),
        (
            LightOccluderOptions2d::COMPONENT_ID,
            "self_shadow",
            SelfShadow2d::ExcludeOwner.encode().unwrap(),
        ),
        (
            LocalLightOptics2d::COMPONENT_ID,
            "cookie",
            replacement.encode().unwrap(),
        ),
        (
            LightSurface2d::COMPONENT_ID,
            "mask_map",
            replacement.encode().unwrap(),
        ),
        (
            Emissive2d::COMPONENT_ID,
            "gi_strength",
            2.0_f32.encode().unwrap(),
        ),
        (
            LightingRaster2d::COMPONENT_ID,
            "snap#WorldTexel.size",
            4.0_f32.encode().unwrap(),
        ),
        (
            LightTransmittance2d::COMPONENT_ID,
            "opacity",
            0.5_f32.encode().unwrap(),
        ),
    ] {
        let component = ComponentTypeId::new(component);
        let field: ComponentFieldPath = field.parse().unwrap();
        let path = PrefabOverridePath::new(Vec::new(), component.clone(), field.clone()).unwrap();
        let raw = encode_override_value(&path, &value, &catalog, &scene.assets).unwrap();
        instance.overrides.insert(path.canonical_key(&catalog), raw);
        let SceneComponent::Known { value: current, .. } =
            row.components.get_mut(&component).unwrap()
        else {
            panic!("expected known companion");
        };
        *current.get_path_mut(&field).unwrap() = value;
    }
    row.set(&TilemapOccluderSource2d::default()).unwrap();
    let marker = ComponentTypeId::new(TilemapOccluderSource2d::COMPONENT_ID);
    instance
        .added_components
        .insert(marker.clone(), row.components[&marker].clone());
    let mut mount = SceneEntity::new(LEFT.parse().unwrap(), "Companion overrides");
    mount.prefab = Some(instance);
    scene.entities.push(mount);
    let ron = scene.to_ron_with(catalog.components()).unwrap();
    let parsed = SceneDocument::parse_with(&ron, catalog.components()).unwrap();
    assert_eq!(parsed, scene);
    let output = cook_scene(&parsed, &catalog, |id| {
        assert_eq!(id, prefab_id);
        Ok::<_, &str>(prefab.clone())
    })
    .unwrap();
    assert_eq!(output.prefab_dependencies, [prefab_id]);
    assert!(output.deferred_asset_dependencies.is_empty());
    assert_eq!(
        output
            .asset_dependencies
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([normal, specular, replacement])
    );
    let cooked = CookedScene::parse(&output.bytes).unwrap();
    cooked.validate_component_schemas(&catalog).unwrap();
    assert_eq!(cooked.asset_dependencies(), output.asset_dependencies);
    let source = RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        MemoryAssetSource::new(),
        output
            .asset_dependencies
            .into_iter()
            .map(|product| (product, NpakEntryKind::Image)),
    );
    let asset = SceneAsset::from_cooked(output.bytes).unwrap();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).unwrap();
    register_render_data_schemas(&mut app).unwrap();
    register_render_data_3d_schemas(&mut app).unwrap();
    app.world()
        .resource::<SceneRegistry>()
        .validate_asset(SCENE.parse().unwrap(), &asset, &source, |prepared| {
            assert_eq!(prepared.rows().len(), 1);
            let decoded = prepared.rows().next().unwrap();
            assert_eq!(decoded.id(), LEFT.parse().unwrap());
            macro_rules! check_companions {
                ($($component:ty),+ $(,)?) => {$(
                    check_postcard::<$component>(&row);
                    assert_eq!(decoded.get::<$component>(), row.typed::<$component>().unwrap().as_ref());
                )+};
            }
            check_companions!(
                LightInfluence2d, LightReceiver2d, LightOccluderOptions2d, LocalLightOptics2d,
                LightSurface2d, Emissive2d, LightingRaster2d, LightTransmittance2d,
                TilemapOccluderSource2d,
            );
            Ok(())
        })
        .unwrap();
}

fn project(root: &Path) -> std::path::PathBuf {
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(root.join("nara.toml"), format!("[project]\nname = 'Built-in schemas'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n")).unwrap();
    write_source(&assets, "example.scene.ron", SCENE, "nara.scene", []);
    assets
}

fn write_source(assets: &Path, filename: &str, id: &str, importer: &str, bytes: impl AsRef<[u8]>) {
    fs::write(assets.join(filename), bytes).unwrap();
    fs::write(
        assets.join(format!("{filename}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn cooked_source(root: &Path) -> RuntimeAssetSource {
    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let bytes = archive
        .read_product_kind(
            AssetProductRef::primary(SCENE.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    assert_eq!(&bytes[..4], b"NSCN");
    RuntimeAssetSource::from_npak_archive(Arc::new(archive))
}

fn spawn_scene(app: &mut App, source: RuntimeAssetSource) -> SceneInstanceId {
    app.set_asset_source(source).unwrap();
    switch_scene_sync(app.world_mut().unwrap(), SCENE.parse().unwrap()).unwrap()
}

fn entity(app: &App, instance: SceneInstanceId, id: &str) -> Entity {
    app.world()
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()[&id.parse().unwrap()]
}

#[test]
fn authored_catalog_cooks_and_attaches_runtime_state_before_the_first_update() {
    let temp = tempfile::tempdir().unwrap();
    let assets = project(temp.path());
    write_source(
        &assets,
        "status.fret",
        PANEL,
        "nara.fret",
        r#"@fret(1)

export component Status() {
    frame(key: "lamp", w: 12px, h: 12px)
}"#,
    );
    write_source(&assets, "music.ogg", MUSIC, "nara.audio", TONE_OGG);

    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    let mut row = SceneEntity::new(LEFT.parse().unwrap(), "Authored subsystems");
    for schema in new_schemas() {
        if let Some(initial) = schema.authoring_initial_value() {
            row.components.insert(
                schema.id().clone(),
                SceneComponent::known(schema.version(), initial.clone()),
            );
        }
    }
    let panel = WorldUi3d::from_document(
        AssetProductRef::primary(PANEL.parse().unwrap()),
        Vec2::new(2.0, 1.0),
        WorldUiResolution {
            width: 192,
            height: 96,
        },
    )
    .with_template("Status");
    let audio = AudioStreamPlayer {
        volume: 0.25,
        paused: true,
        ..AudioStreamPlayer::new(MUSIC.parse().unwrap())
    };
    let trail = Trail2d {
        lifetime: 1.25,
        ..Default::default()
    };
    let particles = ParticleEmitter2d::new(ParticleEmitterConfig {
        burst: 2,
        ..Default::default()
    })
    .unwrap();
    row.set(&panel).unwrap();
    row.set(&audio).unwrap();
    row.set(&trail).unwrap();
    row.set(&particles).unwrap();
    document.entities.push(row);
    let registry = registry();
    let ron = document
        .to_ron_with(registry.catalog().components())
        .unwrap();
    fs::write(assets.join("example.scene.ron"), ron).unwrap();

    let mut app = app();
    let instance = spawn_scene(&mut app, cooked_source(temp.path()));
    let root = entity(&app, instance, LEFT);
    let world = app.world();
    assert_eq!(world.get::<Trail2d>(root), Some(&trail));
    assert_eq!(world.get::<Trail2dState>(root).unwrap().point_count(), 0);
    assert_eq!(world.get::<ParticleEmitter2d>(root), Some(&particles));
    assert_eq!(
        world
            .get::<ParticleEmitterState2d>(root)
            .unwrap()
            .particle_count(),
        0
    );
    assert!(world.get::<CameraTracking>(root).is_some());
    assert!(world.get::<CameraShakeState>(root).is_some());
    assert!(world.get::<OrbitCameraState3d>(root).is_some());
    assert!(world.get::<SpringArmState3d>(root).is_some());
    assert!(world.get::<LodState>(root).is_some());
    assert_eq!(world.get::<WorldUi3d>(root), Some(&panel));
    assert!(world.get::<WorldUiMount>(root).is_some());
    assert_eq!(
        world.get::<AudioStreamPlayer>(root).unwrap().clip,
        audio.clip
    );
    assert_eq!(
        world.get::<AudioStreamPlayback>(root).unwrap().state(),
        PlaybackState::Idle
    );
    assert!(world.get::<Transform>(root).is_some());

    let tick = FixedTime::DEFAULT_TIMESTEP;
    app.step_fixed(tick).unwrap();
    assert_eq!(
        app.world()
            .get::<ParticleEmitterState2d>(root)
            .unwrap()
            .particle_count(),
        2
    );
    let mut playback = app
        .world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayback>(root)
        .unwrap();
    playback.stop();
    app.step_fixed(tick).unwrap();
    assert_eq!(
        app.world()
            .get::<AudioStreamPlayback>(root)
            .unwrap()
            .state(),
        PlaybackState::Stopped
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayback>(root)
        .unwrap()
        .play();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(tick).unwrap();
        let world = app.world();
        let ui = world.non_send::<Ui>();
        let playback = world.get::<AudioStreamPlayback>(root).unwrap();
        assert!(playback.error().is_none(), "{:?}", playback.error());
        assert!(
            ui.world_ui_mount_error(root).is_none(),
            "{:?}",
            ui.world_ui_mount_error(root)
        );
        if let Some(id) = ui.world_ui_id(root)
            && playback.state() == PlaybackState::Paused
        {
            assert!(
                matches!(ui.surface_mode(id), Some(UiSurfaceMode::WorldSpace3d { size_meters, resolution, .. })
                if size_meters == panel.size_meters && resolution == Extent2d::new(192, 96).unwrap())
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "world UI or audio clip did not hydrate"
        );
        std::thread::yield_now();
    }
}

#[test]
fn vehicle_and_audio_occlusion_settings_round_trip_through_cook() {
    let temp = tempfile::tempdir().unwrap();
    let assets = project(temp.path());
    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    let mut chassis = SceneEntity::new(LEFT.parse().unwrap(), "Chassis");
    let mut wheel = SceneEntity::new(RIGHT.parse().unwrap(), "Wheel");
    wheel.parent = Some(chassis.id);
    let occlusion = AudioOcclusion3d {
        occluded_cutoff_hz: 750.0,
        clear_cutoff_hz: 14_000.0,
        max_gain_attenuation_db: 11.0,
        smoothing_speed: 7.0,
        occlusion_factor: 0.0,
    };
    let vehicle = RaycastVehicle3d {
        max_steering_angle: 0.4,
        anti_roll_stiffness: 4_500.0,
        ..Default::default()
    };
    let input = VehicleInput3d {
        throttle: 0.75,
        steering: -0.25,
        brake: 0.5,
        handbrake: 0.125,
    };
    let suspension = VehicleWheel3d {
        mount: Vec3::new(1.1, 0.2, -1.25),
        axle: 2,
        steerable: true,
        radius: 0.37,
        drive_force: 6_000.0,
        ..Default::default()
    };
    chassis.set(&occlusion).unwrap();
    chassis.set(&vehicle).unwrap();
    chassis.set(&input).unwrap();
    wheel.set(&suspension).unwrap();
    document.entities.extend([chassis, wheel]);
    let registry = registry();
    let ron = document
        .to_ron_with(registry.catalog().components())
        .unwrap();
    fs::write(assets.join("example.scene.ron"), ron).unwrap();

    let mut app = app();
    let instance = spawn_scene(&mut app, cooked_source(temp.path()));
    let chassis = entity(&app, instance, LEFT);
    let wheel = entity(&app, instance, RIGHT);
    let world = app.world();
    assert_eq!(world.get::<AudioOcclusion3d>(chassis), Some(&occlusion));
    assert_eq!(world.get::<RaycastVehicle3d>(chassis), Some(&vehicle));
    assert_eq!(world.get::<VehicleInput3d>(chassis), Some(&input));
    assert_eq!(world.get::<VehicleWheel3d>(wheel), Some(&suspension));
    assert_eq!(world.get::<ChildOf>(wheel).unwrap().parent(), chassis);
    assert_eq!(
        world.get::<VehicleWheelState3d>(wheel),
        Some(&VehicleWheelState3d::default())
    );
}

#[test]
fn authored_gameplay_schemas_round_trip_through_cook() {
    let temp = tempfile::tempdir().unwrap();
    let assets = project(temp.path());
    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    let mut rig = SceneEntity::new(LEFT.parse().unwrap(), "Rig");
    let mut tip = SceneEntity::new(RIGHT.parse().unwrap(), "Tip");
    tip.parent = Some(rig.id);
    let fabrik = FabrikIk3d {
        joints: vec![rig.id.into(), tip.id.into()],
        target_entity: Some(tip.id.into()),
        pole: Some(IkPole3d::WorldPosition(Vec3::Y)),
        swing_limits: vec![Some(0.5)],
        ..Default::default()
    };
    let spring = SpringBone3d {
        joints: fabrik.joints.clone(),
        colliders: vec![tip.id.into()],
        stiffness: 20.0,
        ..Default::default()
    };
    let collider = SpringCollider3d::Capsule {
        start: Vec3::ZERO,
        end: Vec3::Y,
        radius: 0.25,
    };
    let retarget = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::humanoid(HumanoidBone::Hips, "pelvis", "hips").with_twist(
                RetargetTwist {
                    axis: Vec3::Y,
                    weight: 0.25,
                },
            ),
        ],
        mask: Some(vec!["hips".into()]),
        root_motion: RetargetRootMotion::Joint {
            target: "hips".into(),
            source_hip_height: Some(1.75),
            target_hip_height: None,
        },
    };
    let probe = AudioOcclusionProbe3d {
        spread_radius: 0.25,
        collision_mask: nara::physics3d::CollisionLayerMask(0x8000_0001),
        ignore_listener_body: false,
        ..Default::default()
    };
    rig.set(&fabrik).unwrap();
    rig.set(&spring).unwrap();
    rig.set(&retarget).unwrap();
    tip.set(&collider).unwrap();
    tip.set(&probe).unwrap();
    document.entities.extend([rig, tip]);
    let registry = registry();
    let ron = document
        .to_ron_with(registry.catalog().components())
        .unwrap();
    fs::write(assets.join("example.scene.ron"), ron).unwrap();

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        PosePostProcessPlugin,
        AnimationRetargetPlugin,
        AudioPlugin::mock(),
    ))
    .unwrap();
    let instance = spawn_scene(&mut app, cooked_source(temp.path()));
    let rig = entity(&app, instance, LEFT);
    let tip = entity(&app, instance, RIGHT);
    let world = app.world();
    assert_eq!(world.get::<FabrikIk3d>(rig), Some(&fabrik));
    assert_eq!(world.get::<SpringBone3d>(rig), Some(&spring));
    assert_eq!(world.get::<SpringCollider3d>(tip), Some(&collider));
    assert_eq!(world.get::<AnimationRetargetMap>(rig), Some(&retarget));
    assert_eq!(world.get::<AudioOcclusionProbe3d>(tip), Some(&probe));
}

#[test]
fn inspector_patches_mixed_masks_and_tags_through_undo_save_cook_and_load() {
    let temp = tempfile::tempdir().unwrap();
    let assets = project(temp.path());
    let path = assets.join("example.scene.ron");
    let registry = registry();
    let mut source = SceneDocument::new(SCENE.parse().unwrap());
    for (id, layer, group, filter, tag) in [
        (LEFT, 63, 31, 0b0100, "left"),
        (RIGHT, 62, 30, 0b1000, "right"),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), tag);
        row.set(&RenderLayers::from_bits((1 << layer) | 1)).unwrap();
        row.set(&CollisionGroups2d::new((1 << group) | 1, filter))
            .unwrap();
        row.set(&CollisionGroups3d::new((1 << group) | 1, filter))
            .unwrap();
        row.set(&Tags::single(tag).with_tag("retired")).unwrap();
        source.entities.push(row);
    }
    let ron = source.to_ron_with(registry.catalog().components()).unwrap();
    fs::write(&path, ron).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::open_with(&path, registry.catalog().components()).unwrap(),
        registry,
    );
    let baseline = session.document().scene().clone();
    session
        .selection_mut()
        .replace([LEFT.parse().unwrap(), RIGHT.parse().unwrap()]);
    let model = InspectorModel::for_session(&session);
    let manifest = ProjectManifest::parse_toml("[project]\nname = 'Layers'\nversion = '0.1.0'\n[bitmasks.render_layers]\n63 = 'Backdrop'\n[bitmasks.collision_layers]\n31 = 'Actors'\n").unwrap();
    let mask = || {
        InspectorPatch::Bitmask(BitmaskPatch {
            set: 0b10,
            clear: 1,
        })
    };
    let mut edits = Vec::new();
    for (id, name, label) in [
        (RenderLayers::COMPONENT_ID, None, Some((63, "Backdrop"))),
        (
            CollisionGroups2d::COMPONENT_ID,
            Some("memberships"),
            Some((31, "Actors")),
        ),
        (
            CollisionGroups3d::COMPONENT_ID,
            Some("memberships"),
            Some((31, "Actors")),
        ),
        (Tags::COMPONENT_ID, None, None),
    ] {
        let id = ComponentTypeId::new(id);
        let field_path = name
            .map(|name| name.parse().unwrap())
            .unwrap_or_else(ComponentFieldPath::empty);
        let field = model
            .components
            .iter()
            .find(|component| component.id == id)
            .unwrap()
            .fields
            .iter()
            .find(|field| field.schema.path() == &field_path)
            .unwrap();
        assert_eq!(field.state.aggregate, AggregateState::Mixed);
        assert_eq!(
            field.bitmask_labels(&manifest).unwrap().collect::<Vec<_>>(),
            label.into_iter().collect::<Vec<_>>()
        );
        let patch = if id.as_str() == Tags::COMPONENT_ID {
            InspectorPatch::Set(SetPatch {
                add: vec![ComponentValue::String("selected".into())],
                remove: vec![ComponentValue::String("retired".into())],
            })
        } else {
            mask()
        };
        edits.push(model.patch_field(&id, &field_path, patch).unwrap());
    }
    let invalid = model
        .patch_field(
            &ComponentTypeId::new(CollisionGroups2d::COMPONENT_ID),
            &"memberships".parse().unwrap(),
            InspectorPatch::Bitmask(BitmaskPatch {
                set: 1 << 32,
                clear: 0,
            }),
        )
        .unwrap();
    assert!(
        session
            .apply(EditorCommand::Batch(vec![edits[0].clone(), invalid]))
            .is_err()
    );
    assert_eq!(session.document().scene(), &baseline);
    assert!(!session.undo().unwrap());

    assert!(session.apply(EditorCommand::Batch(edits)).unwrap());
    let edited = session.document().scene().clone();
    assert_ne!(edited, baseline);
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &baseline);
    assert!(!session.undo().unwrap());
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), &edited);
    session.save().unwrap();
    assert_eq!(
        SceneDocument::parse_with(
            &fs::read_to_string(path).unwrap(),
            session.registry().catalog().components()
        )
        .unwrap(),
        edited
    );

    let mut app = app();
    let instance = spawn_scene(&mut app, cooked_source(temp.path()));
    for (id, layer, group, filter, tag) in [
        (LEFT, 63, 31, 0b0100, "left"),
        (RIGHT, 62, 30, 0b1000, "right"),
    ] {
        let root = entity(&app, instance, id);
        let world = app.world();
        assert_eq!(
            world.get::<RenderLayers>(root).unwrap().bits(),
            (1 << layer) | 2
        );
        assert_eq!(
            world.get::<CollisionGroups2d>(root),
            Some(&CollisionGroups2d::new((1 << group) | 2, filter))
        );
        assert_eq!(
            world.get::<CollisionGroups3d>(root),
            Some(&CollisionGroups3d::new((1 << group) | 2, filter))
        );
        assert_eq!(
            world.get::<Tags>(root),
            Some(&Tags::single(tag).with_tag("selected"))
        );
    }
}

#[test]
fn inspector_and_cook_reject_values_outside_physics_and_audio_ranges() {
    let registry = registry();
    for (component, field, invalid) in [
        (Damping2d::COMPONENT_ID, "linear", -0.1),
        (Damping3d::COMPONENT_ID, "angular", -0.1),
        (PhysicsMaterial::COMPONENT_ID, "friction", -0.1),
        (PhysicsMaterial::COMPONENT_ID, "restitution", -0.1),
        (AudioStreamPlayer::COMPONENT_ID, "volume", -0.1),
        (AudioStreamPlayer::COMPONENT_ID, "volume", 2.01),
        (AudioStreamPlayer::COMPONENT_ID, "pitch", 0.24),
        (AudioStreamPlayer::COMPONENT_ID, "pitch", 4.01),
    ] {
        let id = ComponentTypeId::new(component);
        let schema = registry.schema(&id).unwrap();
        let value = ComponentValue::f64(invalid).unwrap();
        reject_authored_value(&registry, schema, field, value, field);
    }
}

#[test]
fn inspector_cook_and_native_decoders_reject_invalid_particle_configs() {
    use nara::render2d::particles::{ParticleRange2d, ParticleSizeStop2d};

    let registry = registry();
    let schema = registry
        .schema(&ComponentTypeId::new(ParticleEmitter2d::COMPONENT_ID))
        .unwrap();
    for config in [
        ParticleEmitterConfig {
            speed_range: ParticleRange2d { min: 2.0, max: 1.0 },
            ..Default::default()
        },
        ParticleEmitterConfig {
            size_stops: Some(vec![
                ParticleSizeStop2d::from((0.8, 2.0)),
                ParticleSizeStop2d::from((0.3, 2.0)),
            ]),
            ..Default::default()
        },
    ] {
        let expected = config.validate().unwrap_err().to_string();
        let config_value = config.encode().unwrap();
        let value = ComponentValue::map([("config", config_value.clone())]);
        assert_eq!(
            ParticleEmitter2d::decode_component((&value).into())
                .unwrap_err()
                .to_string(),
            expected
        );
        let bytes = config.encode_value_postcard().unwrap();
        assert_eq!(
            ParticleEmitter2d::decode_postcard(&bytes)
                .unwrap_err()
                .to_string(),
            expected
        );
        reject_authored_value(&registry, schema, "config", config_value, &expected);
    }
}

#[test]
fn wave98a_validators_reject_invalid_lighting_authoring() {
    use nara::reflect::SchemaValue;

    let registry = registry();
    let scalars = [
        (LightInfluence2d::COMPONENT_ID, "mix_weight", 1.25_f32),
        (LightOccluderOptions2d::COMPONENT_ID, "trim_scale", 0.0),
        (LightOccluderOptions2d::COMPONENT_ID, "top", -1.0),
        (LocalLightOptics2d::COMPONENT_ID, "height", -1.0),
        (LocalLightOptics2d::COMPONENT_ID, "falloff_exponent", 16.25),
        (LightSurface2d::COMPONENT_ID, "normal_scale", -1.0),
        (LightSurface2d::COMPONENT_ID, "roughness", 1.25),
        (Emissive2d::COMPONENT_ID, "intensity", -1.0),
        (Emissive2d::COMPONENT_ID, "gi_strength", -1.0),
        (TilemapOccluderSource2d::COMPONENT_ID, "inset", -1.0),
        (
            TilemapOccluderSource2d::COMPONENT_ID,
            "corner_chamfer",
            -1.0,
        ),
        (LightTransmittance2d::COMPONENT_ID, "opacity", 1.25),
        (
            LightTransmittance2d::COMPONENT_ID,
            "reference_thickness",
            0.0,
        ),
    ];
    let structured = [
        (
            LightInfluence2d::COMPONENT_ID,
            "z_range",
            LightZRange2d { min: 2.0, max: 1.0 }.encode().unwrap(),
        ),
        (
            LocalLightOptics2d::COMPONENT_ID,
            "cookie_uv_scale",
            Vec2::Y.encode().unwrap(),
        ),
        (
            LightingRaster2d::COMPONENT_ID,
            "snap",
            ComponentValue::map([(
                "WorldTexel",
                ComponentValue::map([
                    ("size", 0.0_f32.encode().unwrap()),
                    ("origin", Vec2::ZERO.encode().unwrap()),
                ]),
            )]),
        ),
    ];
    for (component, field, value) in scalars
        .into_iter()
        .map(|(component, field, number)| (component, field, number.encode().unwrap()))
        .chain(structured)
    {
        let schema = registry.schema(&ComponentTypeId::new(component)).unwrap();
        reject_authored_value(&registry, schema, field, value, field);
    }
}

#[test]
fn wave98a_native_postcard_rejects_invalid_world_texel_sizes() {
    let raster = LightingRaster2d {
        snap: LightingSnap2d::WorldTexel {
            size: 2.0,
            origin: Vec2::ZERO,
        },
        msaa: Msaa2d::X4,
    };
    let mut bytes = raster.encode_postcard().unwrap();
    assert_eq!(bytes[0], 1, "WorldTexel discriminant");
    assert_eq!(bytes.last(), Some(&1), "X4 discriminant");
    assert_eq!(bytes[1..5], 2.0_f32.to_le_bytes());
    for invalid in [0.0_f32, -1.0, f32::INFINITY, f32::NAN] {
        bytes[1..5].copy_from_slice(&invalid.to_le_bytes());
        assert!(LightingRaster2d::decode_postcard(&bytes).is_err());
    }
}

fn reject_authored_value(
    registry: &EditorRegistry,
    schema: &ComponentSchema,
    field: &str,
    invalid: ComponentValue,
    expected: &str,
) {
    let entity = LEFT.parse().unwrap();
    let path = ComponentFieldPath::from_fields([field]);
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut row = SceneEntity::new(entity, "Validation fixture");
    let base = schema.authoring_initial_value().unwrap().clone();
    row.components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), base.clone()),
    );
    scene.entities.push(row);
    let mut editor = EditorSession::new(
        EditorDocument::new(scene.clone()).unwrap(),
        registry.clone(),
    );
    let error = editor
        .apply(EditorCommand::SetField {
            entities: vec![entity],
            component: schema.id().clone(),
            path: path.clone(),
            value: invalid.clone(),
        })
        .unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
    assert_eq!(editor.document().scene(), &scene);
    assert!(!editor.can_undo());

    let mut invalid_component = base;
    *invalid_component.get_path_mut(&path).unwrap() = invalid;
    scene.entities[0].components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), invalid_component),
    );
    let error = cook_scene(&scene, registry.catalog(), |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    });
    let Err(error) = error else {
        panic!("cook accepted invalid authored {field}");
    };
    assert!(error.to_string().contains(expected), "{error}");
}

#[test]
fn cooked_lod_loads_unbounded_band_without_replacing_the_authored_draw() {
    let (mut app, root, original) = cooked_lod_fixture();
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<LodGroup3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(Arc::ptr_eq(
        app.world()
            .get::<Mesh3d>(root)
            .unwrap()
            .0
            .inline_asset()
            .unwrap(),
        &original
    ));
    assert!(app.world().get::<LodState>(root).is_none());
}

fn cooked_lod_fixture() -> (App, Entity, Arc<MeshAsset>) {
    let mesh_id = MESH.parse().unwrap();
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut row = SceneEntity::new(LEFT.parse().unwrap(), "LOD model");
    let group = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: None,
            mesh: AssetProductRef::primary(mesh_id).into(),
            material: None,
        }],
        hysteresis: 0.5,
    };
    let settings = LodSettings3d {
        transition_width: 2.0,
        shadow_lod: ShadowLodPolicy::FixedLevel { index: 0 },
    };
    row.set(&group).unwrap();
    row.set(&settings).unwrap();
    scene.entities.push(row);
    let registry = registry();
    let schemas = registry.catalog().components();
    let scene = SceneDocument::parse_with(&scene.to_ron_with(schemas).unwrap(), schemas).unwrap();
    let cooked = cook_scene(&scene, registry.catalog(), |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    assert_eq!(
        cooked.asset_dependencies,
        [AssetProductRef::primary(mesh_id)]
    );
    let mesh = |width| {
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X * width, Vec3::Y],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap()
    };
    let mut source = MemoryAssetSource::new();
    let scene_id = SCENE.parse().unwrap();
    source
        .insert(&asset_id_path(scene_id), cooked.bytes)
        .unwrap();
    source
        .insert(&asset_id_path(mesh_id), mesh(2.0).encode_cooked().unwrap())
        .unwrap();
    let source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        source,
        [
            (scene_id, NpakEntryKind::Scene),
            (mesh_id, NpakEntryKind::Mesh),
        ],
    );
    let mut app = app();
    let instance = spawn_scene(&mut app, source);
    let root = entity(&app, instance, LEFT);
    assert_eq!(app.world().get::<LodGroup3d>(root), Some(&group));
    assert_eq!(app.world().get::<LodSettings3d>(root), Some(&settings));
    assert!(app.world().get::<LodState>(root).is_some());
    let original = Arc::new(mesh(1.0));
    let world = app.world_mut().unwrap();
    world
        .entity_mut(root)
        .insert(Mesh3d::from_mesh(Arc::clone(&original)));
    world.spawn((
        Camera::pbr_3d(),
        Transform::from_translation(Vec3::X * 10_000.0),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(Arc::ptr_eq(
            app.world()
                .get::<Mesh3d>(root)
                .unwrap()
                .0
                .inline_asset()
                .unwrap(),
            &original
        ));
        if let Some(resident) = app.world().get::<LodState>(root).unwrap().resident_mesh(0) {
            assert_eq!(resident.positions()[1].x, 2.0);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "LOD mesh product did not hydrate"
        );
        std::thread::yield_now();
    }
    (app, root, original)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cooked_unbounded_lod_draws_the_cooked_mesh_in_a_far_view() {
    use nara::{
        ecs::bevy_ecs::system::SystemState,
        picking::RayPickQuery3d,
        render_core::{
            Extent2d, ExtractedView, ExtractedViews, PostProcessMode, PresentedRay3d,
            RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, ViewportRect,
            build_image_render_frame_packet,
        },
        render_wgpu::RenderInput,
    };

    let (mut app, entity, authored) = cooked_lod_fixture();
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).insert(Pickable3d::Triangles);
    let camera = world.spawn_empty().id();
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Orthographic {
        height: 4.0,
        zoom: 1.,
        near: 0.1,
        far: 20_000.0,
    };
    let mapping = projection
        .view_mapping(Mat4::from_translation(Vec3::Z * 10_000.0), viewport)
        .unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        Default::default(),
        RenderTarget::Image(image.image()),
        viewport,
        mapping,
        0,
        Some(Color::BLACK),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let mut renderer = lod_gpu_renderer(world);
    let (lease, report) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet.clone()))
        .unwrap();
    assert_eq!(report.world_instances(packet.target()), 1);
    assert!(report.draw_calls(packet.target()) > 0);
    assert_eq!(
        lease.presentation_stamp(),
        report.presentation_stamp(packet.target())
    );

    let presented = report.presented_packet(packet.target()).unwrap();
    let beyond_authored_mesh = view
        .world_to_viewport_3d(Vec3::new(1.25, 0.2, 0.0))
        .unwrap()
        .truncate();
    let ray = PresentedRay3d::from_target_pixel(presented, view.id, beyond_authored_mesh).unwrap();
    let mut state = SystemState::<RayPickQuery3d>::new(world);
    let query = state.get(world).unwrap();
    let options = RayPick3d {
        max_distance: 20_000.0,
        ..Default::default()
    };
    assert!(query.cast(ray.ray, options).is_none());
    assert_eq!(
        query
            .cast_presented(ray, options, RenderLayers::DEFAULT)
            .unwrap()
            .entity,
        entity
    );
    assert!(Arc::ptr_eq(
        world
            .get::<Mesh3d>(entity)
            .unwrap()
            .0
            .inline_asset()
            .unwrap(),
        &authored
    ));
    renderer.check_errors().unwrap();
}

fn lod_gpu_renderer(world: &mut World) -> nara::render_wgpu::Renderer {
    use nara::render_wgpu::{GpuContext, Renderer, wgpu};

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    if std::env::var("NARA_REQUIRE_HARDWARE_GPU").as_deref() == Ok("1") {
        assert_ne!(adapter.device_type, wgpu::DeviceType::Cpu);
    }
    println!(
        "Cooked and presented LOD on {} ({:?}, {:?})",
        adapter.name, adapter.backend, adapter.device_type
    );
    let mut renderer = Renderer::new(gpu);
    renderer.adopt_passes(world).unwrap();
    renderer
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn presented_lod_drives_native_world_ui_depth_clicks_and_rtt_picks() {
    use nara::{
        asset::{
            Assets, allocate_anonymous_handle,
            model::{AlphaMode, Material3dAsset, Material3dDescriptor},
        },
        ecs::bevy_ecs::{message::Messages, system::SystemState},
        input::{
            ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPointerId, InputSeatId,
            InputWindowId,
        },
        picking::RayPickQuery3d,
        render_core::{
            Extent2d, ExtractedView, ExtractedViews, PostProcessMode, PresentedRay3d,
            RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
            ViewportRect, WorldInputMapping2d,
            runtime_integration::{WorldPointerHits3d, publish_presented_world_frame},
        },
        render_wgpu::{RenderTargetView, WgpuImageOutput, wgpu},
        render3d::{LodGroup3d, LodLevel3d, geometry::cuboid},
        ui::{UiActionEvent, UiDocument, parse_blueprint},
    };

    let mut app = app();
    let viewport_height = 4.0;
    let extent = Extent2d::new(128, 64).unwrap();
    let panel_extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), panel_extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let window = Window {
        resolution: WindowResolution::new(extent.width, extent.height),
        focused: true,
        ..Default::default()
    };
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    let document = UiDocument::new(
        parse_blueprint(
            r#"@fret(1)

action panel() = "panel"

export component Panel() {
    button(w: 64px, h: 64px) {
        on click => emit panel()
    }
}"#,
        )
        .unwrap(),
        "Panel",
    )
    .unwrap();
    let ui = world.non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let (panel, mount) = WorldUiMount::from_ui_id(ui, Vec2::splat(2.0), panel_extent);
    world.spawn((panel, mount, Transform::from_translation(Vec3::NEG_Z)));

    let (mesh, material) = (
        allocate_anonymous_handle().unwrap(),
        allocate_anonymous_handle().unwrap(),
    );
    let cube = cuboid(Vec3::splat(1.0)).unwrap();
    world
        .get_resource_or_init::<Assets<MeshAsset>>()
        .insert(mesh, (*cube).clone());
    let override_material = |alpha_mode| {
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE.with_alpha(0.5),
            alpha_mode,
            ..Default::default()
        })
        .unwrap()
    };
    world
        .get_resource_or_init::<Assets<Material3dAsset>>()
        .insert(material, override_material(AlphaMode::Opaque));
    let model = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&cube)),
            Pickable3d::Triangles,
            Transform::IDENTITY,
            LodGroup3d {
                levels: vec![LodLevel3d {
                    max_distance: Some(5.0),
                    mesh: mesh.into(),
                    material: Some(material.into()),
                }],
                ..Default::default()
            },
        ))
        .id();
    let mut views = ExtractedViews::default();
    let projection = CameraProjection::Orthographic {
        height: viewport_height,
        zoom: 1.,
        near: 0.1,
        far: 30.0,
    };
    for (index, (distance, target, x)) in [
        (3.0, RenderTarget::Window(window.id), 0),
        (10.0, RenderTarget::Window(window.id), 64),
        (3.0, RenderTarget::Image(image.image()), 0),
    ]
    .into_iter()
    .enumerate()
    {
        let viewport = ViewportRect::new(x, 0, 64, 64).unwrap();
        let camera = world.spawn(RayPick3d::default()).id();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            Default::default(),
            target,
            viewport,
            projection
                .view_mapping(Mat4::from_translation(Vec3::Z * distance), viewport)
                .unwrap(),
            index as i32,
            (x == 0).then_some(Color::BLACK),
        ));
    }
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    builder.add_image(image);
    let frame = builder.build().unwrap();
    let window_packet = &frame.packets()[0];
    let image_packet = &frame.packets()[1];
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut renderer = lod_gpu_renderer(app.world_mut().unwrap());
    let device = renderer.context().device();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let attachment = device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("presented LOD world panel"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default());
    let target = RenderTargetView {
        view: &attachment,
        format,
        extent,
    };
    let points = [Vec2::splat(32.0), Vec2::new(96.0, 32.0)];
    let mut old_image: Option<(WgpuImageOutput, PresentedRay3d)> = None;
    for phase in 0..3 {
        let world = app.world_mut().unwrap();
        match phase {
            1 => {
                world.entity_mut(model).remove::<Mesh3d>();
            }
            2 => {
                world.resource_mut::<Assets<Material3dAsset>>().insert(
                    material,
                    override_material(AlphaMode::Blend(nara::asset::BlendMode::Premultiplied)),
                );
                // Refresh the resident LOD material during extraction before presenting it.
                app.update_with_delta(Duration::ZERO).unwrap();
            }
            _ => {}
        }
        let world = app.world_mut().unwrap();
        let output = renderer
            .render_frame(world, &frame, &[(window.id, target)])
            .unwrap();
        let report = &output.report;
        assert_eq!(report.view_count(window_packet.target()), 2);
        assert!(report.draw_calls(window_packet.target()) > 0);
        assert_eq!(report.world_instances(window_packet.target()), 1);
        let presented = report.presented_packet(window_packet.target()).unwrap();
        renderer
            .passes_mut()
            .on_presented(world, presented)
            .unwrap();
        publish_presented_world_frame(world, presented, Some(WorldInputMapping2d::identity()));

        let rtt = report.presented_packet(image_packet.target()).unwrap();
        let ray = PresentedRay3d::from_target_pixel(rtt, rtt.views()[0].id, points[0]).unwrap();
        assert_eq!(
            output.images[0].1.presentation_stamp(),
            Some(ray.presentation)
        );
        let mut state = SystemState::<RayPickQuery3d>::new(world);
        let query = state.get(world).unwrap();
        let cast = |ray| query.cast_presented(ray, RayPick3d::default(), RenderLayers::DEFAULT);
        assert_eq!(cast(ray).unwrap().entity, model);
        assert_eq!(
            query
                .occluder_distance(ray, RenderLayers::DEFAULT)
                .is_some(),
            phase != 2
        );
        if let Some((older, old_ray)) = &old_image {
            assert_eq!(older.presentation_stamp(), Some(old_ray.presentation));
            assert!(old_ray.presentation.submission_id < ray.presentation.submission_id);
            assert!(cast(*old_ray).is_none());
            assert!(
                world
                    .non_send::<Ui>()
                    .world_presentation(ui, ray.target, ray.view, old_ray.presentation)
                    .is_none()
            );
        }
        assert!(
            world
                .non_send::<Ui>()
                .world_presentation(ui, ray.target, ray.view, ray.presentation)
                .is_some()
        );
        old_image = Some((output.images[0].1.clone(), ray));
        world
            .resource_mut::<Messages<InputEdge>>()
            .write_batch(points.into_iter().flat_map(|position| {
                [
                    ButtonTransitionPhase::Pressed,
                    ButtonTransitionPhase::Released,
                ]
                .map(|phase| {
                    InputEdge::new(
                        InputWindowId::PRIMARY,
                        InputSeatId::PRIMARY,
                        InputEdgeKind::PointerButton {
                            pointer: InputPointerId::PRIMARY,
                            button: MouseButton::Left,
                            phase,
                            position: Some(position),
                        },
                    )
                })
            }));
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        let hits = world.resource::<WorldPointerHits3d>();
        assert_eq!(hits.get(0).unwrap().1.unwrap().entity, model);
        assert_eq!(hits.occluder_distance(0).is_some(), phase != 2);
        assert_eq!(hits.get(2).unwrap().1, None);
        assert_eq!(hits.occluder_distance(2), None);
        let actions = world
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .filter_map(|event| event.name)
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            if phase == 2 {
                &["panel", "panel"][..]
            } else {
                &["panel"][..]
            }
        );
        renderer.check_errors().unwrap();
    }
}

// A short stereo Vorbis tone with repeatable pages for the streaming limit test.
const TONE_OGG: &[u8] = include!("builtin_schema_round_trip_tone.rs");

fn long_vorbis_exceeding_static_clip_limit() -> Vec<u8> {
    fn ogg_crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0_u32;
        for &byte in bytes {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                crc = if (crc & 0x8000_0000) != 0 {
                    (crc << 1) ^ 0x04c1_1db7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    let mut remaining = TONE_OGG;
    let mut pages = Vec::new();
    while !remaining.is_empty() {
        let body = 27 + usize::from(remaining[26]);
        let length = body
            + remaining[27..body]
                .iter()
                .map(|&lace| usize::from(lace))
                .sum::<usize>();
        let (page, rest) = remaining.split_at(length);
        pages.push(page);
        remaining = rest;
    }

    // Exceeds AudioClip's 128 MiB static PCM limit (16_777_216 decoded stereo f32 frames).
    let period = 1_792_u64;
    let repeats = 16_777_216_u64 / period;
    let mut long = pages[..3].concat();
    let mut append = |source: &[u8], offset: u64, index: u32| {
        let mut page = source.to_vec();
        let granule = u64::from_le_bytes(page[6..14].try_into().unwrap());
        page[6..14].copy_from_slice(&(granule + offset).to_le_bytes());
        page[18..22].copy_from_slice(&index.to_le_bytes());
        page[22..26].fill(0);
        let crc = ogg_crc32(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        long.extend(page);
    };
    for repeat in 0..repeats {
        append(pages[3], repeat * period, 3 + repeat as u32);
    }
    for (index, page) in pages[3..].iter().enumerate() {
        append(page, repeats * period, (3 + index) as u32 + repeats as u32);
    }
    long
}

#[test]
fn deferred_long_vorbis_streams_in_cooked_scene_and_prefab_without_static_clip_limit() {
    use nara::{
        audio::{AudioClip, AudioClipError, AudioClipSource},
        scene::cooked::{CookedPrefab, CookedScene},
    };

    const STREAM_PREFAB: &str = "ab700000-6231-7000-8000-000000000011";
    const LONG_MUSIC: &str = "ab700000-6231-7000-8000-000000000012";
    const SHARED_CLIP: &str = "ab700000-6231-7000-8000-000000000013";
    const SHARED_SCENE: &str = "ab700000-6231-7000-8000-000000000014";

    let long_ogg = long_vorbis_exceeding_static_clip_limit();
    assert!(matches!(
        AudioClip::from_bytes(&long_ogg),
        Err(AudioClipError::StaticPcmLimit)
    ));

    let temp = tempfile::tempdir().unwrap();
    let assets = temp.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        temp.path().join("nara.toml"),
        format!(
            "[project]\nname = 'Deferred stream audio'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}', '{SHARED_SCENE}']\nassets = ['{STREAM_PREFAB}']\n"
        ),
    )
    .unwrap();
    write_source(&assets, "long.ogg", LONG_MUSIC, "nara.audio", &long_ogg);
    write_source(&assets, "short.ogg", SHARED_CLIP, "nara.audio", TONE_OGG);

    let registry = registry();
    let schemas = registry.catalog().components();
    let stream_player = AudioStreamPlayer {
        paused: true,
        ..AudioStreamPlayer::new(LONG_MUSIC.parse().unwrap())
    };

    let mut scene_doc = SceneDocument::new(SCENE.parse().unwrap());
    let mut scene_entity = SceneEntity::new(LEFT.parse().unwrap(), "Long BGM Scene");
    scene_entity.set(&stream_player).unwrap();
    scene_doc.entities.push(scene_entity);
    write_source(
        &assets,
        "stream.scene.ron",
        SCENE,
        "nara.scene",
        scene_doc.to_ron_with(schemas).unwrap(),
    );

    let mut prefab_doc = SceneDocument::new(STREAM_PREFAB.parse().unwrap());
    let mut prefab_entity = SceneEntity::new(RIGHT.parse().unwrap(), "Long BGM Prefab");
    prefab_entity.set(&stream_player).unwrap();
    prefab_doc.entities.push(prefab_entity);
    write_source(
        &assets,
        "stream.prefab.ron",
        STREAM_PREFAB,
        "nara.prefab",
        prefab_doc.to_ron_with(schemas).unwrap(),
    );

    let mut shared_doc = SceneDocument::new(SHARED_SCENE.parse().unwrap());
    let mut shared_entity = SceneEntity::new(LEFT.parse().unwrap(), "Immediate + Deferred Audio");
    shared_entity
        .set(&AudioClipSource {
            clip: SHARED_CLIP.parse().unwrap(),
            bus: AudioBusId::SFX.as_str().to_owned(),
            volume: 1.0,
            looping: false,
            autoplay: false,
            spatial: false,
        })
        .unwrap();
    shared_entity
        .set(&AudioStreamPlayer {
            paused: true,
            ..AudioStreamPlayer::new(SHARED_CLIP.parse().unwrap())
        })
        .unwrap();
    shared_doc.entities.push(shared_entity);
    write_source(
        &assets,
        "shared.scene.ron",
        SHARED_SCENE,
        "nara.scene",
        shared_doc.to_ron_with(schemas).unwrap(),
    );

    let report = cook_project(temp.path(), ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = Arc::new(NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap());
    let long_ref = AssetProductRef::primary(LONG_MUSIC.parse().unwrap());
    let shared_ref = AssetProductRef::primary(SHARED_CLIP.parse().unwrap());
    assert!(archive.entry(LONG_MUSIC.parse().unwrap()).is_some());

    let scene_bytes = archive
        .read_product_kind(
            AssetProductRef::primary(SCENE.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    let cooked_scene = CookedScene::parse(&scene_bytes).unwrap();
    assert!(cooked_scene.asset_dependencies().is_empty());
    assert_eq!(cooked_scene.deferred_asset_dependencies(), &[long_ref]);

    let prefab_bytes = archive
        .read_product_kind(
            AssetProductRef::primary(STREAM_PREFAB.parse().unwrap()),
            NpakEntryKind::Prefab,
        )
        .unwrap();
    let cooked_prefab = CookedPrefab::parse(&prefab_bytes).unwrap();
    assert!(cooked_prefab.asset_dependencies().is_empty());
    assert_eq!(cooked_prefab.deferred_asset_dependencies(), &[long_ref]);

    let shared_bytes = archive
        .read_product_kind(
            AssetProductRef::primary(SHARED_SCENE.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    let cooked_shared = CookedScene::parse(&shared_bytes).unwrap();
    assert_eq!(cooked_shared.asset_dependencies(), &[shared_ref]);
    assert!(cooked_shared.deferred_asset_dependencies().is_empty());

    let source = RuntimeAssetSource::from_npak_archive(archive);
    let mut app = app();
    app.set_asset_source(source).unwrap();

    // 1. Async SceneManager preload + switch succeeds without loading >128 MiB Vorbis into AudioClip.
    let scene_id = SCENE.parse().unwrap();
    let preload = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .preload_scene(scene_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let state = app
            .world()
            .resource::<SceneManager>()
            .preload_progress(preload)
            .unwrap()
            .clone();
        match state {
            SceneLoadProgress::Ready => break,
            SceneLoadProgress::Failed(message) => panic!("async preload failed: {message}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "async preload timed out");
        std::thread::yield_now();
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .switch_scene(scene_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(instance) = app.world().resource::<SceneManager>().main_instance() {
            let root = entity(&app, instance, LEFT);
            assert!(app.world().resource::<Assets<AudioClip>>().is_empty());
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let playback = app.world().get::<AudioStreamPlayback>(root).unwrap();
            assert!(playback.error().is_none(), "{:?}", playback.error());
            if playback.state() == PlaybackState::Paused {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "async scene stream did not hydrate"
        );
        std::thread::yield_now();
    }

    // 2. Sync scene switch succeeds without StaticPcmLimit.
    let sync_scene = switch_scene_sync(app.world_mut().unwrap(), scene_id).unwrap();
    assert!(app.world().resource::<Assets<AudioClip>>().is_empty());
    let _ = entity(&app, sync_scene, LEFT);

    // 3. Sync prefab instantiation succeeds without StaticPcmLimit and streams cleanly.
    let prefab_outcome = instantiate_prefab_sync(
        app.world_mut().unwrap(),
        STREAM_PREFAB.parse().unwrap(),
        PrefabInstantiateOptions::default(),
    )
    .unwrap();
    assert!(app.world().resource::<Assets<AudioClip>>().is_empty());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let playback = app
            .world()
            .get::<AudioStreamPlayback>(prefab_outcome.root)
            .unwrap();
        assert!(playback.error().is_none(), "{:?}", playback.error());
        if playback.state() == PlaybackState::Paused {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "prefab long vorbis stream did not hydrate"
        );
        std::thread::yield_now();
    }

    // 4. Shared immediate + deferred clip stays in immediate preload and hydrates Assets<AudioClip>.
    switch_scene_sync(app.world_mut().unwrap(), SHARED_SCENE.parse().unwrap()).unwrap();
    assert!(!app.world().resource::<Assets<AudioClip>>().is_empty());

    // 5. Using a >128 MiB Vorbis clip through an immediate AudioClipSource must be rejected at Cook.
    let mut bad_shared = SceneDocument::new(SHARED_SCENE.parse().unwrap());
    let mut bad_entity = SceneEntity::new(LEFT.parse().unwrap(), "Long Static + Stream");
    bad_entity
        .set(&AudioClipSource {
            clip: LONG_MUSIC.parse().unwrap(),
            bus: AudioBusId::SFX.as_str().to_owned(),
            volume: 1.0,
            looping: false,
            autoplay: false,
            spatial: false,
        })
        .unwrap();
    bad_entity.set(&stream_player).unwrap();
    bad_shared.entities.push(bad_entity);
    write_source(
        &assets,
        "shared.scene.ron",
        SHARED_SCENE,
        "nara.scene",
        bad_shared.to_ron_with(schemas).unwrap(),
    );
    let err = cook_project(temp.path(), ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        err.to_string().contains("static PCM limit"),
        "expected static PCM limit Cook rejection, got: {err}"
    );
}

#[test]
fn component_validators_apply_to_set_field_batched_animation_and_invalid_geometry_or_mass() {
    use nara::animation::{
        AnimationPlayer, Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe,
        PropertyPlaybackMode, PropertyTrack,
    };

    // 1. Schema::set_field must enforce component-level validator without mutating on error.
    let mut emitter = ParticleEmitter2d::default();
    let baseline = emitter.clone();
    assert!(
        emitter
            .set_field(
                &"config.lifetime_range.min".parse().unwrap(),
                ComponentValue::f64(1.0).unwrap(),
            )
            .is_err()
    );
    assert_eq!(emitter, baseline);

    // 2. Additional built-in validators reject degenerate UI geometry, bounds, orbit distances, and mass.
    for (component_id, field, invalid) in [
        (
            WorldUi3d::COMPONENT_ID,
            "size_meters.x",
            ComponentValue::f64(0.0).unwrap(),
        ),
        (
            CameraConfiner::COMPONENT_ID,
            "bounds.Rect.min.x",
            ComponentValue::f64(5.0).unwrap(),
        ),
        (
            OrbitCamera3d::COMPONENT_ID,
            "min_distance",
            ComponentValue::f64(200.0).unwrap(),
        ),
        (
            MassProperties2d::COMPONENT_ID,
            "mass",
            ComponentValue::map([("Mass", ComponentValue::f64(0.0).unwrap())]),
        ),
        (
            MassProperties3d::COMPONENT_ID,
            "mass",
            ComponentValue::map([("Density", ComponentValue::f64(-1.0).unwrap())]),
        ),
    ] {
        let registry = registry();
        let schema = registry
            .schema(&ComponentTypeId::new(component_id))
            .unwrap();
        let mut candidate = schema.authoring_initial_value().unwrap().clone();
        *candidate.get_path_mut(&field.parse().unwrap()).unwrap() = invalid;
        assert!(
            nara::reflect::validate_component_value(schema, &candidate).is_err(),
            "expected {component_id}.{field} rejection"
        );
    }

    // 3. Property animation validates batched writes atomically:
    //    - single-field invalid LodGroup3d cutoff is rejected before mutating the entity;
    //    - simultaneous valid OrbitCamera3d min_distance=200 + max_distance=300 succeeds atomically!
    let mut app = app();
    let valid_batch_clip = PropertyAnimationClip::new(
        Duration::from_millis(100),
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(OrbitCamera3d::COMPONENT_ID),
                "min_distance".parse().unwrap(),
                vec![PropertyKeyframe::new(
                    Duration::ZERO,
                    KeyframeValue::F32(200.0),
                    Easing::Step,
                )],
            )
            .unwrap(),
            PropertyTrack::new(
                None,
                ComponentTypeId::new(OrbitCamera3d::COMPONENT_ID),
                "max_distance".parse().unwrap(),
                vec![PropertyKeyframe::new(
                    Duration::ZERO,
                    KeyframeValue::F32(300.0),
                    Easing::Step,
                )],
            )
            .unwrap(),
        ],
        Vec::new(),
    )
    .unwrap();
    let valid_handle = nara::asset::add_asset(app.world_mut().unwrap(), valid_batch_clip).unwrap();
    let orbit_entity = app
        .world_mut()
        .unwrap()
        .spawn((OrbitCamera3d::default(), AnimationPlayer::new(valid_handle)))
        .id();

    let invalid_lod_clip = PropertyAnimationClip::new(
        Duration::from_millis(100),
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(LodGroup3d::COMPONENT_ID),
                "levels[0].max_distance".parse().unwrap(),
                vec![PropertyKeyframe::new(
                    Duration::ZERO,
                    KeyframeValue::F32(-5.0),
                    Easing::Step,
                )],
            )
            .unwrap(),
        ],
        Vec::new(),
    )
    .unwrap();
    let invalid_handle =
        nara::asset::add_asset(app.world_mut().unwrap(), invalid_lod_clip).unwrap();
    let initial_lod = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: Some(10.0),
            mesh: AssetProductRef::primary(MESH.parse().unwrap()).into(),
            material: None,
        }],
        hysteresis: 0.0,
    };
    let lod_entity = app
        .world_mut()
        .unwrap()
        .spawn((initial_lod.clone(), AnimationPlayer::new(invalid_handle)))
        .id();

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

    let world = app.world();
    let updated_orbit = world.get::<OrbitCamera3d>(orbit_entity).unwrap();
    assert_eq!(updated_orbit.min_distance, 200.0);
    assert_eq!(updated_orbit.max_distance, 300.0);
    assert!(
        world
            .get::<AnimationPlayer>(orbit_entity)
            .unwrap()
            .error()
            .is_none()
    );
    assert_eq!(world.get::<LodGroup3d>(lod_entity), Some(&initial_lod));
    assert!(
        world
            .get::<AnimationPlayer>(lod_entity)
            .unwrap()
            .error()
            .is_some()
    );

    // 4. Clearing an unresolved AudioStreamPlayer.clip exits WaitingForClip cleanly.
    let mut headless = App::new();
    headless.add_plugins(DefaultPlugins::headless()).unwrap();
    let stream_entity = headless
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::new(MUSIC.parse().unwrap()))
        .id();
    headless.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        headless
            .world()
            .get::<AudioStreamPlayback>(stream_entity)
            .unwrap()
            .state(),
        PlaybackState::WaitingForClip
    );
    headless
        .world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayer>(stream_entity)
        .unwrap()
        .clip = None;
    headless.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        headless
            .world()
            .get::<AudioStreamPlayback>(stream_entity)
            .unwrap()
            .state(),
        PlaybackState::Idle
    );
}

#[test]
fn builtin_schema_round_trip_detail_layer_preserves_image_and_procedural_fields() {
    use nara::reflect::Schema;

    let schema = DetailLayer3d::type_schema().unwrap();
    let image_only = DetailLayer3d {
        albedo: Some(AssetProductRef::from_bytes([7; 32]).unwrap().into()),
        ..Default::default()
    };
    assert_eq!(image_only.procedural_key(), [0; 6]);
    let combined = DetailLayer3d {
        detail_uv_scale: 2.0,
        detail_normal_strength: 0.5,
        triplanar_scale: 3.0,
        ..image_only.clone()
    };
    assert_ne!(combined.procedural_key(), [0; 6]);
    for layer in [DetailLayer3d::default(), image_only, combined] {
        let value = layer.encode_component().unwrap();
        let bytes = schema.encode_postcard_value(&value).unwrap();
        assert_eq!(bytes, layer.encode_postcard().unwrap());
        assert_eq!(DetailLayer3d::decode_postcard(&bytes).unwrap(), layer);
    }
}
