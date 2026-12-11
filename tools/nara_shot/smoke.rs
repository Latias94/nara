use std::{env, ffi::OsString, fs, path::Path};

use nara::{
    asset::{
        AssetProductRef, NpakEntryKind,
        cooked::{NpakCompression, NpakInput, encode_npak},
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::{
            Material3dAsset, Material3dDescriptor, MaterialAlphaMode, ModelAsset, ModelNode,
            ModelPrimitive,
        },
    },
    core::{Affine3A, AssetId, Vec2, Vec3},
    reflect::{ComponentSchemaCatalog, Schema},
    render3d::{RenderLayers, geometry},
    scene::{
        SceneError,
        authoring::{SceneDocument, SceneEntity},
        components::{Camera3dSource, Mesh3dSource, StandardMaterialSource},
        cook::cook_flattened_scene,
        spatial::Transform3d,
    },
};

use crate::{
    args::{self, Command},
    capture,
    wire::{CaptureAovEvidence, CaptureCameraPose, CaptureReport},
};

const SCENE_ID: &str = "0193f300-657f-7000-8000-000000000001";
const MAIN_CAMERA: &str = "0193f300-657f-7000-8000-000000000002";
const DETAIL_CAMERA: &str = "0193f300-657f-7000-8000-000000000003";
const MESH_ID: &str = "0193f300-657f-7000-8000-000000000004";
const FIRST_QUAD: &str = "0193f300-657f-7000-8000-000000000005";
const SECOND_QUAD: &str = "0193f300-657f-7000-8000-000000000006";
const DETAIL_QUAD: &str = "0193f300-657f-7000-8000-000000000007";
const MASKED_QUAD: &str = "0193f300-657f-7000-8000-000000000008";
const MASKED_MATERIAL: &str = "0193f300-657f-7000-8000-000000000009";

fn cook_authoring(source: &str) -> Vec<u8> {
    let schemas = nara::render_data::builtin_render_data_schemas().unwrap();
    let scene = SceneDocument::parse_with(source, &schemas).unwrap();
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    cook_flattened_scene(&scene, &catalog).unwrap().bytes
}

fn capture_archive(
    archive: &Path,
    out: &Path,
    settings: &[&str],
) -> Result<CaptureReport, capture::CaptureError> {
    let arguments = [
        "--archive".into(),
        archive.as_os_str().to_owned(),
        "--out".into(),
        out.as_os_str().to_owned(),
    ]
    .into_iter()
    .chain(settings.iter().map(OsString::from))
    .collect();
    let Command::Capture(options, out) = args::parse(arguments).unwrap() else {
        panic!("expected capture options");
    };
    capture::run(&options, &out)
}

#[test]
fn preview_rejects_image_products_on_heightfield_sources_before_scene_commit() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("scene.npak");
    let out = dir.path().join("shot.png");
    let asset = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    for component in ["nara.Terrain3dSource", "nara.FoliageField3dSource"] {
        let scene = cook_authoring(&format!(
            r#"Scene(version: 1, id: "{SCENE_ID}", entities: [(
            id: "{FIRST_QUAD}", name: "World", components: {{ "{component}": (heightfield: "{MESH_ID}") }},
        )])"#
        ));
        let bytes = encode_npak(&[
            NpakInput::new(
                SCENE_ID.parse().unwrap(),
                NpakEntryKind::Scene,
                &scene,
                NpakCompression::None,
            ),
            NpakInput::new(
                MESH_ID.parse().unwrap(),
                NpakEntryKind::Image,
                &asset,
                NpakCompression::None,
            ),
        ])
        .unwrap();
        fs::write(&archive, bytes).unwrap();
        let error = capture_archive(&archive, &out, &[]).unwrap_err();
        let capture::CaptureError::Scene(error) = error else {
            panic!("{error}")
        };
        let SceneError::DependencyValidationFailed { scene_id, message } = *error else {
            panic!("{error}")
        };
        assert_eq!(scene_id, SCENE_ID.parse().unwrap());
        for text in [
            FIRST_QUAD,
            MESH_ID,
            &format!("{component}.heightfield"),
            "Image",
            "Heightfield",
        ] {
            assert!(message.contains(text), "{message}");
        }
        assert!(!out.exists());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_authored_lightmaps_on_meshes_and_model_ancestors() {
    const MODEL: &str = "0193f300-657f-7000-8000-000000000010";
    const ATLAS: &str = "0193f300-657f-7000-8000-000000000011";
    let scene = cook_authoring(&format!(
        r#"Scene(version: 1, id: "{SCENE_ID}", entities: [
        (id: "{MAIN_CAMERA}", name: "Main", components: {{
            "nara.Transform3d": (translation: (0.0, 0.0, 4.0)),
            "nara.Camera3dSource": (),
            "nara.Projection3dSource": (orthographic_height: 2.0),
        }}),
        (id: "{ATLAS}", name: "Baked pages", components: {{
            "nara.LightmapAtlas3d": (data: (width: 1, height: 1, pages: [[16384, 0, 0, 15360], [0, 0, 16384, 15360]])),
        }}),
        (id: "{FIRST_QUAD}", name: "Direct", components: {{
            "nara.Transform3d": (translation: (-1.0, 0.0, 0.0)),
            "nara.Mesh3dSource": (mesh: "{MESH_ID}"),
            "nara.Lightmap3dSource": (atlas: "{ATLAS}", uv_set: {{ "Uv0": () }}),
        }}),
        (id: "{SECOND_QUAD}", name: "Inherited", components: {{
            "nara.Transform3d": (translation: (1.0, 0.0, 0.0)),
            "nara.ModelScene3dSource": (model: "{MODEL}"),
            "nara.Lightmap3dSource": (atlas: "{ATLAS}", layer: 1, uv_set: {{ "Uv0": () }}, intensity: 0.75),
        }}),
    ])"#
    ));
    let mesh_id = MESH_ID.parse().unwrap();
    let mesh = geometry::quad(Vec2::ONE).unwrap().encode_cooked().unwrap();
    let model = ModelAsset::new(vec![ModelNode {
        id: DETAIL_QUAD.parse().unwrap(),
        name: "Child quad".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: AssetProductRef::primary(mesh_id),
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap()
    .encode_cooked()
    .unwrap();
    let export = env::var_os("NARA_SHOT_SMOKE_OUT");
    let dir = match export.as_deref() {
        Some(root) => tempfile::Builder::new()
            .prefix("nara-baked-lightmaps-")
            .tempdir_in(root),
        None => tempfile::tempdir(),
    }
    .unwrap();
    let folder = dir.path().to_path_buf();
    let _cleanup = if export.is_some() {
        eprintln!("Capture evidence: {}", dir.keep().display());
        None
    } else {
        Some(dir)
    };
    let archive = folder.join("scene.npak");
    fs::write(
        &archive,
        encode_npak(&[
            NpakInput::new(
                SCENE_ID.parse().unwrap(),
                NpakEntryKind::Scene,
                &scene,
                NpakCompression::None,
            ),
            NpakInput::new(mesh_id, NpakEntryKind::Mesh, &mesh, NpakCompression::None),
            NpakInput::new(
                MODEL.parse().unwrap(),
                NpakEntryKind::Model,
                &model,
                NpakCompression::None,
            ),
        ])
        .unwrap(),
    )
    .unwrap();
    let out = folder.join("shot.png");
    let report = capture_archive(
        &archive,
        &out,
        &["--width", "96", "--height", "48", "--steps", "0"],
    )
    .unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    let image = image::open(out).unwrap().into_rgba8();
    let direct = image.get_pixel(24, 24);
    let inherited = image.get_pixel(72, 24);
    assert!(
        direct[0] >= 200
            && direct[0].saturating_sub(direct[1].max(direct[2])) >= 150
            && direct[3] == 255,
        "{direct:?}"
    );
    // Default 3D AgX tone mapping desaturates bright linear blue `(0, 0, 1.5)` to ~`[97, 97, 226]`.
    assert!(
        inherited[2] >= 200
            && inherited[2].saturating_sub(inherited[0].max(inherited[1])) >= 120
            && inherited[2] >= inherited[0].max(inherited[1]).saturating_mul(2)
            && inherited[3] == 255,
        "{inherited:?}"
    );
}

fn write_archive(path: &Path) {
    let mesh_id: AssetId = MESH_ID.parse().unwrap();
    let mesh = geometry::quad(Vec2::splat(2.0))
        .unwrap()
        .encode_cooked()
        .unwrap();
    let mask = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: MaterialAlphaMode::Mask { cutoff: 0.5 },
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    for (id, name, eye, msaa_4x) in [
        (MAIN_CAMERA, "Main", Vec3::new(0.0, 0.0, 4.0), true),
        (DETAIL_CAMERA, "Detail", Vec3::new(2.6, 0.0, 4.0), false),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), name);
        row.set(&Camera3dSource {
            msaa_4x,
            ..Default::default()
        })
        .unwrap();
        row.set(&Transform3d::looking_at(eye, Vec3::ZERO, Vec3::Y).unwrap())
            .unwrap();
        if id == DETAIL_CAMERA {
            row.set(&RenderLayers::DEFAULT.with(1)).unwrap();
        }
        scene.entities.push(row);
    }
    for (id, translation) in [
        (FIRST_QUAD, Vec3::ZERO),
        (SECOND_QUAD, Vec3::new(0.75, 0.0, 0.0001)),
        (DETAIL_QUAD, Vec3::new(0.0, 1.5, 0.2)),
        (MASKED_QUAD, Vec3::new(0.0, -1.5, 0.2)),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), "Quad");
        row.set(&Transform3d::from_translation(translation))
            .unwrap();
        row.set(&Mesh3dSource {
            mesh: AssetProductRef::primary(mesh_id),
        })
        .unwrap();
        if id == DETAIL_QUAD {
            row.set(&RenderLayers::layer(1)).unwrap();
        } else if id == MASKED_QUAD {
            row.set(&StandardMaterialSource {
                material: AssetProductRef::primary(MASKED_MATERIAL.parse().unwrap()),
            })
            .unwrap();
        }
        scene.entities.push(row);
    }
    let schemas =
        ComponentSchemaCatalog::from_components([RenderLayers::type_schema().unwrap()]).unwrap();
    let scene = cook_flattened_scene(&scene, &schemas).unwrap();
    let bytes = encode_npak(&[
        NpakInput::new(
            SCENE_ID.parse().unwrap(),
            NpakEntryKind::Scene,
            &scene.bytes,
            NpakCompression::None,
        ),
        NpakInput::new(mesh_id, NpakEntryKind::Mesh, &mesh, NpakCompression::None),
        NpakInput::new(
            MASKED_MATERIAL.parse().unwrap(),
            NpakEntryKind::Material3d,
            &mask,
            NpakCompression::None,
        ),
    ])
    .unwrap();
    fs::write(path, bytes).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_multiple_cameras_with_aovs_and_visual_probes() {
    let export = env::var_os("NARA_SHOT_SMOKE_OUT");
    let dir = match &export {
        Some(root) => tempfile::Builder::new()
            .prefix("nara-shot-")
            .tempdir_in(root),
        None => tempfile::tempdir(),
    }
    .unwrap();
    let folder = dir.path().to_path_buf();
    let _cleanup = if export.is_some() {
        eprintln!("Capture evidence: {}", dir.keep().display());
        None
    } else {
        Some(dir)
    };
    let archive = folder.join("scene.npak");
    let out = folder.join("shot.png");
    write_archive(&archive);
    let args = [
        OsString::from("--archive"),
        archive.into_os_string(),
        "--out".into(),
        out.into_os_string(),
    ]
    .into_iter()
    .chain(
        [
            "--camera",
            MAIN_CAMERA,
            "--camera",
            "Detail",
            "--camera",
            "2d:0,0",
            "--width",
            "96",
            "--height",
            "64",
            "--steps",
            "3",
            "--frames",
            "2",
            "--default-light",
            "--aov",
            "3d.depth",
            "--aov",
            "3d.normal",
            "--aov",
            "entity_id",
            "--probe",
            "zfight",
            "--probe",
            "missing_mat",
            "--probe",
            "luma_hist",
        ]
        .map(OsString::from),
    )
    .collect();
    let Command::Capture(options, out) = args::parse(args).unwrap() else {
        panic!("expected capture");
    };
    let report = capture::run(&options, &out)
        .unwrap_or_else(|error| crate::failure(error.code(), &error.to_string()));
    if export.is_some() {
        let file = fs::File::create(folder.join("report.json")).unwrap();
        serde_json::to_writer_pretty(file, &report).unwrap();
    }
    assert!(report.ok, "{:?}", report.diagnostics);
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["scene_id"], SCENE_ID);
    assert_eq!(json["camera"]["entity_id"], MAIN_CAMERA);
    assert_eq!(json["views"][1]["selector"], "name:Detail");
    assert_eq!(json["som_mapping"].as_array().unwrap().len(), 4);
    for view in json["views"].as_array().unwrap() {
        assert!(view.get("som_mapping").is_none());
    }
    let report: CaptureReport = serde_json::from_value(json).unwrap();
    let evidence = report.evidence.unwrap();
    assert_eq!(evidence.steps, 3);
    assert_eq!(evidence.fixed_dt_ns, 16_666_667);
    assert_eq!(evidence.frame_metrics.len(), 2);
    for frame in &evidence.frame_metrics {
        assert!(frame.render_ns > 0);
        assert_eq!(frame.view_draw_calls.len(), 3);
        assert_eq!(frame.draw_calls, frame.view_draw_calls.iter().sum::<u64>());
    }
    assert_eq!(evidence.views[0].image, evidence.primary);
    assert_ne!(
        evidence.views[0].image.image_blake3,
        evidence.views[1].image.image_blake3
    );
    for (index, view) in evidence.views[..2].iter().enumerate() {
        let camera = &view.image.camera;
        let expected_camera = [MAIN_CAMERA, DETAIL_CAMERA][index];
        assert_eq!(camera.entity_id.as_deref(), Some(expected_camera));
        assert!(
            matches!(&camera.pose, CaptureCameraPose::ThreeD { msaa, .. } if msaa == ["X4", "Off"][index])
        );
        let output = |name: &str| {
            let CaptureAovEvidence::Ready {
                out,
                image_blake3,
                depth,
                ..
            } = &view.aovs[name]
            else {
                panic!("{name} should be available");
            };
            let png = fs::read(out).unwrap();
            assert_eq!(image_blake3, blake3::hash(&png).to_hex().as_str());
            (image::load_from_memory(&png).unwrap(), depth)
        };
        let (depth_png, depth) = output("3d.depth");
        assert_eq!(depth_png.color(), image::ColorType::L16);
        assert!(depth.as_ref().unwrap().valid_pixels > 0);
        assert!(
            output("3d.normal")
                .0
                .to_rgba8()
                .pixels()
                .any(|pixel| pixel[3] == 255)
        );
        let (ids, _) = output("entity_id");
        assert_eq!(view.som.as_ref().unwrap().approximate_meshes, 1);
        assert_eq!(view.som_index.len(), [2, 3][index]);
        for entry in &view.som_index {
            assert_ne!(entry.entity_uuid.to_string(), MASKED_QUAD);
            assert_eq!(
                entry.entity_uuid,
                evidence.som_mapping[(entry.id - 1) as usize].entity_uuid
            );
        }
        let indexed: u64 = view
            .som_index
            .iter()
            .map(|entry| entry.visible_pixels)
            .sum();
        assert_eq!(
            ids.to_rgba8()
                .pixels()
                .filter(|pixel| pixel.0 != [0; 4])
                .count() as u64,
            indexed
        );
        let zfight = view.probes.zfight.as_ref().unwrap();
        assert_eq!(zfight.depth.as_ref().unwrap().camera_samples, [4, 1][index]);
        assert!(!zfight.geometry.as_ref().unwrap().candidates.is_empty());
        assert_eq!(
            view.probes.missing_mat.as_ref().unwrap().unassigned_meshes,
            [2, 3][index]
        );
        assert_eq!(
            view.probes
                .luma_hist
                .as_ref()
                .unwrap()
                .bins
                .iter()
                .sum::<u64>(),
            96 * 64
        );
    }
    let flat_view = &evidence.views[2];
    assert!(matches!(
        flat_view.image.camera.pose,
        CaptureCameraPose::TwoD { .. }
    ));
    assert_eq!(flat_view.aovs.len(), 3);
    assert!(
        flat_view
            .aovs
            .values()
            .all(|aov| matches!(aov, CaptureAovEvidence::Unavailable { .. }))
    );
    assert!(flat_view.som_index.is_empty());

    // A second capture at the same output reports only artifacts produced by that capture.
    let args = [
        OsString::from("--archive"),
        options.archive.as_os_str().to_owned(),
        "--out".into(),
        out.as_os_str().to_owned(),
    ]
    .into_iter()
    .chain(
        [
            "--camera",
            "2d:0,0",
            "--width",
            "96",
            "--height",
            "64",
            "--aov",
            "3d.depth",
            "--aov",
            "3d.normal",
            "--aov",
            "entity_id",
        ]
        .map(OsString::from),
    )
    .collect();
    let Command::Capture(flat, flat_out) = args::parse(args).unwrap() else {
        panic!("expected capture");
    };
    let flat = capture::run(&flat, &flat_out).unwrap();
    assert!(flat.ok);
    let flat = serde_json::to_value(flat).unwrap();
    assert_eq!(flat["out"], evidence.primary.out);
    assert!(flat.get("som_mapping").is_none());
    assert!(flat["views"][0].get("som_index").is_none());
    let manifest = flat.to_string();
    for (name, previous) in &evidence.views[0].aovs {
        let CaptureAovEvidence::Ready {
            out, image_blake3, ..
        } = previous
        else {
            panic!("expected ready {name}");
        };
        assert_eq!(flat["views"][0]["aovs"][name]["status"], "unavailable");
        assert!(!manifest.contains(&serde_json::to_string(out).unwrap()));
        assert!(!manifest.contains(image_blake3));
    }
}
