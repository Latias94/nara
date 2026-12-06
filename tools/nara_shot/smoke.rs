use std::{env, ffi::OsString, fs, path::Path};

use nara::{
    asset::{
        AssetProductRef, NpakEntryKind,
        cooked::{NpakCompression, NpakInput, encode_npak},
    },
    core::{AssetId, Vec2, Vec3},
    reflect::ComponentSchemaCatalog,
    render3d::geometry,
    scene::{
        authoring::{SceneDocument, SceneEntity},
        components::{Camera3dSource, Mesh3dSource},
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

fn write_archive(path: &Path) {
    let mesh_id: AssetId = MESH_ID.parse().unwrap();
    let mesh = geometry::quad(Vec2::splat(2.0))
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
        scene.entities.push(row);
    }
    for (id, translation) in [
        (FIRST_QUAD, Vec3::ZERO),
        (SECOND_QUAD, Vec3::new(0.75, 0.0, 0.0001)),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), "Quad");
        row.set(&Transform3d::from_translation(translation))
            .unwrap();
        row.set(&Mesh3dSource {
            mesh: AssetProductRef::primary(mesh_id),
        })
        .unwrap();
        scene.entities.push(row);
    }
    let scene = cook_flattened_scene(&scene, &ComponentSchemaCatalog::default()).unwrap();
    let bytes = encode_npak(&[
        NpakInput::new(
            SCENE_ID.parse().unwrap(),
            NpakEntryKind::Scene,
            &scene.bytes,
            NpakCompression::None,
        ),
        NpakInput::new(mesh_id, NpakEntryKind::Mesh, &mesh, NpakCompression::None),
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
    let Command::Capture(options) = args::parse(args).unwrap() else {
        panic!("expected capture");
    };
    let report = capture::run(&options)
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
        assert_eq!(view.som_mapping.len(), 2);
        assert_eq!(view.som_index.len(), 2);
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
            2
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
}
