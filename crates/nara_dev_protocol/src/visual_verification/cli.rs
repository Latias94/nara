use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_core::{EntityUuid, Vec2, Vec3};

use super::{output, validate_png_output};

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
            let separation = (eye - target).length_squared();
            if !separation.is_finite() || separation <= 1.0e-12 {
                return Err(
                    "--camera-3d eye and target must have finite separation greater than 1e-6"
                        .into(),
                );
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

#[cfg(test)]
mod tests {
    use super::*;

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
        for selector in [
            " ",
            "name:  ",
            "3d:0,0,0:0,0,0",
            "3d:0,0,0:1e-9,0,0",
            "3d:3e38,0,0:-3e38,0,0",
            "2d:1,2:0",
        ] {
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
}
