use std::process::Command;

use nara_asset::model::{
    ModelCameraProjection, ModelLightKind, MorphDelta3d, ShadingModel3d, TextureUvSet,
};
use nara_cook::delivery::{ExportTarget, export_project_for_target};
use nara_core::{LinearRgb, Vec2};
use nara_reflect::ComponentFieldPathSegment;

use super::*;

const MODELS: [(&str, &[u8], &str); 5] = [
    (
        "rigged.glb",
        include_bytes!("RiggedSimple/RiggedSimple.glb"),
        "a3f0ba10-0200-7000-8000-000000000001",
    ),
    (
        "packed_joints.gltf",
        include_bytes!("packed_joints.gltf"),
        "a3f0ba10-0200-7000-8000-000000000002",
    ),
    (
        "morph.gltf",
        include_bytes!("morph.gltf"),
        "a3f0ba10-0200-7000-8000-000000000003",
    ),
    (
        "cameras_lights.gltf",
        include_bytes!("cameras_lights.gltf"),
        "a3f0ba10-0200-7000-8000-000000000004",
    ),
    (
        "materials.gltf",
        include_bytes!("materials.gltf"),
        "a3f0ba10-0200-7000-8000-000000000005",
    ),
];

#[test]
fn cook_preserves_advanced_gltf_data_and_reuses_all_imports() {
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let cold = cook(project.path());
    assert_eq!((cold.cache_hits, cold.cache_misses), (0, MODELS.len()));
    let cold_bytes = fs::read(&cold.archive).unwrap();
    let warm = cook(project.path());
    assert_eq!((warm.cache_hits, warm.cache_misses), (MODELS.len(), 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), cold_bytes);
    verify(&RuntimeAssetSource::from_npak(&warm.archive).unwrap());
}

#[test]
fn obj_multi_library_cook_tracks_only_the_inputs_used_by_diffuse_conversion() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let id = "a3f0ba10-0200-7000-8000-000000000007";
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'OBJ surfaces'\nversion = '0.1.0'\n[delivery]\nassets = ['{id}']\n"
        ),
    )
    .unwrap();
    fs::write(
        assets.join("piece.obj"),
        concat!(
            "mtllib a.mtl b.mtl\nusemtl paint\n",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n",
            "usemtl undefined\nf 1/1 2/2 3/3\n",
        ),
    )
    .unwrap();
    let earlier = "newmtl paint\nKd 1 0 0\nmap_Kd superseded.png\n";
    let selected = concat!(
        "newmtl paint\nKd 0 1 0\nsharpness 60\nmap_Kd diffuse.jpg\n",
        "map_Ks specular.png\nmap_Ka ambient.png\n",
    );
    fs::write(assets.join("a.mtl"), earlier).unwrap();
    fs::write(assets.join("b.mtl"), selected).unwrap();
    fs::write(assets.join("diffuse.jpg"), include_bytes!("pixel.png")).unwrap();
    for (name, source_id, importer) in [
        ("piece.obj", id, "nara.baozi"),
        ("a.mtl", "a3f0ba10-0200-7000-8000-000000000008", "nara.raw"),
        ("b.mtl", "a3f0ba10-0200-7000-8000-000000000009", "nara.raw"),
        (
            "diffuse.jpg",
            "a3f0ba10-0200-7000-8000-000000000010",
            "nara.raw",
        ),
    ] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id:"{source_id}",importer:"{importer}",settings:())"#),
        )
        .unwrap();
    }
    let cold = cook(root);
    assert_eq!((cold.cache_hits, cold.cache_misses), (0, 1));
    let warm = cook(root);
    assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
    let source = RuntimeAssetSource::from_npak(&warm.archive).unwrap();
    let model = load(&source, primary(id), ModelAssetLoader);
    let [paint, fallback] = model.value().nodes()[0].primitives.as_slice() else {
        panic!("expected separate draws for the declared and undefined materials");
    };
    let paint = load(&source, paint.material.unwrap(), Material3dAssetLoader);
    let fallback = load(&source, fallback.material.unwrap(), Material3dAssetLoader);
    let paint = paint.value().descriptor();
    assert_eq!(paint.base_color, Color::rgb(0.0, 1.0, 0.0));
    let image = load(
        &source,
        paint
            .base_color_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap(),
        ImageAssetLoader,
    );
    assert_pixel(image.value(), ImageColorSpace::Srgb, [64, 128, 240, 192]);
    assert_eq!(fallback.value().descriptor().base_color, Color::WHITE);
    drop(source);
    fs::write(assets.join("a.mtl"), format!("{earlier}# edit\n")).unwrap();
    let edited = cook(root);
    assert_eq!((edited.cache_hits, edited.cache_misses), (0, 1));
    fs::write(assets.join("b.mtl"), format!("{selected}# edit\n")).unwrap();
    let edited = cook(root);
    assert_eq!((edited.cache_hits, edited.cache_misses), (0, 1));
}

#[test]
#[ignore = "builds and launches a standalone release executable"]
fn export_loads_advanced_gltf_products_outside_the_project() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("project");
    let output = temporary.path().join("distribution");
    write_project(&root);
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let asset = checkout.join("crates/nara_asset");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"
[package]
name = "nara-baozi-export-probe"
version = "0.1.0"
edition = "2024"

[workspace]
resolver = "3"

[dependencies]
nara_asset = {{ path = {:?}, default-features = false, features = ["cooked", "runtime"] }}

[[bin]]
name = "game"
path = "src/main.rs"
"#,
            asset
        ),
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), include_str!("export_game.txt")).unwrap();
    fs::copy(checkout.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    let report = export_project_for_target(
        &root,
        &output,
        nara_cook::delivery::ExportOptions {
            target: Some(ExportTarget::Host),
            ..Default::default()
        },
        ProjectTrust::Trusted,
        || false,
        |event| eprintln!("{event:?}"),
    )
    .unwrap();
    assert_eq!(report.cache_misses, MODELS.len());
    verify(&RuntimeAssetSource::from_npak(&report.archive).unwrap());
    let run = Command::new(report.executable.unwrap())
        .current_dir(temporary.path())
        .args(MODELS.map(|(_, _, id)| id))
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8(run.stdout).unwrap().trim(),
        "Loaded 5 cooked models"
    );
}

fn write_project(root: &Path) {
    let assets = root.join("assets");
    fs::create_dir_all(&assets).unwrap();
    let ids = MODELS.map(|(_, _, id)| id);
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Advanced glTF'\nversion = '0.1.0'\n[delivery]\nassets = {ids:?}\n"
        ),
    )
    .unwrap();
    for (name, bytes, id, importer) in MODELS
        .map(|(name, bytes, id)| (name, bytes, id, "nara.baozi"))
        .into_iter()
        .chain([(
            "pixel.png",
            include_bytes!("pixel.png").as_slice(),
            "a3f0ba10-0200-7000-8000-000000000006",
            "nara.image",
        )])
    {
        fs::write(assets.join(name), bytes).unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id:"{id}",importer:"{importer}",settings:())"#),
        )
        .unwrap();
    }
}

fn verify(source: &RuntimeAssetSource) {
    let [rigged, packed, morph, attachments, materials] =
        MODELS.map(|(_, _, id)| load(source, primary(id), ModelAssetLoader));
    check_skin(source, rigged.value(), ["Bone", "Bone.001"]);
    let clip = load(
        source,
        rigged.value().animation_clips()[0],
        PropertyAnimationLoader,
    );
    assert_eq!(clip.value().tracks().len(), 3);
    for track in clip.value().tracks() {
        assert_eq!(
            track.target_child,
            Some(node(rigged.value(), "Bone.001").id)
        );
        assert_eq!(track.keyframes().len(), 50);
    }
    check_skin(source, packed.value(), ["Root", "Tip"]);
    check_morph(source, morph.value());
    check_attachments(attachments.value());
    check_materials(source, materials.value());
}

fn check_skin(source: &RuntimeAssetSource, model: &ModelAsset, names: [&str; 2]) {
    let node = model
        .nodes()
        .iter()
        .find(|node| node.skin.is_some())
        .unwrap();
    let skin = node.skin.as_ref().unwrap();
    let skeleton = load(source, skin.skeleton, SkeletonAssetLoader);
    let joints: Vec<_> = skin
        .joints
        .iter()
        .map(|&id| model.nodes()[id as usize].name.as_str())
        .collect();
    assert_eq!(joints, names);
    let mesh = load(source, node.primitives[0].mesh, MeshAssetLoader);
    mesh.value().validate_skin(skeleton.value()).unwrap();
    if names == ["Root", "Tip"] {
        for (position, skin) in mesh
            .value()
            .positions()
            .iter()
            .zip(mesh.value().attributes().skin.as_ref().unwrap())
        {
            let mut weights = [0.0; 2];
            for (joint, weight) in skin.joints.into_iter().zip(skin.weights) {
                weights[usize::from(joint)] += weight;
            }
            assert_eq!(
                weights,
                if position.y < 0.0 {
                    [1.0, 0.0]
                } else {
                    [0.25, 0.75]
                }
            );
        }
    }
}

fn check_morph(source: &RuntimeAssetSource, model: &ModelAsset) {
    let original = node(model, "MorphDefault");
    let overridden = node(model, "MorphOverride");
    assert_eq!(original.primitives, overridden.primitives);
    assert_eq!(original.morph_weights, None);
    assert_eq!(
        overridden.morph_weights.as_deref(),
        Some([0.75, 0.125].as_slice())
    );
    let mesh = load(source, original.primitives[0].mesh, MeshAssetLoader);
    let mesh = mesh.value();
    assert_eq!(mesh.default_morph_weights(), [0.25, 0.5]);
    let [sparse, dense] = mesh.morph_targets() else {
        panic!("expected both morph targets")
    };
    for (stream, value) in [
        (&sparse.positions, Vec3::new(0.0, 0.0, -0.5)),
        (&sparse.normals, Vec3::new(0.0, 0.5, 0.125)),
        (&sparse.tangents, Vec3::new(0.0, 0.25, 0.0)),
    ] {
        assert_eq!(
            *stream,
            Some(MorphDelta3d::Sparse {
                indices: vec![1],
                values: vec![value]
            })
        );
    }
    assert_eq!(
        dense.positions,
        Some(MorphDelta3d::Dense(vec![
            Vec3::NEG_Y * 0.25,
            Vec3::NEG_X * 0.25,
            Vec3::Y * 0.25
        ]))
    );
    let clip = load(source, model.animation_clips()[0], PropertyAnimationLoader);
    assert_eq!(clip.value().tracks().len(), 2);
    for (index, track) in clip.value().tracks().iter().enumerate() {
        assert_eq!(track.target_child, Some(overridden.id));
        assert_eq!(track.component.as_str(), "nara.MorphWeights3d");
        assert_eq!(
            track.path.segments(),
            [
                ComponentFieldPathSegment::field("weights"),
                ComponentFieldPathSegment::index(index as u32),
            ]
        );
        assert_eq!(
            track.sample(Duration::from_millis(250)).as_ref(),
            &KeyframeValue::F32(0.5)
        );
    }
}

fn check_attachments(model: &ModelAsset) {
    let perspective = node(model, "Perspective").camera.as_ref().unwrap();
    assert_eq!(
        perspective.projection,
        ModelCameraProjection::Perspective {
            vertical_fov: 0.75,
            aspect_ratio: Some(1.5),
            near: 0.125,
            far: Some(64.0),
        }
    );
    assert_eq!(perspective.local_axes.forward, Vec3::Z);
    assert_eq!(perspective.local_axes.right, Vec3::NEG_X);
    assert_eq!(
        node(model, "Orthographic")
            .camera
            .as_ref()
            .unwrap()
            .projection,
        ModelCameraProjection::Orthographic {
            half_width: 3.0,
            half_height: 2.0,
            near: 0.25,
            far: 32.0
        }
    );
    for (name, kind, intensity, color) in [
        (
            "Sun",
            ModelLightKind::Directional,
            2.0,
            LinearRgb::new(1.0, 0.75, 0.5),
        ),
        (
            "Point",
            ModelLightKind::Point { range: Some(6.0) },
            16.0,
            LinearRgb::new(0.25, 0.5, 1.0),
        ),
        (
            "Spot",
            ModelLightKind::Spot {
                range: Some(12.0),
                inner_angle: 0.125,
                outer_angle: 0.5,
            },
            32.0,
            LinearRgb::new(0.5, 1.0, 0.25),
        ),
    ] {
        let light = node(model, name).light.as_ref().unwrap();
        assert_eq!(
            (light.kind, light.intensity, light.color),
            (kind, intensity, color)
        );
        assert_eq!(light.local_axes.forward, Vec3::Z);
    }
}

fn check_materials(source: &RuntimeAssetSource, model: &ModelAsset) {
    let material = |name| {
        load(
            source,
            node(model, name).primitives[0].material.unwrap(),
            Material3dAssetLoader,
        )
    };
    let layered = material("LayeredSample");
    let layered = layered.value().descriptor();
    let unlit = material("UnlitSample");
    let unlit = unlit.value().descriptor();
    assert_eq!(layered.shading_model, ShadingModel3d::Pbr);
    assert_eq!(
        layered.emissive,
        nara_core::LinearRgb::new(0.875, 1.75, 2.625)
    );
    assert_eq!(
        (
            layered.clearcoat_factor,
            layered.clearcoat_roughness,
            layered.clearcoat_normal_scale
        ),
        (0.625, 0.375, 0.5)
    );
    assert_eq!(
        layered.sheen_color,
        nara_core::LinearRgb::new(0.125, 0.375, 0.625)
    );
    assert_eq!(layered.sheen_roughness, 0.5);
    assert_eq!(unlit.shading_model, ShadingModel3d::Unlit);
    assert_eq!(unlit.base_color, Color::rgba(0.375, 0.625, 0.875, 1.0));
    for (index, (slot, set_1)) in [
        (layered.base_color_texture.as_ref(), true),
        (layered.metallic_roughness_texture.as_ref(), false),
        (layered.normal_texture.as_ref(), false),
        (layered.occlusion_texture.as_ref(), true),
        (layered.emissive_texture.as_ref(), true),
        (layered.clearcoat_texture.as_ref(), false),
        (layered.clearcoat_roughness_texture.as_ref(), true),
        (layered.clearcoat_normal_texture.as_ref(), false),
        (layered.sheen_color_texture.as_ref(), true),
        (layered.sheen_roughness_texture.as_ref(), false),
        (unlit.base_color_texture.as_ref(), true),
    ]
    .into_iter()
    .enumerate()
    {
        let slot = slot.unwrap();
        let i = (index + 1) as f32;
        assert_eq!(
            slot.uv_set,
            if set_1 {
                TextureUvSet::Uv1
            } else {
                TextureUvSet::Uv0
            }
        );
        assert_eq!(slot.uv_transform.offset, Vec2::new(i / 32.0, -i / 64.0));
        assert_eq!(
            slot.uv_transform.scale,
            Vec2::new(1.0 + i / 16.0, 1.0 - i / 32.0)
        );
        assert_eq!(
            slot.uv_transform.rotation,
            if index % 2 == 0 { -i / 32.0 } else { i / 32.0 }
        );
        let image = load(
            source,
            slot.texture.product_ref().unwrap(),
            ImageAssetLoader,
        );
        let color = if matches!(index, 0 | 4 | 8 | 10) {
            ImageColorSpace::Srgb
        } else {
            ImageColorSpace::Linear
        };
        assert_pixel(image.value(), color, [64, 128, 240, 192]);
    }
}

fn node<'a>(model: &'a ModelAsset, name: &str) -> &'a nara_asset::model::ModelNode {
    model
        .nodes()
        .iter()
        .find(|node| node.name == name)
        .unwrap_or_else(|| panic!("missing node {name}"))
}
