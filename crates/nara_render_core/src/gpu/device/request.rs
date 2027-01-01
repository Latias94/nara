use super::*;

impl GpuContext {
    /// Imports a host-owned device once. Clone the returned context to share the device binding,
    /// callbacks, tickets, and owner boundary with additional renderers and host consumers.
    /// The host forwards loss notifications and exposes uncaptured errors through its observer.
    pub fn from_shared(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        errors: Arc<dyn GpuDeviceErrors>,
    ) -> Self {
        let epoch = GpuEpoch::next().expect("GPU epoch counter exhausted");
        let hub = Arc::new(GpuCallbackHub::new(epoch));
        let ingress = Arc::downgrade(&hub.ingress);
        let loss_observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(ingress) = ingress.upgrade() {
                ingress.device_lost();
            }
        });
        errors.on_device_lost(&loss_observer);
        let ingress = Arc::downgrade(&hub.ingress);
        let error_observer: Arc<SharedGpuErrorObserver> = Arc::new(move |error| {
            if let Some(ingress) = ingress.upgrade() {
                ingress.record_error(error);
            }
        });
        let error_observer = errors
            .on_uncaptured_error(&error_observer)
            .then_some(error_observer);
        #[cfg(not(target_family = "wasm"))]
        let cap = match force_no_compute() {
            Ok(force) => force.then_some(GpuFeatureTier::DownlevelNoCompute),
            Err(error) => {
                hub.ingress.record_error(error.to_string());
                Some(GpuFeatureTier::DownlevelNoCompute)
            }
        };
        #[cfg(target_family = "wasm")]
        let cap = None;
        Self {
            binding: Arc::new(DeviceBinding {
                memoryless_attachments: guarantees_memoryless(&adapter.get_info()),
                capabilities: GpuCapabilitiesSummary::capture(&adapter, &device, cap),
                instance,
                adapter,
                device,
                queue,
                hub,
                #[cfg(feature = "gpu-resource-stats")]
                compute_buffer_creations: AtomicU64::new(0),
                pipeline_cache: OnceLock::new(),
                shared: Some(SharedSignals {
                    source: errors,
                    _loss_observer: loss_observer,
                    error_observer,
                    cursor: AtomicU64::new(0),
                }),
            }),
        }
    }

    /// Requests an application-owned GPU context before starting native rendering.
    #[cfg(not(target_family = "wasm"))]
    pub fn request(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async(instance, compatible_surface))
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async_with_requirements(
            instance,
            compatible_surface,
            requirements,
        ))
    }

    /// Requests a native device and enables the given immediate byte limit when supported.
    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_optional_immediates(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        immediate_size: u32,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements {
                optional_immediate_size: immediate_size,
                ..Default::default()
            },
        )
    }

    pub async fn request_async(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_async_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements::default(),
        )
        .await
    }

    pub async fn request_async_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_for_epoch(
            GpuEpoch::next()?,
            instance,
            compatible_surface,
            requirements,
            None,
            None,
        )
        .await
    }

    pub async fn request_for_epoch(
        epoch: GpuEpoch,
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        mut requirements: GpuDeviceRequirements,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        on_adapter: Option<&(dyn Fn() + Sync)>,
    ) -> Result<Self, WgpuRenderError> {
        #[cfg(target_family = "wasm")]
        let force_fallback_adapter = false;
        #[cfg(not(target_family = "wasm"))]
        let env = GpuEnvConfig::from_env()?;
        #[cfg(not(target_family = "wasm"))]
        let force_fallback_adapter = env.force_fallback_adapter;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface,
                force_fallback_adapter,
                #[cfg(not(target_family = "wasm"))]
                power_preference: power_preference(force_fallback_adapter),
                #[cfg(target_family = "wasm")]
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
        if let Some(on_adapter) = on_adapter {
            on_adapter();
        }
        let info = adapter.get_info();
        nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
            code: Some("nara.render.adapter".into()),
            location: None,
            severity: nara_core::DiagnosticSeverity::Info,
            message: format!(
                "GPU name={} backend={:?} device_type={:?} driver={} driver_info={}",
                info.name, info.backend, info.device_type, info.driver, info.driver_info
            ),
        });
        let supported_features = adapter.features();
        let optional_features = requirements.supported_optional_features(supported_features);
        let supported_limits = adapter.limits();
        #[cfg(not(target_family = "wasm"))]
        if env.force_no_compute {
            requirements.max_feature_tier = Some(GpuFeatureTier::DownlevelNoCompute);
        }
        let flags = adapter.get_downlevel_capabilities().flags;
        let incompatible =
            |error: WgpuRenderError| WgpuRenderError::DeviceRequirements(error.to_string());
        #[cfg(not(target_family = "wasm"))]
        if requirements.required_limits != wgpu::Limits::default()
            && !requirements.required_limits.check_limits(&supported_limits)
        {
            return Err(WgpuRenderError::DeviceRequirements(
                "mandatory limits exceed adapter capabilities".into(),
            ));
        }
        if requirements.required_limits == wgpu::Limits::default() {
            requirements.required_limits = resolve_device_limits_for_contract(
                &supported_limits,
                flags,
                info.backend,
                requirements.contract,
                requirements.strict_contract,
            )
            .map_err(incompatible)?;
        } else if requirements.strict_contract
            && requirements.contract != GpuShaderContract::Restricted
        {
            validate_core(&supported_limits, flags).map_err(incompatible)?;
            validate_core(&requirements.required_limits, flags).map_err(incompatible)?;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            validate_native_request(
                &info,
                requirements.required_features,
                supported_features,
                &requirements.required_limits,
            )
            .map_err(incompatible)?;
            requirements.required_features = submission::negotiate_native_material_submission(
                &info,
                optional_features,
                &supported_limits,
                flags,
                env.force_tier1
                    || requirements.max_feature_tier == Some(GpuFeatureTier::DownlevelNoCompute),
                requirements.required_features,
                &mut requirements.required_limits,
            );

            let optional_immediate_size = requirements.optional_immediate_size;
            if optional_immediate_size > requirements.required_limits.max_immediate_size
                && supported_features.contains(wgpu::Features::IMMEDIATES)
                && supported_limits.max_immediate_size >= optional_immediate_size
            {
                requirements
                    .required_features
                    .insert(wgpu::Features::IMMEDIATES);
                requirements.required_limits.max_immediate_size = optional_immediate_size;
            }
        }
        #[cfg(target_family = "wasm")]
        {
            requirements.required_features = web_device_features(
                &requirements,
                supported_features,
                &supported_limits,
                optional_features,
            )
            .map_err(incompatible)?;
        }
        #[cfg(not(target_family = "wasm"))]
        let experimental_features =
            requirements.negotiate_ray_query(info.backend, supported_features, &supported_limits);
        #[cfg(target_family = "wasm")]
        let experimental_features = wgpu::ExperimentalFeatures::disabled();
        #[cfg(not(target_family = "wasm"))]
        let memory_hints = env.resolve_memory_hints(requirements.memory_hints);
        #[cfg(target_family = "wasm")]
        let memory_hints = requirements.memory_hints;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nara_render"),
                experimental_features,
                required_features: requirements.required_features,
                required_limits: requirements.required_limits,
                memory_hints,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;

        let binding = Arc::new(DeviceBinding {
            memoryless_attachments: guarantees_memoryless(&adapter.get_info()),
            capabilities: GpuCapabilitiesSummary::capture(
                &adapter,
                &device,
                requirements.max_feature_tier,
            ),
            instance,
            adapter,
            device,
            queue,
            hub: Arc::new(GpuCallbackHub::new(epoch)),
            shared: None,
            #[cfg(feature = "gpu-resource-stats")]
            compute_buffer_creations: AtomicU64::new(0),
            pipeline_cache: OnceLock::new(),
        });
        binding.hub.set_wake_hook(wake);
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding.device.set_device_lost_callback(move |_, _| {
            if let Some(hub) = hub.upgrade() {
                hub.device_lost();
            }
        });
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding
            .device
            .on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if let Some(hub) = hub.upgrade() {
                    hub.uncaptured_error(error);
                }
            }));

        let context = Self { binding };
        if let Some(config) = requirements.pipeline_cache.as_ref() {
            context.install_pipeline_cache(config);
        }
        Ok(context)
    }
}
