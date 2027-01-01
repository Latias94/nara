use crate::ModelImportWarning;
use prepose_baozi::{ClipDiagnostic, ClipDiagnosticKind, ExtractedClip, ExtractedSkeleton};
use prepose_cook::{AssetDiagnostic, AssetDiagnosticKind, CookDiagnostic, diagnose_clip};

pub(super) fn diagnose(
    skeleton: &ExtractedSkeleton,
    clip: &ExtractedClip,
    warnings: &mut Vec<ModelImportWarning>,
) {
    let report = diagnose_clip(&skeleton.raw, &clip.raw);
    push_asset_diagnostics(
        clip.clip_index,
        clip.name.as_deref(),
        &report.diagnostics,
        warnings,
    );
    push_clip_diagnostics(clip.name.as_deref(), &clip.diagnostics, warnings);
}

fn push_asset_diagnostics(
    clip_index: usize,
    clip_name: Option<&str>,
    diagnostics: &[AssetDiagnostic],
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, detail) = match diag.kind {
            AssetDiagnosticKind::HemisphereFlip => (
                "nara.model.skeletal_hemisphere_flip",
                format!(
                    "quaternion hemisphere flip on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            AssetDiagnosticKind::NegativeScale => (
                "nara.model.skeletal_negative_scale",
                format!(
                    "negative scale on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            AssetDiagnosticKind::DegenerateBone => (
                "nara.model.skeletal_degenerate_bone",
                format!("degenerate bone at joint {:?}", diag.joint),
            ),
            AssetDiagnosticKind::StaticTail { frames } => (
                "nara.model.skeletal_static_tail",
                format!("static tail of {frames} redundant trailing frames"),
            ),
            AssetDiagnosticKind::RootVelocitySpike { speed, median } => (
                "nara.model.skeletal_root_velocity_spike",
                format!(
                    "root velocity spike at key {:?} ({speed:.3} m/s vs median {median:.3} m/s)",
                    diag.key
                ),
            ),
            AssetDiagnosticKind::NonUnitQuaternion => (
                "nara.model.skeletal_non_unit_quaternion",
                format!(
                    "non-unit quaternion on joint {:?} key {:?}",
                    diag.joint, diag.key
                ),
            ),
            other => (
                "nara.model.skeletal_asset_diagnostic",
                format!("skeletal clip diagnostic {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index,
            clip_name: clip_name.map(str::to_owned),
            code,
            message: detail,
        });
    }
}

fn push_clip_diagnostics(
    clip_name: Option<&str>,
    diagnostics: &[ClipDiagnostic],
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, message) = match &diag.kind {
            ClipDiagnosticKind::ClockCollisionsCollapsed { channel, removed } => (
                "nara.model.skeletal_clock_collisions_collapsed",
                format!("channel {channel} collapsed {removed} colliding keyframe timestamp(s)"),
            ),
            ClipDiagnosticKind::IgnoredPointerChannel { channel, path } => (
                "nara.model.skeletal_ignored_pointer_channel",
                format!("ignored non-skeletal pointer channel {channel} ({path:?})"),
            ),
            // Quaternion renormalization, hemisphere alignment, and Slerp subdivision are
            // expected routine conditioning steps, not actionable asset warnings.
            ClipDiagnosticKind::QuaternionRenormalized { .. }
            | ClipDiagnosticKind::HemisphereAligned { .. }
            | ClipDiagnosticKind::SlerpSubdivided { .. } => continue,
            other => (
                "nara.model.skeletal_extract_diagnostic",
                format!("skeletal extraction diagnostic {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index: diag.clip,
            clip_name: clip_name.map(str::to_owned),
            code,
            message,
        });
    }
}

pub(super) fn push_cook_diagnostics(
    clip_index: usize,
    clip_name: Option<&str>,
    diagnostics: &[CookDiagnostic],
    rebase_extreme_translations: bool,
    warnings: &mut Vec<ModelImportWarning>,
) {
    for diag in diagnostics {
        let (code, message) = match diag {
            CookDiagnostic::ScaleFloored(joint) => (
                "nara.model.skeletal_scale_floored",
                format!("floored near-zero scale on joint {joint} during PCLIP compression"),
            ),
            CookDiagnostic::ExtremeTranslation {
                joint,
                distance_m,
                origin,
            } => {
                let rebased = rebase_extreme_translations && origin.iter().any(|&v| v != 0.0);
                let message = if rebased {
                    format!(
                        "rebased extreme translation ({distance_m:.2} m from origin {origin:?}) on joint {joint:?}"
                    )
                } else {
                    format!(
                        "detected extreme root translation ({distance_m:.2} m) on joint {joint:?}"
                    )
                };
                ("nara.model.skeletal_extreme_translation", message)
            }
            CookDiagnostic::LoopEndRemoved => continue,
            other => (
                "nara.model.skeletal_cook_diagnostic",
                format!("PCLIP cook diagnostic: {other:?}"),
            ),
        };
        warnings.push(ModelImportWarning::AnimationDiagnostic {
            clip_index,
            clip_name: clip_name.map(str::to_owned),
            code,
            message,
        });
    }
}

#[test]
fn extreme_translation_warning_distinguishes_detected_vs_rebased() {
    let diag = CookDiagnostic::ExtremeTranslation {
        joint: Some(0),
        distance_m: 150_000.0,
        origin: [0.0, 0.0, 0.0],
    };
    let mut detected_warnings = Vec::new();
    push_cook_diagnostics(0, Some("FarRun"), &[diag], false, &mut detected_warnings);
    let [
        ModelImportWarning::AnimationDiagnostic {
            code,
            message: detected_msg,
            ..
        },
    ] = detected_warnings.as_slice()
    else {
        panic!("expected one warning: {detected_warnings:?}");
    };
    assert_eq!(*code, "nara.model.skeletal_extreme_translation");
    assert!(
        detected_msg.contains("detected extreme root translation"),
        "expected detected wording when rebase disabled, got: {detected_msg}"
    );
    assert!(!detected_msg.contains("rebased"));

    let rebased_diag = CookDiagnostic::ExtremeTranslation {
        joint: Some(0),
        distance_m: 150_000.0,
        origin: [150_000.0, 0.0, 0.0],
    };
    let mut rebased_warnings = Vec::new();
    push_cook_diagnostics(
        0,
        Some("FarRun"),
        &[rebased_diag],
        true,
        &mut rebased_warnings,
    );
    let [
        ModelImportWarning::AnimationDiagnostic {
            message: rebased_msg,
            ..
        },
    ] = rebased_warnings.as_slice()
    else {
        panic!("expected one warning: {rebased_warnings:?}");
    };
    assert!(
        rebased_msg.contains("rebased extreme translation"),
        "expected rebased wording when rebase enabled with nonzero origin, got: {rebased_msg}"
    );
}
