//! The headless capture contract shared by the command dispatcher and its GPU helper.

mod diff;
mod output;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_core::{EntityUuid, Vec2, Vec3};

pub use diff::{VisualDiffReport, VisualTolerance};
pub use output::{open_regular, validate_png_output};

pub const DEFAULT_CHANNEL_TOLERANCE: u8 = 2;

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

#[derive(Clone, Debug)]
pub enum CameraTarget {
    Uuid(EntityUuid),
    Name(String),
    Override(CameraOverride),
}

impl CameraTarget {
    /// The normalized UTF-8 selector forwarded to the helper and returned in evidence.
    pub fn argument(&self) -> String {
        match self {
            Self::Uuid(id) => id.to_string(),
            Self::Name(name) => format!("name:{name}"),
            Self::Override(camera) => {
                let (dimension, spec) = camera_override_argument(*camera);
                format!("{dimension}:{spec}")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Aov {
    Depth,
    Normal,
    EntityId,
}

impl Aov {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Depth => "3d.depth",
            Self::Normal => "3d.normal",
            Self::EntityId => "entity_id",
        }
    }

    const fn suffix(self) -> &'static str {
        match self {
            Self::Depth => "depth",
            Self::Normal => "normal",
            Self::EntityId => "entity-id",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VisualProbe {
    Zfight,
    MissingMat,
    LumaHist,
}

impl VisualProbe {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zfight => "zfight",
            Self::MissingMat => "missing_mat",
            Self::LumaHist => "luma_hist",
        }
    }
}

#[derive(Debug)]
pub struct CaptureOutputPlan {
    pub views: Vec<CaptureViewOutput>,
}

#[derive(Debug)]
pub struct CaptureViewOutput {
    pub out: PathBuf,
    pub aovs: BTreeMap<Aov, PathBuf>,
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
    pub camera: Option<CameraOverride>,
    pub cameras: Vec<CameraTarget>,
    pub aovs: BTreeSet<Aov>,
    pub probes: BTreeSet<VisualProbe>,
    pub default_light: bool,
    pub require_gi: bool,
    pub strict: bool,
    pub conversion: ColorConversion,
    pub backend: Backend,
    pub compare: Option<PathBuf>,
    pub budget: Budget,
    fixed_dt: Option<(f64, u64)>,
    explicit_channel_tolerance: bool,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            steps: 1,
            frames: 1,
            camera: None,
            cameras: Vec::new(),
            aovs: BTreeSet::new(),
            probes: BTreeSet::new(),
            default_light: false,
            require_gi: false,
            strict: false,
            conversion: ColorConversion::Straight,
            backend: Backend::Auto,
            compare: None,
            budget: Budget {
                channel_tolerance: DEFAULT_CHANNEL_TOLERANCE,
                max_channel_diff: None,
                max_mean_abs_error: None,
                max_outlier_ratio: None,
            },
            fixed_dt: None,
            explicit_channel_tolerance: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidCaptureDuration;

impl std::fmt::Display for InvalidCaptureDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture step must be a finite, positive duration representable in nanoseconds")
    }
}

impl std::error::Error for InvalidCaptureDuration {}

/// Invalid request fields, including values supplied directly by an IPC client.
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureValidationError {
    Bounds(&'static str),
    Timeout,
    Output,
    Budget,
    Camera(String),
    Comparison(&'static str),
}

impl std::fmt::Display for CaptureValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bounds(message) | Self::Comparison(message) => f.write_str(message),
            Self::Timeout => f.write_str("timeout must be between 1ms and 1h"),
            Self::Output => f.write_str("capture output must have a .png extension"),
            Self::Budget => f.write_str("--budget cannot be combined with PNG output, comparisons, AOVs, GI requirements or visual probes"),
            Self::Camera(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for CaptureValidationError {}

impl CaptureSettings {
    pub const MAX_CAMERAS: usize = 16;
    pub const DEFAULT_FIXED_DT_NS: u64 = 16_666_667;

    pub fn set_fixed_dt_ms(&mut self, ms: f64) -> Result<(), InvalidCaptureDuration> {
        let duration =
            Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| InvalidCaptureDuration)?;
        let nanos = u64::try_from(duration.as_nanos()).map_err(|_| InvalidCaptureDuration)?;
        if nanos == 0 {
            return Err(InvalidCaptureDuration);
        }
        self.fixed_dt = Some((ms, nanos));
        Ok(())
    }

    pub fn fixed_dt_ns(&self) -> u64 {
        self.fixed_dt
            .map_or(Self::DEFAULT_FIXED_DT_NS, |(_, nanos)| nanos)
    }

    pub fn is_repeatable(flag: &str) -> bool {
        matches!(flag, "--camera" | "--aov" | "--probe")
    }

    pub fn view_count(&self) -> usize {
        self.cameras.len().max(1)
    }

    /// Validates every generated output against the same protected paths as the primary PNG.
    pub fn output_plan(&self, out: &Path, protected: &[&Path]) -> io::Result<CaptureOutputPlan> {
        self.validate_request(None, Some(out), false)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let primary = validate_png_output(out, protected)?;
        let mut views = Vec::with_capacity(self.view_count());
        for index in 0..self.view_count() {
            let out = if index == 0 {
                primary.clone()
            } else {
                validate_png_output(
                    &suffix_png(&primary, &format!("view-{}", index + 1)),
                    protected,
                )?
            };
            let aovs = self
                .aovs
                .iter()
                .map(|&aov| {
                    let path = validate_png_output(&suffix_png(&out, aov.suffix()), protected)?;
                    Ok((aov, path))
                })
                .collect::<io::Result<_>>()?;
            views.push(CaptureViewOutput { out, aovs });
        }
        Ok(CaptureOutputPlan { views })
    }

    pub fn parse_option(
        &mut self,
        flag: &str,
        arguments: &mut impl Iterator<Item = OsString>,
    ) -> Result<(), String> {
        match flag {
            "--strict" => {
                self.strict = true;
                return Ok(());
            }
            "--default-light" => {
                self.default_light = true;
                return Ok(());
            }
            "--require-gi" => {
                self.require_gi = true;
                return Ok(());
            }
            "--width"
            | "--height"
            | "--steps"
            | "--frames"
            | "--fixed-dt-ms"
            | "--camera"
            | "--camera-2d"
            | "--camera-3d"
            | "--aov"
            | "--probe"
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
            "--width" => self.width = value.parse().map_err(|_| invalid())?,
            "--height" => self.height = value.parse().map_err(|_| invalid())?,
            "--steps" => self.steps = value.parse().map_err(|_| invalid())?,
            "--frames" => self.frames = value.parse().map_err(|_| invalid())?,
            "--fixed-dt-ms" => self
                .set_fixed_dt_ms(value.parse().map_err(|_| invalid())?)
                .map_err(|error| error.to_string())?,
            "--camera" => {
                if self.cameras.len() >= Self::MAX_CAMERAS {
                    return Err(format!(
                        "at most {} cameras can be captured",
                        Self::MAX_CAMERAS
                    ));
                }
                self.cameras.push(parse_camera_target(value)?);
            }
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
            "--aov" => {
                let aov = match value {
                    "3d.depth" => Aov::Depth,
                    "3d.normal" => Aov::Normal,
                    "entity_id" => Aov::EntityId,
                    _ => return Err(invalid()),
                };
                self.aovs.insert(aov);
            }
            "--probe" => {
                let probe = match value {
                    "zfight" => VisualProbe::Zfight,
                    "missing_mat" => VisualProbe::MissingMat,
                    "luma_hist" => VisualProbe::LumaHist,
                    _ => return Err(invalid()),
                };
                self.probes.insert(probe);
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
                self.budget.max_mean_abs_error = Some(value.parse().map_err(|_| invalid())?)
            }
            "--max-outlier-ratio" => {
                self.budget.max_outlier_ratio = Some(value.parse().map_err(|_| invalid())?)
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_request(None, None, false)
            .map_err(|error| error.to_string())
    }

    /// Validate the settings and any enclosing request fields before opening files or starting a helper.
    /// The supervisor owns the timeout. Filesystem alias checks remain in `output_plan`.
    pub fn validate_request(
        &self,
        timeout: Option<Duration>,
        out: Option<&Path>,
        budget: bool,
    ) -> Result<(), CaptureValidationError> {
        use CaptureValidationError as Error;
        for (valid, message) in [
            (
                (1..=4096).contains(&self.width),
                "--width requires a number in 1..=4096",
            ),
            (
                (1..=4096).contains(&self.height),
                "--height requires a number in 1..=4096",
            ),
            (
                self.steps <= 10_000,
                "--steps requires a number in 0..=10000",
            ),
            (
                (1..=120).contains(&self.frames),
                "--frames requires a number in 1..=120",
            ),
            (
                self.fixed_dt
                    .is_none_or(|(ms, _)| (0.1..=1000.0).contains(&ms)),
                "--fixed-dt-ms requires a number in 0.1..=1000",
            ),
            (
                self.budget
                    .max_mean_abs_error
                    .is_none_or(|v| (0.0..=255.0).contains(&v)),
                "--max-mean-abs-error requires a number in 0..=255",
            ),
            (
                self.budget
                    .max_outlier_ratio
                    .is_none_or(|v| (0.0..=1.0).contains(&v)),
                "--max-outlier-ratio requires a number in 0..=1",
            ),
            (
                self.view_count() <= Self::MAX_CAMERAS,
                "at most 16 cameras can be captured",
            ),
        ] {
            if !valid {
                return Err(Error::Bounds(message));
            }
        }
        if timeout
            .is_some_and(|v| !(Duration::from_millis(1)..=Duration::from_secs(3600)).contains(&v))
        {
            return Err(Error::Timeout);
        }
        if budget
            && (out.is_some()
                || self.require_gi
                || self.compare.is_some()
                || !self.aovs.is_empty()
                || !self.probes.is_empty())
        {
            return Err(Error::Budget);
        }
        if out.is_some_and(|path| !output::is_png_path(path)) {
            return Err(Error::Output);
        }

        if self.camera.is_some() && !self.cameras.is_empty() {
            return Err(Error::Camera(
                "use --camera or a single --camera-2d / --camera-3d override".into(),
            ));
        }
        if let Some(camera) = self.camera {
            validate_camera_override(camera, Some(self.height)).map_err(Error::Camera)?;
        }
        for target in &self.cameras {
            match target {
                CameraTarget::Override(camera) => {
                    validate_camera_override(*camera, Some(self.height)).map_err(Error::Camera)?
                }
                CameraTarget::Name(name) => validate_camera_name(name).map_err(Error::Camera)?,
                CameraTarget::Uuid(_) => {}
            }
        }
        if self.compare.is_some() && !self.budget.has_limit() {
            return Err(Error::Comparison(
                "--compare requires an explicit --max-channel-diff, --max-mean-abs-error, or --max-outlier-ratio",
            ));
        }
        if self.compare.is_none()
            && (self.budget.has_limit()
                || self.explicit_channel_tolerance
                || self.budget.channel_tolerance != DEFAULT_CHANNEL_TOLERANCE)
        {
            return Err(Error::Comparison(
                "comparison tolerances require --compare <ref.png>",
            ));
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
        if let Some((ms, _)) = self.fixed_dt {
            value("--fixed-dt-ms", ms.to_string());
        }
        if let Some(camera) = self.camera {
            let (dimension, spec) = camera_override_argument(camera);
            value(&format!("--camera-{dimension}"), spec);
        }
        for camera in &self.cameras {
            value("--camera", camera.argument());
        }
        for aov in &self.aovs {
            value("--aov", aov.name().into());
        }
        for probe in &self.probes {
            value("--probe", probe.name().into());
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
        if self.strict {
            arguments.push("--strict".into());
        }
        if self.default_light {
            arguments.push("--default-light".into());
        }
        if self.require_gi {
            arguments.push("--require-gi".into());
        }
    }
}

fn suffix_png(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    name.push(".png");
    path.with_file_name(name)
}

fn parse_camera_target(value: &str) -> Result<CameraTarget, String> {
    if let Some(spec) = value.strip_prefix("2d:") {
        return camera_2d(spec).map(CameraTarget::Override);
    }
    if let Some(spec) = value.strip_prefix("3d:") {
        return camera_3d(spec).map(CameraTarget::Override);
    }
    if let Some(name) = value.strip_prefix("name:") {
        validate_camera_name(name)?;
        return Ok(CameraTarget::Name(name.into()));
    }
    validate_camera_name(value)?;
    Ok(value
        .parse()
        .map_or_else(|_| CameraTarget::Name(value.into()), CameraTarget::Uuid))
}

fn validate_camera_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("--camera name must not be empty".into());
    }
    Ok(())
}

// During option parsing the final viewport height may not yet be known.
fn validate_camera_override(camera: CameraOverride, height: Option<u32>) -> Result<(), String> {
    match camera {
        CameraOverride::TwoD { center, zoom } => {
            if !center.is_finite() {
                return Err("--camera-2d requires finite x,y coordinates".into());
            }
            if !zoom.is_finite() || zoom <= 0.0 {
                return Err("--camera-2d zoom must be finite and positive".into());
            }
            if let Some(height) = height {
                viewport_height(height, zoom)?;
            }
        }
        CameraOverride::ThreeD {
            eye,
            target,
            fov_deg,
        } => {
            if !eye.is_finite() || !target.is_finite() {
                return Err("--camera-3d requires finite eye and target coordinates".into());
            }
            if eye == target {
                return Err("--camera-3d eye and target must be different".into());
            }
            if !(1.0..=170.0).contains(&fov_deg) {
                return Err("--camera-3d fov_deg requires a number in 1..=170".into());
            }
        }
    }
    Ok(())
}

fn camera_override_argument(camera: CameraOverride) -> (&'static str, String) {
    match camera {
        CameraOverride::ThreeD {
            eye,
            target,
            fov_deg,
        } => (
            "3d",
            format!(
                "{},{},{}:{},{},{}:{fov_deg}",
                eye.x, eye.y, eye.z, target.x, target.y, target.z
            ),
        ),
        CameraOverride::TwoD { center, zoom } => {
            ("2d", format!("{},{}:{zoom}", center.x, center.y))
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
    let camera = CameraOverride::TwoD {
        center: Vec2::from_array(center),
        zoom: zoom
            .parse()
            .map_err(|_| "--camera-2d zoom must be finite and positive")?,
    };
    validate_camera_override(camera, None)?;
    Ok(camera)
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
    let camera = CameraOverride::ThreeD {
        eye,
        target,
        fov_deg: fov
            .parse()
            .map_err(|_| "--camera-3d fov_deg requires a number in 1..=170")?,
    };
    validate_camera_override(camera, None)?;
    Ok(camera)
}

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

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureEvidence {
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub scene_id: nara_core::AssetId,
    pub scene_path: String,
    pub archive_blake3: String,
    pub width: u32,
    pub height: u32,
    pub steps: u64,
    pub frames: u32,
    pub fixed_dt_ns: u64,
    pub color_conversion: String,
    pub default_light_applied: bool,
    pub adapter: CaptureAdapter,
    pub skipped_components: Vec<CaptureSkippedComponent>,
    pub frame_metrics: Vec<CaptureFrameMetrics>,
    #[serde(flatten)]
    pub primary: CaptureImageEvidence,
    /// Stable entity IDs shared by every entity-ID raster in this capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub som_mapping: Vec<CaptureSomMapping>,
    pub views: Vec<CaptureViewEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_atlas: Option<CaptureLightAtlasEvidence>,
}

impl std::ops::Deref for CaptureEvidence {
    type Target = CaptureImageEvidence;

    fn deref(&self) -> &Self::Target {
        &self.primary
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureImageEvidence {
    pub out: String,
    pub image_blake3: String,
    pub camera: CaptureCamera,
    pub pixel_summary: CapturePixelSummary,
    pub comparison: Option<CaptureComparison>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureViewEvidence {
    /// Starts at one and follows the order of the camera selectors.
    pub index: u32,
    pub selector: Option<String>,
    #[serde(flatten)]
    pub image: CaptureImageEvidence,
    /// Draw commands in the final submitted frame for this image target.
    pub draw_calls: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub aovs: std::collections::BTreeMap<String, CaptureAovEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub som: Option<CaptureSomCoverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub som_index: Vec<CaptureSomIndexEntry>,
    #[serde(default, skip_serializing_if = "CaptureProbes::is_empty")]
    pub probes: CaptureProbes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gi_status: Option<CaptureGiStatus>,
}

/// GI effects recorded for the captured view and any degradation codes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureGiStatus {
    pub ssil: bool,
    pub sscs: bool,
    pub ddgi: bool,
    pub ambient_cubes: usize,
    pub issues: Vec<String>,
}

/// Shared light atlas admission for the captured submission.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLightAtlasEvidence {
    pub lightmap: Option<bool>,
    pub admitted_sources: usize,
    pub resident_bytes: u64,
    pub dropped: CaptureLightAtlasDrops,
    /// Helpers that report resolution failures include the number of affected visible meshes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_lightmaps: Option<usize>,
}

fn usize_is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLightAtlasDrops {
    pub missing_baked_irradiance: usize,
    pub omit_baked_contribution: usize,
    pub unmodulated_light: usize,
    #[serde(default, skip_serializing_if = "usize_is_zero")]
    pub omit_decal_texture: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureFrameMetrics {
    pub frame_index: u64,
    /// Wall time to prepare, encode, submit, and finish this frame on the GPU.
    /// This includes graph-encoded copies. ECS updates, CPU readback, and PNG writes run outside it.
    pub render_ns: u64,
    pub draw_calls: u64,
    pub view_draw_calls: Vec<u64>,
    pub world_instances: u64,
    pub graph_passes: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCamera {
    pub source: CaptureCameraSource,
    pub entity_id: Option<String>,
    pub order: i32,
    pub viewport: CaptureViewport,
    #[serde(flatten)]
    pub pose: CaptureCameraPose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureCameraSource {
    Authored,
    Override,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", tag = "dimension")]
pub enum CaptureCameraPose {
    #[serde(rename = "2d")]
    TwoD {
        center: [f32; 2],
        zoom: f32,
        viewport_height: f32,
        world_from_camera: [f32; 6],
        world_to_clip: [f32; 9],
    },
    #[serde(rename = "3d")]
    ThreeD {
        eye: [f32; 3],
        target: [f32; 3],
        forward: [f32; 3],
        world_from_camera: [f32; 16],
        world_to_clip: [f32; 16],
        clip_from_camera: [f32; 16],
        projection: CaptureProjection,
        aspect_ratio: f32,
        msaa: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", tag = "kind", rename_all = "snake_case")]
pub enum CaptureProjection {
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

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureAdapter {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub driver: String,
    pub driver_info: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CapturePixelSummary {
    pub non_black_pixels: u64,
    pub non_transparent_pixels: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureComparison {
    pub reference: String,
    pub passed: bool,
    pub max_channel_diff: u8,
    pub mean_abs_error: f64,
    pub outlier_ratio: f64,
    pub outlier_pixels: u64,
    pub channel_tolerance: u8,
    pub exceeded_budgets: Vec<String>,
    pub budgets: CaptureComparisonBudgets,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureComparisonBudgets {
    pub max_channel_diff: Option<u8>,
    pub max_mean_abs_error: Option<f64>,
    pub max_outlier_ratio: Option<f64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSkippedComponent {
    pub type_hash: String,
    pub row_count: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(
    crate = "serde",
    tag = "status",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CaptureAovEvidence {
    Ready {
        out: String,
        image_blake3: String,
        encoding: CaptureAovEncoding,
        #[serde(skip_serializing_if = "Option::is_none")]
        depth: Option<CaptureDepthSummary>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureAovEncoding {
    ReverseZUnorm16,
    ViewNormalRgbAlpha,
    EntityIdLeRgba8,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDepthSummary {
    pub valid_pixels: u64,
    pub background_pixels: u64,
    pub min: Option<f32>,
    pub max: Option<f32>,
    pub mean: Option<f64>,
    /// Fingerprint of the full reverse-Z raster as little-endian f32 values.
    pub raw_blake3: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomCoverage {
    pub raster: String,
    pub unmapped_meshes: u64,
    /// Mesh candidates outside the exact raster's coverage, including alpha masks.
    pub approximate_meshes: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomMapping {
    pub id: u32,
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub entity_uuid: nara_core::EntityUuid,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomIndexEntry {
    pub id: u32,
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub entity_uuid: nara_core::EntityUuid,
    pub visible_pixels: u64,
    /// Pixel coordinates from the top-left of the image, then inclusive width and height.
    pub bbox: [u32; 4],
    /// Mean of visible pixel centers, in image pixels.
    pub centroid: [f64; 2],
    /// Fraction of the entire image covered by the entity.
    pub coverage_ratio: f64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureProbes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zfight: Option<CaptureZfightProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_mat: Option<CaptureMissingMatProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub luma_hist: Option<CaptureLumaHistogram>,
}

impl CaptureProbes {
    pub const fn is_empty(&self) -> bool {
        self.zfight.is_none() && self.missing_mat.is_none() && self.luma_hist.is_none()
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureZfightProbe {
    pub geometry: Option<CaptureCoplanarProbe>,
    pub depth: Option<CaptureDepthEdges>,
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCoplanarProbe {
    pub checked_pairs: u64,
    pub skipped_meshes: u64,
    pub truncated: bool,
    pub candidates: Vec<CaptureCoplanarPair>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCoplanarPair {
    pub entities: [Option<String>; 2],
    pub triangles: [u32; 2],
    pub plane_separation_meters: f32,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDepthEdges {
    pub camera_samples: u32,
    pub tested_pixels: u64,
    pub discontinuity_pixels: u64,
    pub alternating_depth_pixels: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureMissingMatProbe {
    pub checked_meshes: u64,
    pub unassigned_meshes: u64,
    pub missing_resource_meshes: u64,
    pub invalid_resource_meshes: u64,
    /// Meshes whose requested custom material failed pipeline validation for this view.
    pub rejected_pipeline_meshes: u64,
    pub unresolved_meshes: u64,
    pub truncated: bool,
    pub findings: Vec<CaptureMissingMaterial>,
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureMissingMaterial {
    pub entity_uuid: Option<String>,
    pub reason: CaptureMissingMaterialReason,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureMissingMaterialReason {
    Unassigned,
    MissingResource,
    InvalidResource,
    PipelineRejected,
    OtherRejection,
    LodUnobserved,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLumaHistogram {
    pub bins: [u64; 16],
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub clipped_white_ratio: f64,
    pub crushed_black_ratio: f64,
}

fn serialize_capture_uuid<T: std::fmt::Display, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn deserialize_capture_uuid<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    D: serde::Deserializer<'de>,
{
    <String as serde::Deserialize>::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn camera_selector_limit_round_trip_and_exclusive_overrides() {
        let mut settings = CaptureSettings::default();
        let add = |settings: &mut CaptureSettings, flag: &str, value: &str| {
            settings.parse_option(flag, &mut [OsString::from(value)].into_iter())
        };
        for selector in [
            "name:Main",
            "0513a100-1111-7000-8000-000000000006",
            "2d:1,2:3",
            "3d:0,1,4:0,0,0:55",
        ] {
            add(&mut settings, "--camera", selector).unwrap();
        }
        assert!(matches!(settings.cameras[1], CameraTarget::Uuid(_)));
        for i in 4..16 {
            add(&mut settings, "--camera", &format!("Cam{i}")).unwrap();
        }
        assert!(settings.validate().is_ok());
        assert!(add(&mut settings, "--camera", "extra").is_err());
        assert_eq!(settings.view_count(), 16);
        for target in &settings.cameras {
            let arg = target.argument();
            assert_eq!(parse_camera_target(&arg).unwrap().argument(), arg);
        }
        for (flag, spec) in [("--camera-2d", "0,0"), ("--camera-3d", "0,1,4:0,0,0")] {
            let mut single = CaptureSettings::default();
            add(&mut single, flag, spec).unwrap();
            assert!(add(&mut single, flag, spec).is_err());
            add(&mut single, "--camera", "Main").unwrap();
            assert!(single.validate().is_err());
        }
    }

    #[test]
    fn invalid_cameras_are_rejected_for_single_and_multi_view_requests() {
        for camera in [
            CameraOverride::TwoD {
                center: Vec2::NAN,
                zoom: 1.0,
            },
            CameraOverride::TwoD {
                center: Vec2::ZERO,
                zoom: -1.0,
            },
            CameraOverride::TwoD {
                center: Vec2::ZERO,
                zoom: f32::from_bits(1),
            },
            CameraOverride::ThreeD {
                eye: Vec3::ZERO,
                target: Vec3::ZERO,
                fov_deg: 60.0,
            },
            CameraOverride::ThreeD {
                eye: Vec3::NAN,
                target: Vec3::ZERO,
                fov_deg: 60.0,
            },
            CameraOverride::ThreeD {
                eye: Vec3::X,
                target: Vec3::ZERO,
                fov_deg: 171.0,
            },
        ] {
            let mut settings = CaptureSettings {
                camera: Some(camera),
                ..Default::default()
            };
            assert!(matches!(
                settings.validate_request(None, None, false),
                Err(CaptureValidationError::Camera(_))
            ));
            settings.camera = None;
            settings.cameras.push(CameraTarget::Override(camera));
            assert!(settings.validate().is_err());
        }
        for selector in [" ", "name:  ", "3d:0,0,0:0,0,0", "2d:1,2:0"] {
            assert!(parse_camera_target(selector).is_err());
        }
        let settings = CaptureSettings {
            cameras: vec![CameraTarget::Name("  ".into())],
            ..Default::default()
        };
        assert!(settings.validate().is_err());
    }

    #[test]
    fn channel_tolerance_requires_a_reference_even_without_cli_flags() {
        let mut settings = CaptureSettings::default();
        assert!(settings.validate().is_ok());
        settings.budget.channel_tolerance = 3;
        assert!(matches!(
            settings.validate_request(None, None, false),
            Err(CaptureValidationError::Comparison(_))
        ));
        settings
            .parse_option(
                "--channel-tolerance",
                &mut [OsString::from("2")].into_iter(),
            )
            .unwrap();
        assert_eq!(settings.budget.channel_tolerance, DEFAULT_CHANNEL_TOLERANCE);
        assert!(settings.validate().is_err());
    }

    #[test]
    fn typed_capture_bounds_cover_programmatic_requests() {
        let mut settings = CaptureSettings::default();
        assert_eq!(
            settings.validate_request(Some(Duration::ZERO), None, false),
            Err(CaptureValidationError::Timeout)
        );
        assert_eq!(
            settings.validate_request(None, Some(Path::new("bad.jpg")), false),
            Err(CaptureValidationError::Output)
        );
        settings.frames = 121;
        assert!(settings.validate().is_err());
        settings.frames = 120;
        settings.compare = Some("ref.png".into());
        settings.budget.max_mean_abs_error = Some(f64::NAN);
        assert!(settings.validate().is_err());
        settings.budget.max_mean_abs_error = Some(0.5);
        assert!(settings.validate().is_ok());
        assert_eq!(
            settings.validate_request(None, None, true),
            Err(CaptureValidationError::Budget)
        );
    }

    #[test]
    fn fixed_step_rejects_invalid_and_unrepresentable_durations() {
        let mut settings = CaptureSettings::default();
        settings.set_fixed_dt_ms(7.5).unwrap();
        for invalid in [f64::NAN, f64::INFINITY, -0.1, 0.0, 1e14, f64::MAX] {
            assert_eq!(
                settings.set_fixed_dt_ms(invalid),
                Err(InvalidCaptureDuration)
            );
            assert_eq!(settings.fixed_dt_ns(), 7_500_000);
        }
    }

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
