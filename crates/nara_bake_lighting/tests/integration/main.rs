#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{fs, path::Path};

use nara_asset::{
    AssetMeta, AssetProductRef, BAKED_SCENE_IMPORTER, ImportedBundle, ImporterRegistry,
    NpakEntryKind,
    cooked::NpakArchive,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
};
use nara_bake_lighting::{
    BakeLightingMode, BakeLightingOptions, BakeLightingReport, bake_project_lighting,
};
use nara_cook::{
    delivery::{DeliveryError, DeliveryReport, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{AssetId, Color, EntityUuid, UVec3, Vec2, Vec3};
use nara_reflect::PackedU32;
use nara_render_data_3d::{
    AmbientCubeGrid3d, IrradianceProbe3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::{
        AmbientLight, CameraSource, DirectionalLight, EnvironmentMapSource, Mesh3d, PointLight,
        SpotLight, StandardMaterial,
    },
    cooked::{CookedRegistry, CookedScene},
    spatial::Transform,
};
use serde_json::Value;

mod archive_freshness;
mod freshness_review;
#[path = "bake_lighting/transport.rs"]
mod transport;
#[path = "bake_lighting/workflow.rs"]
mod workflow;

const SCENE: &str = "0193a100-1111-7000-8000-000000000251";

#[test]
fn cornell_box_bakes_deterministic_hdr_atlas_and_directional_sh() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let dry = json(run(
        root,
        BakeLightingOptions {
            dry_run: true,
            atlas_size: 63,
            output_dir: Some("dry".into()),
            ..Default::default()
        },
    ));
    assert!(dry["dry_run"].as_bool().unwrap());
    assert_eq!(dry["atlas_size"], 64);
    assert_eq!(dry["probe_count"], 1);
    assert_eq!(dry["atlas_texel_coverage"], 48 * 48);
    assert!(dry["scenes"][0]["content_hash"].is_null());
    assert!(!root.join("dry").exists());
    let args = BakeLightingOptions {
        scene: Some("assets/box.scene.ron".into()),
        samples: 64,
        bounces: 2,
        mode: BakeLightingMode::Static,
        atlas_size: 64,
        output_dir: Some("assets/baked".into()),
        ..Default::default()
    };
    let baked = json(run(root, args.clone()));
    let repeated = json(run(root, args.clone()));
    assert_eq!(baked["schema_version"], 1);
    assert_eq!(baked["probe_count"], 1);
    assert_eq!(baked["bounces"], 2);
    assert_eq!(baked["atlas_texel_coverage"], 48 * 48);
    assert!(baked["elapsed_ms"].is_u64());
    assert_eq!(baked["scenes"], repeated["scenes"]);
    let scene = &baked["scenes"][0];
    let bytes = fs::read(root.join(scene["output"].as_str().unwrap())).unwrap();
    assert_eq!(
        scene["content_hash"],
        blake3::hash(&bytes).to_hex().as_str()
    );
    let meta = AssetMeta::from_ron(
        fs::read_to_string(root.join(scene["meta"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    assert_eq!(meta.importer(), BAKED_SCENE_IMPORTER);
    assert_eq!(scene["baked_asset_id"], meta.id().to_string());
    assert!(
        meta.as_ron()
            .contains(&format!(r#"authored_scene: "{SCENE}""#))
    );
    let (atlas, probe) = decode(&bytes);
    assert_eq!(atlas.extent().width, 64);
    assert_eq!(atlas.layer_count(), 1);
    assert!(
        probe.sh.coefficients()[4..]
            .iter()
            .any(|band| band[0].abs() > 0.01)
    );
    let pixels = atlas.half_pixels(0);
    let sample = |x: usize, y: usize| {
        let pixel = pixels[y * 64 + x];
        Vec3::new(half(pixel[0]), half(pixel[1]), half(pixel[2]))
    };
    let dark = sample(32, 32);
    let lit = sample(46, 32);
    assert!(
        lit.length() > dark.length() * 2.0,
        "lit {lit:?}, shadow {dark:?}"
    );
    let seam_delta = pixels[20 * 64 + 5]
        .iter()
        .zip(pixels[20 * 64 + 6])
        .map(|(&left, right)| left.abs_diff(right))
        .max()
        .unwrap_or_default();
    assert!(seam_delta < 256, "edge dilation delta {seam_delta}");
    assert_eq!(pixels[20 * 64 + 4][3], 0x3c00);
    assert_eq!(pixels[20 * 64 + 3][3], 0);

    let direct = json(run(
        root,
        BakeLightingOptions {
            samples: 64,
            bounces: 0,
            mode: BakeLightingMode::Static,
            atlas_size: 64,
            output_dir: Some("direct".into()),
            ..Default::default()
        },
    ));
    let (direct, direct_probe) =
        decode(&fs::read(root.join(direct["scenes"][0]["output"].as_str().unwrap())).unwrap());
    let up = direct_probe.sh.evaluate(Vec3::Y);
    let down = direct_probe.sh.evaluate(-Vec3::Y);
    assert!(
        up.length() > down.length() * 1.2,
        "up {up:?}, down {down:?}"
    );
    assert!(probe.sh.evaluate(-Vec3::Y).x > down.x + 0.5);

    let energy = |atlas: &LightmapAtlas3d| -> Vec3 {
        (20..44)
            .flat_map(|y| (10..19).map(move |x| y * 64 + x))
            .map(|i| Vec3::from_array(std::array::from_fn(|c| half(atlas.half_pixels(0)[i][c]))))
            .sum::<Vec3>()
            / (24.0 * 9.0)
    };
    let bleed = energy(&atlas) - energy(&direct);
    assert!(
        bleed.x > 0.01 && bleed.x > bleed.y * 2.0,
        "bounce color bleed {bleed:?}"
    );
    let baked_id = scene["baked_asset_id"].as_str().unwrap();
    assert_delivered(root, baked_id, &bytes);
    let rebaked = json(run(
        root,
        BakeLightingOptions {
            samples: 8,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    assert_eq!(rebaked["scenes"][0]["asset_id"], SCENE);
    assert_eq!(rebaked["scenes"][0]["output"], scene["output"]);
    let repeated = json(run(
        root,
        BakeLightingOptions {
            samples: 8,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    assert_eq!(rebaked["scenes"], repeated["scenes"]);
}

#[test]
fn mixed_bake_cooks_signed_lightmaps_and_ambient_cubes_with_live_lights() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        let mut grid = SceneEntity::new(entity(13), "Room ambient grid");
        grid.set(&AmbientCubeGrid3d {
            min: Vec3::new(-1.2, 0.8, -0.5),
            max: Vec3::new(1.2, 1.2, 0.5),
            resolution: UVec3::new(2, 1, 1),
            irradiance: PackedU32(vec![0; 12]),
            ..Default::default()
        })
        .unwrap();
        scene.entities.push(grid);
        let point = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(8))
            .unwrap();
        let mut light = point.typed::<PointLight>().unwrap().unwrap();
        light.shadows_enabled = true;
        point.set(&light).unwrap();
        scene.entities.reverse();
    });
    cook(root);
    let options = BakeLightingOptions {
        mode: BakeLightingMode::MixedShadowmask,
        directional_lightmaps: true,
        samples: 64,
        atlas_size: 64,
        ..Default::default()
    };
    let report = json(run(root, options.clone()));
    assert_eq!(report["mode"], "mixed_shadowmask");
    assert_eq!(report["include_direct"], false);
    let bytes = read_output(root, &report);
    let (atlas, _) = decode_components(&bytes);
    assert_eq!(atlas.layer_count(), 5);
    assert!(atlas.page_layout().directional);
    assert_eq!(
        atlas.page_layout().shadowmask_lights,
        [entity(6), entity(8)]
    );
    assert!((1..4).any(|page| atlas.half_pixels(page).iter().any(|px| px[0] > 0x8000)));
    let mask = atlas.half_pixels(4);
    assert!(half(mask[32 * 64 + 32][0]) < 0.1);
    assert!(half(mask[32 * 64 + 46][0]) > 0.9);

    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    let sun = prepared
        .row(entity(6))
        .unwrap()
        .get::<DirectionalLight>()
        .unwrap();
    let point = prepared
        .row(entity(8))
        .unwrap()
        .get::<PointLight>()
        .unwrap();
    assert!(sun.shadows_enabled && point.shadows_enabled);
    let grid = prepared
        .row(entity(13))
        .unwrap()
        .get::<AmbientCubeGrid3d>()
        .unwrap();
    assert!(grid.enabled && grid.is_valid());
    let (left, right) = grid.irradiance.0.split_at(6);
    assert!(left.iter().any(|&face| face != 0) && right.iter().any(|&face| face != 0));
    assert_ne!(left, right);

    let report = json(run(
        root,
        BakeLightingOptions {
            mode: BakeLightingMode::Indirect,
            ..options
        },
    ));
    let (indirect, _) = decode_components(&read_output(root, &report));
    assert_eq!(indirect.layer_count(), 4);
    for page in 0..4 {
        assert_eq!(atlas.half_pixels(page), indirect.half_pixels(page));
    }
}

#[test]
fn constant_environment_has_matching_probe_and_atlas_energy() {
    let project = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let authored = root.join("assets/box.scene.ron");
    edit_scene(&authored, |scene| {
        scene
            .entities
            .retain(|row| [1, 9, 10, 11].map(entity).contains(&row.id));
        let mut camera = SceneEntity::new(entity(12), "IBL camera");
        camera
            .set(&CameraSource {
                enabled: true,
                ..CameraSource::pbr_3d()
            })
            .unwrap();
        camera
            .set(&EnvironmentMapSource { image: primary(21) })
            .unwrap();
        scene.entities.push(camera);
        let probe = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(11))
            .unwrap();
        probe
            .set(&Transform::from_translation(Vec3::new(1.55, 0.65, 0.0)))
            .unwrap();
    });
    write_product(root, "image", 21, &image([32, 64, 128, 255]));
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            scene: Some(authored.to_str().unwrap().into()),
            samples: 512,
            bounces: 0,
            atlas_size: 64,
            output_dir: Some(output.path().to_owned()),
            ..Default::default()
        },
    ));
    let path = Path::new(report["scenes"][0]["output"].as_str().unwrap());
    assert!(path.starts_with(output.path().canonicalize().unwrap()));
    let (atlas, probe) = decode(&fs::read(path).unwrap());
    let pixel = atlas.half_pixels(0)[32 * 64 + 32];
    let expected = Vec3::new(32.0, 64.0, 128.0) / 255.0;
    let color = Vec3::from_array(std::array::from_fn(|lane| half(pixel[lane])));
    assert!(color.abs_diff_eq(expected, 0.001), "atlas {color:?}");
    // The open floor occludes incident light in the lower hemisphere. The configured probe
    // is close to the open side, leaving nonzero sky visibility in its downward hemisphere.
    let irradiance = probe.sh.evaluate(Vec3::Y);
    assert!(
        irradiance.abs_diff_eq(expected, 0.04),
        "probe {irradiance:?}"
    );
    assert!(probe.sh.evaluate(-Vec3::Y).z < irradiance.z);
}

#[test]
fn emissive_panel_bakes_a_penumbra_between_shadow_and_open_floor() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene
            .entities
            .retain(|row| [1, 3, 4].map(entity).contains(&row.id));
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 320,
            bounces: 0,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    assert_eq!(report["probe_count"], 0);
    let relative = Path::new(report["scenes"][0]["output"].as_str().unwrap());
    assert!(relative.starts_with("assets/baked-lighting"));
    let bytes = fs::read(root.join(relative)).unwrap();
    let (atlas, _) = decode_components(&bytes);
    let band = |x: usize| {
        (29..35)
            .map(|y| half(atlas.half_pixels(0)[y * 64 + x][0]))
            .sum::<f32>()
            / 6.0
    };
    let (dark, edge, lit) = (band(32), band(40), band(46));
    assert!(
        dark + 0.01 < edge && edge + 0.01 < lit,
        "area shadow {dark}, penumbra {edge}, lit {lit}"
    );
}

#[test]
fn model_expansion_preserves_mask4_layers_and_shadow_flags_like_layers_scene() {
    use nara_asset::model::{ModelAsset, ModelNode, ModelPrimitive};
    use nara_core::Affine3A;
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::{NotShadowCaster, NotShadowReceiver};
    use nara_scene::components::ModelScene3dSource;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir_all(&assets).unwrap();
    fs::create_dir_all(root.join(".nara")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Layers'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"
        ),
    )
    .unwrap();
    fs::write(
        assets.join("layers.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    // Build a single-primitive wall model with clean lightmap UVs (modeled on wall-probe/assets/layers.scene.ron).
    let wall_mesh = MeshAsset::new(
        horizontal(1.0, 0.5, true).to_vec(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
            tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap();
    let wall_material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::WHITE,
        ..Default::default()
    })
    .unwrap();
    write_product(root, "mesh", 1, &wall_mesh.encode_cooked().unwrap());
    write_product(root, "material", 2, &wall_material.encode_cooked().unwrap());
    let wall_model = ModelAsset::new(vec![ModelNode {
        id: entity(20),
        name: "WallNode".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: primary(1),
            material: Some(primary(2)),
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap();
    write_product(root, "model", 3, &wall_model.encode_cooked().unwrap());

    let mask1 = RenderLayers::from_bits(1);
    let mask4 = RenderLayers::from_bits(4);
    let mask5 = RenderLayers::from_bits(5);

    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut barrier = SceneEntity::new(entity(1), "Barrier");
    barrier.set(&Transform::IDENTITY).unwrap();
    barrier
        .set(&ModelScene3dSource {
            model: primary(3),
            material: None,
            enable_cameras: false,
            enable_shadows: true,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    barrier.set(&mask4).unwrap();
    barrier.set(&NotShadowCaster).unwrap();
    barrier.set(&NotShadowReceiver).unwrap();
    barrier.set(&Lightmap3dSource::default()).unwrap();
    scene.entities.push(barrier);

    let mut cam1 = SceneEntity::new(entity(2), "Mask1");
    cam1.set(&mask1).unwrap();
    cam1.set(&Transform::from_xyz(5.0, 3.8, 5.8)).unwrap();
    cam1.set(&CameraSource::pbr_3d()).unwrap();
    scene.entities.push(cam1);

    let mut cam4 = SceneEntity::new(entity(3), "Mask4");
    cam4.set(&mask4).unwrap();
    cam4.set(&Transform::from_xyz(5.0, 3.8, 5.8)).unwrap();
    cam4.set(&CameraSource {
        enabled: false,
        order: 1,
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    scene.entities.push(cam4);

    let mut sun = SceneEntity::new(entity(4), "Sun");
    sun.set(&mask5).unwrap();
    sun.set(
        &Transform::from_translation(Vec3::new(0.2, 4.0, 0.2))
            .try_looking_at(Vec3::ZERO, Vec3::Z)
            .unwrap(),
    )
    .unwrap();
    sun.set(&DirectionalLight {
        intensity: 2.0,
        shadows_enabled: true,
        ..Default::default()
    })
    .unwrap();
    scene.entities.push(sun);

    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    fs::write(
        assets.join("layers.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    cook(root);

    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 16,
            bounces: 0,
            atlas_size: 32,
            ..Default::default()
        },
    ));
    let bytes = read_output(root, &report);
    let cooked = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = cooked.prepare(&registry).unwrap();

    // Verify lighting bake actually expanded the model and removed ModelScene3dSource on Barrier.
    let barrier_row = prepared.row(entity(1)).unwrap();
    assert!(
        barrier_row.get::<ModelScene3dSource>().is_none(),
        "expected lighting bake to retain the expanded model primitives"
    );

    let mut expanded_draws = 0usize;
    for row in prepared.rows() {
        if row.get::<Mesh3d>().is_some() {
            expanded_draws += 1;
            let layers = row.get::<RenderLayers>().copied().unwrap_or_default();
            assert_eq!(layers, mask4, "expanded draw must remain strictly on Mask4");
            assert!(
                !layers.intersects(mask1),
                "expanded draw must be invisible to Mask1"
            );
            assert!(
                layers.intersects(mask4),
                "expanded draw must be visible to Mask4"
            );
            assert!(
                row.get::<NotShadowCaster>().is_some(),
                "expanded draw must preserve NotShadowCaster"
            );
            assert!(
                row.get::<NotShadowReceiver>().is_some(),
                "expanded draw must preserve NotShadowReceiver"
            );
            assert!(
                row.get::<Lightmap3dSource>()
                    .and_then(|lm| lm.atlas)
                    .is_some(),
                "expanded draw must carry a bound lightmap"
            );
        }
    }
    assert_eq!(expanded_draws, 1);
}

fn assert_delivered(root: &Path, baked: &str, expected: &[u8]) {
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Baked box'\nversion = '0.1.0'\n[delivery]\nscenes = ['{baked}']\n"
        ),
    )
    .unwrap();
    cook(root);
    let archive =
        NpakArchive::open(nara_core::ProjectWorkspaceLayout::new(root).cook_archive()).unwrap();
    let baked = archive
        .read_product_kind(
            AssetProductRef::primary(baked.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    assert_eq!(baked, expected);
}

fn edit_scene(path: &Path, edit: impl FnOnce(&mut SceneDocument)) {
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    let mut scene =
        SceneDocument::parse_with(&fs::read_to_string(path).unwrap(), &schemas).unwrap();
    edit(&mut scene);
    fs::write(path, scene.to_ron_with(&schemas).unwrap()).unwrap();
}

fn run(root: &Path, options: BakeLightingOptions) -> BakeLightingReport {
    bake_project_lighting(root, &options, || false)
}

fn json(report: BakeLightingReport) -> Value {
    assert!(report.ok, "{:?}", report.diagnostics);
    serde_json::to_value(report).unwrap()
}

fn decode(bytes: &[u8]) -> (LightmapAtlas3d, IrradianceProbe3d) {
    let (atlas, probe) = decode_components(bytes);
    (atlas, probe.unwrap())
}

fn decode_components(bytes: &[u8]) -> (LightmapAtlas3d, Option<IrradianceProbe3d>) {
    let scene = CookedScene::parse(bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    let lightmap = prepared
        .row(entity(1))
        .unwrap()
        .get::<Lightmap3dSource>()
        .unwrap();
    let atlas = prepared
        .row(lightmap.atlas.unwrap())
        .unwrap()
        .get::<LightmapAtlas3d>()
        .unwrap();
    let probe = prepared
        .row(entity(11))
        .and_then(|row| row.get::<IrradianceProbe3d>())
        .cloned();
    (atlas.clone(), probe)
}

fn registry() -> CookedRegistry {
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    registry.register::<AmbientCubeGrid3d>().unwrap();
    registry
        .register::<LightmapAtlas3d>()
        .unwrap()
        .register::<Lightmap3dSource>()
        .unwrap()
        .register::<IrradianceProbe3d>()
        .unwrap()
        .register::<nara_render_data_3d::ProceduralSky>()
        .unwrap()
        .register::<nara_render_data_3d::AtmosphericSky3d>()
        .unwrap()
        .register::<nara_render_data_3d::AreaLight3d>()
        .unwrap()
        .register::<nara_render_data_3d::LightCookie3d>()
        .unwrap()
        .register::<nara_render_data_3d::MultiMesh3d>()
        .unwrap()
        .register::<nara_render_data_3d::NotShadowCaster>()
        .unwrap()
        .register::<nara_render_data_3d::NotShadowReceiver>()
        .unwrap()
        .register::<nara_render_data::RenderLayers>()
        .unwrap();
    registry
}

fn read_output(root: &Path, report: &Value) -> Vec<u8> {
    fs::read(root.join(report["scenes"][0]["output"].as_str().unwrap())).unwrap()
}

fn atlas_pixel(atlas: &LightmapAtlas3d, x: usize, y: usize) -> Vec3 {
    let pixel = atlas.half_pixels(0)[y * atlas.extent().width as usize + x];
    Vec3::from_array(std::array::from_fn(|c| half(pixel[c])))
}

fn half(word: u16) -> f32 {
    let exp = ((word >> 10) & 31) as i32;
    let fraction = f32::from(word & 1023) / 1024.0;
    if exp == 0 {
        fraction * 2.0_f32.powi(-14)
    } else {
        (1.0 + fraction) * 2.0_f32.powi(exp - 15)
    }
}

fn entity(value: u8) -> EntityUuid {
    format!("0193a100-1111-7000-8000-0000000003{value:02x}")
        .parse()
        .unwrap()
}
fn asset(value: u8) -> AssetId {
    format!("0193a100-1111-7000-8000-0000000004{value:02x}")
        .parse()
        .unwrap()
}
fn primary(value: u8) -> AssetProductRef {
    AssetProductRef::primary(asset(value))
}

fn fixture(root: &Path) {
    let assets = root.join("assets");
    fs::create_dir_all(&assets).unwrap();
    fs::create_dir_all(root.join(".nara")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Box'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"),
    )
    .unwrap();
    fs::write(
        assets.join("box.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let floor = horizontal(2.0, 0.0, true);
    let occluder = horizontal(0.43, 1.5, false);
    let panel = horizontal(0.88, 3.0, false);
    let wall = [
        Vec3::new(-2.0, 0.0, -2.0),
        Vec3::new(-2.0, 3.0, -2.0),
        Vec3::new(-2.0, 3.0, 2.0),
        Vec3::new(-2.0, 0.0, 2.0),
    ];
    let back = [
        Vec3::new(-2.0, 0.0, -2.0),
        Vec3::new(2.0, 0.0, -2.0),
        Vec3::new(2.0, 3.0, -2.0),
        Vec3::new(-2.0, 3.0, -2.0),
    ];
    for (i, (vertices, color, emissive)) in [
        (floor, Color::WHITE, Vec3::ZERO),
        (wall, Color::rgb(0.92, 0.025, 0.02), Vec3::ZERO),
        (occluder, Color::BLACK, Vec3::ZERO),
        (panel, Color::BLACK, Vec3::splat(7.0)),
        (back, Color::rgb(0.6, 0.65, 0.65), Vec3::ZERO),
    ]
    .into_iter()
    .enumerate()
    {
        let mesh_key = i as u8 + 1;
        let material_key = mesh_key + 10;
        let mesh = MeshAsset::new(
            vertices.to_vec(),
            vec![0u32, 1, 2, 0, 2, 3],
            MeshAttributes {
                tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                tex_coords_1: (i == 0).then(|| vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                ..Default::default()
            },
        )
        .unwrap();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            emissive: emissive.into(),
            ..Default::default()
        })
        .unwrap();
        write_product(root, "mesh", mesh_key, &mesh.encode_cooked().unwrap());
        write_product(
            root,
            "material",
            material_key,
            &material.encode_cooked().unwrap(),
        );
        let mut row = SceneEntity::new(entity(mesh_key), format!("Mesh {i}"));
        row.set(&Transform::default()).unwrap();
        row.set(&Mesh3d::product(primary(mesh_key))).unwrap();
        row.set(&StandardMaterial::product(primary(material_key)))
            .unwrap();
        if i == 0 {
            row.set(&Lightmap3dSource {
                uv_rect: LightmapUvRect::new(Vec2::splat(0.125), Vec2::splat(0.75)).unwrap(),
                ..Default::default()
            })
            .unwrap();
        }
        scene.entities.push(row);
    }
    let mut sun = SceneEntity::new(entity(6), "Sun");
    sun.set(
        &Transform::from_translation(Vec3::new(0.22, 1.0, 0.02))
            .try_looking_at(Vec3::ZERO, Vec3::Z)
            .unwrap(),
    )
    .unwrap();
    sun.set(&DirectionalLight {
        intensity: 100.0,
        shadows_enabled: true,
        ..Default::default()
    })
    .unwrap();
    scene.entities.push(sun);
    let mut spot = SceneEntity::new(entity(7), "Spot");
    spot.set(
        &Transform::from_translation(Vec3::new(-0.1, 2.0, 0.5))
            .try_looking_at(Vec3::new(-2.0, 1.0, 0.5), Vec3::Y)
            .unwrap(),
    )
    .unwrap();
    spot.set(&SpotLight {
        intensity: 36.0,
        ..Default::default()
    })
    .unwrap();
    scene.entities.push(spot);
    let mut point = SceneEntity::new(entity(8), "Point");
    point
        .set(&Transform::from_translation(Vec3::new(1.4, 2.4, 1.0)))
        .unwrap();
    point
        .set(&PointLight {
            intensity: 0.4,
            ..Default::default()
        })
        .unwrap();
    scene.entities.push(point);
    let mut ambient = SceneEntity::new(entity(9), "Ambient");
    ambient
        .set(&AmbientLight {
            intensity: 0.01,
            ..Default::default()
        })
        .unwrap();
    scene.entities.push(ambient);
    let mut parent = SceneEntity::new(entity(10), "Probe parent");
    parent
        .set(&Transform::from_translation(Vec3::new(0.85, 0.5, 0.0)))
        .unwrap();
    let parent_id = parent.id;
    scene.entities.push(parent);
    let mut probe = SceneEntity::new(entity(11), "Probe");
    probe.parent = Some(parent_id);
    probe
        .set(&Transform::from_translation(Vec3::new(0.43, 0.65, 0.0)))
        .unwrap();
    probe.set(&IrradianceProbe3d::default()).unwrap();
    scene.entities.push(probe);
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    fs::write(
        assets.join("box.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    cook(root);
}

fn write_product(root: &Path, label: &str, id: u8, bytes: &[u8]) {
    let asset = asset(id);
    let path = root.join(format!("assets/{label}-{id}.fixture"));
    fs::write(&path, bytes).unwrap();
    fs::write(
        path.with_extension("fixture.meta"),
        format!(r#"AssetMeta(id: "{asset}", importer: "fixture.{label}", settings: ())"#),
    )
    .unwrap();
}

fn cook(root: &Path) {
    try_cook(root).unwrap();
}

fn try_cook(root: &Path) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_importers(
        root,
        ProjectTrust::Untrusted,
        fixture_importers(),
        || false,
        |_| {},
    )
}

fn fixture_importers() -> ImporterRegistry {
    let mut importers = default_importers().unwrap();
    for (label, kind) in [
        ("mesh", NpakEntryKind::Mesh),
        ("material", NpakEntryKind::Material3d),
        ("image", NpakEntryKind::Image),
        ("model", NpakEntryKind::Model),
    ] {
        importers
            .register_path_independent_adapter(
                format!("fixture.{label}"),
                "1",
                move |bytes, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        kind,
                        bytes.to_vec(),
                        Vec::new(),
                    ))
                },
            )
            .unwrap();
    }
    importers
}

fn image(pixel: [u8; 4]) -> Vec<u8> {
    ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixel.repeat(2),
    )
    .unwrap()
    .encode_cooked()
    .unwrap()
}

fn horizontal(half: f32, y: f32, up: bool) -> [Vec3; 4] {
    let mut result = [
        Vec3::new(-half, y, half),
        Vec3::new(half, y, half),
        Vec3::new(half, y, -half),
        Vec3::new(-half, y, -half),
    ];
    if !up {
        result.reverse();
    }
    result
}

#[test]
fn non_shadow_casting_panel_lights_receiver_and_probe() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene
            .entities
            .retain(|row| [1, 4, 10, 11].map(entity).contains(&row.id));
        let panel = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(4))
            .unwrap();
        panel.set(&nara_render_data_3d::NotShadowCaster).unwrap();
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 128,
            bounces: 1,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let (atlas, probe) = decode(&read_output(root, &report));
    assert!(half(atlas.half_pixels(0)[32 * 64 + 32][0]) > 0.01);
    assert!(probe.sh.evaluate(Vec3::Y).x > 0.01);
}
