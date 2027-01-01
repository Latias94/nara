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
    use nara_ecs::bevy_ecs::change_detection::Tick;

    #[derive(Clone, Copy, Default, nara_ecs::Resource)]
    struct HostDefaults {
        memory: Option<Tick>,
        quality: Option<Tick>,
    }

    fn install<T: nara_ecs::Resource>(
        world: &mut nara_ecs::World,
        value: T,
        installed: Option<Tick>,
    ) -> Option<Tick> {
        if world
            .get_resource_change_ticks::<T>()
            .is_some_and(|ticks| Some(ticks.changed) != installed)
        {
            return None;
        }
        world.insert_resource(value);
        world
            .get_resource_change_ticks::<T>()
            .map(|ticks| ticks.changed)
    }

    let config = facts.resolve_config(world.get_resource());
    #[cfg(any(
        feature = "winit",
        all(feature = "offscreen-runtime", not(target_family = "wasm"))
    ))]
    let config = if world
        .get_resource::<GpuRecoveryStats>()
        .is_some_and(|s| s.breaker == GpuBreakerState::Degraded)
    {
        ResolvedRenderConfig {
            quality: nara_render_settings::RenderQualityTier::Low,
            ..config
        }
    } else {
        config
    };
    let mut defaults = world
        .get_resource::<HostDefaults>()
        .copied()
        .unwrap_or_default();
    defaults.memory = install(world, config.memory, defaults.memory);
    defaults.quality = install(world, config.quality, defaults.quality);
    world.insert_resource(defaults);
    world.insert_resource(config.effective(world));
    // A game may write the same value immediately, before the next schedule runs.
    world.increment_change_tick();
}

#[cfg(any(
    feature = "winit",
    all(feature = "offscreen-runtime", not(target_family = "wasm"))
))]
fn sync_host_pressure(
    renderer: &mut nara_render_core::gpu::Renderer,
    world: &nara_ecs::World,
    suspended: bool,
    observed: &mut u64,
    resume: u64,
) {
    // Suspension and resumption may both occur between maintenance ticks. Only
    // change the OS signal. Renderer combines it with the game's RenderMemoryPressure
    // floor on every sync, including the first sync on a replacement device.
    if !suspended && *observed != resume {
        renderer.sync_memory_pressure(world, true);
    }
    *observed = resume;
    renderer.sync_memory_pressure(world, suspended);
}

#[cfg(any(
    feature = "winit",
    all(feature = "offscreen-runtime", not(target_family = "wasm"))
))]
mod recovery;
#[cfg(any(
    feature = "winit",
    all(feature = "offscreen-runtime", not(target_family = "wasm"))
))]
pub use recovery::{GpuBreakerState, GpuRecoveryFault, GpuRecoveryStats};
#[cfg(any(
    feature = "winit",
    all(feature = "offscreen-runtime", not(target_family = "wasm"))
))]
mod device {
    //! Shared device transition. Surface ownership and lifecycle tickets stay with each host.
    use nara_ecs::World;
    use nara_render_core::gpu::{
        GpuContext, GpuTelemetry, RenderPassRegistry, RenderShaderErrors, Renderer,
        RendererRecovery, WgpuRenderError,
    };

    pub(crate) fn is_device_lost(error: &WgpuRenderError, ctx: &GpuContext) -> bool {
        matches!(error, WgpuRenderError::DeviceLost) || ctx.is_lost()
    }

    #[derive(Default)]
    pub(crate) struct DeviceTransition {
        pub history: super::recovery::DeviceLossHistory,
        recovery: Option<RendererRecovery>,
        #[cfg(not(target_family = "wasm"))]
        tracked: Option<GpuContext>,
    }
    impl DeviceTransition {
        pub fn passes(&self) -> Option<&RenderPassRegistry> {
            self.recovery.as_ref().map(RendererRecovery::passes)
        }
        pub fn track(&mut self, _context: &GpuContext) {
            #[cfg(not(target_family = "wasm"))]
            {
                self.tracked = Some(_context.clone());
            }
        }
        pub fn flush(&mut self) {
            #[cfg(not(target_family = "wasm"))]
            if let Some(context) = self.tracked.take()
                && !context.is_lost()
            {
                context.flush_pipeline_cache_best_effort("render host");
            }
        }
        pub fn retire(
            &mut self,
            world: &mut World,
            renderer: &mut Renderer,
        ) -> Result<(), WgpuRenderError> {
            self.flush();
            renderer.context().retire()?;
            #[cfg(feature = "gpu-resource-stats")]
            renderer.retire_telemetry(world);
            renderer.passes_mut().revoke_image_presentations(world);
            world.insert_resource(GpuTelemetry::default());
            world.insert_resource(RenderShaderErrors::default());
            self.recovery = Some(renderer.take_for_handoff().into_recovery());
            Ok(())
        }
        pub fn install(&mut self, world: &mut World, context: GpuContext) -> Renderer {
            self.track(&context);
            let renderer = match self.recovery.take() {
                Some(state) => state.install(context),
                None => Renderer::new(context),
            };
            world.insert_resource(renderer.idle_texture_cap());
            crate::install_render_config(world, renderer.context());
            renderer
        }
    }
    impl Drop for DeviceTransition {
        fn drop(&mut self) {
            self.flush();
        }
    }

    #[cfg(all(test, feature = "gpu-resource-stats", not(target_family = "wasm")))]
    #[test]
    fn offscreen_recovery_withdraws_old_owner_and_shader_failures() {
        fn gpu() -> GpuContext {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = wgpu::Backends::NOOP;
            desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
            desc.backend_options.noop.features = Some(wgpu::Features::empty());
            GpuContext::request(wgpu::Instance::new(desc), None).unwrap()
        }
        let mut world = World::new();
        #[cfg(feature = "offscreen-runtime")]
        {
            let mut preconfigured = Renderer::new(gpu());
            preconfigured.set_idle_texture_budget_bytes(37);
            let runner = crate::OffscreenRunner::start_with_renderer(
                preconfigured,
                nara_app::App::new(),
                None,
                Default::default(),
            )
            .unwrap();
            let installed = runner.runtime().world();
            let snapshot = installed.resource::<crate::ResolvedRenderConfig>();
            assert_eq!(snapshot.memory.idle_texture_budget_bytes, 37);
            assert_eq!(
                snapshot.effective(installed).memory,
                runner.renderer().effective_memory_budget(installed)
            );
        }
        let mut device = DeviceTransition::default();
        let mut renderer = device.install(&mut world, gpu());
        renderer.set_idle_texture_budget_bytes(0);
        let owner = renderer.telemetry_owner();
        world.init_resource::<RenderShaderErrors>();
        world
            .resource_mut::<RenderShaderErrors>()
            .material_pipeline_errors
            .insert(nara_ecs::Entity::PLACEHOLDER, WgpuRenderError::DeviceLost);
        device.retire(&mut world, &mut renderer).unwrap();
        assert!(world.resource::<GpuTelemetry>().native_work.is_none());
        assert!(
            world
                .resource::<RenderShaderErrors>()
                .material_pipeline_errors
                .is_empty()
        );
        let renderer = device.install(&mut world, gpu());
        assert_ne!(owner, renderer.telemetry_owner());
        assert_eq!(
            world
                .resource::<crate::ResolvedRenderConfig>()
                .effective(&world)
                .memory
                .idle_texture_budget_bytes,
            0
        );
        assert_eq!(
            renderer.effective_memory_budget(&world),
            world.resource::<crate::ResolvedRenderConfig>().memory
        );
    }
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
                target_os = "android",
                target_os = "ios",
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
        target_os = "android",
        target_os = "ios",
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
                target_os = "android",
                target_os = "ios",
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
