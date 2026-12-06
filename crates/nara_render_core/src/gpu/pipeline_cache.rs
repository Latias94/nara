use std::{io, path::Path};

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
                return Self { vulkan: None };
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
            Self {}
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
}
