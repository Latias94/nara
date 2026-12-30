//! Desktop/WebGPU window presentation, surface lifecycle, offscreen runner, and PNG encoding.

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub mod capture;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub use capture::{ExternalCaptureController, ExternalCaptureGuard};

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub mod pipelined;
#[cfg(feature = "wgpu")]
pub use nara_render_core::gpu::{AdapterFacts, RenderConfigCustomizer, ResolvedRenderConfig};

/// Install adapter defaults and retain explicit game settings across device recovery.
#[cfg(feature = "wgpu")]
pub fn install_render_config(world: &mut nara_ecs::World, gpu: &nara_render_core::gpu::GpuContext) {
    apply_render_config(world, &gpu.adapter_facts());
}

#[cfg(feature = "wgpu")]
fn apply_render_config(world: &mut nara_ecs::World, facts: &AdapterFacts) {
    let config = facts.resolve_config(world.get_resource());
    let previous = world.get_resource::<ResolvedRenderConfig>().copied();
    if world
        .get_resource()
        .is_none_or(|m| Some(*m) == previous.map(|old| old.memory))
    {
        world.insert_resource(config.memory);
    }
    if world
        .get_resource()
        .is_none_or(|q| Some(*q) == previous.map(|old| old.quality))
    {
        world.insert_resource(config.quality);
    }
    world.insert_resource(config);
}

mod startup;
pub use startup::{StartupPhase, StartupProgress};

#[cfg(all(
    not(target_family = "wasm"),
    any(
        feature = "offscreen-runtime",
        all(
            feature = "winit",
            any(
                target_os = "windows",
                target_os = "macos",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            )
        )
    )
))]
pub(crate) fn default_pipeline_cache_config(
    app_key: Option<&str>,
    tag: &str,
) -> nara_render_core::gpu::PipelineCacheConfig {
    let key = app_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.file_stem().map(|s| s.to_string_lossy().into_owned()))
        })
        .unwrap_or_else(|| "nara".to_owned());
    nara_render_core::gpu::PipelineCacheConfig::from_env(
        key,
        nara_render_core::gpu::default_pipeline_cache_fingerprint(tag),
    )
}

#[cfg(all(
    feature = "winit",
    any(
        all(target_arch = "wasm32", target_os = "unknown"),
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod desktop;

#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod dev_launch;
#[cfg(all(feature = "offscreen-runtime", not(target_family = "wasm")))]
pub mod offscreen;
#[cfg(all(feature = "offscreen-runtime", not(target_family = "wasm")))]
pub use offscreen::*;

#[cfg(feature = "png")]
pub mod png;
#[cfg(all(feature = "png", not(target_family = "wasm")))]
pub use png::write_rgba8_png;
#[cfg(feature = "png")]
pub use png::{ReadbackError, encode_rgba8_png};

#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub mod surface;
#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub use surface::{
    DesktopSurface, SurfaceAcquisition, SurfaceError, SurfaceFrame, SurfaceFrameView,
};

#[cfg(all(test, feature = "winit", not(target_family = "wasm")))]
#[path = "../tests/support"]
mod test_support {
    pub(crate) use nara_render_core as render_core;

    #[allow(dead_code)]
    pub(crate) mod gpu;
}

#[cfg(all(
    not(target_family = "wasm"),
    any(
        feature = "offscreen-runtime",
        all(
            feature = "winit",
            any(
                target_os = "windows",
                target_os = "macos",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            )
        )
    )
))]
fn include_pass_shaders(
    config: &mut nara_render_core::gpu::PipelineCacheConfig,
    passes: &nara_render_core::gpu::RenderPassRegistry,
) {
    for fingerprint in passes.pipeline_cache_fingerprints() {
        config.shader_fingerprint = nara_render_core::gpu::mix_pipeline_cache_fingerprint(
            config.shader_fingerprint,
            &fingerprint,
        );
    }
}
