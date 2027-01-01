use super::{CaptureAdapter, CaptureEvidence};

/// Budget sampling includes informational timing counters, unlike image capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct BudgetDiagnostic {
    pub code: String,
    pub stage: String,
    pub message: String,
    pub severity: BudgetSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_count: Option<u32>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetCaptureReport {
    pub schema_version: u32,
    pub ok: bool,
    pub exit_code: u8,
    pub failure_kind: Option<String>,
    pub scene_id: nara_core::AssetId,
    pub archive_blake3: String,
    pub adapter: CaptureAdapter,
    pub skipped_component_count: usize,
    pub skipped_dependency_count: usize,
    pub vram_bytes_source: String,
    pub diagnostics: Vec<BudgetDiagnostic>,
    pub snapshots: Vec<serde_json::Value>,
}

/// The capture result exchanged by the standalone GPU helper and the CLI.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureReport {
    pub schema_version: u32,
    pub ok: bool,
    pub diagnostics: Vec<CaptureDiagnostic>,
    #[serde(flatten)]
    pub evidence: Option<CaptureEvidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureSeverity {
    Warning,
    Error,
}

impl CaptureSeverity {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDiagnostic {
    pub code: String,
    pub stage: String,
    pub severity: CaptureSeverity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use serde_json::json;

    #[test]
    fn strict_gi_checks_baked_contributions_even_without_per_view_issues() {
        let mut atlas = CaptureLightAtlasEvidence {
            lightmap: None,
            admitted_sources: 1,
            resident_bytes: 32,
            dropped: CaptureLightAtlasDrops {
                unmodulated_light: 1,
                ..Default::default()
            },
            unresolved_lightmaps: None,
        };
        assert!(!has_gi_degradation(&[], Some(&atlas)));
        atlas.unresolved_lightmaps = Some(1);
        assert!(has_gi_degradation(&[], Some(&atlas)));
        atlas.unresolved_lightmaps = Some(0);
        atlas.dropped.missing_baked_irradiance = 1;
        assert!(has_gi_degradation(&[], Some(&atlas)));
        atlas.dropped.missing_baked_irradiance = 0;
        atlas.dropped.omit_baked_contribution = 1;
        assert!(has_gi_degradation(&[], Some(&atlas)));
    }

    #[test]
    fn capture_report_round_trips_optional_gi_evidence() {
        let matrix = [0; 16];
        let mut report = json!({
            "schema_version": 1, "ok": true, "diagnostics": [],
            "scene_id": "0193f300-657f-7000-8000-000000000001",
            "scene_path": "sample.nscn", "archive_blake3": "0".repeat(64),
            "width": 16, "height": 16, "steps": 0, "frames": 1, "fixed_dt_ns": 16666667,
            "color_conversion": "srgb-straight", "default_light_applied": false,
            "adapter": {"name": "Fixture", "backend": "vulkan", "device_type": "Cpu",
                "vendor_id": 0, "device_id": 0, "driver": "", "driver_info": ""},
            "skipped_components": [], "frame_metrics": [],
            "out": "sample.png", "image_blake3": "1".repeat(64), "comparison": null,
            "camera": {"source": "authored", "entity_id": null, "order": 0,
                "viewport": {"x": 0, "y": 0, "width": 16, "height": 16},
                "dimension": "3d", "eye": [0, 0, 1], "target": [0, 0, 0], "forward": [0, 0, -1],
                "world_from_camera": matrix, "world_to_clip": matrix, "clip_from_camera": matrix,
                "projection": {"kind": "perspective", "fov_deg": 60, "near": 0.1, "far": null},
                "aspect_ratio": 1, "msaa": "Off"},
            "pixel_summary": {"non_black_pixels": 0, "non_transparent_pixels": 0}
        });
        report["views"] = json!([{
            "index": 1, "selector": null, "draw_calls": 1,
            "out": report["out"], "image_blake3": report["image_blake3"],
            "comparison": null, "camera": report["camera"], "pixel_summary": report["pixel_summary"]
        }]);
        let round_trip = |json| {
            let decoded = serde_json::from_value::<CaptureReport>(json).unwrap();
            assert!(decoded.evidence.is_some());
            serde_json::to_value(decoded).unwrap()
        };
        let legacy = round_trip(report.clone());
        assert!(legacy.get("light_atlas").is_none());
        assert!(legacy["views"][0].get("gi_status").is_none());

        let gi_status = json!({"ssil": false, "sscs": true, "ddgi": false, "ambient_cubes": 1,
            "issues": ["ssil_history_exhausted"]});
        report["views"][0]["gi_status"] = gi_status.clone();
        let mut atlas = json!({"lightmap": null, "admitted_sources": 1, "resident_bytes": 32,
            "dropped": {"missing_baked_irradiance": 0, "omit_baked_contribution": 1, "unmodulated_light": 0}});
        for unresolved in [None, Some(2)] {
            if let Some(count) = unresolved {
                atlas["unresolved_lightmaps"] = json!(count);
            }
            report["light_atlas"] = atlas.clone();
            let decoded = round_trip(report.clone());
            assert_eq!(decoded["views"][0]["gi_status"], gi_status);
            assert_eq!(decoded["light_atlas"], atlas);
        }
    }
}
