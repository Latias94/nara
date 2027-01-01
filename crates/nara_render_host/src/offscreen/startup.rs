//! Device requests, app preparation and runner startup.

use super::*;

impl OffscreenRunner {
    /// Requests an adapter without a surface, using environment defaults for unset options
    /// and loading the desktop GPU pipeline cache from the environment unless overridden.
    pub fn request_gpu(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut requirements = requirements.unwrap_or_default();
        if requirements.pipeline_cache.is_none() {
            requirements.pipeline_cache =
                Some(crate::default_pipeline_cache_config(None, "offscreen"));
        }
        Self::request_gpu_with_requirements(backends, requirements)
    }

    /// Includes all view owners registered before offscreen device creation.
    pub fn request_gpu_for_passes(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
        passes: &RenderPassRegistry,
    ) -> Result<GpuContext, WgpuRenderError> {
        let requirements = Self::requirements_for_passes(requirements, passes);
        Self::request_gpu_with_requirements(backends, requirements)
    }

    pub(super) fn requirements_for_passes(
        requirements: Option<GpuDeviceRequirements>,
        passes: &RenderPassRegistry,
    ) -> GpuDeviceRequirements {
        let mut requirements = requirements.unwrap_or_default();
        let config = requirements
            .pipeline_cache
            .get_or_insert_with(|| crate::default_pipeline_cache_config(None, "offscreen"));
        crate::include_pass_shaders(config, passes);
        requirements
    }

    /// Requests an adapter without a surface using an explicit [`PipelineCacheConfig`].
    pub fn request_gpu_with_pipeline_cache(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
        pipeline_cache: PipelineCacheConfig,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut requirements = requirements.unwrap_or_default();
        requirements.pipeline_cache = Some(pipeline_cache);
        Self::request_gpu_with_requirements(backends, requirements)
    }

    fn request_gpu_with_requirements(
        backends: Option<wgpu::Backends>,
        requirements: GpuDeviceRequirements,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        if let Some(backends) = backends {
            descriptor.backends = backends;
        }
        let instance = wgpu::Instance::new(descriptor);
        GpuContext::request_with_requirements(instance, None, requirements)
    }

    /// Starts an app with its existing image targets and an optional primary image to register.
    pub fn new(
        gpu: GpuContext,
        app: App,
        primary_image: Option<RenderImagePacket>,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::start_with_renderer(Renderer::new(gpu), app, primary_image, config)
    }

    /// Starts an app whose logical primary window is backed by an offscreen image.
    pub fn new_window(
        gpu: GpuContext,
        mut app: App,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::prepare(&mut app, None, config)?;
        app.init_resource::<nara_window::LifecycleStateMachine>()?;
        let image = RenderImage2d::allocate_handle()?;
        let mut runner = Self::start::<OffscreenRunnerError>(
            Renderer::new(gpu),
            app,
            Some(image),
            config,
            |_, _| Ok(()),
        )?;
        runner.window = Some(WindowBacking::default());
        runner.refresh_window()?;
        if runner
            .window
            .as_ref()
            .and_then(|backing| backing.window.as_ref())
            .is_none()
        {
            return Err(OffscreenRunnerError::MissingPrimaryWindow);
        }
        Ok(runner)
    }

    /// Starts a new runtime on an existing renderer, adopting any nonconflicting app passes.
    pub fn start_with_renderer(
        renderer: Renderer,
        mut app: App,
        primary_image: Option<RenderImagePacket>,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::prepare(&mut app, primary_image, config)?;
        Self::start(
            renderer,
            app,
            primary_image.map(RenderImagePacket::image),
            config,
            |_, _| Ok(()),
        )
    }

    /// Allocates and registers a primary image before the caller sets up the scene.
    pub fn builder(
        gpu: GpuContext,
        mut app: App,
        extent: Extent2d,
        config: OffscreenRunnerConfig,
    ) -> Result<OffscreenRunnerBuilder, OffscreenRunnerError> {
        let primary = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
        Self::prepare(&mut app, Some(primary), config)?;
        Ok(OffscreenRunnerBuilder {
            gpu,
            app,
            primary,
            config,
        })
    }

    fn prepare(
        app: &mut App,
        primary: Option<RenderImagePacket>,
        _config: OffscreenRunnerConfig,
    ) -> Result<(), OffscreenRunnerError> {
        init_telemetry_resources(app)?;
        if let Some(image) = primary {
            app.init_resource::<RenderImageTargets>()?
                .world_mut()?
                .resource_mut::<RenderImageTargets>()
                .insert(image);
        }
        #[cfg(feature = "render-diagnostics")]
        if _config.diagnostics {
            app.init_resource::<RenderDiagnostics>()?
                .world_mut()?
                .resource_mut::<RenderDiagnostics>()
                .set_enabled(true);
        }
        Ok(())
    }

    pub(super) fn start<E: From<OffscreenRunnerError>>(
        renderer: Renderer,
        app: App,
        primary: Option<Handle<RenderImage2d>>,
        config: OffscreenRunnerConfig,
        configure: impl FnOnce(&mut Renderer, &mut World) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut transition = crate::device::DeviceTransition::default();
        transition.track(renderer.context());
        transition.history.install(
            renderer.context().epoch().nonzero().get(),
            std::time::Instant::now(),
        );
        let mut runner = Self {
            worker: Default::default(),
            returned: Default::default(),
            extent: None,
            status: Default::default(),
            runtime: RuntimeOwner {
                instance: Some(RuntimeInstance::start(app).map_err(OffscreenRunnerError::from)?),
                pending: None,
            },
            #[cfg(any(
                feature = "render-diagnostics",
                all(
                    feature = "dev-runtime",
                    any(windows, target_os = "linux", target_os = "macos")
                )
            ))]
            pressure_epoch: Some(renderer.context().epoch().nonzero().get()),
            renderer,
            transition,
            readback: RefCell::new(FrameReadback::default()),
            primary,
            config,
            resolution: Default::default(),
            frame_index: 0,
            samples: TimingSamples::default(),
            window: None,
            resume_serial: 0,
        };
        if let Some(machine) = runner
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
            && machine.snapshot(None).gpu_epoch.is_none()
        {
            machine
                .record(nara_window::LifecycleEvent::DeviceAvailable {
                    epoch: runner.renderer.context().epoch().nonzero(),
                })
                .map_err(OffscreenRunnerError::from)?;
        }
        runner.adopt_pending_passes()?;
        let outcome = runner
            .runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(runner.transition.history.stats);
                    world.insert_resource(runner.renderer.idle_texture_cap());
                    crate::install_render_config(world, runner.renderer.context());
                    let result = configure(&mut runner.renderer, world);
                    world.insert_resource(runner.renderer.idle_texture_cap());
                    let resolved = world
                        .resource::<crate::ResolvedRenderConfig>()
                        .effective(world);
                    world.insert_resource(resolved);
                    result
                })
            })
            .map_err(OffscreenRunnerError::from)?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(
                OffscreenRunnerError::from(nara_app::RuntimeScopeError::Faulted { fault }).into(),
            );
        }
        outcome.output?;
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        runner.sync_health()?;
        Ok(runner)
    }
}

#[test]
fn offscreen_device_requirements_include_registered_shader_owners() {
    use nara_render_core::{
        ExtractedView, ViewPipelineId,
        gpu::{RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources, ViewStepId},
    };
    struct Owner(u8);
    impl RenderViewPass for Owner {
        fn pipeline_cache_fingerprint(&self) -> Option<[u8; 32]> {
            Some([self.0; 32])
        }
        fn plan(&self, _: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
    }
    let key = |byte| {
        let mut registry = RenderPassRegistry::default();
        registry
            .register_view_pass(ViewPipelineId::RENDER_3D, Owner(byte))
            .unwrap();
        OffscreenRunner::requirements_for_passes(None, &registry)
            .pipeline_cache
            .unwrap()
            .shader_fingerprint
    };
    assert_ne!(key(1), key(2));
}
