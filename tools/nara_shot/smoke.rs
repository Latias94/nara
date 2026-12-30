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

mod gi;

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
    if let Some(root) = env::var_os("NARA_SHOT_SMOKE_OUT") {
        let path = builder.tempdir_in(root).unwrap().keep();
        eprintln!("Capture evidence: {}", path.display());
        (path, None)
    } else {
        let dir = builder.tempdir().unwrap();
        (dir.path().to_path_buf(), Some(dir))
    }
}

fn write_nms2_scene(path: &Path) {
    let mesh_id = MESH_ID.parse().unwrap();
    let mesh = Mesh2dAsset::try_rect(Vec2::splat(24.0), [1.0, 0.0, 0.0, 1.0])
        .unwrap()
        .encode_cooked()
        .unwrap();
    assert!(mesh.starts_with(b"NMS2"));
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut camera = SceneEntity::new(MAIN_CAMERA.parse().unwrap(), "2D camera");
    camera
        .set(&CameraSource {
            orthographic_height: Some(64.0),
            clear_color: Some(Color::BLACK),
            ..Default::default()
        })
        .unwrap();
    scene.entities.push(camera);
    let mut quad = SceneEntity::new(FIRST_QUAD.parse().unwrap(), "Red mesh");
    quad.set(&Mesh2dSource {
        mesh: AssetProductRef::primary(mesh_id),
        texture: None,
        tint: Color::WHITE,
        alpha_mode: nara::render_data::AlphaMode::Opaque,
        z_order: 0.0,
    })
    .unwrap();
    scene.entities.push(quad);
    write_scene_archive(
        path,
        &scene,
        &[NpakInput::new(
            mesh_id,
            NpakEntryKind::Mesh2d,
            &mesh,
            NpakCompression::None,
        )],
    );
}

#[test]
fn preview_hydrates_cooked_nms2_without_skipping_content() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("scene.npak");
    write_nms2_scene(&archive);
    let Command::Capture(options, _) = args::parse(vec![
        "scene".into(),
        "--archive".into(),
        archive.as_os_str().to_owned(),
        "--out".into(),
        dir.path().join("nms2.png").into_os_string(),
    ])
    .unwrap() else {
        panic!("expected capture options");
    };
    let (mut app, spawned) = capture::load_preview(&options).unwrap();
    assert!(spawned.skipped_components.is_empty());
    assert!(spawned.skipped_dependencies.is_empty());
    let world = app.world_mut().unwrap();
    assert_eq!(world.query::<&Mesh2d>().iter(world).count(), 1);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_pixels_from_cooked_nms2_with_no_skipped_content() {
    let (dir, _cleanup) = smoke_output("nara-shot-nms2-");
    let archive = dir.join("scene.npak");
    let out = dir.join("nms2.png");
    write_nms2_scene(&archive);
    let report = capture_archive(
        &archive,
        &out,
        &[
            "--width",
            "64",
            "--height",
            "64",
            "--require-gi",
            "--strict",
        ],
    )
    .unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    assert!(
        report.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code.as_str(),
                "nara.shot.skipped_component" | "nara.shot.skipped_dependency"
            )
        }),
        "{:?}",
        report.diagnostics
    );
    let evidence = report.evidence.unwrap();
    assert!(evidence.skipped_components.is_empty());
    assert!(evidence.pixel_summary.non_black_pixels > 0);
    assert!(evidence.views[0].draw_calls > 0);
    assert!(evidence.views[0].gi_status.is_none());
    let pixels = image::open(out).unwrap().into_rgba8();
    let [r, g, b, a] = pixels.get_pixel(32, 32).0;
    assert!(r > 0 && r > g && r > b && a == 255, "{:?}", [r, g, b, a]);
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
        let capture::CaptureError::Scene(error) = *error else {
            panic!("{error}")
        };
        assert!(
            matches!(*error, SceneError::DependencyValidationFailed { scene_id, .. } if scene_id == SCENE_ID.parse().unwrap()),
            "{component}"
        );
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
            "nara.Transform": (translation: (0.0, 0.0, 4.0)),
            "nara.Camera": (pipeline: {{ "Pbr3d": () }}, orthographic_height: 2.0),
        }}),
        (id: "{ATLAS}", name: "Baked pages", components: {{
            "nara.LightmapAtlas3d": (data: (width: 1, height: 1, pages: [[16384, 0, 0, 15360], [0, 0, 16384, 15360]])),
        }}),
        (id: "{FIRST_QUAD}", name: "Direct", components: {{
            "nara.Transform": (translation: (-1.0, 0.0, 0.0)),
            "nara.Mesh3d": "{MESH_ID}",
            "nara.Lightmap3dSource": (atlas: "{ATLAS}", uv_set: {{ "Uv0": () }}),
        }}),
        (id: "{SECOND_QUAD}", name: "Inherited", components: {{
            "nara.Transform": (translation: (1.0, 0.0, 0.0)),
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
    let (folder, _cleanup) = smoke_output("nara-baked-lightmaps-");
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
    let report = serde_json::to_value(report).unwrap();
    assert_eq!(report["light_atlas"]["lightmap"], true);
    assert_eq!(report["light_atlas"]["admitted_sources"], 2);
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn captures_multiple_cameras_with_aovs_and_visual_probes() {
    fn add_flat_content(app: &mut nara::app::App) {
        app.world_mut()
            .unwrap()
            .spawn(nara::render2d::sprite::Sprite::from_color(
                Vec2::splat(12.),
                Color::WHITE,
            ));
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
    }
    let (folder, cleanup) = smoke_output("nara-shot-");
    let archive = folder.join("scene.npak");
    let out = folder.join("shot.png");
    write_archive(&archive);
    let args = [
        OsString::from("scene"),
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
    assert!(matches!(
        capture::run(&options, &out),
        Err(capture::CaptureError::EmptyView(
            3,
            capture::PixelError::Blank
        ))
    ));
    let report = capture::run_with_setup(&options, &out, add_flat_content)
        .unwrap_or_else(|error| crate::failure(error.code(), &error.to_string()));
    assert!(report.ok, "{:?}", report.diagnostics);
    let json = serde_json::to_value(report).unwrap();
    if cleanup.is_none() {
        let file = fs::File::create(folder.join("report.json")).unwrap();
        serde_json::to_writer_pretty(file, &json).unwrap();
    }
    assert_eq!(json["scene_id"], SCENE_ID);
    assert_eq!(json["camera"]["entity_id"], MAIN_CAMERA);
    assert_eq!(json["views"][1]["selector"], "name:Detail");
    assert_eq!(json["som_mapping"].as_array().unwrap().len(), 4);
    for view in json["views"].as_array().unwrap() {
        assert!(view.get("som_mapping").is_none());
    }
    for view in &json["views"].as_array().unwrap()[..2] {
        assert_eq!(view["gi_status"]["sscs"], false);
        assert_eq!(view["gi_status"]["ddgi"], false);
    }
    assert!(json["views"][2].get("gi_status").is_none());
    let report: CaptureReport = serde_json::from_value(json).unwrap();
    check_adapter(&report);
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
        OsString::from("scene"),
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
    let post_only = capture::run_with_setup(&flat, &flat_out, |app| {
        let world = app.world_mut().unwrap();
        let view = world
            .resource::<nara::render_core::ExtractedViews>()
            .as_slice()[0];
        world
            .entity_mut(view.camera_entity)
            .insert(nara::render_data::VignetteSettings {
                enabled: true,
                intensity: 1.,
                ..Default::default()
            });
        world
            .get_mut::<nara::render_data::Camera>(view.camera_entity)
            .unwrap()
            .clear_color = Some(Color::WHITE);
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
    });
    assert!(matches!(
        post_only,
        Err(capture::CaptureError::EmptyView(
            1,
            capture::PixelError::Blank
        ))
    ));
    let wrong_layer = capture::run_with_setup(&flat, &flat_out, |app| {
        app.world_mut().unwrap().spawn((
            nara::render2d::sprite::Sprite::from_color(Vec2::splat(12.), Color::WHITE),
            RenderLayers::layer(5),
        ));
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
    });
    assert!(matches!(
        wrong_layer,
        Err(capture::CaptureError::EmptyView(
            1,
            capture::PixelError::Blank
        ))
    ));
    let offscreen = capture::run_with_setup(&flat, &flat_out, |app| {
        app.world_mut().unwrap().spawn((
            nara::render2d::sprite::Sprite::from_color(Vec2::splat(12.), Color::WHITE),
            Transform::from_xy(100_000., 100_000.),
        ));
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
    });
    assert!(matches!(
        offscreen,
        Err(capture::CaptureError::EmptyView(
            1,
            capture::PixelError::Blank
        ))
    ));
    let flat = capture::run_with_setup(&flat, &flat_out, add_flat_content).unwrap();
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

fn taa_camera(id: &str, name: &str, msaa_4x: bool, height: f32) -> SceneEntity {
    let mut camera = SceneEntity::new(id.parse().unwrap(), name);
    camera
        .set(&CameraSource {
            msaa_4x,
            clear_color: Some(Color::BLACK),
            orthographic_height: Some(height),
            far: Some(15.0),
            ..CameraSource::pbr_3d()
        })
        .unwrap();
    camera
        .set(&Transform::from_translation(5.0 * Vec3::Z))
        .unwrap();
    camera.set(&TaaSettings::default()).unwrap();
    camera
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
#[ignore = "requires a native Vulkan adapter"]
fn missing_material_probe_preserves_taa_and_dynamic_reflection_lods() {
    const EMITTER_MESH: &str = "0193f300-657f-7000-8000-000000000010";
    const CHROME: &str = "0193f300-657f-7000-8000-000000000011";
    const EMISSIVE: &str = "0193f300-657f-7000-8000-000000000012";
    const BLACK_ENVIRONMENT: &str = "0193f300-657f-7000-8000-000000000013";
    let mesh = MESH_ID.parse().unwrap();
    let emitter_mesh = EMITTER_MESH.parse().unwrap();
    let chrome = CHROME.parse().unwrap();
    let emissive = EMISSIVE.parse().unwrap();
    let environment = BLACK_ENVIRONMENT.parse().unwrap();
    let mut mirror = SceneEntity::new(FIRST_QUAD.parse().unwrap(), "Chrome receiver");
    mirror.set(&Transform::default()).unwrap();
    mirror
        .set(&Mesh3d::product(AssetProductRef::primary(mesh)))
        .unwrap();
    mirror
        .set(&StandardMaterial::product(AssetProductRef::primary(chrome)))
        .unwrap();

    let capture_layers = RenderLayers::layer(5);
    let mut emitter = SceneEntity::new(SECOND_QUAD.parse().unwrap(), "Probe-only emitter LOD");
    emitter
        .set(&Transform::from_translation(3.0 * Vec3::Z))
        .unwrap();
    emitter.set(&capture_layers).unwrap();
    emitter
        .set(&LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(3.25),
                mesh: AssetProductRef::primary(emitter_mesh).into(),
                material: Some(AssetProductRef::primary(emissive).into()),
            }],
            ..Default::default()
        })
        .unwrap();

    let mut probe = SceneEntity::new(DETAIL_QUAD.parse().unwrap(), "Dynamic reflection probe");
    probe
        .set(&Transform::from_translation(0.75 * Vec3::Z))
        .unwrap();
    probe
        .set(&ReflectionProbe3dSource {
            image: AssetProductRef::primary(environment),
            half_extents: Vec3::splat(4.0),
            edge_blend: 0.25,
            priority: 0,
        })
        .unwrap();
    let mut capture_settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 });
    capture_settings.resolution = 64;
    capture_settings.far = 6.0;
    capture_settings.capture_layers = capture_layers;
    probe.set(&capture_settings).unwrap();

    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    // Keep the unlit receiver distinguishable from the background before the bake.
    let mut receiver_view = taa_camera(MAIN_CAMERA, "Main", false, 4.0);
    let mut source = receiver_view.typed::<CameraSource>().unwrap().unwrap();
    source.clear_color = Some(Color::rgb(0.02, 0.03, 0.04));
    receiver_view.set(&source).unwrap();
    scene
        .entities
        .extend([receiver_view, mirror, emitter, probe]);
    let mirror_mesh = geometry::quad(Vec2::splat(3.8))
        .unwrap()
        .encode_cooked()
        .unwrap();
    let lod_mesh = geometry::cuboid(Vec3::new(0.7, 0.85, 0.3))
        .unwrap()
        .encode_cooked()
        .unwrap();
    let chrome_material = Material3dAsset::new(Material3dDescriptor {
        metallic: 1.0,
        roughness: 0.045,
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let emitter_material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::BLACK,
        emissive: nara::core::LinearRgb::new(4.0, 0.0, 0.0),
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let black = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0, 0, 0, 255],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();

    let (folder, _cleanup) = smoke_output("nara-material-probe-parity-");
    let archive = folder.join("scene.npak");
    write_scene_archive(
        &archive,
        &scene,
        &[
            NpakInput::new(
                mesh,
                NpakEntryKind::Mesh,
                &mirror_mesh,
                NpakCompression::None,
            ),
            NpakInput::new(
                emitter_mesh,
                NpakEntryKind::Mesh,
                &lod_mesh,
                NpakCompression::None,
            ),
            NpakInput::new(
                chrome,
                NpakEntryKind::Material3d,
                &chrome_material,
                NpakCompression::None,
            ),
            NpakInput::new(
                emissive,
                NpakEntryKind::Material3d,
                &emitter_material,
                NpakCompression::None,
            ),
            NpakInput::new(
                environment,
                NpakEntryKind::Image,
                &black,
                NpakCompression::None,
            ),
        ],
    );
    let capture = |name: &str, frames: &str, probe: &[&str]| {
        let out = folder.join(name);
        let mut settings = vec![
            "--backend",
            smoke_backend(),
            "--width",
            "96",
            "--height",
            "96",
            "--steps",
            "0",
            "--frames",
            frames,
        ];
        settings.extend_from_slice(probe);
        let report = capture_archive(&archive, &out, &settings).unwrap();
        assert!(report.ok, "{:?}", report.diagnostics);
        (
            report.evidence.unwrap(),
            image::open(out).unwrap().into_rgba8(),
        )
    };
    let (_, before_bake) = capture("before-bake.png", "5", &[]);
    let (baseline, off) = capture("probe-off.png", "8", &[]);
    let (probed, on) = capture("probe-on.png", "8", &["--probe", "missing_mat"]);
    assert!(before_bake.get_pixel(48, 48)[0] < 16);
    let reflected = off.get_pixel(48, 48);
    assert!(
        reflected[0] > 128 && reflected[0] > reflected[1] + 60,
        "{reflected:?}"
    );
    assert_eq!(
        off.pixels()
            .zip(on.pixels())
            .filter(|(a, b)| a != b)
            .count(),
        0
    );
    assert_eq!(baseline.primary.image_blake3, probed.primary.image_blake3);
    assert_eq!(
        probed.views[0]
            .probes
            .missing_mat
            .as_ref()
            .unwrap()
            .checked_meshes,
        1
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn entity_id_matches_sloped_scene_depth_through_a_halton_cycle() {
    const HALTON_SAMPLES: u32 = 8;
    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    for (id, name, msaa_4x) in [(MAIN_CAMERA, "Off", false), (DETAIL_CAMERA, "X4", true)] {
        let mut camera = taa_camera(id, name, msaa_4x, 2.0);
        camera
            .set(&TemporalJitter3d {
                sample_count: HALTON_SAMPLES,
                ..Default::default()
            })
            .unwrap();
        scene.entities.push(camera);
    }
    // Cover every sample so the comparison isolates depth rejection from silhouette sampling.
    let mesh_id = MESH_ID.parse().unwrap();
    let mesh = geometry::quad(Vec2::splat(5.0))
        .unwrap()
        .encode_cooked()
        .unwrap();
    let mut plane = SceneEntity::new(FIRST_QUAD.parse().unwrap(), "Sloped plane");
    plane
        .set(&Transform::default().with_rotation(Quat::from_rotation_y(0.7)))
        .unwrap();
    plane
        .set(&Mesh3d::product(AssetProductRef::primary(mesh_id)))
        .unwrap();
    scene.entities.push(plane);
    let (folder, _cleanup) = smoke_output("nara-jittered-entity-id-");
    let archive = folder.join("scene.npak");
    write_scene_archive(
        &archive,
        &scene,
        &[NpakInput::new(
            mesh_id,
            NpakEntryKind::Mesh,
            &mesh,
            NpakCompression::None,
        )],
    );

    let mut depth_hashes = [BTreeSet::new(), BTreeSet::new()];
    for frame in 1..=HALTON_SAMPLES {
        let report = capture_archive(
            &archive,
            &folder.join(format!("sample-{frame}.png")),
            &[
                "--backend",
                smoke_backend(),
                "--width",
                "96",
                "--height",
                "64",
                "--steps",
                "0",
                "--frames",
                &frame.to_string(),
                "--camera",
                "Off",
                "--camera",
                "X4",
                "--default-light",
                "--aov",
                "3d.depth",
                "--aov",
                "entity_id",
            ],
        )
        .unwrap();
        assert!(report.ok, "{:?}", report.diagnostics);
        let evidence = report.evidence.unwrap();
        assert_eq!(evidence.som_mapping.len(), 1);
        for ((view, hashes), msaa) in evidence
            .views
            .iter()
            .zip(&mut depth_hashes)
            .zip(["Off", "X4"])
        {
            assert!(
                matches!(&view.image.camera.pose, CaptureCameraPose::ThreeD { msaa: actual, .. } if actual == msaa)
            );
            let CaptureAovEvidence::Ready {
                out: depth_png,
                depth: Some(summary),
                ..
            } = &view.aovs["3d.depth"]
            else {
                panic!("missing depth for {msaa}, frame {frame}");
            };
            let CaptureAovEvidence::Ready { out: id_png, .. } = &view.aovs["entity_id"] else {
                panic!("missing entity IDs for {msaa}, frame {frame}");
            };
            assert_eq!(summary.valid_pixels, 96 * 64);
            assert!(summary.max.unwrap() - summary.min.unwrap() > 0.1);
            assert!(
                hashes.insert(summary.raw_blake3.clone()),
                "repeated depth for {msaa}, frame {frame}"
            );
            let depth = image::open(depth_png).unwrap().into_luma16();
            let ids = image::open(id_png).unwrap().into_rgba8();
            assert_eq!(depth.dimensions(), ids.dimensions());
            let mismatches = depth
                .pixels()
                .zip(ids.pixels())
                .filter(|(z, id)| u32::from_le_bytes(id.0) != u32::from(z[0] > 0))
                .count();
            assert_eq!(mismatches, 0, "{msaa}, Halton frame {frame}");
        }
    }
}

#[test]
#[ignore = "requires a native timestamp-capable adapter"]
fn captures_multiple_cameras_with_budget_profile_json_and_material_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("scene.npak");
    let path = dir.path().join("profile.json");
    write_archive(&archive);
    let Command::Budget(options, profile) = args::parse(vec![
        "budget".into(),
        "--json".into(),
        "--archive".into(),
        archive.into_os_string(),
        "--profile-out".into(),
        path.clone().into_os_string(),
        "--camera".into(),
        MAIN_CAMERA.into(),
        "--camera".into(),
        DETAIL_CAMERA.into(),
        "--width".into(),
        "96".into(),
        "--height".into(),
        "64".into(),
        "--frames".into(),
        "3".into(),
    ])
    .unwrap() else {
        panic!("expected budget options")
    };
    let report = capture::budget::run_with_profile(&options, profile.as_deref()).unwrap();
    assert_eq!(report.samples.len(), 3);
    let json: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["alignment"], "matched");
    assert_eq!(json["cpu_ticket"], json["gpu_ticket"]);
    assert_eq!(json["passes"][0]["name"], "nara.frame");
    assert_eq!(
        json["passes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "nara.target.image")
            .count(),
        2
    );
    assert!(json["cpu_total_ns"]["measured"].is_u64());
    assert!(json["gpu_total_ns"]["measured"].is_u64());
    assert!(!json["passes"].as_array().unwrap().is_empty());
    let stats = &json["submission"];
    assert!(
        stats["direct_draw_calls"].as_u64().unwrap()
            + stats["indirect_draw_calls"].as_u64().unwrap()
            > 0
    );
    assert!(stats["surface_upload_bytes"].as_u64().unwrap() > 0);
    assert!(json["vram"]["mesh_pool"]["measured"].is_u64());
}
