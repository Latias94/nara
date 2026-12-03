use std::path::Path;

use nara_core::{
    AssetId,
    visual_verification::{Backend, CameraOverride, CaptureSettings},
};
use serde::Deserialize;
use serde_json::Value;

use super::{super::diagnostics::DiagnosticSeverity, ShotReport};

#[derive(Deserialize)]
struct Evidence {
    out: String,
    scene_id: AssetId,
    archive_blake3: String,
    image_blake3: String,
    width: u32,
    height: u32,
    camera: Camera,
    adapter: Adapter,
    pixel_summary: PixelSummary,
    comparison: Option<Comparison>,
}

#[derive(Deserialize)]
#[serde(tag = "dimension")]
enum Camera {
    #[serde(rename = "2d")]
    TwoD {
        center: [f32; 2],
        zoom: f32,
        viewport_height: f32,
    },
    #[serde(rename = "3d")]
    ThreeD {
        eye: [f32; 3],
        target: [f32; 3],
        projection: Projection,
        aspect_ratio: f32,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Projection {
    Perspective {
        fov_deg: f32,
        near: f32,
        far: Option<f32>,
    },
    Orthographic {
        viewport_height: f32,
        near: f32,
        far: f32,
    },
}

#[derive(Deserialize)]
struct Adapter {
    name: String,
    backend: String,
    device_type: String,
    #[serde(rename = "vendor_id")]
    _vendor_id: u32,
    #[serde(rename = "device_id")]
    _device_id: u32,
    #[serde(rename = "driver")]
    _driver: String,
    #[serde(rename = "driver_info")]
    _driver_info: String,
}

#[derive(Deserialize)]
struct PixelSummary {
    non_black_pixels: u64,
    non_transparent_pixels: u64,
}

#[derive(Deserialize)]
struct Comparison {
    reference: String,
    passed: bool,
    max_channel_diff: u8,
    mean_abs_error: f64,
    outlier_ratio: f64,
}

pub(super) fn valid(
    report: &ShotReport,
    out: &Path,
    scene: AssetId,
    compare: Option<&Path>,
    settings: &CaptureSettings,
) -> bool {
    let visual_mismatch = report.diagnostics.iter().any(|entry| {
        entry.code == "nara.shot.visual_mismatch" && entry.severity == DiagnosticSeverity::Error
    });
    let has_error = report
        .diagnostics
        .iter()
        .any(|entry| entry.severity == DiagnosticSeverity::Error);
    if report.metadata.is_empty() {
        return !report.ok && has_error && !visual_mismatch;
    }
    let Ok(evidence) = serde_json::from_value::<Evidence>(Value::Object(report.metadata.clone()))
    else {
        return false;
    };
    let pixels = u64::from(evidence.width) * u64::from(evidence.height);
    if evidence.out != out.to_string_lossy()
        || evidence.scene_id != scene
        || (evidence.width, evidence.height) != (settings.width, settings.height)
        || !is_hash(&evidence.archive_blake3)
        || !is_hash(&evidence.image_blake3)
        || !evidence.camera.valid(settings.camera)
        || !evidence.adapter.valid(settings.backend)
        || evidence.pixel_summary.non_black_pixels > pixels
        || evidence.pixel_summary.non_transparent_pixels > pixels
        || report.ok == has_error
    {
        return false;
    }
    match (evidence.comparison, compare) {
        (None, None) => report.ok,
        (Some(comparison), Some(reference)) => {
            let budget = settings.budget;
            let within_budget = budget
                .max_channel_diff
                .is_none_or(|limit| comparison.max_channel_diff <= limit)
                && budget
                    .max_mean_abs_error
                    .is_none_or(|limit| comparison.mean_abs_error <= limit)
                && budget
                    .max_outlier_ratio
                    .is_none_or(|limit| comparison.outlier_ratio <= limit);
            comparison.reference == reference.to_string_lossy()
                && (0.0..=255.0).contains(&comparison.mean_abs_error)
                && (0.0..=1.0).contains(&comparison.outlier_ratio)
                && comparison.passed == within_budget
                && comparison.passed == report.ok
                && visual_mismatch != report.ok
        }
        _ => false,
    }
}

fn is_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

impl Camera {
    fn valid(&self, expected: Option<CameraOverride>) -> bool {
        match (self, expected) {
            (
                Self::TwoD {
                    center,
                    zoom,
                    viewport_height,
                },
                None | Some(CameraOverride::TwoD { .. }),
            ) => {
                center.iter().all(|value| value.is_finite())
                    && positive(*zoom)
                    && positive(*viewport_height)
            }
            (
                Self::ThreeD {
                    eye,
                    target,
                    projection,
                    aspect_ratio,
                },
                None | Some(CameraOverride::ThreeD { .. }),
            ) => {
                eye.iter().chain(target).all(|value| value.is_finite())
                    && positive(*aspect_ratio)
                    && projection.valid()
            }
            _ => false,
        }
    }
}

impl Projection {
    fn valid(&self) -> bool {
        match *self {
            Self::Perspective { fov_deg, near, far } => {
                (0.0..180.0).contains(&fov_deg)
                    && positive(fov_deg)
                    && positive(near)
                    && far.is_none_or(|far| far.is_finite() && far > near)
            }
            Self::Orthographic {
                viewport_height,
                near,
                far,
            } => positive(viewport_height) && near.is_finite() && far.is_finite() && far > near,
        }
    }
}

impl Adapter {
    fn valid(&self, expected: Backend) -> bool {
        !self.name.is_empty()
            && !self.device_type.is_empty()
            && !self.backend.is_empty()
            && (expected == Backend::Auto || self.backend == expected.name())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn requires_typed_evidence_and_consistent_comparison() {
        let scene = "0193f300-657f-7000-8000-000000000101"
            .parse::<AssetId>()
            .unwrap();
        let mut settings = CaptureSettings::default();
        settings
            .parse_option("--compare", &mut ["ref.png".into()].into_iter())
            .unwrap();
        settings
            .parse_option("--max-channel-diff", &mut ["2".into()].into_iter())
            .unwrap();
        let check = |report: &ShotReport| {
            valid(
                report,
                Path::new("shot.png"),
                scene,
                settings.compare.as_deref(),
                &settings,
            )
        };
        let mut report: ShotReport = serde_json::from_value(json!({
            "schema_version": 1, "ok": true, "diagnostics": [], "out": "shot.png",
            "scene_id": scene.to_string(), "archive_blake3": "0".repeat(64), "image_blake3": "1".repeat(64),
            "width": 1280, "height": 720,
            "camera": {"dimension": "2d", "center": [0, 0], "zoom": 1, "viewport_height": 720},
            "adapter": {"name": "Adapter", "backend": "vulkan", "device_type": "DiscreteGpu", "driver": "", "driver_info": "", "device_id": 0, "vendor_id": 0},
            "pixel_summary": {"non_black_pixels": 0, "non_transparent_pixels": 0},
            "comparison": {"reference": "ref.png", "passed": true, "max_channel_diff": 2, "mean_abs_error": 0.1, "outlier_ratio": 0.0},
        })).unwrap();
        assert!(check(&report));
        for field in [
            "out",
            "scene_id",
            "archive_blake3",
            "image_blake3",
            "width",
            "height",
            "camera",
            "adapter",
            "pixel_summary",
            "comparison",
        ] {
            let value = report.metadata.remove(field).unwrap();
            assert!(!check(&report), "accepted missing {field}");
            report.metadata.insert(field.into(), value);
        }
        report.metadata.get_mut("comparison").unwrap()["max_channel_diff"] = json!(3);
        assert!(!check(&report));
        report.metadata.get_mut("comparison").unwrap()["passed"] = json!(false);
        report.ok = false;
        report
            .diagnostics
            .push(super::super::failure("visual_mismatch", "over budget"));
        assert!(check(&report));
    }
}
