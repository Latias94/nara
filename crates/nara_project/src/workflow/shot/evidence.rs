use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use nara_core::{AssetId, EntityUuid};
use nara_dev_protocol::visual_verification::{
    Aov, Backend, Budget, CameraOverride, CameraTarget, CaptureAovEncoding, CaptureAovEvidence,
    CaptureCamera, CaptureCameraPose, CaptureCameraSource, CaptureComparison,
    CaptureComparisonBudgets, CaptureOutputPlan, CaptureProjection, CaptureReport, CaptureSettings,
    CaptureSeverity, CaptureViewEvidence, CaptureViewOutput, VisualProbe,
};

pub(super) fn valid(
    report: &CaptureReport,
    outputs: &CaptureOutputPlan,
    scene: AssetId,
    compare: Option<&Path>,
    settings: &CaptureSettings,
) -> bool {
    let visual_mismatch = report.diagnostics.iter().any(|entry| {
        entry.code == "nara.shot.visual_mismatch" && entry.severity == CaptureSeverity::Error
    });
    let has_error = report
        .diagnostics
        .iter()
        .any(|entry| entry.severity == CaptureSeverity::Error);
    if report.ok == has_error {
        return false;
    }
    let Some(evidence) = &report.evidence else {
        return !report.ok && !visual_mismatch;
    };
    if evidence.scene_id != scene
        || (evidence.width, evidence.height) != (settings.width, settings.height)
        || evidence.steps != u64::from(settings.steps)
        || evidence.frames != settings.frames
        || evidence.fixed_dt_ns != settings.fixed_dt_ns()
        || evidence.color_conversion != settings.conversion.name()
        || evidence.scene_path.is_empty()
        || !is_hash(&evidence.archive_blake3)
        || evidence.adapter.name.is_empty()
        || evidence.adapter.device_type.is_empty()
        || evidence.adapter.backend.is_empty()
        || (settings.backend != Backend::Auto
            && evidence.adapter.backend != settings.backend.name())
        || evidence.views.len() != outputs.views.len()
        || !evidence
            .views
            .first()
            .is_some_and(|view| view.image == evidence.primary)
        || evidence.frame_metrics.len() != settings.frames as usize
        || evidence
            .frame_metrics
            .iter()
            .any(|frame| frame.view_draw_calls.len() != evidence.views.len())
        || evidence
            .frame_metrics
            .windows(2)
            .any(|pair| pair[0].frame_index >= pair[1].frame_index)
    {
        return false;
    }
    if let Some(frame) = evidence.frame_metrics.last()
        && evidence
            .views
            .iter()
            .map(|view| view.draw_calls)
            .ne(frame.view_draw_calls.iter().copied())
    {
        return false;
    }
    let pixels = u64::from(evidence.width) * u64::from(evidence.height);
    let mut mapping = BTreeMap::new();
    let mut uuids = BTreeSet::new();
    if evidence.som_mapping.iter().any(|entry| {
        entry.id == 0
            || mapping.insert(entry.id, entry.entity_uuid).is_some()
            || !uuids.insert(entry.entity_uuid)
    }) || (!mapping.is_empty() && !evidence.views.iter().any(entity_id_ready))
    {
        return false;
    }
    let (mut checks, mut passed) = (true, true);
    for (index, (view, output)) in evidence.views.iter().zip(&outputs.views).enumerate() {
        let selector = settings.cameras.get(index);
        let image = &view.image;
        checks &= view.index as usize == index + 1
            && view.selector == selector.map(CameraTarget::argument)
            && image.out == output.out.to_string_lossy()
            && is_hash(&image.image_blake3)
            && valid_camera(&image.camera, settings, selector)
            && image.pixel_summary.non_black_pixels <= pixels
            && image.pixel_summary.non_transparent_pixels <= pixels
            && valid_aovs(view, output, pixels)
            && valid_som(view, &mapping, settings.width, settings.height, pixels)
            && view.probes.zfight.is_some() == settings.probes.contains(&VisualProbe::Zfight)
            && view.probes.missing_mat.is_some()
                == settings.probes.contains(&VisualProbe::MissingMat)
            && view.probes.luma_hist.is_some() == settings.probes.contains(&VisualProbe::LumaHist)
            && view.probes.luma_hist.as_ref().is_none_or(|histogram| {
                histogram.bins.into_iter().try_fold(0, u64::checked_add) == Some(pixels)
            });
        let reference = compare.filter(|_| index == 0);
        match (image.comparison.as_ref(), reference) {
            (None, None) => {}
            (Some(comparison), Some(reference)) => {
                checks &= valid_comparison(comparison, reference, settings.budget, pixels);
                passed &= comparison.passed;
            }
            _ => return false,
        }
    }
    checks && report.ok == passed && visual_mismatch != passed
}

fn valid_aovs(view: &CaptureViewEvidence, output: &CaptureViewOutput, pixels: u64) -> bool {
    view.aovs.len() == output.aovs.len()
        && output
            .aovs
            .iter()
            .all(|(&aov, path)| match view.aovs.get(aov.name()) {
                Some(CaptureAovEvidence::Unavailable { reason }) => !reason.is_empty(),
                Some(CaptureAovEvidence::Ready {
                    out,
                    image_blake3,
                    encoding,
                    depth,
                }) => {
                    let encoded = match aov {
                        Aov::Depth => CaptureAovEncoding::ReverseZUnorm16,
                        Aov::Normal => CaptureAovEncoding::ViewNormalRgbAlpha,
                        Aov::EntityId => CaptureAovEncoding::EntityIdLeRgba8,
                    };
                    matches!(view.image.camera.pose, CaptureCameraPose::ThreeD { .. })
                        && out == &path.to_string_lossy()
                        && is_hash(image_blake3)
                        && *encoding == encoded
                        && match (aov, depth) {
                            (Aov::Depth, Some(summary)) => {
                                summary.valid_pixels.checked_add(summary.background_pixels)
                                    == Some(pixels)
                                    && is_hash(&summary.raw_blake3)
                            }
                            (Aov::Depth, None) | (_, Some(_)) => false,
                            _ => true,
                        }
                }
                None => false,
            })
}

fn entity_id_ready(view: &CaptureViewEvidence) -> bool {
    matches!(
        view.aovs.get(Aov::EntityId.name()),
        Some(CaptureAovEvidence::Ready { .. })
    )
}

fn valid_som(
    view: &CaptureViewEvidence,
    mapping: &BTreeMap<u32, EntityUuid>,
    width: u32,
    height: u32,
    pixels: u64,
) -> bool {
    if !entity_id_ready(view) {
        return view.som.is_none() && view.som_index.is_empty();
    }
    if view
        .som
        .as_ref()
        .is_none_or(|coverage| coverage.raster.is_empty())
    {
        return false;
    }
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    for entry in &view.som_index {
        let [x, y, box_width, box_height] = entry.bbox;
        let (Some(right), Some(bottom)) = (x.checked_add(box_width), y.checked_add(box_height))
        else {
            return false;
        };
        let Some(next_total) = total.checked_add(entry.visible_pixels) else {
            return false;
        };
        total = next_total;
        let coverage = entry.visible_pixels as f64 / pixels as f64;
        if mapping.get(&entry.id) != Some(&entry.entity_uuid)
            || !seen.insert(entry.id)
            || entry.visible_pixels == 0
            || entry.visible_pixels > u64::from(box_width) * u64::from(box_height)
            || total > pixels
            || right > width
            || bottom > height
            || !(f64::from(x) + 0.5..=f64::from(right) - 0.5).contains(&entry.centroid[0])
            || !(f64::from(y) + 0.5..=f64::from(bottom) - 0.5).contains(&entry.centroid[1])
            || !(0.0..=1.0).contains(&entry.coverage_ratio)
            || (entry.coverage_ratio - coverage).abs() > 4.0 * f64::EPSILON * coverage
        {
            return false;
        }
    }
    true
}

fn valid_comparison(
    comparison: &CaptureComparison,
    reference: &Path,
    budget: Budget,
    pixels: u64,
) -> bool {
    let limits = CaptureComparisonBudgets {
        max_channel_diff: budget.max_channel_diff,
        max_mean_abs_error: budget.max_mean_abs_error,
        max_outlier_ratio: budget.max_outlier_ratio,
    };
    let mut exceeded = Vec::new();
    if limits
        .max_channel_diff
        .is_some_and(|limit| comparison.max_channel_diff > limit)
    {
        exceeded.push("max_channel_diff");
    }
    if limits
        .max_mean_abs_error
        .is_some_and(|limit| comparison.mean_abs_error > limit)
    {
        exceeded.push("max_mean_abs_error");
    }
    let outlier_ratio = comparison.outlier_pixels as f64 / pixels as f64;
    if limits
        .max_outlier_ratio
        .is_some_and(|limit| outlier_ratio > limit)
    {
        exceeded.push("max_outlier_ratio");
    }
    comparison.reference == reference.to_string_lossy()
        && (0.0..=255.0).contains(&comparison.mean_abs_error)
        && (0.0..=1.0).contains(&comparison.outlier_ratio)
        && comparison.outlier_pixels <= pixels
        && (comparison.outlier_ratio - outlier_ratio).abs() <= 2.0 * f64::EPSILON * outlier_ratio
        && comparison.channel_tolerance == budget.channel_tolerance
        && comparison.budgets == limits
        && comparison.exceeded_budgets == exceeded
        && comparison.passed == exceeded.is_empty()
}

fn valid_camera(
    camera: &CaptureCamera,
    settings: &CaptureSettings,
    selector: Option<&CameraTarget>,
) -> bool {
    let viewport = camera.viewport;
    if viewport.width == 0
        || viewport.height == 0
        || viewport
            .x
            .checked_add(viewport.width)
            .is_none_or(|x| x > settings.width)
        || viewport
            .y
            .checked_add(viewport.height)
            .is_none_or(|y| y > settings.height)
    {
        return false;
    }
    let explicit = match selector {
        Some(CameraTarget::Override(pose)) => Some(*pose),
        _ => settings.camera,
    };
    if (camera.source == CaptureCameraSource::Override) != explicit.is_some()
        || camera
            .entity_id
            .as_deref()
            .is_some_and(|id| id.parse::<EntityUuid>().is_err())
        || matches!(selector, Some(CameraTarget::Uuid(id)) if camera.entity_id.as_deref().and_then(|value| value.parse().ok()) != Some(*id))
    {
        return false;
    }
    match (&camera.pose, explicit) {
        (
            CaptureCameraPose::TwoD {
                center,
                zoom,
                viewport_height,
                world_from_camera,
                world_to_clip,
            },
            None | Some(CameraOverride::TwoD { .. }),
        ) => {
            center
                .iter()
                .chain(world_from_camera)
                .chain(world_to_clip)
                .all(|value| value.is_finite())
                && positive(*zoom)
                && positive(*viewport_height)
        }
        (
            CaptureCameraPose::ThreeD {
                eye,
                target,
                forward,
                world_from_camera,
                world_to_clip,
                clip_from_camera,
                projection,
                aspect_ratio,
                ..
            },
            None | Some(CameraOverride::ThreeD { .. }),
        ) => {
            eye.iter()
                .chain(target)
                .chain(forward)
                .chain(world_from_camera)
                .chain(world_to_clip)
                .chain(clip_from_camera)
                .all(|value| value.is_finite())
                && positive(*aspect_ratio)
                && valid_projection(*projection)
        }
        _ => false,
    }
}

fn valid_projection(projection: CaptureProjection) -> bool {
    match projection {
        CaptureProjection::Perspective { fov_deg, near, far } => {
            positive(fov_deg)
                && fov_deg < 180.0
                && positive(near)
                && far.is_none_or(|far| far.is_finite() && far > near)
        }
        CaptureProjection::Orthographic {
            viewport_height,
            near,
            far,
        } => positive(viewport_height) && near.is_finite() && far.is_finite() && far > near,
    }
}

fn is_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

#[cfg(test)]
mod tests {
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
        let matrix = [0; 16];
        for (index, output) in outputs.views.iter().enumerate() {
            views.push(json!({
                "index":index + 1,"selector":settings.cameras[index].argument(),"draw_calls":1,
                "out":output.out.to_string_lossy(),"image_blake3":"1".repeat(64),
                "camera":{"source":"authored","order":0,"viewport":{"x":0,"y":0,"width":4,"height":4},
                    "dimension":"3d","eye":[0,0,4],"target":[0,0,0],"forward":[0,0,-1],
                    "world_from_camera":matrix,"world_to_clip":matrix,"clip_from_camera":matrix,
                    "projection":{"kind":"perspective","fov_deg":60,"near":0.1},"aspect_ratio":1,"msaa":"Off"},
                "pixel_summary":{"non_black_pixels":12,"non_transparent_pixels":12},
                "aovs":{"entity_id":{"status":"ready","out":output.aovs[&Aov::EntityId].to_string_lossy(),
                    "image_blake3":"2".repeat(64),"encoding":"entity_id_le_rgba8"}},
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
    }

    #[test]
    fn requires_submitted_frame_metadata_and_valid_comparison_budget() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("shot.png");
        let reference = temp.path().join("reference.png");
        let scene: AssetId = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
        let mut settings = CaptureSettings::default();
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
}
