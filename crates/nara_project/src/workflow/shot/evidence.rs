use std::path::Path;

use nara_core::{
    AssetId, EntityUuid,
    visual_verification::{
        Aov, Backend, Budget, CameraOverride, CameraTarget, CaptureAovEncoding, CaptureAovEvidence,
        CaptureCamera, CaptureCameraPose, CaptureCameraSource, CaptureComparison,
        CaptureComparisonBudgets, CaptureOutputPlan, CaptureProjection, CaptureReport,
        CaptureSettings, CaptureSeverity, CaptureViewOutput, VisualProbe,
    },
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
            && valid_aovs(&view.aovs, output, pixels)
            && view.probes.zfight.is_some() == settings.probes.contains(&VisualProbe::Zfight)
            && view.probes.missing_mat.is_some()
                == settings.probes.contains(&VisualProbe::MissingMat)
            && view.probes.luma_hist.is_some() == settings.probes.contains(&VisualProbe::LumaHist);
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

fn valid_aovs(
    aovs: &std::collections::BTreeMap<String, CaptureAovEvidence>,
    output: &CaptureViewOutput,
    pixels: u64,
) -> bool {
    aovs.len() == output.aovs.len()
        && output
            .aovs
            .iter()
            .all(|(&aov, path)| match aovs.get(aov.name()) {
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
                    out == &path.to_string_lossy()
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
    if limits
        .max_outlier_ratio
        .is_some_and(|limit| comparison.outlier_ratio > limit)
    {
        exceeded.push("max_outlier_ratio");
    }
    comparison.reference == reference.to_string_lossy()
        && (0.0..=255.0).contains(&comparison.mean_abs_error)
        && (0.0..=1.0).contains(&comparison.outlier_ratio)
        && comparison.outlier_pixels <= pixels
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
