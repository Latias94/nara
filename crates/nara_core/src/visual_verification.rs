//! The headless capture contract shared by the command dispatcher and its GPU helper.

mod output;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{EntityUuid, Vec2, Vec3};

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
    pub fixed_dt_ms: Option<f64>,
    pub camera: Option<CameraOverride>,
    pub cameras: Vec<CameraTarget>,
    pub aovs: BTreeSet<Aov>,
    pub probes: BTreeSet<VisualProbe>,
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
            cameras: Vec::new(),
            aovs: BTreeSet::new(),
            probes: BTreeSet::new(),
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
    pub const MAX_CAMERAS: usize = 16;
    pub const DEFAULT_FIXED_DT_NS: u64 = 16_666_667;

    pub fn fixed_dt_ns(&self) -> u64 {
        self.fixed_dt_ms.map_or(Self::DEFAULT_FIXED_DT_NS, |ms| {
            Duration::from_secs_f64(ms / 1000.0).as_nanos() as u64
        })
    }

    pub fn is_repeatable(flag: &str) -> bool {
        matches!(flag, "--camera" | "--aov" | "--probe")
    }

    pub fn view_count(&self) -> usize {
        self.cameras.len().max(1)
    }

    /// Validates every generated output against the same protected paths as the primary PNG.
    pub fn output_plan(&self, out: &Path, protected: &[&Path]) -> io::Result<CaptureOutputPlan> {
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
            "--width" => self.width = number_in(flag, value, 1, 4096)?,
            "--height" => self.height = number_in(flag, value, 1, 4096)?,
            "--steps" => self.steps = number_in(flag, value, 0, 10_000)?,
            "--frames" => self.frames = number_in(flag, value, 1, 120)?,
            "--fixed-dt-ms" => self.fixed_dt_ms = Some(number_in(flag, value, 0.1, 1000.0)?),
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
        if self.camera.is_some() && !self.cameras.is_empty() {
            return Err("use --camera or a single --camera-2d / --camera-3d override".into());
        }
        for camera in self
            .camera
            .into_iter()
            .chain(self.cameras.iter().filter_map(|target| match target {
                CameraTarget::Override(camera) => Some(*camera),
                _ => None,
            }))
        {
            if let CameraOverride::TwoD { zoom, .. } = camera {
                viewport_height(self.height, zoom)?;
            }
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
        if self.default_light {
            arguments.push("--default-light".into());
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
        if name.is_empty() {
            return Err("--camera name must not be empty".into());
        }
        return Ok(CameraTarget::Name(name.into()));
    }
    Ok(value
        .parse()
        .map_or_else(|_| CameraTarget::Name(value.into()), CameraTarget::Uuid))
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

/// Defines the report wire types for consumers that already have Serde in scope.
/// The standalone GPU helper reaches Serde through the cooked-scene feature graph.
#[doc(hidden)]
#[macro_export]
macro_rules! __nara_capture_report_types {
    () => {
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
            pub scene_id: $crate::AssetId,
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
            pub entity_uuid: $crate::EntityUuid,
        }

        #[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
        #[serde(crate = "serde")]
        pub struct CaptureSomIndexEntry {
            pub id: u32,
            #[serde(
                serialize_with = "serialize_capture_uuid",
                deserialize_with = "deserialize_capture_uuid"
            )]
            pub entity_uuid: $crate::EntityUuid,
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
    };
}

#[cfg(feature = "serde")]
mod report {
    crate::__nara_capture_report_types!();
}

#[cfg(feature = "serde")]
pub use report::*;
