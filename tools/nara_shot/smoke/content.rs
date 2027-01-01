use super::*;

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

pub(super) fn captures_pixels_from_cooked_nms2_with_no_skipped_content() {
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
            matches!(&*error, SceneError::AssetKindMismatch {
                scene_id, entity, component:actual_component, field:"heightfield", reference,
                expected:NpakEntryKind::Heightfield, actual:NpakEntryKind::Image,
            } if *scene_id==SCENE_ID.parse().unwrap() && *entity==FIRST_QUAD.parse().unwrap()
                && *actual_component==component && **reference==AssetProductRef::primary(MESH_ID.parse().unwrap())),
            "{component}: {error:?}"
        );
        assert!(!out.exists());
    }
}

pub(super) fn captures_authored_lightmaps_on_meshes_and_model_ancestors() {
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
