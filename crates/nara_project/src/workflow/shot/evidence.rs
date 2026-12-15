use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read as _},
    path::Path,
};

use nara_core::{AssetId, EntityUuid};
use nara_dev_protocol::visual_verification::{
    Aov, Backend, Budget, CameraOverride, CameraTarget, CaptureAovEncoding, CaptureAovEvidence,
    CaptureCamera, CaptureCameraPose, CaptureCameraSource, CaptureComparison,
    CaptureComparisonBudgets, CaptureOutputPlan, CaptureProjection, CaptureReport, CaptureSettings,
    CaptureSeverity, CaptureViewEvidence, CaptureViewOutput, VisualProbe, open_regular,
};

use crate::capture_evidence::has_gi_degradation;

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
    if report.ok
        && settings.require_gi
        && has_gi_degradation(&evidence.views, evidence.light_atlas.as_ref())
    {
        return false;
    }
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
    // Comparison evidence accounts for visual mismatch errors. Other diagnostics can also fail a capture.
    checks && visual_mismatch != passed
}

pub(super) fn verify_artifacts(
    report: &CaptureReport,
    outputs: &CaptureOutputPlan,
    archive_hash: blake3::Hash,
    stop: &mut impl FnMut() -> bool,
) -> io::Result<()> {
    let Some(evidence) = &report.evidence else {
        return Ok(());
    };
    if blake3::Hash::from_hex(&evidence.archive_blake3).ok() != Some(archive_hash) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "nara-shot reported a digest different from the capture archive",
        ));
    }
    if report.ok {
        for (view, output) in evidence.views.iter().zip(&outputs.views) {
            verify_png(&output.out, &view.image.image_blake3, stop)?;
            for (aov, path) in &output.aovs {
                if let Some(CaptureAovEvidence::Ready { image_blake3, .. }) =
                    view.aovs.get(aov.name())
                {
                    verify_png(path, image_blake3, stop)?;
                }
            }
        }
    }
    Ok(())
}

fn verify_png(path: &Path, expected: &str, stop: &mut impl FnMut() -> bool) -> io::Result<()> {
    let read = (|| {
        let mut file = open_regular(path)?;
        let mut signature = [0; 8];
        file.read_exact(&mut signature)?;
        if &signature != b"\x89PNG\r\n\x1a\n" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a PNG"));
        }
        super::hash_reader(signature.as_slice().chain(file), stop)
    })();
    let actual =
        read.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    if blake3::Hash::from_hex(expected).ok() != Some(actual) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: digest disagrees with nara-shot", path.display()),
        ));
    }
    Ok(())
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
#[path = "../../../tests/unit/capture_evidence.rs"]
mod tests;
