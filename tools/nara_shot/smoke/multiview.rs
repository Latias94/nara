use super::*;

pub(super) fn captures_multiple_cameras_with_aovs_and_visual_probes() {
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

pub(super) fn captures_multiple_cameras_with_budget_profile_json_and_material_evidence() {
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
            + stats["native_mdi_calls"].as_u64().unwrap()
            > 0
    );
    assert!(stats["surface_upload_bytes"].as_u64().unwrap() > 0);
    assert!(json["vram"]["mesh_pool"]["measured"].is_u64());
}
