use std::path::PathBuf;

use nara_manifest::{ManifestError, ProjectDelivery, ResolvedExportProfile, TargetProfileId};

#[cfg(feature = "web-export")]
use super::web;
use super::{CookPackLimits, DeliveryError, SharedDdcConfig, assets};
use crate::{baked_scene::DeliveryScene, cargo::LockfilePolicy, process::ProjectTrust};

/// Explicit options controlling Cook payload limits, cache usage, and L2 Shared DDC.
#[derive(Debug, Clone)]
pub struct CookOptions {
    /// Named delivery preset, falling back to the manifest default.
    pub preset: Option<String>,
    pub limits: CookPackLimits,
    pub shared_ddc: Option<SharedDdcConfig>,
    pub use_import_cache: bool,
}

impl Default for CookOptions {
    fn default() -> Self {
        Self {
            preset: None,
            limits: CookPackLimits::default(),
            shared_ddc: None,
            use_import_cache: true,
        }
    }
}

impl CookOptions {
    /// Configures an explicit L2 Shared DDC for this Cook invocation.
    #[must_use]
    pub fn with_shared_ddc(self, config: SharedDdcConfig) -> Self {
        self.with_optional_shared_ddc(Some(config))
    }

    /// Configures an optional L2 Shared DDC for this Cook invocation.
    #[must_use]
    pub fn with_optional_shared_ddc(mut self, config: Option<SharedDdcConfig>) -> Self {
        self.shared_ddc = config;
        self
    }

    /// Configures L2 Shared DDC from environment variables (`SharedDdcConfig::from_env()`).
    #[must_use]
    pub fn with_env_shared_ddc(self) -> Self {
        self.with_optional_shared_ddc(SharedDdcConfig::from_env())
    }

    /// Overrides Cook pack payload limits.
    #[must_use]
    pub fn with_limits(mut self, limits: CookPackLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Disables reading from or writing to the L1/L2 import cache when `true`.
    #[must_use]
    pub fn with_bypass_cache(mut self, bypass: bool) -> Self {
        self.use_import_cache = !bypass;
        self
    }
}

#[derive(Clone)]
pub(super) struct CookPolicy {
    pub(super) preset: Option<String>,
    pub(super) limits: CookPackLimits,
    pub(super) trust: ProjectTrust,
    pub(super) lockfile: LockfilePolicy,
    pub(super) use_import_cache: bool,
    pub(super) shared_ddc: Option<SharedDdcConfig>,
    pub(super) discover_sources: bool,
    pub(super) schema_publication: SchemaPublication,
}

#[derive(Clone, Copy)]
pub(super) enum SchemaPublication {
    None,
    Delivery,
    DeliveryAndAuthoring,
}

impl From<ProjectTrust> for CookPolicy {
    fn from(trust: ProjectTrust) -> Self {
        Self::new(trust, CookOptions::default())
    }
}

impl CookPolicy {
    pub(super) fn new(trust: ProjectTrust, options: CookOptions) -> Self {
        Self {
            trust,
            preset: options.preset,
            limits: options.limits,
            lockfile: LockfilePolicy::Unlocked,
            use_import_cache: options.use_import_cache,
            shared_ddc: options.shared_ddc,
            discover_sources: true,
            schema_publication: SchemaPublication::DeliveryAndAuthoring,
        }
    }
}

/// The platform for a standalone game export.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExportTarget {
    #[default]
    Host,
    #[cfg(feature = "web-export")]
    Web,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// None lets the selected preset supply the platform.
    pub target: Option<ExportTarget>,
    pub preset: Option<String>,
    /// Reimport every source without reading or updating the incremental import cache.
    pub force: bool,
    pub lockfile: LockfilePolicy,
}

impl ExportTarget {
    /// Platform key passed to importers and used for delivery caches.
    #[must_use]
    pub fn platform(self) -> String {
        match self {
            Self::Host => assets::host_platform(),
            #[cfg(feature = "web-export")]
            Self::Web => web::TARGET.to_owned(),
        }
    }

    fn id(self) -> TargetProfileId {
        TargetProfileId::new(match self {
            Self::Host => "host",
            #[cfg(feature = "web-export")]
            Self::Web => "web",
        })
        .expect("static target slug")
    }
}

pub(crate) struct ExportPlan {
    pub(crate) profile: ResolvedExportProfile,
    pub(super) target: ExportTarget,
    pub(crate) import_target: String,
}

impl ExportPlan {
    pub(crate) fn resolve(
        delivery: &ProjectDelivery,
        preset: Option<&str>,
        explicit: Option<ExportTarget>,
    ) -> Result<Self, DeliveryError> {
        let profile = delivery.resolve_export_profile(preset, explicit.map(ExportTarget::id))?;
        let target = match profile.target.as_str() {
            "host" => ExportTarget::Host,
            #[cfg(feature = "web-export")]
            "web" => ExportTarget::Web,
            other => return Err(ManifestError::UnsupportedTarget(other.into()).into()),
        };
        let mut import_target = target.platform();
        // The importer protocol and cache share this key. Preserve plain platform
        // keys for base exports. JSON escaping keeps arbitrary tag lists distinct.
        if !profile.feature_tags.is_empty()
            || profile.texture_profile.is_some()
            || profile.audio_profile.is_some()
        {
            import_target.push('#');
            let settings = serde_json::json!({
                "audio_profile": profile.audio_profile,
                "feature_tags": profile.feature_tags,
                "texture_profile": profile.texture_profile,
            });
            import_target.push_str(&settings.to_string());
            if import_target.len() > 256 {
                return Err(DeliveryError::ImportTargetLimit);
            }
        }
        Ok(Self {
            profile,
            target,
            import_target,
        })
    }

    pub(super) fn limits(&self, mut limits: CookPackLimits) -> CookPackLimits {
        if self.profile.target.as_str() == "web"
            && let Some(mib) = self.profile.max_segment_mib
        {
            limits.max_pack_bytes = limits.max_pack_bytes.min((mib as usize) << 20);
        }
        limits
    }
}

#[derive(Debug)]
pub struct DeliveryReport {
    pub required_textures: nara_asset::image::TextureCapabilities,
    /// The manifest selection used by both schema discovery and the game build.
    pub export_profile: Option<ResolvedExportProfile>,
    /// Primary asset entry point. Cook and host export report `game.npak`. Web export reports `assets.manifest`.
    pub archive: PathBuf,
    pub archive_kind: nara_asset::image::TexturePackageKind,
    pub archive_digest: String,
    /// JSON description of logical render pipelines for the delivered products.
    pub pso_manifest: Option<PathBuf>,
    /// Cooked logical render pipelines for runtime prewarming.
    pub pso_manifest_cooked: Option<PathBuf>,
    /// Segmented asset artifacts, present for Cook and Web export.
    pub segmented: Option<SegmentedDeliveryReport>,
    /// The native executable for a host export or `game_bg.wasm` for a web export.
    pub executable: Option<PathBuf>,
    /// Transfer sizes and precompressed variants of the web executable.
    pub web_wasm: Option<WebWasmReport>,
    /// Cargo inputs observed during export.
    pub build: Option<ExportBuildReport>,
    /// Size of the desktop archive, or the combined manifest and packs for a Web export.
    pub bytes: u64,
    pub assets: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub delivery_scenes: Vec<DeliveryScene>,
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
}

#[derive(Debug, serde::Serialize)]
pub struct ExportBuildReport {
    pub toolchain: String,
    pub lockfile_policy: LockfilePolicy,
    pub lockfile_blake3: String,
    pub features: Vec<String>,
}

#[derive(Debug)]
pub struct SegmentedDeliveryReport {
    /// Resolved shard companions and simultaneous leases for Web requalification.
    pub policy: super::DeliveryPolicy,
    pub manifest: PathBuf,
    pub packs: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct WebWasmReport {
    pub bytes: u64,
    pub optimized: bool,
    pub wasm_opt_version: Option<String>,
    pub brotli: PrecompressedWasm,
    pub gzip: PrecompressedWasm,
}

/// A precompressed representation of `game_bg.wasm`. Static hosts negotiate `br`, `gzip`, or
/// identity for the Wasm URL and return `Vary: Accept-Encoding` and `Content-Type: application/wasm`.
#[derive(Debug, serde::Serialize)]
pub struct PrecompressedWasm {
    pub path: PathBuf,
    pub bytes: u64,
}
