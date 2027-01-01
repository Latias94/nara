use std::{
    io,
    path::{Path, PathBuf},
};

use super::WgpuRenderError;

/// Configuration for desktop GPU pipeline cache (`NPLC v1`) persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineCacheConfig {
    pub app_key: String,
    pub shader_fingerprint: blake3::Hash,
    pub directory: Option<PathBuf>,
    pub enabled: bool,
}

impl PipelineCacheConfig {
    /// Builds a pipeline cache configuration from `NARA_PIPELINE_CACHE` and
    /// `NARA_PIPELINE_CACHE_DIR` (falling back to the platform per-user cache directory).
    #[must_use]
    pub fn from_env(app_key: impl Into<String>, shader_fingerprint: blake3::Hash) -> Self {
        Self::from_resolved_env(
            nara_core::paths::pipeline_cache_enabled(),
            nara_core::paths::pipeline_cache_dir(),
            app_key,
            shader_fingerprint,
        )
    }

    fn from_resolved_env(
        enabled: bool,
        directory: Option<PathBuf>,
        app_key: impl Into<String>,
        shader_fingerprint: blake3::Hash,
    ) -> Self {
        Self {
            app_key: app_key.into(),
            shader_fingerprint,
            directory,
            enabled,
        }
    }

    /// Returns a configuration that disables persistent pipeline caching.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            app_key: String::new(),
            shader_fingerprint: blake3::Hash::from_bytes([0; 32]),
            directory: None,
            enabled: false,
        }
    }

    /// Builds an enabled configuration targeting an explicit trusted directory.
    #[must_use]
    pub fn in_dir(
        dir: impl Into<PathBuf>,
        app_key: impl Into<String>,
        shader_fingerprint: blake3::Hash,
    ) -> Self {
        Self {
            app_key: app_key.into(),
            shader_fingerprint,
            directory: Some(dir.into()),
            enabled: true,
        }
    }

    /// Mixes additional caller-owned domain bytes into `shader_fingerprint`.
    #[must_use]
    pub fn with_extra_fingerprint(mut self, extra: &[u8]) -> Self {
        self.shader_fingerprint = mix_pipeline_cache_fingerprint(self.shader_fingerprint, extra);
        self
    }

    /// Resolves the deterministic cache file path (`<dir>/<sanitized-app-key>-<hex16>.nplc`)
    /// when enabled and backed by a cache directory.
    #[must_use]
    pub fn cache_path(&self) -> Option<PathBuf> {
        if !self.enabled {
            return None;
        }
        let dir = self.directory.as_ref()?;
        Some(dir.join(pipeline_cache_filename(
            &self.app_key,
            self.shader_fingerprint,
        )))
    }
}

/// Sanitizes an application key to lowercase ASCII `[a-z0-9_-]`, falling back to `"nara"`.
#[must_use]
pub fn sanitize_app_key(raw: &str) -> String {
    const MAX_LEN: usize = 64;
    let mut out = String::with_capacity(raw.len().min(MAX_LEN));
    let mut pending_dash = false;
    for ch in raw.chars() {
        if out.len() >= MAX_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() && out.len() + 1 < MAX_LEN {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch.to_ascii_lowercase());
        } else if ch == '_' {
            if !out.is_empty() && !out.ends_with('_') && !out.ends_with('-') {
                out.push('_');
            }
            pending_dash = false;
        } else if ch == '-' {
            pending_dash = !out.is_empty();
        } else if !out.is_empty() {
            pending_dash = true;
        }
    }
    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        "nara".to_owned()
    } else {
        out
    }
}

/// Formats the deterministic cache file name `<sanitized-app-key>-<fingerprint-hex-16>.nplc`.
#[must_use]
pub fn pipeline_cache_filename(app_key: &str, shader_fingerprint: blake3::Hash) -> String {
    let key = sanitize_app_key(app_key);
    let hex = shader_fingerprint.to_hex();
    format!("{key}-{}.nplc", &hex[..16])
}

const BUILTIN_PIPELINE_CACHE_SHADERS: [&str; 10] = [
    crate::shader::builtin::OVERLAY_COVERAGE,
    crate::shader::builtin::CANVAS,
    crate::shader::builtin::DEBUG_LINES,
    crate::shader::builtin::DEPTH_PYRAMID,
    crate::shader::builtin::MSAA_DEPTH,
    crate::shader::builtin::POST_PROCESS,
    crate::shader::builtin::FUSED_COMPOSITE,
    crate::shader::builtin::BLOOM_HISTORY,
    crate::shader::builtin::PRESENT_SRGB,
    crate::shader::builtin::SCENE_COLOR_MIPS,
];

fn pipeline_cache_fingerprint_from_sources(tag: &str, sources: &[&str]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.pipeline-cache.fingerprint.v1\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(tag.as_bytes());
    hasher.update(b"\0");
    for source in sources {
        hasher.update(blake3::hash(source.as_bytes()).as_bytes());
    }
    hasher.finalize()
}

/// Derives a default engine pipeline cache fingerprint incorporating the `nara_render_core`
/// package version, built-in core shaders, and a caller-supplied domain `tag`.
#[must_use]
pub fn default_pipeline_cache_fingerprint(tag: &str) -> blake3::Hash {
    pipeline_cache_fingerprint_from_sources(tag, &BUILTIN_PIPELINE_CACHE_SHADERS)
}

/// Mixes caller-owned domain bytes into an existing pipeline cache fingerprint.
#[must_use]
pub fn mix_pipeline_cache_fingerprint(base: blake3::Hash, extra: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_keyed(base.as_bytes());
    hasher.update(b"nara.pipeline-cache.mix.v1\0");
    hasher.update(extra);
    hasher.finalize()
}

/// Successful creations and reuses. Driver-internal shader compilation is opaque.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineCacheStats {
    pub creations: u64,
    pub hits: u64,
}

impl PipelineCacheStats {
    fn record(&mut self, created: bool) {
        let counter = if created {
            &mut self.creations
        } else {
            &mut self.hits
        };
        *counter = counter.saturating_add(1);
    }
}

impl<K: Clone + Eq + std::hash::Hash, T: Clone> super::RenderPipelineCache<K, T> {
    /// Start a caller-owned measurement interval for this cache.
    #[must_use]
    pub fn new_stats(&self) -> PipelineCacheStats {
        PipelineCacheStats::default()
    }

    /// Count successful lookups without a second probe or a change to LRU order.
    pub fn get_or_try_create_tracked(
        &mut self,
        key: K,
        frame: u64,
        stats: &mut PipelineCacheStats,
        create: impl FnOnce(&wgpu::Device) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError>,
    ) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError> {
        let mut created = false;
        let pipeline = self.get_or_try_create(key, frame, |device| {
            created = true;
            create(device)
        })?;
        stats.record(created);
        Ok(pipeline)
    }
}

// These are the targets with Vulkan in the workspace's wgpu features.
#[cfg(any(
    windows,
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux"
))]
mod file;

/// An optional Vulkan pipeline cache for one device and shader fingerprint.
///
/// Use a trusted local cache directory controlled by the application. Cache files contain opaque
/// driver data and should only be loaded from a path previously written by this type.
#[derive(Clone, Debug)]
pub struct PersistentPipelineCache {
    stats: PipelineCacheStats,
    #[cfg(any(
        windows,
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux"
    ))]
    vulkan: Option<VulkanCache>,
}

#[cfg(any(
    windows,
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux"
))]
#[derive(Clone, Debug)]
struct VulkanCache {
    pipeline: wgpu::PipelineCache,
    device: wgpu::Device,
    identity: blake3::Hash,
}

impl PersistentPipelineCache {
    #[cfg(test)]
    pub(crate) fn disabled_for_test() -> Self {
        Self {
            stats: PipelineCacheStats::default(),
            #[cfg(any(
                windows,
                target_os = "android",
                target_os = "freebsd",
                target_os = "linux"
            ))]
            vulkan: None,
        }
    }

    /// One cache object creation and a hit if a validated disk payload seeded it.
    /// Disabled backends report zero for both counters.
    #[must_use]
    pub fn stats(&self) -> PipelineCacheStats {
        self.stats
    }

    /// Loads a cache for the supplied shader fingerprint, or starts with an empty cache on a miss.
    /// A cache miss includes an unreadable, oversized, invalid, or incompatible file.
    /// Devices without Vulkan pipeline caching and Wasm builds return a disabled cache.
    ///
    /// # Safety
    ///
    /// Pass the adapter used to create `device`. The application must control the cache path and
    /// ensure any cache file there was written by [`Self::flush_to_path`]. The checksums detect
    /// accidental corruption. The caller supplies the trust required by
    /// [`wgpu::Device::create_pipeline_cache`] for driver data loaded from disk.
    #[must_use]
    pub unsafe fn load_or_create(
        device: &wgpu::Device,
        adapter: &wgpu::Adapter,
        path: impl AsRef<Path>,
        shader_fingerprint: blake3::Hash,
    ) -> Self {
        #[cfg(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        ))]
        {
            let info = adapter.get_info();
            if info.backend != wgpu::Backend::Vulkan
                || !device.features().contains(wgpu::Features::PIPELINE_CACHE)
            {
                return Self {
                    stats: PipelineCacheStats::default(),
                    vulkan: None,
                };
            }

            let identity = file::identity(&info, shader_fingerprint);
            let data = file::read(path.as_ref(), identity);
            // SAFETY: The caller supplies a trusted cache path. `read` verifies the identity,
            // size, and checksum before returning the bytes saved from `PipelineCache::get_data`.
            let pipeline = unsafe {
                device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                    label: Some("nara_persistent_pipeline_cache"),
                    data: data.as_deref(),
                    fallback: true,
                })
            };
            Self {
                stats: PipelineCacheStats {
                    creations: 1,
                    hits: u64::from(data.is_some()),
                },
                vulkan: Some(VulkanCache {
                    pipeline,
                    device: device.clone(),
                    identity,
                }),
            }
        }
        #[cfg(not(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        )))]
        {
            let _ = (device, adapter, path, shader_fingerprint);
            Self {
                stats: PipelineCacheStats::default(),
            }
        }
    }

    /// Returns the cache handle for a pipeline descriptor on the same device.
    #[must_use]
    pub fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        #[cfg(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        ))]
        {
            self.vulkan.as_ref().map(|cache| &cache.pipeline)
        }
        #[cfg(not(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        )))]
        {
            None
        }
    }

    /// Returns the cache handle if `device` is the device that created it.
    #[must_use]
    pub fn pipeline_cache_for(&self, device: &wgpu::Device) -> Option<&wgpu::PipelineCache> {
        #[cfg(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        ))]
        {
            let cache = self.vulkan.as_ref()?;
            // Device IDs are scoped to their wgpu instance.
            // SAFETY: The guards are used only to compare references to wgpu-owned devices.
            let (origin, target) = unsafe {
                (
                    cache.device.as_hal::<wgpu::hal::api::Vulkan>()?,
                    device.as_hal::<wgpu::hal::api::Vulkan>()?,
                )
            };
            std::ptr::eq(&*origin, &*target).then_some(&cache.pipeline)
        }
        #[cfg(not(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        )))]
        {
            let _ = device;
            None
        }
    }

    /// Atomically replaces the cache file in an existing trusted directory.
    /// A disabled cache or a driver with no cache data leaves the filesystem untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache payload exceeds 64 MiB or writing or replacing the file fails.
    pub fn flush_to_path(&self, path: impl AsRef<Path>) -> io::Result<()> {
        #[cfg(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        ))]
        if let Some(cache) = &self.vulkan
            && let Some(payload) = cache.pipeline.get_data()
            && !payload.is_empty()
        {
            return file::write(path.as_ref(), cache.identity, &payload);
        }
        #[cfg(not(any(
            windows,
            target_os = "android",
            target_os = "freebsd",
            target_os = "linux"
        )))]
        let _ = path;
        Ok(())
    }

    #[cfg(any(
        windows,
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux"
    ))]
    pub(super) fn flush_to_path_creating_dir(&self, path: impl AsRef<Path>) -> io::Result<()> {
        if let Some(cache) = &self.vulkan
            && let Some(payload) = cache.pipeline.get_data()
            && !payload.is_empty()
        {
            return file::write_creating_dir(path.as_ref(), cache.identity, &payload);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_hits_are_independent() {
        let mut stats = PipelineCacheStats::default();
        for created in [true, false, false] {
            stats.record(created);
        }
        assert_eq!((stats.creations, stats.hits), (1, 2));
    }

    #[test]
    fn sanitize_app_key_normalizes_and_falls_back_to_nara() {
        assert_eq!(sanitize_app_key(""), "nara");
        assert_eq!(sanitize_app_key("   ...///   "), "nara");
        assert_eq!(sanitize_app_key("日本語"), "nara");
        assert_eq!(sanitize_app_key("nara_test"), "nara_test");
        assert_eq!(sanitize_app_key("My Game 3D!"), "my-game-3d");
        assert_eq!(
            sanitize_app_key("../escape\\dir/app.exe"),
            "escape-dir-app-exe"
        );
        assert_eq!(sanitize_app_key("Nara--Editor___v1"), "nara-editor_v1");

        let long = "A".repeat(120);
        let sanitized = sanitize_app_key(&long);
        assert_eq!(sanitized.len(), 64);
        assert!(sanitized.bytes().all(|b| b == b'a'));
    }

    #[test]
    fn pipeline_cache_config_paths_and_toggle_semantics() {
        let fp = default_pipeline_cache_fingerprint("desktop");
        assert_eq!(fp, default_pipeline_cache_fingerprint("desktop"));
        assert_ne!(fp, default_pipeline_cache_fingerprint("offscreen"));
        assert_ne!(fp, mix_pipeline_cache_fingerprint(fp, b"custom-shader"));

        let disabled = PipelineCacheConfig::disabled();
        assert!(!disabled.enabled);
        assert_eq!(disabled.cache_path(), None);

        let dir = PathBuf::from("cache-root");
        let cfg = PipelineCacheConfig::in_dir(&dir, "Night Relay!", fp);
        assert!(cfg.enabled);
        let expected_name = format!("night-relay-{}.nplc", &fp.to_hex()[..16]);
        assert_eq!(cfg.cache_path(), Some(dir.join(&expected_name)));

        let env_disabled =
            PipelineCacheConfig::from_resolved_env(false, Some(dir.clone()), "app", fp);
        assert!(!env_disabled.enabled);
        assert_eq!(env_disabled.cache_path(), None);

        let env_no_dir = PipelineCacheConfig::from_resolved_env(true, None, "app", fp);
        assert!(env_no_dir.enabled);
        assert_eq!(env_no_dir.cache_path(), None);

        let env_enabled =
            PipelineCacheConfig::from_resolved_env(true, Some(dir.clone()), "App_01", fp);
        assert!(env_enabled.enabled);
        assert_eq!(
            env_enabled.cache_path(),
            Some(dir.join(format!("app_01-{}.nplc", &fp.to_hex()[..16])))
        );

        let mixed = cfg.clone().with_extra_fingerprint(b"extra");
        assert_ne!(mixed.cache_path(), cfg.cache_path());
    }

    #[test]
    fn default_pipeline_cache_fingerprint_covers_debug_lines_and_all_builtin_shaders() {
        assert!(
            BUILTIN_PIPELINE_CACHE_SHADERS.contains(&crate::shader::builtin::DEBUG_LINES),
            "DEBUG_LINES shader must be included in default_pipeline_cache_fingerprint"
        );
        let baseline = default_pipeline_cache_fingerprint("desktop");
        assert_eq!(
            baseline,
            pipeline_cache_fingerprint_from_sources("desktop", &BUILTIN_PIPELINE_CACHE_SHADERS)
        );
        for (index, source) in BUILTIN_PIPELINE_CACHE_SHADERS.iter().enumerate() {
            let mutated = format!("{source}\n// mutation-{index}");
            let mut sources = BUILTIN_PIPELINE_CACHE_SHADERS;
            sources[index] = &mutated;
            assert_ne!(
                pipeline_cache_fingerprint_from_sources("desktop", &sources),
                baseline,
                "mutating builtin shader index {index} must change the pipeline cache fingerprint"
            );
        }
    }
}
