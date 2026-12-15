//! Shared validation for structured capture evidence.

use nara_dev_protocol::visual_verification::{CaptureLightAtlasEvidence, CaptureViewEvidence};

/// Whether `--require-gi` must fail for the reported views and their shared light atlas.
pub fn has_gi_degradation(
    views: &[CaptureViewEvidence],
    light_atlas: Option<&CaptureLightAtlasEvidence>,
) -> bool {
    views.iter().any(|view| {
        view.gi_status
            .as_ref()
            .is_some_and(|status| !status.issues.is_empty())
    }) || light_atlas.is_some_and(|atlas| {
        atlas.unresolved_lightmaps.unwrap_or_default() > 0
            || atlas.dropped.missing_baked_irradiance > 0
            || atlas.dropped.omit_baked_contribution > 0
    })
}
