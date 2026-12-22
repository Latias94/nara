use std::{collections::BTreeSet, fs, path::Path};

use image::RgbaImage;
use nara::{
    asset::{
        AssetProductRef, NpakEntryKind,
        cooked::{NpakCompression, NpakInput},
        model::{Material3dAsset, Material3dDescriptor},
    },
    core::{Color, Mat4, Quat, UVec3, Vec2, Vec3},
    render_data::HdrSettings,
    render3d::{
        DdgiCascade3d, DdgiVolume3d, Lightmap3dSource, NotShadowCaster, SscsSettings, SsilSettings,
        SsrSettings, TaaSettings, geometry,
    },
    scene::{
        authoring::{SceneDocument, SceneEntity},
        components::{AmbientLight, CameraSource, DirectionalLight, Mesh3d, StandardMaterial},
        spatial::Transform,
    },
};
use serde_json::json;

use super::{MAIN_CAMERA, MESH_ID, SCENE_ID, capture_archive, smoke_output, write_scene_archive};
use crate::wire::{CaptureCameraPose, CaptureSeverity};

const NEUTRAL: &str = "0193f300-657f-7000-8000-000000000010";
const EMISSIVE: &str = "0193f300-657f-7000-8000-000000000011";

fn write_archive(path: &Path, gi_enabled: bool, casts_shadows: bool) {
    let mut camera = SceneEntity::new(MAIN_CAMERA.parse().unwrap(), "Main");
    camera.set(&CameraSource::pbr_3d()).unwrap();
    camera.set(&HdrSettings::linear()).unwrap();
    camera
        .set(&Transform::from_xyz(2.3, 3.7, 6.5).looking_at(Vec3::new(0.0, 0.45, -0.5), Vec3::Y))
        .unwrap();
    camera
        .set(&SscsSettings {
            enabled: gi_enabled,
            max_distance: 1.5,
            thickness: 0.22,
            step_count: 64,
            ..Default::default()
        })
        .unwrap();
    camera
        .set(&DdgiVolume3d {
            enabled: gi_enabled,
            near: DdgiCascade3d {
                spacing: 1.5,
                counts: UVec3::new(8, 6, 12),
            },
            far: DdgiCascade3d {
                spacing: 3.0,
                counts: UVec3::new(8, 6, 10),
            },
            intensity: 1.8,
            ..Default::default()
        })
        .unwrap();

    let mut lights = SceneEntity::new(
        "0193f300-657f-7000-8000-000000000003".parse().unwrap(),
        "Lighting",
    );
    lights
        .set(&AmbientLight {
            intensity: 0.17,
            ..Default::default()
        })
        .unwrap();
    lights
        .set(&DirectionalLight {
            color: Color::rgb(0.0, 1.0, 0.0),
            intensity: 1.65,
            shadows_enabled: casts_shadows,
        })
        .unwrap();
    lights
        .set(&Transform::from_rotation(Quat::from_rotation_arc(
            Vec3::Z,
            Vec3::new(0.7, 1.0, 0.2).normalize(),
        )))
        .unwrap();

    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    scene.entities.extend([camera, lights]);
    for (i, (name, center, size, material)) in [
        (
            "Floor",
            Vec3::new(0.0, -0.09, 0.0),
            Vec3::new(6.8, 0.18, 5.2),
            NEUTRAL,
        ),
        (
            "Emissive wall",
            Vec3::new(0.0, 1.1, -2.0),
            Vec3::new(5.4, 2.2, 0.12),
            EMISSIVE,
        ),
        (
            "Contact occluder",
            Vec3::new(0.15, 0.45, -0.1),
            Vec3::new(0.82, 0.52, 0.9),
            NEUTRAL,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("0193f300-657f-7000-8000-{:012x}", i + 5);
        let mut entity = SceneEntity::new(id.parse().unwrap(), name);
        entity
            .set(&Transform::from_translation(center).with_scale(size))
            .unwrap();
        entity
            .set(&Mesh3d::product(AssetProductRef::primary(
                MESH_ID.parse().unwrap(),
            )))
            .unwrap();
        entity
            .set(&StandardMaterial::product(AssetProductRef::primary(
                material.parse().unwrap(),
            )))
            .unwrap();
        if i == 2 {
            // The block participates in screen-space occlusion and leaves the cascade unchanged.
            entity.set(&NotShadowCaster).unwrap();
        }
        scene.entities.push(entity);
    }

    let mesh = geometry::cuboid(Vec3::ONE)
        .unwrap()
        .encode_cooked()
        .unwrap();
    let neutral = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.68, 0.68, 0.68),
        roughness: 0.9,
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let emissive = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.55, 0.10, 0.05),
        emissive: Color::rgb(1.55, 0.22, 0.025).into(),
        roughness: 1.0,
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let assets = [
        (MESH_ID, NpakEntryKind::Mesh, &mesh),
        (NEUTRAL, NpakEntryKind::Material3d, &neutral),
        (EMISSIVE, NpakEntryKind::Material3d, &emissive),
    ]
    .map(|(id, kind, bytes)| {
        NpakInput::new(id.parse().unwrap(), kind, bytes, NpakCompression::None)
    });
    write_scene_archive(path, &scene, &assets);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn captures_sscs_and_ddgi_with_visible_contact_shadows_and_bounce() {
    let (folder, cleanup) = smoke_output("nara-shot-gi-");
    let capture = |label: &str, enabled, casts_shadows, frames| {
        let archive = folder.join(format!("{label}.npak"));
        let out = folder.join(format!("{label}.png"));
        write_archive(&archive, enabled, casts_shadows);
        let report = capture_archive(
            &archive,
            &out,
            &[
                "--width",
                "320",
                "--height",
                "216",
                "--backend",
                super::smoke_backend(),
                "--camera",
                "Main",
                "--steps",
                "0",
                "--frames",
                frames,
                "--require-gi",
            ],
        )
        .unwrap();
        let json = serde_json::to_value(&report).unwrap();
        if cleanup.is_none() {
            serde_json::to_writer_pretty(
                fs::File::create(folder.join(format!("{label}.json"))).unwrap(),
                &json,
            )
            .unwrap();
        }
        (report, json, image::open(out).unwrap().into_rgba8())
    };
    let (off_report, off_json, off) = capture("off", false, true, "13");
    let (on_report, on_json, on) = capture("on", true, true, "13");
    for (report, json, enabled) in [
        (&off_report, &off_json, false),
        (&on_report, &on_json, true),
    ] {
        assert!(report.ok, "{:?}", report.diagnostics);
        assert_eq!(
            json["views"][0]["gi_status"],
            json!({
                "ssil": false, "sscs": enabled, "ddgi": enabled, "ambient_cubes": 0, "issues": [],
            })
        );
        assert!(
            json["adapter"]["backend"]
                .as_str()
                .unwrap()
                .eq_ignore_ascii_case(super::smoke_backend())
        );
    }
    assert_eq!(off_json["camera"], on_json["camera"]);
    let CaptureCameraPose::ThreeD { world_to_clip, .. } =
        on_report.evidence.unwrap().primary.camera.pose
    else {
        panic!("expected a 3D capture");
    };
    let world_to_clip = Mat4::from_cols_array(&world_to_clip);
    let pixel = |x, z| {
        let ndc = world_to_clip.project_point3(Vec3::new(x, 0.002, z));
        let px = ((ndc.x + 1.0) * 0.5 * off.width() as f32) as u32;
        let py = ((1.0 - ndc.y) * 0.5 * off.height() as f32) as u32;
        assert!(px < off.width() && py < off.height());
        (px, py)
    };
    let channels = |image: &RgbaImage, (x, y)| image.get_pixel(x, y).0;

    // Green direct light is attenuated on the floor beside the suspended block.
    let contacts: BTreeSet<_> = (-24..=9)
        .flat_map(|x| (-15..=14).map(move |z| pixel(x as f32 * 0.04, z as f32 * 0.04)))
        .filter(|&p| channels(&off, p)[1] > channels(&on, p)[1].saturating_add(8))
        .collect();
    // Red radiance increases on the floor in front of the emissive wall as probes converge.
    let bounce_mean = (-6..=6)
        .flat_map(|x| (0..6).map(move |z| pixel(x as f32 * 0.25, -1.65 + z as f32 * 0.18)))
        .map(|p| f32::from(channels(&on, p)[0]) - f32::from(channels(&off, p)[0]))
        .sum::<f32>()
        / 78.0;
    eprintln!(
        "{}: {} contact-shadow pixels, {bounce_mean:.2} mean red channel increase on the floor",
        on_json["adapter"]["name"],
        contacts.len()
    );
    assert!(
        contacts.len() >= 12,
        "{} contact-shadow pixels",
        contacts.len()
    );
    assert!(
        bounce_mean > 5.0,
        "mean red channel increase: {bounce_mean}"
    );

    let (degraded, json, _) = capture("no-caster", true, false, "1");
    assert!(!degraded.ok);
    assert_eq!(json["views"][0]["gi_status"]["sscs"], false);
    assert!(degraded.diagnostics.iter().any(|entry| {
        entry.code == "nara.shot.inactive_sscs" && entry.severity == CaptureSeverity::Error
    }));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn strict_capture_distinguishes_ssil_history_exhaustion_from_warmup() {
    let (folder, _cleanup) = smoke_output("nara-shot-ssil-history-");
    let archive = folder.join("scene.npak");
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut settings = vec![
        "--width",
        "32",
        "--height",
        "32",
        "--steps",
        "0",
        "--backend",
        super::smoke_backend(),
        "--default-light",
        "--require-gi",
    ];
    // Each view needs two post-process history pairs and three SSIL pairs.
    let names: Vec<_> = (0..14).map(|index| format!("Camera {index}")).collect();
    for (index, name) in names.iter().enumerate() {
        let id = format!("0193f300-657f-7000-8000-{:012x}", index + 0x100);
        let mut camera = SceneEntity::new(id.parse().unwrap(), name.as_str());
        camera.set(&CameraSource::pbr_3d()).unwrap();
        camera.set(&Transform::from_xyz(0.0, 0.0, 4.0)).unwrap();
        camera.set(&SsilSettings::default()).unwrap();
        camera.set(&TaaSettings::default()).unwrap();
        camera.set(&SsrSettings::default()).unwrap();
        scene.entities.push(camera);
    }
    let mut receiver = SceneEntity::new(super::FIRST_QUAD.parse().unwrap(), "SSIL receiver");
    receiver
        .set(&Mesh3d::product(AssetProductRef::primary(
            MESH_ID.parse().unwrap(),
        )))
        .unwrap();
    receiver.set(&Transform::IDENTITY).unwrap();
    scene.entities.push(receiver);
    write_quad_archive(&archive, &scene);

    // Cap history pairs at 64 so 14 multi-effect views (70 pairs) exercise exhaustion cleanly.
    let cap_history_budget = |app: &mut nara::app::App| {
        app.insert_resource(nara::render_wgpu::RenderMemoryBudget {
            max_history_pairs: Some(64),
            ..Default::default()
        })
        .unwrap();
    };

    settings.extend(["--camera", &names[0]]);
    let warmup = super::capture_archive_with_setup(
        &archive,
        &folder.join("warmup.png"),
        &settings,
        cap_history_budget,
    )
    .unwrap();
    assert!(warmup.ok, "{:?}", warmup.diagnostics);
    let warmup = warmup.evidence.unwrap();
    assert!(warmup.pixel_summary.non_black_pixels > 0);
    let status = warmup.views[0].gi_status.as_ref().unwrap();
    assert!(status.ssil);
    assert!(status.issues.is_empty());

    for name in &names[1..] {
        settings.extend(["--camera", name]);
    }
    let degraded = super::capture_archive_with_setup(
        &archive,
        &folder.join("exhausted.png"),
        &settings,
        cap_history_budget,
    )
    .unwrap();
    assert!(!degraded.ok);
    let views = degraded.evidence.unwrap().views;
    let exhausted = views
        .iter()
        .filter(|view| {
            let status = view.gi_status.as_ref().unwrap();
            if status.ssil {
                assert!(status.issues.is_empty());
                false
            } else {
                assert_eq!(status.issues, ["ssil_history_exhausted"]);
                true
            }
        })
        .count();
    assert!((1..views.len()).contains(&exhausted));
    assert_eq!(degraded.diagnostics.len(), exhausted);
    assert!(degraded.diagnostics.iter().all(|entry| {
        entry.code == "render3d.gi.ssil_history_exhausted"
            && entry.severity == CaptureSeverity::Error
    }));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn reports_unresolved_explicit_lightmaps_only_on_visible_meshes() {
    let (folder, _cleanup) = smoke_output("nara-shot-unresolved-lightmap-");
    let archive = folder.join("scene.npak");
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut camera = SceneEntity::new(MAIN_CAMERA.parse().unwrap(), "Main");
    camera.set(&CameraSource::pbr_3d()).unwrap();
    camera.set(&Transform::from_xyz(0.0, 0.0, 4.0)).unwrap();
    let without_atlas = camera.id;
    scene.entities.push(camera);
    for (index, x, atlas) in [
        (1, -0.5, Some(without_atlas)),
        (2, 0.5, None),
        (3, 100.0, Some(without_atlas)),
    ] {
        let id = format!("0193f300-657f-7000-8000-{:012x}", index + 0x100);
        let mut mesh = SceneEntity::new(id.parse().unwrap(), "Lightmap receiver");
        mesh.set(&Mesh3d::product(AssetProductRef::primary(
            MESH_ID.parse().unwrap(),
        )))
        .unwrap();
        mesh.set(&Transform::from_xyz(x, 0.0, 0.0)).unwrap();
        mesh.set(&Lightmap3dSource {
            atlas,
            ..Default::default()
        })
        .unwrap();
        scene.entities.push(mesh);
    }
    write_quad_archive(&archive, &scene);

    let mut settings = vec![
        "--width",
        "32",
        "--height",
        "32",
        "--steps",
        "0",
        "--backend",
        super::smoke_backend(),
        "--default-light",
    ];
    for severity in [CaptureSeverity::Warning, CaptureSeverity::Error] {
        if severity == CaptureSeverity::Error {
            settings.push("--require-gi");
        }
        let report = capture_archive(&archive, &folder.join("quad.png"), &settings).unwrap();
        assert_eq!(
            report.ok,
            severity == CaptureSeverity::Warning,
            "{:?}",
            report.diagnostics
        );
        let evidence = report.evidence.unwrap();
        assert!(evidence.pixel_summary.non_black_pixels > 0);
        let atlas = evidence.light_atlas.unwrap();
        assert_eq!(atlas.unresolved_lightmaps, Some(1));
        assert_eq!(atlas.admitted_sources, 0);
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].code, "nara.shot.unresolved_lightmaps");
        assert_eq!(report.diagnostics[0].severity, severity);
    }
}

fn write_quad_archive(path: &Path, scene: &SceneDocument) {
    let quad = geometry::quad(Vec2::ONE).unwrap().encode_cooked().unwrap();
    write_scene_archive(
        path,
        scene,
        &[NpakInput::new(
            MESH_ID.parse().unwrap(),
            NpakEntryKind::Mesh,
            &quad,
            NpakCompression::None,
        )],
    );
}
