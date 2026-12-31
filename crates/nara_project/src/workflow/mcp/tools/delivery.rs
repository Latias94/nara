use super::project_path;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use nara_bake_lighting::{BakeLightingMode, BakeLightingOptions, bake_project_lighting};
use nara_cook::{
    cargo::BuildEvent,
    delivery::{CookOptions, DeliveryError, cook_project_with_options, default_importers},
    process::ProjectTrust,
};
use nara_dev_protocol::visual_verification::CaptureSettings;
use serde::Deserialize;
use serde_json::json;

use super::{ToolControl, ToolOutput, build_event, log_output};
use crate::workflow::mcp::TOOL_TIMEOUT;
use crate::workflow::{
    diagnostics::collect_build_diagnostics,
    shot::{self, ArchiveSelection, ShotOptions, capture_project},
};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct BakeLightingArgs {
    scene: Option<String>,
    samples: u32,
    bounces: u32,
    atlas_size: u32,
    output_dir: Option<PathBuf>,
    mode: Option<BakeLightingMode>,
    directional_lightmaps: bool,
    include_direct: bool,
    pin_baked: bool,
    dry_run: bool,
}

impl Default for BakeLightingArgs {
    fn default() -> Self {
        let defaults = BakeLightingOptions::default();
        Self {
            scene: defaults.scene,
            samples: defaults.samples,
            bounces: defaults.bounces,
            atlas_size: defaults.atlas_size,
            output_dir: defaults.output_dir,
            mode: None,
            directional_lightmaps: defaults.directional_lightmaps,
            include_direct: false,
            pin_baked: defaults.pin_baked,
            dry_run: defaults.dry_run,
        }
    }
}

pub(super) fn bake_lighting(
    project: &Path,
    args: BakeLightingArgs,
    control: &ToolControl<'_>,
) -> ToolOutput {
    let mode = match BakeLightingOptions::resolve_mode(args.mode, args.include_direct) {
        Ok(mode) => mode,
        Err(error) => return ToolOutput::invalid(error),
    };
    let options = BakeLightingOptions {
        scene: args.scene,
        samples: args.samples,
        bounces: args.bounces,
        atlas_size: args.atlas_size,
        output_dir: args.output_dir.map(|path| project_path(project, path)),
        mode,
        directional_lightmaps: args.directional_lightmaps,
        pin_baked: args.pin_baked,
        dry_run: args.dry_run,
    };
    let report = bake_project_lighting(project, &options, || control.stop());
    ToolOutput::report(&report, &report.diagnostics).executed(super::Execution::known(
        !report.scenes.is_empty() && !report.dry_run,
    ))
}

pub(super) fn cook(project: &Path, control: &ToolControl<'_>) -> ToolOutput {
    cook_with_options(
        project,
        CookOptions::default().with_env_shared_ddc(),
        control,
    )
}

pub(super) fn cook_with_options(
    project: &Path,
    options: CookOptions,
    control: &ToolControl<'_>,
) -> ToolOutput {
    let mut diagnostics = Vec::new();
    let result = default_importers()
        .map_err(DeliveryError::from)
        .and_then(|importers| {
            cook_project_with_options(
                project,
                ProjectTrust::Trusted,
                options,
                importers,
                || control.stop(),
                |event| {
                    if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                        collect_build_diagnostics(diagnostic, &mut diagnostics);
                    }
                    build_event(control, event);
                },
            )
        });
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            diagnostics.extend(nara_cook::diagnostics::extract_delivery_diagnostics(&error));
            diagnostics.sort_unstable();
            diagnostics.dedup();
            if let DeliveryError::StaleBakedScene {
                delivery_scenes, ..
            } = error
            {
                return ToolOutput::report(
                    &json!({ "delivery_scenes": delivery_scenes }),
                    &diagnostics,
                );
            }
            return ToolOutput::from_diagnostics(&diagnostics);
        }
    };
    diagnostics.extend(report.diagnostics);
    diagnostics.sort_unstable();
    let segmented = report.segmented.as_ref();
    ToolOutput::report(
        &json!({
            "archive": report.archive.to_string_lossy(),
            "texture_package": {"required": report.required_textures, "source":report.archive.to_string_lossy()},
            "export_profile":report.export_profile,
            "asset_manifest": segmented.map(|assets| assets.manifest.to_string_lossy()),
            "packs": segmented.map(|assets| assets.packs.to_string_lossy()),
            "segmented_bytes": segmented.map(|assets| assets.bytes),
            "pso_manifest": report.pso_manifest.as_deref().map(Path::to_string_lossy),
            "pso_manifest_cooked": report.pso_manifest_cooked.as_deref().map(Path::to_string_lossy),
            "bytes": report.bytes,
            "assets": report.assets,
            "cache_hits": report.cache_hits,
            "cache_misses": report.cache_misses,
            "delivery_scenes": report.delivery_scenes,
        }),
        &diagnostics,
    )
    .executed(super::Execution::known(true))
}

#[cfg(test)]
#[path = "../../../../tests/unit/mcp_delivery.rs"]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ShotArgs {
    out: PathBuf,
    scene: Option<String>,
    archive: Option<PathBuf>,
    #[serde(default)]
    cook: bool,
    helper: Option<PathBuf>,
    timeout_secs: Option<u64>,
    timeout_ms: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    steps: Option<u32>,
    frames: Option<u32>,
    fixed_dt_ms: Option<f64>,
    camera_2d: Option<String>,
    camera_3d: Option<String>,
    #[serde(default)]
    cameras: Vec<String>,
    #[serde(default)]
    aovs: Vec<String>,
    #[serde(default)]
    probes: Vec<String>,
    #[serde(default)]
    default_light: bool,
    #[serde(default)]
    require_gi: bool,
    #[serde(default)]
    strict: bool,
    color_conversion: Option<String>,
    backend: Option<String>,
    compare: Option<PathBuf>,
    channel_tolerance: Option<u8>,
    max_channel_diff: Option<u8>,
    max_mean_abs_error: Option<f64>,
    max_outlier_ratio: Option<f64>,
}

impl ShotArgs {
    fn options(self, project: &Path) -> Result<ShotOptions, String> {
        let timeout = match (self.timeout_secs, self.timeout_ms) {
            (Some(_), Some(_)) => return Err("specify one timeout".into()),
            (_, Some(ms)) => Duration::from_millis(ms),
            (secs, None) => Duration::from_secs(secs.unwrap_or(TOOL_TIMEOUT.as_secs())),
        };
        let archive = match (self.archive, self.cook) {
            (Some(_), true) => return Err("archive and cook are mutually exclusive".to_owned()),
            (Some(archive), false) => ArchiveSelection::Explicit(project_path(project, archive)),
            (None, true) => ArchiveSelection::Cook(ProjectTrust::Trusted),
            (None, false) => ArchiveSelection::Existing,
        };
        let mut settings = CaptureSettings::default();
        settings.default_light = self.default_light;
        settings.require_gi = self.require_gi;
        settings.strict = self.strict;
        settings.compare = self.compare.map(|path| project_path(project, path));
        for (flag, value) in [
            ("--width", text(self.width)),
            ("--height", text(self.height)),
            ("--steps", text(self.steps)),
            ("--frames", text(self.frames)),
            ("--fixed-dt-ms", text(self.fixed_dt_ms)),
            ("--camera-2d", self.camera_2d),
            ("--camera-3d", self.camera_3d),
            ("--color-conversion", self.color_conversion),
            ("--backend", self.backend),
            ("--channel-tolerance", text(self.channel_tolerance)),
            ("--max-channel-diff", text(self.max_channel_diff)),
            ("--max-mean-abs-error", text(self.max_mean_abs_error)),
            ("--max-outlier-ratio", text(self.max_outlier_ratio)),
        ] {
            if let Some(value) = value {
                settings.parse_option(flag, &mut std::iter::once(value.into()))?;
            }
        }
        for (flag, values) in [
            ("--camera", self.cameras),
            ("--aov", self.aovs),
            ("--probe", self.probes),
        ] {
            for value in values {
                settings.parse_option(flag, &mut std::iter::once(value.into()))?;
            }
        }
        settings
            .validate_request(Some(timeout), Some(&self.out), false)
            .map_err(|error| error.to_string())?;
        Ok(ShotOptions {
            scene: self.scene,
            out: project_path(project, self.out),
            archive,
            helper: self.helper.map(|path| project_path(project, path)),
            settings,
            timeout,
        })
    }
}

fn text(value: Option<impl ToString>) -> Option<String> {
    value.map(|value| value.to_string())
}

pub(super) fn shot(project: &Path, args: ShotArgs, control: &ToolControl<'_>) -> ToolOutput {
    match args.options(project) {
        Ok(options) => control.capture(options.timeout, |control| {
            let report = capture_project(
                project,
                &options,
                || control.stop(),
                |event| build_event(control, event),
                log_output,
            );
            ToolOutput::report(&report, &report.diagnostics)
        }),
        Err(error) => ToolOutput::invalid(error),
    }
}

pub(super) fn ui_preview(
    project: &Path,
    mut args: shot::UiPreviewShotOptions,
    control: &ToolControl<'_>,
) -> ToolOutput {
    if args.timeout_ms.is_none() && args.timeout_secs.is_none() {
        args.timeout_secs = Some(TOOL_TIMEOUT.as_secs());
    }
    let timeout = match args.validate() {
        Ok(timeout) => timeout,
        Err(error) => return ToolOutput::invalid(error),
    };
    args.out = project_path(project, args.out);
    args.helper = args.helper.map(|path| project_path(project, path));
    control.capture(timeout, |control| {
        let report = shot::preview(Some(project), &args, true, || control.stop(), log_output);
        let mut output = ToolOutput::report(&report, &report.diagnostics);
        if let Some(entries) = output.value["diagnostics"].as_array_mut() {
            for entry in entries {
                entry["suggestion"] = entry["suggested_replacement"].clone();
            }
        }
        if let Some(evidence) = report.ui_preview {
            let i = evidence.inspect;
            output.value["ui_preview"]["inspect"] = json!({
                "surfaces": i.surfaces, "total_nodes": i.total_nodes, "truncated": i.truncated,
                "overlap_count": i.total_overlaps, "clipped_text_count": i.total_clipped_text,
                "layout_blame_count": i.total_layout_blames,
            });
        }
        output
    })
}
