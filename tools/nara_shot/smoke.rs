use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use nara::{
    asset::{
        AssetProductRef, NpakEntryKind,
        cooked::{NpakCompression, NpakInput, encode_npak},
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::{
            AlphaMode, Material3dAsset, Material3dDescriptor, ModelAsset, ModelNode, ModelPrimitive,
        },
    },
    core::{Affine3A, AssetId, Color, Quat, Vec2, Vec3},
    reflect::{ComponentSchemaCatalog, Schema},
    render2d::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dSource},
    render3d::{
        LodGroup3d, LodLevel3d, ReflectionCapture3d, ReflectionCaptureMode, RenderLayers,
        TaaSettings, TemporalJitter3d, geometry,
    },
    scene::{
        SceneError,
        authoring::{SceneDocument, SceneEntity},
        components::{CameraSource, Mesh3d, ReflectionProbe3dSource, StandardMaterial},
        cook::cook_flattened_scene,
        spatial::Transform,
    },
};

use crate::{
    args::{self, Command},
    wire::{CaptureAovEvidence, CaptureCameraPose, CaptureReport},
};

use nara_dev_capture::shot as capture;

mod content;
mod gi;
mod multiview;
mod temporal;

// Keep the test names used by the workspace GPU concurrency filters.

fn check_adapter(report: &CaptureReport) {
    let adapter = &report.evidence.as_ref().unwrap().adapter;
    eprintln!("Capture adapter {} ({})", adapter.name, adapter.backend);
    if let Ok(backend) = env::var("WGPU_BACKEND")
        && matches!(backend.as_str(), "vulkan" | "dx12")
    {
        assert_eq!(adapter.backend, backend);
    }
}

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
    let mut schemas = nara::render_data::builtin_render_data_schemas().unwrap();
    schemas.extend(nara::render_data_3d::builtin_render_data_3d_schemas().unwrap());
    let scene = SceneDocument::parse_with(source, &schemas).unwrap();
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    cook_flattened_scene(&scene, &catalog).unwrap().bytes
}

fn capture_archive(
    archive: &Path,
    out: &Path,
    settings: &[&str],
) -> Result<CaptureReport, Box<capture::CaptureError>> {
    capture_archive_with_setup(archive, out, settings, |_| {})
}

fn capture_archive_with_setup(
    archive: &Path,
    out: &Path,
    settings: &[&str],
    configure_app: impl FnOnce(&mut nara::app::App),
) -> Result<CaptureReport, Box<capture::CaptureError>> {
    let arguments = [
        "scene".into(),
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
    capture::run_with_setup(&options, &out, configure_app)
        .inspect(check_adapter)
        .map_err(Box::new)
}

// Keep the Vulkan baseline and exercise the same assertions in the DX12 job.
fn smoke_backend() -> &'static str {
    match env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => "dx12",
        _ => "vulkan",
    }
}

fn smoke_output(prefix: &str) -> (PathBuf, Option<tempfile::TempDir>) {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    if let Some(root) = env::var_os("NARA_SHOT_SMOKE_OUT").filter(|p| !p.is_empty()) {
        fs::create_dir_all(&root).unwrap();
        let path = builder.tempdir_in(root).unwrap().keep();
        eprintln!("Capture evidence: {}", path.display());
        (path, None)
    } else {
        let dir = builder.tempdir().unwrap();
        (dir.path().to_path_buf(), Some(dir))
    }
}

fn write_archive(path: &Path) {
    let mesh_id: AssetId = MESH_ID.parse().unwrap();
    let mesh = geometry::quad(Vec2::splat(2.0))
        .unwrap()
        .encode_cooked()
        .unwrap();
    let mask = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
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
        row.set(&CameraSource {
            msaa_4x,
            ..CameraSource::pbr_3d()
        })
        .unwrap();
        row.set(
            &Transform::from_translation(eye)
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        )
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
        row.set(&Transform::from_translation(translation)).unwrap();
        row.set(&Mesh3d::product(AssetProductRef::primary(mesh_id)))
            .unwrap();
        if id == DETAIL_QUAD {
            row.set(&RenderLayers::layer(1)).unwrap();
        } else if id == MASKED_QUAD {
            row.set(&StandardMaterial::product(AssetProductRef::primary(
                MASKED_MATERIAL.parse().unwrap(),
            )))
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

fn write_scene_archive(path: &Path, scene: &SceneDocument, assets: &[NpakInput<'_>]) {
    let mut schemas = nara::render_data::builtin_render_data_schemas().unwrap();
    schemas.extend(nara::render_data_3d::builtin_render_data_3d_schemas().unwrap());
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    let cooked = cook_flattened_scene(scene, &catalog).unwrap();
    let mut entries = vec![NpakInput::new(
        SCENE_ID.parse().unwrap(),
        NpakEntryKind::Scene,
        &cooked.bytes,
        NpakCompression::None,
    )];
    entries.extend_from_slice(assets);
    fs::write(path, encode_npak(&entries).unwrap()).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_pixels_from_cooked_nms2_with_no_skipped_content() {
    content::captures_pixels_from_cooked_nms2_with_no_skipped_content();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_authored_lightmaps_on_meshes_and_model_ancestors() {
    content::captures_authored_lightmaps_on_meshes_and_model_ancestors();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_multiple_cameras_with_aovs_and_visual_probes() {
    multiview::captures_multiple_cameras_with_aovs_and_visual_probes();
}

#[test]
#[ignore = "requires a native timestamp-capable adapter"]
fn captures_multiple_cameras_with_budget_profile_json_and_material_evidence() {
    multiview::captures_multiple_cameras_with_budget_profile_json_and_material_evidence();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn missing_material_probe_preserves_taa_and_dynamic_reflection_lods() {
    temporal::missing_material_probe_preserves_taa_and_dynamic_reflection_lods();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn entity_id_matches_sloped_scene_depth_through_a_halton_cycle() {
    temporal::entity_id_matches_sloped_scene_depth_through_a_halton_cycle();
}
