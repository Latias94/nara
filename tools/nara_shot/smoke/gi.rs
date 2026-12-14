use std::{collections::BTreeSet, fs, path::Path};

use image::RgbaImage;
use nara::{
    asset::{
        AssetProductRef, NpakEntryKind,
        cooked::{NpakCompression, NpakInput},
        model::{Material3dAsset, Material3dDescriptor},
    },
    core::{Color, Mat4, Quat, UVec3, Vec3},
    render_data::HdrSettings,
    render3d::{DdgiCascade3d, DdgiVolume3d, NotShadowCaster, SscsSettings, geometry},
    scene::{
        authoring::{SceneDocument, SceneEntity},
        components::{AmbientLight, Camera3dSource, DirectionalLight, Mesh3d, StandardMaterial},
        spatial::Transform3d,
    },
};
use serde_json::json;

use super::{MAIN_CAMERA, MESH_ID, SCENE_ID, capture_archive, smoke_output, write_scene_archive};
use crate::wire::{CaptureCameraPose, CaptureSeverity};

const NEUTRAL: &str = "0193f300-657f-7000-8000-000000000010";
const EMISSIVE: &str = "0193f300-657f-7000-8000-000000000011";

fn write_archive(path: &Path, gi_enabled: bool, casts_shadows: bool) {
    let mut camera = SceneEntity::new(MAIN_CAMERA.parse().unwrap(), "Main");
    camera.set(&Camera3dSource::default()).unwrap();
    camera.set(&HdrSettings::linear()).unwrap();
    camera
        .set(&Transform3d::from_xyz(2.3, 3.7, 6.5).looking_at(Vec3::new(0.0, 0.45, -0.5), Vec3::Y))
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
        .set(&Transform3d::from_rotation(Quat::from_rotation_arc(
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
            .set(&Transform3d::from_translation(center).with_scale(size))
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
                "vulkan",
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
        let json = report.to_json().unwrap();
        if cleanup.is_none() {
            serde_json::to_writer_pretty(
                fs::File::create(folder.join(format!("{label}.json"))).unwrap(),
                &json,
            )
            .unwrap();
        }
        (report.base, json, image::open(out).unwrap().into_rgba8())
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
                .eq_ignore_ascii_case("vulkan")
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
