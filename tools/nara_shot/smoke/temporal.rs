use super::*;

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

pub(super) fn missing_material_probe_preserves_taa_and_dynamic_reflection_lods() {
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

pub(super) fn entity_id_matches_sloped_scene_depth_through_a_halton_cycle() {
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
