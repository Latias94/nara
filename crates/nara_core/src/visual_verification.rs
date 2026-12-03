//! The headless capture contract shared by the command dispatcher and its GPU helper.

mod output;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use crate::{Vec2, Vec3};

pub use output::{open_regular, validate_png_output};

#[derive(Clone, Copy, Debug)]
pub enum CameraOverride {
    ThreeD {
        eye: Vec3,
        target: Vec3,
        fov_deg: f32,
    },
    TwoD {
        center: Vec2,
        zoom: f32,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorConversion {
    #[default]
    Straight,
    Opaque,
}

impl ColorConversion {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Straight => "srgb-straight",
            Self::Opaque => "srgb-opaque",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    Auto,
    Dx12,
    Vulkan,
    Metal,
    Gl,
}

impl Backend {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dx12 => "dx12",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
            Self::Gl => "gl",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub channel_tolerance: u8,
    pub max_channel_diff: Option<u8>,
    pub max_mean_abs_error: Option<f64>,
    pub max_outlier_ratio: Option<f64>,
}

impl Budget {
    pub const fn has_limit(self) -> bool {
        self.max_channel_diff.is_some()
            || self.max_mean_abs_error.is_some()
            || self.max_outlier_ratio.is_some()
    }
}

#[derive(Debug)]
pub struct CaptureSettings {
    pub width: u32,
    pub height: u32,
    pub steps: u32,
    pub frames: u32,
    pub fixed_dt_ms: Option<f64>,
    pub camera: Option<CameraOverride>,
    pub default_light: bool,
    pub conversion: ColorConversion,
    pub backend: Backend,
    pub compare: Option<PathBuf>,
    pub budget: Budget,
    explicit_channel_tolerance: bool,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            steps: 1,
            frames: 1,
            fixed_dt_ms: None,
            camera: None,
            default_light: false,
            conversion: ColorConversion::Straight,
            backend: Backend::Auto,
            compare: None,
            budget: Budget {
                channel_tolerance: 2,
                max_channel_diff: None,
                max_mean_abs_error: None,
                max_outlier_ratio: None,
            },
            explicit_channel_tolerance: false,
        }
    }
}

impl CaptureSettings {
    pub fn parse_option(
        &mut self,
        flag: &str,
        arguments: &mut impl Iterator<Item = OsString>,
    ) -> Result<(), String> {
        if flag == "--default-light" {
            self.default_light = true;
            return Ok(());
        }
        match flag {
            "--width"
            | "--height"
            | "--steps"
            | "--frames"
            | "--fixed-dt-ms"
            | "--camera-2d"
            | "--camera-3d"
            | "--color-conversion"
            | "--backend"
            | "--compare"
            | "--channel-tolerance"
            | "--max-channel-diff"
            | "--max-mean-abs-error"
            | "--max-outlier-ratio" => {}
            _ => return Err(format!("unknown capture option {flag:?}")),
        }
        let value = arguments
            .next()
            .filter(|value| !value.is_empty() && !value.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(|| format!("missing value for {flag}"))?;
        if flag == "--compare" {
            self.compare = Some(value.into());
            return Ok(());
        }
        let value = value
            .to_str()
            .ok_or_else(|| format!("{flag} requires a UTF-8 value"))?;
        let invalid = || format!("invalid value {value:?} for {flag}");
        match flag {
            "--width" => self.width = number_in(flag, value, 1, 4096)?,
            "--height" => self.height = number_in(flag, value, 1, 4096)?,
            "--steps" => self.steps = number_in(flag, value, 0, 10_000)?,
            "--frames" => self.frames = number_in(flag, value, 1, 120)?,
            "--fixed-dt-ms" => self.fixed_dt_ms = Some(number_in(flag, value, 0.1, 1000.0)?),
            "--camera-2d" | "--camera-3d" => {
                if self.camera.is_some() {
                    return Err("--camera-2d and --camera-3d are mutually exclusive".into());
                }
                self.camera = Some(if flag == "--camera-2d" {
                    camera_2d(value)?
                } else {
                    camera_3d(value)?
                });
            }
            "--color-conversion" => {
                self.conversion = match value {
                    "srgb-straight" => ColorConversion::Straight,
                    "srgb-opaque" => ColorConversion::Opaque,
                    _ => return Err(invalid()),
                }
            }
            "--backend" => {
                self.backend = match value {
                    "auto" => Backend::Auto,
                    "dx12" => Backend::Dx12,
                    "vulkan" => Backend::Vulkan,
                    "metal" => Backend::Metal,
                    "gl" => Backend::Gl,
                    _ => return Err(invalid()),
                }
            }
            "--channel-tolerance" => {
                self.budget.channel_tolerance = value.parse().map_err(|_| invalid())?;
                self.explicit_channel_tolerance = true;
            }
            "--max-channel-diff" => {
                self.budget.max_channel_diff = Some(value.parse().map_err(|_| invalid())?)
            }
            "--max-mean-abs-error" => {
                self.budget.max_mean_abs_error = Some(number_in(flag, value, 0.0, 255.0)?)
            }
            "--max-outlier-ratio" => {
                self.budget.max_outlier_ratio = Some(number_in(flag, value, 0.0, 1.0)?)
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(CameraOverride::TwoD { zoom, .. }) = self.camera {
            viewport_height(self.height, zoom)?;
        }
        if self.compare.is_some() && !self.budget.has_limit() {
            return Err("--compare requires an explicit --max-channel-diff, --max-mean-abs-error, or --max-outlier-ratio".into());
        }
        if self.compare.is_none() && (self.budget.has_limit() || self.explicit_channel_tolerance) {
            return Err("comparison tolerances require --compare <ref.png>".into());
        }
        Ok(())
    }

    pub fn append_arguments(&self, arguments: &mut Vec<OsString>, compare: Option<&Path>) {
        let mut value = |flag: &str, text: String| arguments.extend([flag.into(), text.into()]);
        value("--width", self.width.to_string());
        value("--height", self.height.to_string());
        value("--steps", self.steps.to_string());
        value("--frames", self.frames.to_string());
        value("--color-conversion", self.conversion.name().into());
        value("--backend", self.backend.name().into());
        if let Some(ms) = self.fixed_dt_ms {
            value("--fixed-dt-ms", ms.to_string());
        }
        match self.camera {
            Some(CameraOverride::ThreeD {
                eye,
                target,
                fov_deg,
            }) => value(
                "--camera-3d",
                format!(
                    "{},{},{}:{},{},{}:{fov_deg}",
                    eye.x, eye.y, eye.z, target.x, target.y, target.z
                ),
            ),
            Some(CameraOverride::TwoD { center, zoom }) => {
                value("--camera-2d", format!("{},{}:{zoom}", center.x, center.y))
            }
            None => {}
        }
        if compare.is_some() {
            value(
                "--channel-tolerance",
                self.budget.channel_tolerance.to_string(),
            );
            if let Some(limit) = self.budget.max_channel_diff {
                value("--max-channel-diff", limit.to_string());
            }
            if let Some(limit) = self.budget.max_mean_abs_error {
                value("--max-mean-abs-error", limit.to_string());
            }
            if let Some(limit) = self.budget.max_outlier_ratio {
                value("--max-outlier-ratio", limit.to_string());
            }
        }
        if let Some(path) = compare {
            arguments.extend(["--compare".into(), path.as_os_str().to_owned()]);
        }
        if self.default_light {
            arguments.push("--default-light".into());
        }
    }
}

pub fn viewport_height(height: u32, zoom: f32) -> Result<f32, String> {
    let viewport = height as f32 / zoom;
    if viewport.is_finite() && viewport > 0.0 {
        Ok(viewport)
    } else {
        Err("--camera-2d zoom must produce a finite positive viewport height".into())
    }
}

fn number_in<T: std::str::FromStr + PartialOrd + std::fmt::Display>(
    flag: &str,
    input: &str,
    min: T,
    max: T,
) -> Result<T, String> {
    let bounds = min..=max;
    input
        .parse()
        .ok()
        .filter(|number| bounds.contains(number))
        .ok_or_else(|| {
            format!(
                "{flag} requires a number in {}..={}",
                bounds.start(),
                bounds.end()
            )
        })
}

fn coordinates<const COUNT: usize>(input: &str) -> Option<[f32; COUNT]> {
    let mut result = [0.0; COUNT];
    let mut fields = input.split(',');
    for output in &mut result {
        *output = fields
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())?;
    }
    fields.next().is_none().then_some(result)
}

fn camera_2d(value: &str) -> Result<CameraOverride, String> {
    let (center, zoom) = value.split_once(':').unwrap_or((value, "1"));
    let center = coordinates(center).ok_or("--camera-2d requires finite x,y coordinates")?;
    let zoom = zoom
        .parse::<f32>()
        .ok()
        .filter(|zoom| zoom.is_finite() && *zoom > 0.0)
        .ok_or("--camera-2d zoom must be finite and positive")?;
    Ok(CameraOverride::TwoD {
        center: Vec2::from_array(center),
        zoom,
    })
}

fn camera_3d(value: &str) -> Result<CameraOverride, String> {
    let (eye, aim) = value
        .split_once(':')
        .ok_or("--camera-3d requires eye:target[:fov_deg]")?;
    let (aim, fov) = aim.split_once(':').unwrap_or((aim, "60"));
    let eye = Vec3::from_array(
        coordinates(eye).ok_or("--camera-3d eye requires finite x,y,z coordinates")?,
    );
    let target = Vec3::from_array(
        coordinates(aim).ok_or("--camera-3d target requires finite x,y,z coordinates")?,
    );
    if eye == target {
        return Err("--camera-3d eye and target must be different".into());
    }
    let fov_deg = number_in::<f32>("--camera-3d fov_deg", fov, 1.0, 170.0)?;
    Ok(CameraOverride::ThreeD {
        eye,
        target,
        fov_deg,
    })
}
