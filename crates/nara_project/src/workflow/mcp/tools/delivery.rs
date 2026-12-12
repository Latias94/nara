use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nara_bake_lighting::{BakeLightingOptions, bake_project_lighting};
use nara_cook::delivery::cook_project;
use nara_dev_protocol::visual_verification::CaptureSettings;
use serde::Deserialize;
use serde_json::json;

use super::{ToolOutput, log_build, log_output};
use crate::{
    play::{BuildEvent, ProjectTrust},
    workflow::{
        diagnostics::{Diagnostic, collect_build_diagnostics},
        shot::{ArchiveSelection, ShotOptions, capture_project},
    },
};

pub(super) fn bake_lighting(project: &Path, options: BakeLightingOptions) -> ToolOutput {
    let started = Instant::now();
    let report = bake_project_lighting(project, &options, || {
        started.elapsed() >= Duration::from_secs(300)
    });
    ToolOutput::report(&report, &report.diagnostics)
}

pub(super) fn cook(project: &Path) -> ToolOutput {
    cook_with_timeout(project, Duration::from_secs(300))
}

fn cook_with_timeout(project: &Path, timeout: Duration) -> ToolOutput {
    let mut diagnostics = Vec::new();
    let started = Instant::now();
    let mut expired = false;
    let result = cook_project(
        project,
        ProjectTrust::Trusted,
        || {
            expired |= started.elapsed() >= timeout;
            expired
        },
        |event| {
            if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
                collect_build_diagnostics(diagnostic, &mut diagnostics);
            }
            log_build(event);
        },
    );
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            diagnostics.push(if expired {
                Diagnostic::error(
                    "nara.mcp.cook_timeout",
                    "cook",
                    format!("Cook exceeded its {timeout:?} time limit"),
                )
            } else {
                Diagnostic::from(&error)
            });
            diagnostics.sort_unstable();
            diagnostics.dedup();
            return ToolOutput::from_diagnostics(&diagnostics);
        }
    };
    diagnostics.sort_unstable();
    let segmented = report.segmented.as_ref();
    ToolOutput::report(
        &json!({
            "archive": report.archive.to_string_lossy(),
            "asset_manifest": segmented.map(|assets| assets.manifest.to_string_lossy()),
            "packs": segmented.map(|assets| assets.packs.to_string_lossy()),
            "segmented_bytes": segmented.map(|assets| assets.bytes),
            "pso_manifest": report.pso_manifest.as_deref().map(Path::to_string_lossy),
            "pso_manifest_cooked": report.pso_manifest_cooked.as_deref().map(Path::to_string_lossy),
            "bytes": report.bytes,
            "assets": report.assets,
            "cache_hits": report.cache_hits,
            "cache_misses": report.cache_misses,
        }),
        &diagnostics,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_cook_reports_a_structured_timeout() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("nara.toml"),
            "[project]\nname = 'Timeout'\nversion = '0.1.0'\n[delivery]\n",
        )
        .unwrap();
        let report = cook_with_timeout(project.path(), Duration::ZERO);
        assert!(!report.ok);
        assert_eq!(
            report.value["diagnostics"][0]["code"],
            "nara.mcp.cook_timeout"
        );
        assert!(!project.path().join(".nara/game.npak").exists());
    }

    #[test]
    fn cook_times_out_while_the_import_cache_lock_is_held() {
        use std::{fs, sync::mpsc, thread};

        const SCENE: &str = "0193a100-1111-7000-8000-000000000001";
        let project = tempfile::tempdir().unwrap();
        let path = project.path();
        fs::write(
            path.join("nara.toml"),
            format!(
                "[project]\nname = 'Timeout'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"
            ),
        )
        .unwrap();
        fs::write(
            path.join("Cargo.toml"),
            "[package]\nname = 'timeout-fixture'\nversion = '0.1.0'\n",
        )
        .unwrap();
        fs::create_dir(path.join("src")).unwrap();
        fs::write(path.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir(path.join("assets")).unwrap();
        fs::write(
            path.join("assets/fixture.scene.ron"),
            format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
        )
        .unwrap();
        fs::write(
            path.join("assets/fixture.scene.ron.meta"),
            format!("AssetMeta(id: \"{SCENE}\", importer: \"nara.scene\", settings: ())"),
        )
        .unwrap();
        let warm = cook_with_timeout(path, Duration::from_secs(10));
        assert!(warm.ok, "{}", warm.value);
        let directory = nara_asset::source::SourceDirectory::open_root(path)
            .unwrap()
            .open_dir(".nara")
            .unwrap()
            .open_dir("cache")
            .unwrap();
        let lock = directory.lock_file(".gc.lock").unwrap();
        lock.lock().unwrap();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let report = cook_with_timeout(path, Duration::from_millis(300));
                let _ = send.send(report);
            });
            let result = receive.recv_timeout(Duration::from_secs(3));
            drop(lock);
            let report = result.expect("Cook must return before releasing the cache lock");
            assert!(!report.ok);
            assert_eq!(
                report.value["diagnostics"][0]["code"], "nara.mcp.cook_timeout",
                "{}",
                report.value
            );
        });
    }
}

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
        let timeout = self.timeout_secs.unwrap_or(120);
        if !(1..=3600).contains(&timeout) {
            return Err("timeout_secs must be an integer in 1..=3600".to_owned());
        }
        let archive = match (self.archive, self.cook) {
            (Some(_), true) => return Err("archive and cook are mutually exclusive".to_owned()),
            (Some(archive), false) => ArchiveSelection::Explicit(project.join(archive)),
            (None, true) => ArchiveSelection::Cook(ProjectTrust::Trusted),
            (None, false) => ArchiveSelection::Existing,
        };
        let mut settings = CaptureSettings::default();
        settings.default_light = self.default_light;
        settings.compare = self.compare.map(|path| project.join(path));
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
        settings.validate()?;
        Ok(ShotOptions {
            scene: self.scene,
            out: project.join(self.out),
            archive,
            helper: self.helper.map(|path| project.join(path)),
            settings,
            timeout: Duration::from_secs(timeout),
        })
    }
}

fn text(value: Option<impl ToString>) -> Option<String> {
    value.map(|value| value.to_string())
}

pub(super) fn shot(project: &Path, args: ShotArgs) -> ToolOutput {
    match args.options(project) {
        Ok(options) => {
            let report = capture_project(project, &options, || false, log_build, log_output);
            ToolOutput::report(&report, &report.diagnostics)
        }
        Err(error) => ToolOutput::invalid(error),
    }
}
