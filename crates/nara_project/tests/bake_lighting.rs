#![cfg(feature = "delivery")]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use nara_asset::{
    AssetMeta, AssetProductRef, BAKED_SCENE_IMPORTER, ImportedBundle, NpakEntryKind,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
};
use nara_core::{AssetId, Color, EntityUuid, Vec2, Vec3};
use nara_project::workflow::{
    ProjectTrust, builtin_subsystem_schemas,
    delivery::{cook_project_with_importers, default_importers},
};
use nara_render_data::{IrradianceProbe3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::{
        AmbientLight, DirectionalLight, Mesh3dSource, PointLight, SpotLight, StandardMaterialSource,
    },
    cooked::{CookedRegistry, CookedScene},
    spatial::Transform3d,
};
use serde_json::Value;

const SCENE: &str = "0193a100-1111-7000-8000-000000000251";

#[test]
fn cornell_box_bakes_deterministic_hdr_atlas_and_directional_sh() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let dry = json(run(
        root,
        &["--dry-run", "--atlas-size", "63", "--output-dir", "dry"],
    ));
    assert!(dry["dry_run"].as_bool().unwrap());
    assert_eq!(dry["atlas_size"], 64);
    assert_eq!(dry["probe_count"], 1);
    assert_eq!(dry["atlas_texel_coverage"], 48 * 48);
    assert!(dry["scenes"][0]["content_hash"].is_null());
    assert!(!root.join("dry").exists());
    let args = [
        "--scene",
        "assets/box.scene.ron",
        "--samples",
        "64",
        "--bounces",
        "2",
        "--atlas-size",
        "64",
        "--output-dir",
        "assets/baked",
    ];
    let baked = json(run(root, &args));
    let repeated = json(run(root, &args));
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
        &[
            "--samples",
            "64",
            "--bounces",
            "0",
            "--atlas-size",
            "64",
            "--output-dir",
            "direct",
        ],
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
        let ambient = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(9))
            .unwrap();
        ambient
            .set(&AmbientLight {
                color: Color::rgb(0.25, 0.5, 1.0),
                intensity: 0.5,
            })
            .unwrap();
        let probe = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(11))
            .unwrap();
        probe
            .set(&Transform3d::from_translation(Vec3::new(1.55, 0.65, 0.0)))
            .unwrap();
    });
    let report = json(run(
        root,
        &[
            "--project",
            root.to_str().unwrap(),
            "--scene",
            authored.to_str().unwrap(),
            "--samples",
            "512",
            "--bounces",
            "0",
            "--atlas-size",
            "64",
            "--output-dir",
            output.path().to_str().unwrap(),
        ],
    ));
    let path = Path::new(report["scenes"][0]["output"].as_str().unwrap());
    assert_eq!(path.parent().unwrap(), output.path());
    let (atlas, probe) = decode(&fs::read(path).unwrap());
    let pixel = atlas.half_pixels(0)[32 * 64 + 32];
    let expected = Vec3::new(0.125, 0.25, 0.5);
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
    let report = json(run(
        root,
        &["--samples", "320", "--bounces", "0", "--atlas-size", "64"],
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

fn assert_delivered(root: &Path, baked: &str, expected: &[u8]) {
    let archive = NpakArchive::open(root.join(".nara/game.npak")).unwrap();
    let mut importers = default_importers().unwrap();
    for (label, kind, ids) in [
        ("mesh", NpakEntryKind::Mesh, 1..=5),
        ("material", NpakEntryKind::Material3d, 11..=15),
    ] {
        let importer = format!("fixture.{label}");
        importers
            .register_path_independent_adapter(&importer, "1", move |bytes, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    kind,
                    bytes.to_vec(),
                    Vec::new(),
                ))
            })
            .unwrap();
        for id in ids {
            let path = root.join(format!("assets/{label}-{id}.fixture"));
            fs::write(&path, archive.read_product_kind(primary(id), kind).unwrap()).unwrap();
            let asset = asset(id);
            fs::write(
                path.with_extension("fixture.meta"),
                format!(r#"AssetMeta(id: "{asset}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        }
    }
    drop(archive);
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Baked box'\nversion = '0.1.0'\n[delivery]\nscenes = ['{baked}']\n"
        ),
    )
    .unwrap();
    let archive =
        cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {})
            .unwrap();
    let archive = NpakArchive::open(archive.archive).unwrap();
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

#[test]
fn bake_cli_errors_use_the_workflow_json_envelope() {
    let project = tempfile::tempdir().unwrap();
    let invalid = run(project.path(), &["--samples", "0"]);
    assert_eq!(invalid.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["ok"], false);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.cli.invalid_arguments"
    );
    let missing = run(project.path(), &[]);
    assert!(!missing.status.success());
    let report: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        report["diagnostics"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["bake-lighting", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    report
}

fn decode(bytes: &[u8]) -> (LightmapAtlas3d, IrradianceProbe3d) {
    let (atlas, probe) = decode_components(bytes);
    (atlas, probe.unwrap())
}

fn decode_components(bytes: &[u8]) -> (LightmapAtlas3d, Option<IrradianceProbe3d>) {
    let scene = CookedScene::parse(bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    registry
        .register::<LightmapAtlas3d>()
        .unwrap()
        .register::<Lightmap3dSource>()
        .unwrap()
        .register::<IrradianceProbe3d>()
        .unwrap();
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
    let mut payloads = Vec::new();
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
                tex_coords_1: (i == 0).then(|| vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]),
                ..Default::default()
            },
        )
        .unwrap();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            emissive,
            ..Default::default()
        })
        .unwrap();
        payloads.push((
            asset(mesh_key),
            NpakEntryKind::Mesh,
            mesh.encode_cooked().unwrap(),
        ));
        payloads.push((
            asset(material_key),
            NpakEntryKind::Material3d,
            material.encode_cooked().unwrap(),
        ));
        let mut row = SceneEntity::new(entity(mesh_key), format!("Mesh {i}"));
        row.set(&Transform3d::default()).unwrap();
        row.set(&Mesh3dSource {
            mesh: primary(mesh_key),
        })
        .unwrap();
        row.set(&StandardMaterialSource {
            material: primary(material_key),
        })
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
    sun.set(&Transform3d::looking_at(Vec3::new(0.22, 1.0, 0.02), Vec3::ZERO, Vec3::Z).unwrap())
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
        &Transform3d::looking_at(
            Vec3::new(-0.1, 2.0, 0.5),
            Vec3::new(-2.0, 1.0, 0.5),
            Vec3::Y,
        )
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
        .set(&Transform3d::from_translation(Vec3::new(1.4, 2.4, 1.0)))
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
        .set(&Transform3d::from_translation(Vec3::new(0.85, 0.5, 0.0)))
        .unwrap();
    let parent_id = parent.id;
    scene.entities.push(parent);
    let mut probe = SceneEntity::new(entity(11), "Probe");
    probe.parent = Some(parent_id);
    probe
        .set(&Transform3d::from_translation(Vec3::new(0.43, 0.65, 0.0)))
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
    let entries: Vec<_> = payloads
        .iter()
        .map(|(id, kind, bytes)| NpakInput::new(*id, *kind, bytes, NpakCompression::None))
        .collect();
    fs::write(root.join(".nara/game.npak"), encode_npak(&entries).unwrap()).unwrap();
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
