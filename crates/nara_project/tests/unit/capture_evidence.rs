use super::*;
use serde_json::json;

#[test]
fn rejects_inconsistent_entity_ids_and_histograms() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("shot.png");
    let scene: AssetId = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let first = "0193f300-657f-7000-8000-000000000102";
    let second = "0193f300-657f-7000-8000-000000000103";
    let mut settings = CaptureSettings::default();
    (settings.width, settings.height) = (4, 4);
    settings.cameras = vec![
        CameraTarget::Name("Main".into()),
        CameraTarget::Name("Detail".into()),
    ];
    settings.aovs.insert(Aov::EntityId);
    settings.probes.insert(VisualProbe::LumaHist);
    let outputs = settings.output_plan(&path, &[]).unwrap();
    let mut views = Vec::new();
    let image = b"\x89PNG\r\n\x1a\nimage fixture";
    let aov = b"\x89PNG\r\n\x1a\nAOV fixture";
    let image_digest = blake3::hash(image).to_hex().to_string();
    let aov_digest = blake3::hash(aov).to_hex().to_string();
    let matrix = [0; 16];
    for (index, output) in outputs.views.iter().enumerate() {
        views.push(json!({
            "index":index + 1,"selector":settings.cameras[index].argument(),"draw_calls":1,
            "out":output.out.to_string_lossy(),"image_blake3":image_digest,
            "camera":{"source":"authored","order":0,"viewport":{"x":0,"y":0,"width":4,"height":4},
                "dimension":"3d","eye":[0,0,4],"target":[0,0,0],"forward":[0,0,-1],
                "world_from_camera":matrix,"world_to_clip":matrix,"clip_from_camera":matrix,
                "projection":{"kind":"perspective","fov_deg":60,"near":0.1},"aspect_ratio":1,"msaa":"Off"},
            "pixel_summary":{"non_black_pixels":12,"non_transparent_pixels":12},
            "aovs":{"entity_id":{"status":"ready","out":output.aovs[&Aov::EntityId].to_string_lossy(),
                "image_blake3":aov_digest,"encoding":"entity_id_le_rgba8"}},
            "som":{"raster":"opaque_rigid_3d_meshes","unmapped_meshes":0,"approximate_meshes":0,"truncated":false},
            "som_index":[{"id":1,"entity_uuid":first,"bbox":[0,0,4,4],"centroid":[2.0,2.0],
                "visible_pixels":12,"coverage_ratio":0.75}],
            "probes":{"luma_hist":{"bins":[16,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],
                "min":0,"mean":0,"p50":0,"p95":0,"max":0,"clipped_white_ratio":0,"crushed_black_ratio":1}}
        }));
    }
    let mut wire = json!({
        "schema_version":1,"ok":true,"diagnostics":[],
        "scene_id":scene,"scene_path":"fixture.scene.ron","archive_blake3":"0".repeat(64),
        "width":4,"height":4,"steps":1,"frames":1,"fixed_dt_ns":16666667,
        "color_conversion":"srgb-straight","default_light_applied":false,
        "adapter":{"name":"Fixture","backend":"vulkan","device_type":"integrated_gpu","vendor_id":0,"device_id":0,"driver":"","driver_info":""},
        "skipped_components":[],"views":views,
        "frame_metrics":[{"frame_index":0,"draw_calls":2,"view_draw_calls":[1,1],"world_instances":2,"graph_passes":1,"render_ns":100}],
        "som_mapping":[{"id":1,"entity_uuid":first},{"id":2,"entity_uuid":second}]
    });
    for field in ["out", "camera", "image_blake3", "pixel_summary"] {
        wire[field] = wire["views"][0][field].clone();
    }
    let check = |wire| {
        serde_json::from_value::<CaptureReport>(wire)
            .is_ok_and(|report| valid(&report, &outputs, scene, None, &settings))
    };
    assert!(check(wire.clone()));
    for (pointer, malformed) in [
        ("/som_mapping/1/id", json!(1)),
        ("/som_mapping/1/id", json!(0)),
        ("/som_mapping/1/entity_uuid", json!(first)),
        ("/views/1/som_index/0/entity_uuid", json!(second)),
        ("/views/1/som_index/0/id", json!(3)),
        ("/views/1/som_index/0/bbox", json!([3, 0, 4, 4])),
        ("/views/1/som_index/0/bbox", json!([u32::MAX, 0, 4, 4])),
        ("/views/1/som_index/0/coverage_ratio", json!(0.8)),
        ("/views/1/som_index/0/coverage_ratio", json!(1.1)),
        ("/views/1/som_index/0/visible_pixels", json!(0)),
        ("/views/1/som", serde_json::Value::Null),
        ("/views/1/probes/luma_hist/bins/0", json!(15)),
        ("/views/1/probes/luma_hist/bins/1", json!(u64::MAX)),
        ("/views/1/probes/luma_hist/bins", json!([16])),
        (
            "/views/1/aovs/entity_id",
            json!({"status":"unavailable","reason":"no attachment"}),
        ),
    ] {
        let mut invalid = wire.clone();
        *invalid.pointer_mut(pointer).unwrap() = malformed;
        assert!(!check(invalid), "accepted malformed evidence at {pointer}");
    }

    let mut too_many_pixels = wire.clone();
    let mut extra = too_many_pixels["views"][1]["som_index"][0].clone();
    too_many_pixels["views"][1]["som_index"]
        .as_array_mut()
        .unwrap()
        .push(extra.clone());
    assert!(
        !check(too_many_pixels.clone()),
        "accepted a repeated view index entry"
    );
    extra["id"] = json!(2);
    extra["entity_uuid"] = json!(second);
    too_many_pixels["views"][1]["som_index"][1] = extra;
    assert!(
        !check(too_many_pixels),
        "accepted more indexed pixels than the image contains"
    );

    let mut unavailable = wire["views"][1]["aovs"]["entity_id"].clone();
    unavailable["status"] = json!("unavailable");
    unavailable["reason"] = json!("no attachment");
    assert!(serde_json::from_value::<CaptureAovEvidence>(unavailable).is_err());

    let archive_digest = blake3::Hash::from_bytes([0; 32]);
    let report = serde_json::from_value::<CaptureReport>(wire).unwrap();
    for output in &outputs.views {
        std::fs::write(&output.out, image).unwrap();
        std::fs::write(&output.aovs[&Aov::EntityId], aov).unwrap();
    }
    let artifacts = |digest| verify_artifacts(&report, &outputs, digest, &mut || false);
    artifacts(archive_digest).unwrap();
    assert!(artifacts(blake3::hash(b"other archive")).is_err());

    let detail = &outputs.views[1];
    std::fs::remove_file(&detail.out).unwrap();
    assert_eq!(
        artifacts(archive_digest).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    std::fs::write(&detail.out, image).unwrap();
    std::fs::write(&detail.aovs[&Aov::EntityId], image).unwrap();
    assert_eq!(
        artifacts(archive_digest).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn requires_submitted_frame_metadata_and_valid_comparison_budget() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("shot.png");
    let reference = temp.path().join("reference.png");
    let scene: AssetId = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let mut settings = CaptureSettings::default();
    settings.require_gi = true;
    settings.compare = Some(reference.clone());
    settings.budget.max_channel_diff = Some(0);
    let outputs = settings.output_plan(&path, &[&reference]).unwrap();
    let out = outputs.views[0].out.to_string_lossy();
    let image = json!({
        "out": out, "image_blake3": "1".repeat(64),
        "camera": {"source":"authored", "entity_id":null, "order":0,
            "viewport":{"x":0,"y":0,"width":1280,"height":720},
            "dimension":"2d","center":[0.0,0.0],"zoom":1.0,"viewport_height":720.0,
            "world_from_camera":[1,0,0,1,0,0],"world_to_clip":[1,0,0,0,1,0,0,0,1]},
        "pixel_summary": {"non_black_pixels":0,"non_transparent_pixels":0},
        "comparison": {"reference":reference,"passed":true,"max_channel_diff":0,
            "mean_abs_error":0.0,"outlier_ratio":0.0,"outlier_pixels":0,"channel_tolerance":2,
            "exceeded_budgets":[],"budgets":{"max_channel_diff":0}}
    });
    let mut view = image.clone();
    view["index"] = json!(1);
    view["draw_calls"] = json!(0);
    let mut wire = image;
    wire.as_object_mut().unwrap().extend(json!({
        "schema_version":1,"ok":true,"diagnostics":[],
        "scene_id":scene,"scene_path":"fixture.scene.ron","archive_blake3":"0".repeat(64),
        "width":1280,"height":720,"steps":1,"frames":1,"fixed_dt_ns":16666667,
        "color_conversion":"srgb-straight","default_light_applied":false,
        "adapter":{"name":"Fixture","backend":"vulkan","device_type":"integrated_gpu","vendor_id":0,"device_id":0,"driver":"","driver_info":""},
        "skipped_components":[],"views":[view],
        "frame_metrics":[{"frame_index":0,"draw_calls":0,"view_draw_calls":[0],"world_instances":0,"graph_passes":1,"render_ns":100}],
    }).as_object().unwrap().clone());
    let check = |wire| {
        serde_json::from_value::<CaptureReport>(wire)
            .is_ok_and(|report| valid(&report, &outputs, scene, Some(&reference), &settings))
    };
    assert!(check(wire.clone()));
    for field in [
        "frames",
        "steps",
        "fixed_dt_ns",
        "color_conversion",
        "frame_metrics",
        "views",
    ] {
        let mut incomplete = wire.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(!check(incomplete), "accepted missing {field}");
    }
    let mut mismatch = wire.clone();
    mismatch["views"][0]["comparison"]["max_channel_diff"] = json!(1);
    mismatch["comparison"]["max_channel_diff"] = json!(1);
    assert!(!check(mismatch));
    let mut mismatch = wire.clone();
    mismatch["views"][0]["comparison"]["outlier_pixels"] = json!(1);
    mismatch["comparison"]["outlier_pixels"] = json!(1);
    assert!(!check(mismatch));

    let mut multi_settings = settings;
    multi_settings.cameras = vec![
        CameraTarget::Name("Main".into()),
        CameraTarget::Name("Detail".into()),
    ];
    let multi_outputs = multi_settings.output_plan(&path, &[&reference]).unwrap();
    let mut multi = wire;
    multi["views"][0]["selector"] = json!("name:Main");
    let mut detail = multi["views"][0].clone();
    detail["index"] = json!(2);
    detail["selector"] = json!("name:Detail");
    detail["out"] = json!(multi_outputs.views[1].out.to_string_lossy());
    detail.as_object_mut().unwrap().remove("comparison");
    multi["views"].as_array_mut().unwrap().push(detail);
    multi["frame_metrics"][0]["view_draw_calls"] = json!([0, 0]);
    let report = serde_json::from_value::<CaptureReport>(multi).unwrap();
    assert!(valid(
        &report,
        &multi_outputs,
        scene,
        Some(&reference),
        &multi_settings
    ));
}
