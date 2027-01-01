//! Code-first project configuration from `nara.toml`.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    num::NonZeroU32,
};

use nara_core::{AssetId, source::AssetSourcePath, vfs::VfsPath};
use nara_reflect::{ComponentSchema, ComponentValueShape, validate_bitmask_registry_name};
use serde::{Deserialize, Deserializer, de::Error as _};

mod capabilities;
pub use capabilities::*;
pub use nara_asset_core::TextureProfile;
mod export;
pub use export::{
    DEFAULT_SEGMENT_MIB, FeatureTags, GpuCoverageBps, ManifestError, ResolvedExportProfile,
    SegmentLimitMib,
};

pub const MANIFEST_BYTE_LIMIT: u64 = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ManifestReadError {
    #[error(transparent)]
    Read(#[from] io::Error),
    #[error("{source}")]
    Parse {
        line_column: Option<(usize, usize)>,
        #[source]
        source: Box<toml::de::Error>,
    },
}

/// Reads bounded project configuration and locates TOML errors in the original text.
pub fn read_toml<T: serde::de::DeserializeOwned>(
    reader: impl Read,
) -> Result<T, ManifestReadError> {
    let bytes = nara_core::vfs::read_stream_bounded(reader, MANIFEST_BYTE_LIMIT as usize)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    toml::from_str(text).map_err(|source: toml::de::Error| {
        let line_column = source.span().and_then(|span| {
            let prefix = text.get(..span.start)?;
            let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next()?.chars().count() + 1;
            Some((line, column))
        });
        ManifestReadError::Parse {
            line_column,
            source: Box::new(source),
        }
    })
}

impl BudgetLimits {
    pub fn validate(&self) -> Result<(), ManifestError> {
        for (name, limit) in [
            ("max_vram_mb", self.max_vram_mb),
            ("max_frame_p95_ms", self.max_frame_p95_ms),
            ("max_frame_ms", self.max_frame_ms),
        ] {
            if limit.is_some_and(|v| !v.is_finite() || v < 0.) {
                return Err(ManifestError::InvalidBudgetLimit(name));
            }
        }
        validate_drs_scale(self.health.and_then(|h| h.min_drs_scale_bps))?;
        self.min_gpu_coverage_bps
            .map(GpuCoverageBps::try_from)
            .transpose()?;
        Ok(())
    }

    /// Reject invalid input even when a later layer would mask it.
    pub fn try_override_with(&self, overrides: &Self) -> Result<Self, ManifestError> {
        self.validate()?;
        overrides.validate()?;
        Ok(self.override_with(overrides))
    }

    /// Merge without validation so workflow callers can diagnose the effective limits.
    pub fn override_with(&self, overrides: &Self) -> Self {
        Self {
            health: match (self.health, overrides.health) {
                (Some(base), Some(other)) => Some(base.merge(other)),
                (a, b) => a.or(b),
            },
            max_vram_mb: overrides.max_vram_mb.or(self.max_vram_mb),
            max_steady_gpu_allocs: overrides
                .max_steady_gpu_allocs
                .or(self.max_steady_gpu_allocs),
            max_hitches: overrides.max_hitches.or(self.max_hitches),
            hitch_limits_ns: overrides.hitch_limits_ns.or(self.hitch_limits_ns),
            min_gpu_coverage_bps: overrides.min_gpu_coverage_bps.or(self.min_gpu_coverage_bps),
            max_frame_p95_ms: overrides.max_frame_p95_ms.or(self.max_frame_p95_ms),
            max_entities: overrides.max_entities.or(self.max_entities),
            max_resident_assets: overrides.max_resident_assets.or(self.max_resident_assets),
            max_assets: overrides.max_assets.or(self.max_assets),
            max_source_bytes: overrides.max_source_bytes.or(self.max_source_bytes),
            max_archive_bytes: overrides.max_archive_bytes.or(self.max_archive_bytes),
            max_cooked_products: overrides.max_cooked_products.or(self.max_cooked_products),
            max_draw_calls: overrides.max_draw_calls.or(self.max_draw_calls),
            max_frame_ms: overrides.max_frame_ms.or(self.max_frame_ms),
            baseline_draw_calls: overrides.baseline_draw_calls.or(self.baseline_draw_calls),
        }
    }
}

/// The tooling metadata in `nara.toml`. Game settings are configured in Rust.
#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest<A = DeliveryAsset> {
    pub project: ProjectInfo,
    #[serde(default)]
    pub paths: ProjectPaths,
    pub window: Option<ProjectWindow>,
    #[serde(default)]
    pub editor: ProjectEditor,
    pub delivery: Option<ProjectDelivery<A>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<ProjectVerify>,
    /// Human-readable names for individual bits, keyed by Schema bitmask registry name.
    #[serde(
        default,
        deserialize_with = "bitmask_tables",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub bitmasks: BTreeMap<String, BitmaskLabels>,
    /// Project-wide settings keyed by plugin ID. Each plugin owns its table's schema.
    #[serde(
        default,
        deserialize_with = "plugin_tables",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub plugins: BTreeMap<String, toml::Table>,
}

/// Labels indexed by bit position in ascending order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmaskLabels(BTreeMap<u8, String>);

impl BitmaskLabels {
    pub fn iter(&self) -> impl Iterator<Item = (u8, &str)> {
        self.0.iter().map(|(&bit, label)| (bit, label.as_str()))
    }
}

impl serde::Serialize for BitmaskLabels {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(bit, label)| (bit.to_string(), label)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("bitmask registry {registry:?} labels bit {bit}, outside its schema width of {width} bits")]
pub struct BitmaskLabelError {
    pub registry: String,
    pub bit: u8,
    pub width: u8,
}

fn bitmask_tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, BitmaskLabels>, D::Error> {
    let tables = BTreeMap::<String, BTreeMap<String, String>>::deserialize(deserializer)?;
    let mut registries = BTreeMap::new();
    for (registry, labels) in tables {
        validate_bitmask_registry_name(&registry).map_err(|error| {
            D::Error::custom(format!(
                "invalid bitmask registry name {registry:?}: {error}"
            ))
        })?;
        let mut used_labels = BTreeSet::new();
        let mut indexed = BTreeMap::new();
        for (index, label) in labels {
            let bit = index
                .parse::<u8>()
                .ok()
                .filter(|bit| *bit < 64 && bit.to_string() == index)
                .ok_or_else(|| {
                    D::Error::custom(format!(
                        "bitmask {registry:?} index {index:?} must be a decimal bit position in 0..64"
                    ))
                })?;
            if label.trim().is_empty() || label.chars().any(char::is_control) {
                return Err(D::Error::custom(format!(
                    "bitmask {registry:?} index {bit} needs a visible label"
                )));
            }
            if !used_labels.insert(label.trim().to_owned()) {
                return Err(D::Error::custom(format!(
                    "bitmask {registry:?} repeats the label {label:?}"
                )));
            }
            indexed.insert(bit, label);
        }
        registries.insert(registry, BitmaskLabels(indexed));
    }
    Ok(registries)
}

impl ProjectManifest {
    pub fn parse_toml(source: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(source)
    }
}

impl<A> ProjectManifest<A> {
    /// Checks the labels against every use of their registry in an admitted schema catalog.
    pub fn validate_bitmasks(&self, schemas: &[ComponentSchema]) -> Result<(), BitmaskLabelError> {
        if !self.bitmasks.is_empty() {
            for field in schemas.iter().flat_map(ComponentSchema::fields) {
                self.validate_bitmask_shape(field.shape())?;
            }
        }
        Ok(())
    }

    /// Looks up the labels for a field and reports labels outside its declared width.
    pub fn bitmask_labels(
        &self,
        registry: &str,
        width: u8,
    ) -> Result<Option<&BitmaskLabels>, BitmaskLabelError> {
        let labels = self.bitmasks.get(registry);
        if let Some(labels) = labels
            && let Some((&bit, _)) = labels.0.range(width..).next()
        {
            return Err(BitmaskLabelError {
                registry: registry.into(),
                bit,
                width,
            });
        }
        Ok(labels)
    }

    fn validate_bitmask_shape(&self, shape: &ComponentValueShape) -> Result<(), BitmaskLabelError> {
        use ComponentValueShape as Shape;

        match shape {
            Shape::Bitmask {
                bits,
                registry: Some(registry),
            } => {
                self.bitmask_labels(registry, *bits)?;
            }
            Shape::Record { members } => {
                for member in members {
                    self.validate_bitmask_shape(&member.shape)?;
                }
            }
            Shape::Enum { variants } => {
                for payload in variants
                    .iter()
                    .filter_map(|variant| variant.payload.as_ref())
                {
                    self.validate_bitmask_shape(payload)?;
                }
            }
            Shape::List { item }
            | Shape::Set { item }
            | Shape::KeyedList { item, .. }
            | Shape::Map { value: item }
            | Shape::Optional { value: item } => {
                self.validate_bitmask_shape(item)?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInfo {
    #[serde(deserialize_with = "nonempty")]
    pub name: String,
    #[serde(deserialize_with = "nonempty")]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPaths {
    /// Portable path relative to the project directory. Defaults to `assets`.
    #[serde(deserialize_with = "asset_path")]
    pub assets: String,
    /// Project-root ignore rules using the same syntax as `.naraignore`.
    pub ignore: Vec<String>,
}

#[cfg(all(feature = "asset-scan", any(unix, windows)))]
impl From<&ProjectPaths> for nara_asset_authoring::AssetScanOptions {
    fn from(paths: &ProjectPaths) -> Self {
        Self {
            ignore_patterns: paths.ignore.clone(),
        }
    }
}

impl Default for ProjectPaths {
    fn default() -> Self {
        Self {
            assets: "assets".into(),
            ignore: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectWindow {
    #[serde(default, deserialize_with = "optional_nonempty")]
    pub title: Option<String>,
    pub width: Option<NonZeroU32>,
    pub height: Option<NonZeroU32>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectEditor {
    pub play: EditorPlayMode,
}

/// Defaults for opt-in verification gates in `nara.toml`.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectVerify {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetLimits>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthBudget {
    pub max_device_losses: Option<u64>,
    pub max_audio_underruns: Option<u64>,
    pub max_audio_reopen_failures: Option<u64>,
    pub max_io_rejected: Option<u64>,
    pub max_storage_quota_failures: Option<u64>,
    pub max_io_queued: Option<u32>,
    pub max_saturated_frames: Option<u64>,
    #[serde(deserialize_with = "drs_scale")]
    pub min_drs_scale_bps: Option<u16>,
}

fn validate_drs_scale(value: Option<u16>) -> Result<Option<u16>, ManifestError> {
    if value.is_some_and(|n| !(1..=10_000).contains(&n)) {
        return Err(ManifestError::InvalidDrsScale);
    }
    Ok(value)
}

fn drs_scale<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let value = Option::<u16>::deserialize(d)
        .map_err(|_| D::Error::custom(ManifestError::InvalidDrsScale))?;
    validate_drs_scale(value).map_err(D::Error::custom)
}

impl HealthBudget {
    fn merge(self, other: Self) -> Self {
        Self {
            max_device_losses: other.max_device_losses.or(self.max_device_losses),
            max_audio_underruns: other.max_audio_underruns.or(self.max_audio_underruns),
            max_audio_reopen_failures: other
                .max_audio_reopen_failures
                .or(self.max_audio_reopen_failures),
            max_io_rejected: other.max_io_rejected.or(self.max_io_rejected),
            max_storage_quota_failures: other
                .max_storage_quota_failures
                .or(self.max_storage_quota_failures),
            max_io_queued: other.max_io_queued.or(self.max_io_queued),
            max_saturated_frames: other.max_saturated_frames.or(self.max_saturated_frames),
            min_drs_scale_bps: other.min_drs_scale_bps.or(self.min_drs_scale_bps),
        }
    }
}

/// Inclusive `[verify.budget]` limits. The perf suite measures authored scenes,
/// artifacts, and captures; the runtime budget gate measures a running scene.
/// Omitted metrics are unlimited in this configuration layer.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthBudget>,
    /// Total measured VRAM, in units of 1,048,576 bytes.
    #[serde(deserialize_with = "parse_max_vram_mb")]
    pub max_vram_mb: Option<f64>,
    /// Maximum buffers plus textures created in any one measured steady-state frame.
    pub max_steady_gpu_allocs: Option<u64>,
    /// Nearest-rank 95th percentile of measured CPU frame durations, in milliseconds.
    #[serde(deserialize_with = "parse_max_frame_p95_ms")]
    pub max_frame_p95_ms: Option<f64>,
    pub max_hitches: Option<u32>,
    /// CPU excluding fixed simulation, fixed simulation, GPU, and present wait.
    pub hitch_limits_ns: Option<[u64; 4]>,
    #[serde(deserialize_with = "parse_min_gpu_coverage_bps")]
    pub min_gpu_coverage_bps: Option<u16>,
    /// Entity count limit for both expanded authored scenes and runtime snapshots.
    pub max_entities: Option<u64>,
    pub max_resident_assets: Option<u64>,
    /// Number of indexed authoring assets.
    pub max_assets: Option<u64>,
    pub max_source_bytes: Option<u64>,
    pub max_archive_bytes: Option<u64>,
    pub max_cooked_products: Option<u64>,
    pub max_draw_calls: Option<u64>,
    /// Maximum duration of a captured render frame, in milliseconds.
    #[serde(deserialize_with = "parse_max_frame_ms")]
    pub max_frame_ms: Option<f64>,
    /// Reference draw-call count for the perf badge (not a limit).
    pub baseline_draw_calls: Option<u32>,
}

fn parse_max_vram_mb<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let value = Option::deserialize(d)?;
    BudgetLimits {
        max_vram_mb: value,
        ..Default::default()
    }
    .validate()
    .map_err(D::Error::custom)?;
    Ok(value)
}

fn parse_max_frame_p95_ms<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let value = Option::deserialize(d)?;
    BudgetLimits {
        max_frame_p95_ms: value,
        ..Default::default()
    }
    .validate()
    .map_err(D::Error::custom)?;
    Ok(value)
}

fn parse_max_frame_ms<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let value = Option::deserialize(d)?;
    BudgetLimits {
        max_frame_ms: value,
        ..Default::default()
    }
    .validate()
    .map_err(D::Error::custom)?;
    Ok(value)
}

fn parse_min_gpu_coverage_bps<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let value = Option::deserialize(d)?;
    BudgetLimits {
        min_gpu_coverage_bps: value,
        ..Default::default()
    }
    .validate()
    .map_err(D::Error::custom)?;
    Ok(value)
}

/// How the editor launches the project's default game binary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditorPlayMode {
    /// Supervise an ordinary game process with its usual startup.
    #[default]
    External,
    /// Pass `--editor-play PATH` and use the editor's control protocol.
    Snapshot,
}

/// An open target identifier, independent of the set of installed exporters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(try_from = "String")]
pub struct TargetProfileId(String);

fn valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl TargetProfileId {
    pub fn new(value: impl Into<String>) -> Result<Self, &'static str> {
        let value: String = value.into();
        Self::try_from(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TargetProfileId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !valid_slug(&value) {
            return Err("target profile must be a nonempty ASCII slug");
        }
        Ok(Self(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExportPreset {
    pub target: TargetProfileId,
    /// Replaces the base features, even when empty. Binary requirements still apply.
    #[serde(default, deserialize_with = "export_features")]
    pub features: Vec<String>,
    #[serde(default, deserialize_with = "feature_tags")]
    pub feature_tags: Vec<String>,
    /// Texture storage policy shared by Cook and Export.
    pub texture_profile: Option<TextureProfile>,
    #[serde(default, deserialize_with = "audio_profile")]
    pub audio_profile: Option<String>,
    /// Web pack cap in MiB for both uncompressed products and the encoded file.
    #[serde(default, deserialize_with = "segment_limit")]
    pub max_segment_mib: Option<u32>,
}

fn export_features<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let features = Vec::<String>::deserialize(d)?;
    export::validate_features(&features).map_err(D::Error::custom)?;
    Ok(features)
}

fn audio_profile<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let audio = Option::<String>::deserialize(d)?;
    export::validate_audio(audio.as_deref()).map_err(D::Error::custom)?;
    Ok(audio)
}

fn feature_tags<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    FeatureTags::deserialize(d).map(FeatureTags::into_vec)
}

fn segment_limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    Ok(Option::<SegmentLimitMib>::deserialize(d)?.map(SegmentLimitMib::get))
}

/// Stable asset roots and additional Cargo features for standalone export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDelivery<A = DeliveryAsset> {
    /// Scenes to deliver. The first scene is the entry point.
    pub scenes: Vec<A>,
    /// Baked scene UUIDs whose snapshots can be delivered after their authored inputs change.
    pub pinned_baked_scenes: Vec<AssetId>,
    /// Additional assets to cook even when no scene refers to them.
    pub assets: Vec<A>,
    /// Additional roots to pack into the boot segment with the first scene.
    pub boot_assets: Vec<A>,
    /// Features added to the game binary's required features with Cargo defaults disabled.
    pub features: Vec<String>,
    /// Replaces `features` when exporting for the web. The binary's required features still apply.
    pub web_features: Option<Vec<String>>,
    /// A project-relative directory whose contents are copied to the root of the web bundle.
    pub web_static_dir: Option<String>,
    /// An optional ES module from `web_static_dir` with `beforeInit` and `afterInit` hooks.
    pub web_boot_module: Option<String>,
    /// Portable project-relative files and directories copied at the same paths in host exports.
    /// Use exact-case, whitespace-free paths with forward slashes and list each subtree once.
    /// Web exports use `web_static_dir` for static content.
    pub extra_files: Vec<String>,
    /// Optional default preset name referencing an entry in `presets`.
    pub default_preset: Option<String>,
    /// Named export target presets (`[delivery.presets.<name>]`).
    pub presets: BTreeMap<String, ExportPreset>,
}

impl<'de, A: Deserialize<'de>> Deserialize<'de> for ProjectDelivery<A> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, bound(deserialize = "A: Deserialize<'de>"))]
        struct Delivery<A> {
            #[serde(default)]
            scenes: Vec<A>,
            #[serde(default)]
            pinned_baked_scenes: Vec<AssetId>,
            #[serde(default)]
            assets: Vec<A>,
            #[serde(default)]
            boot_assets: Vec<A>,
            #[serde(default)]
            features: Vec<String>,
            web_features: Option<Vec<String>>,
            #[serde(default, deserialize_with = "web_static_directory")]
            web_static_dir: Option<String>,
            #[serde(default, deserialize_with = "web_module")]
            web_boot_module: Option<String>,
            #[serde(default, deserialize_with = "desktop_extra_files")]
            extra_files: Vec<String>,
            default_preset: Option<String>,
            #[serde(default)]
            presets: BTreeMap<String, ExportPreset>,
        }
        let value = Delivery::<A>::deserialize(d)?;
        export::validate_features(&value.features).map_err(D::Error::custom)?;
        if let Some(web) = &value.web_features {
            export::validate_features(web).map_err(D::Error::custom)?;
        }
        if value.presets.keys().any(|name| !valid_slug(name)) {
            return Err(D::Error::custom("invalid delivery preset name"));
        }
        if let Some(name) = &value.default_preset
            && !value.presets.contains_key(name)
        {
            return Err(D::Error::custom(format!("unknown default_preset {name:?}")));
        }
        Ok(Self {
            scenes: value.scenes,
            pinned_baked_scenes: value.pinned_baked_scenes,
            assets: value.assets,
            boot_assets: value.boot_assets,
            features: value.features,
            web_features: value.web_features,
            web_static_dir: value.web_static_dir,
            web_boot_module: value.web_boot_module,
            extra_files: value.extra_files,
            default_preset: value.default_preset,
            presets: value.presets,
        })
    }
}

impl<A: serde::Serialize> serde::Serialize for ProjectDelivery<A> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        // Postcard needs every positional field. Keep existing text profiles sparse.
        let binary = !serializer.is_human_readable();
        let default = binary || self.default_preset.is_some();
        let presets = binary || !self.presets.is_empty();
        let count = 9 + usize::from(default) + usize::from(presets);
        let mut fields = serializer.serialize_struct("ProjectDelivery", count)?;
        fields.serialize_field("scenes", &self.scenes)?;
        fields.serialize_field("pinned_baked_scenes", &self.pinned_baked_scenes)?;
        fields.serialize_field("assets", &self.assets)?;
        fields.serialize_field("boot_assets", &self.boot_assets)?;
        fields.serialize_field("features", &self.features)?;
        fields.serialize_field("web_features", &self.web_features)?;
        fields.serialize_field("web_static_dir", &self.web_static_dir)?;
        fields.serialize_field("web_boot_module", &self.web_boot_module)?;
        fields.serialize_field("extra_files", &self.extra_files)?;
        if default {
            fields.serialize_field("default_preset", &self.default_preset)?;
        }
        if presets {
            fields.serialize_field("presets", &self.presets)?;
        }
        fields.end()
    }
}

impl<A> ProjectDelivery<A> {
    pub fn entry_scene(&self) -> Option<&A> {
        self.scenes.first()
    }
}

impl<A> Default for ProjectDelivery<A> {
    fn default() -> Self {
        Self {
            scenes: Vec::new(),
            pinned_baked_scenes: Vec::new(),
            assets: Vec::new(),
            boot_assets: Vec::new(),
            features: Vec::new(),
            web_features: None,
            web_static_dir: None,
            web_boot_module: None,
            extra_files: Vec::new(),
            default_preset: None,
            presets: BTreeMap::new(),
        }
    }
}

/// An asset UUID or an exact, portable source path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryAsset {
    Id(AssetId),
    Path(AssetSourcePath),
}

impl std::fmt::Display for DeliveryAsset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Id(id) => id.fmt(f),
            Self::Path(path) => path.fmt(f),
        }
    }
}

impl std::str::FromStr for DeliveryAsset {
    type Err = nara_core::source::AssetPathError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Ok(id) = value.parse() {
            return Ok(Self::Id(id));
        }
        AssetSourcePath::new(value).map(Self::Path)
    }
}

impl<'de> Deserialize<'de> for DeliveryAsset {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

impl serde::Serialize for DeliveryAsset {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Plugin settings keys are nonempty and contain no whitespace or control characters.
#[must_use]
pub fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn plugin_tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, toml::Table>, D::Error> {
    BTreeMap::<String, toml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(id, value)| {
            if !is_valid_plugin_id(&id) {
                return Err(D::Error::custom(format!(
                    "invalid plugin ID {id:?}. Use a nonempty key without whitespace or control characters"
                )));
            }
            match value {
                toml::Value::Table(table) => Ok((id, table)),
                other => Err(D::Error::custom(format!(
                    "expected a table for plugin {id:?}, found {}", other.type_str()
                ))),
            }
        })
        .collect()
}

pub fn is_static_path(path: &str) -> bool {
    VfsPath::new(path).is_ok()
        && !path.split('/').any(|part| part.starts_with('.'))
        && !path.chars().any(char::is_control)
}

pub fn is_desktop_static_path(path: &str) -> bool {
    is_static_path(path) && !path.chars().any(char::is_whitespace)
}

pub fn extra_file_key(path: &str) -> String {
    path.to_lowercase().to_uppercase()
}

fn desktop_extra_files<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let paths = Vec::<String>::deserialize(deserializer)?;
    let mut selected = BTreeMap::new();
    for path in &paths {
        if !is_desktop_static_path(path) {
            return Err(D::Error::custom(format!(
                "extra_files entry {path:?} must be a portable project-relative path without whitespace or dot-prefixed components"
            )));
        }
        if let Some(first) = selected.insert(extra_file_key(path), path) {
            return Err(D::Error::custom(format!(
                "extra_files entries {first:?} and {path:?} are duplicates when ignoring case"
            )));
        }
    }
    let mut directories = BTreeMap::new();
    for (key, path) in &selected {
        for ((separator, _), (original_separator, _)) in
            key.match_indices('/').zip(path.match_indices('/'))
        {
            let prefix = &key[..separator];
            if let Some(ancestor) = selected.get(prefix) {
                return Err(D::Error::custom(format!(
                    "extra_files entries {ancestor:?} and {path:?} overlap when ignoring case"
                )));
            }
            let directory = &path[..original_separator];
            if let Some(first) = directories.insert(prefix, directory)
                && first != directory
            {
                return Err(D::Error::custom(format!(
                    "extra_files directories {first:?} and {directory:?} collide when ignoring case"
                )));
            }
        }
    }
    Ok(paths)
}

fn web_static_directory<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let path = Option::<String>::deserialize(deserializer)?;
    if path.as_deref().is_some_and(|path| !is_static_path(path)) {
        return Err(D::Error::custom(
            "web_static_dir must be a nonempty portable project-relative directory without dot-prefixed components",
        ));
    }
    Ok(path)
}

fn web_module<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let Some(value) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let path = value.strip_prefix("./").unwrap_or(&value);
    if !is_static_path(path)
        || path.chars().any(char::is_whitespace)
        || path.contains(['%', '#', '?'])
    {
        return Err(D::Error::custom(
            "web_boot_module must be a portable relative module path such as './scripts/boot.js'",
        ));
    }
    Ok(Some(format!("./{path}")))
}

pub fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    validate_nonempty(value)
}

fn validate_nonempty<E: serde::de::Error>(value: String) -> Result<String, E> {
    if value.trim().is_empty() {
        return Err(E::custom("expected a nonempty string"));
    }
    Ok(value)
}

pub fn optional_nonempty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(validate_nonempty)
        .transpose()
}

fn asset_path<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    VfsPath::new(value.as_str()).map_err(D::Error::custom)?;
    Ok(value)
}

#[cfg(test)]
#[path = "../tests/unit/manifest.rs"]
mod tests;
