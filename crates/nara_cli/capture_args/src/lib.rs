//! Shared clap adapter for the two native executables. The protocol stays clap-free.
#![forbid(unsafe_code)]
#![cfg(any(unix, windows))]

use clap::Args;
use nara_dev_protocol::visual_verification::{CaptureSettings, VisualTolerance};
use std::path::{Path, PathBuf};

#[derive(Args, Debug)]
pub struct FrameArgs {
    #[arg(long)]
    width: Option<u32>,
    #[arg(long)]
    height: Option<u32>,
    #[arg(long)]
    steps: Option<u32>,
    #[arg(long)]
    frames: Option<u32>,
    #[arg(long)]
    fixed_dt_ms: Option<f64>,
    #[arg(long)]
    camera: Vec<String>,
    #[arg(
        long = "camera-2d",
        allow_hyphen_values = true, value_parser = camera_spec,
        conflicts_with = "camera_3d"
    )]
    camera_2d: Option<String>,
    #[arg(long = "camera-3d", allow_hyphen_values = true, value_parser = camera_spec)]
    camera_3d: Option<String>,
    #[arg(long)]
    default_light: bool,
    #[arg(long)]
    strict: bool,
    #[arg(long,value_parser=["srgb-straight","srgb-opaque"])]
    color_conversion: Option<String>,
    #[arg(long,value_parser=["auto","dx12","vulkan","metal","gl"])]
    backend: Option<String>,
}
impl FrameArgs {
    pub fn settings(self, budget: bool) -> Result<CaptureSettings, String> {
        let mut settings = CaptureSettings::default();
        settings.strict = self.strict;
        settings.default_light = self.default_light;
        if let Some(w) = self.width {
            settings.width = w;
        }
        if let Some(h) = self.height {
            settings.height = h;
        }
        if let Some(steps) = self.steps {
            settings.steps = steps;
        }
        settings.frames = self
            .frames
            .unwrap_or(if budget { 20 } else { settings.frames });
        if let Some(dt) = self.fixed_dt_ms {
            settings.set_fixed_dt_ms(dt).map_err(|e| e.to_string())?;
        }
        for (flag, value) in [
            ("--camera-2d", self.camera_2d),
            ("--camera-3d", self.camera_3d),
            ("--backend", self.backend),
            ("--color-conversion", self.color_conversion),
        ] {
            if let Some(v) = value {
                settings.parse_option(flag, &mut std::iter::once(v.into()))?;
            }
        }
        for v in self.camera {
            settings.parse_option("--camera", &mut std::iter::once(v.into()))?;
        }
        if budget {
            settings
                .validate_request(None, None, true)
                .map_err(|e| e.to_string())?;
        }
        Ok(settings)
    }
}
#[derive(Args, Debug)]
pub struct SceneSettings {
    #[command(flatten)]
    frame: FrameArgs,
    #[arg(long)]
    require_gi: bool,
    #[arg(long,value_parser=["3d.depth","3d.normal","entity_id"])]
    aov: Vec<String>,
    #[arg(long,value_parser=["zfight","missing_mat","luma_hist"])]
    probe: Vec<String>,
    #[arg(long)]
    compare: Option<PathBuf>,
    #[arg(long)]
    channel_tolerance: Option<u8>,
    #[arg(long)]
    max_channel_diff: Option<u8>,
    #[arg(long)]
    max_mean_abs_error: Option<f64>,
    #[arg(long)]
    max_outlier_ratio: Option<f64>,
}
impl SceneSettings {
    pub fn settings(self, out: &Path) -> Result<CaptureSettings, String> {
        let mut s = self.frame.settings(false)?;
        s.require_gi = self.require_gi;
        for (flag, values) in [("--aov", self.aov), ("--probe", self.probe)] {
            for v in values {
                s.parse_option(flag, &mut std::iter::once(v.into()))?;
            }
        }
        s.compare = self
            .compare
            .map(std::path::absolute)
            .transpose()
            .map_err(|e| e.to_string())?;
        if let Some(v) = self.channel_tolerance {
            s.parse_option(
                "--channel-tolerance",
                &mut std::iter::once(v.to_string().into()),
            )?;
        }
        s.budget.max_channel_diff = self.max_channel_diff;
        s.budget.max_mean_abs_error = self.max_mean_abs_error;
        s.budget.max_outlier_ratio = self.max_outlier_ratio;
        s.validate_request(None, Some(out), false)
            .map_err(|e| e.to_string())?;
        Ok(s)
    }
}
#[derive(Args, Debug)]
pub struct DiffArgs {
    pub actual: PathBuf,
    pub golden: PathBuf,
    #[arg(short = 'o', long)]
    pub out: Option<PathBuf>,
    #[arg(long)]
    min_ssim: Option<f64>,
    #[arg(long)]
    max_mae: Option<f64>,
    #[arg(long)]
    max_mismatch_ratio: Option<f64>,
    #[arg(long)]
    channel_tolerance: Option<u8>,
}
impl DiffArgs {
    pub fn tolerance(&self) -> Result<VisualTolerance, String> {
        let mut t = VisualTolerance::strict();
        if let Some(v) = self.min_ssim {
            t.min_ssim = v;
        }
        if let Some(v) = self.max_mae {
            t.max_mae = v;
        }
        if let Some(v) = self.max_mismatch_ratio {
            t.max_mismatch_ratio = v;
        }
        if let Some(v) = self.channel_tolerance {
            t.channel_tolerance = v;
        }
        t.is_valid()
            .then_some(t)
            .ok_or_else(|| "invalid visual tolerance".into())
    }
}

fn camera_spec(value: &str) -> Result<String, String> {
    if value.starts_with("--") {
        return Err("expected camera coordinates".into());
    }
    Ok(value.to_owned())
}

/// Check argv before clap propagates globals from the innermost command.
pub fn check_globals(arguments: &[std::ffi::OsString]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut record = |name: &'static str| {
        if seen.insert(name) {
            Ok(())
        } else {
            Err(format!("--{name} cannot be used more than once"))
        }
    };
    for arg in arguments.iter().take_while(|arg| *arg != "--") {
        let arg = arg.to_string_lossy();
        if let Some(long) = arg.strip_prefix("--") {
            for name in [
                "project",
                "format",
                "json",
                "color",
                "quiet",
                "verbose",
                "deny-warnings",
                "trusted",
            ] {
                if long.split('=').next() == Some(name) {
                    record(name)?;
                    break;
                }
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            for ch in short.chars() {
                match ch {
                    'p' => {
                        record("project")?;
                        break;
                    }
                    'q' => record("quiet")?,
                    'v' => record("verbose")?,
                    // Other short options can consume the rest as a value.
                    _ => break,
                }
            }
        }
    }
    Ok(())
}
