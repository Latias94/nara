//! Trusted native adapters. The graph owns submission and keeps textures alive until retirement.
//! Adapters may only use borrowed views and the encoder during encode. Handle cloning makes
//! this a lifecycle contract, not a sandbox for untrusted implementations.
pub use nara_render_core::gpu::external_upscaler::*;
use nara_render_core::gpu::{GpuEpoch, RenderPassRegistry, WgpuRenderError};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
mod lifecycle;
pub use lifecycle::ExternalSession;

impl NativeReconstructionDispatcher for ExternalUpscalerRegistry {
    fn explicit_recovery(
        &self,
        view: nara_render_core::gpu::TemporalViewId,
        backend: u64,
    ) -> Option<UpscalerRecovery> {
        self.session.as_ref()?.recovery(view, backend)
    }
    fn backend(&mut self, id: u64) -> Option<&mut dyn ExternalUpscalerBackend> {
        self.get_mut(id)
    }
    fn reset_device(&mut self, epoch: GpuEpoch) {
        Self::reset_device(self, epoch);
    }
}

/// Device-local adapters live with the registered camera pipeline. No Send bound is required.
#[derive(Default)]
pub struct ExternalUpscalerRegistry {
    backends: BTreeMap<u64, lifecycle::Adapter>,
    session: Option<ExternalSession>,
}

impl ExternalUpscalerRegistry {
    pub const fn new() -> Self {
        Self {
            backends: BTreeMap::new(),
            session: None,
        }
    }

    /// Opt into device-thread recording. Built-in passes remain transferable without this hook.
    pub fn install(self, passes: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        passes.install_native_reconstruction(self)
    }

    pub fn get(passes: &mut RenderPassRegistry) -> Option<&mut dyn NativeReconstructionDispatcher> {
        passes.native_reconstruction_mut()
    }

    pub fn register(
        &mut self,
        backend: Box<dyn ExternalUpscalerBackend>,
    ) -> Result<(), ExternalUpscalerError> {
        let id = backend.id();
        let std::collections::btree_map::Entry::Vacant(entry) = self.backends.entry(id) else {
            return Err(ExternalUpscalerError::DuplicateBackend(id));
        };
        entry.insert(lifecycle::Adapter(Rc::new(RefCell::new(backend))));
        Ok(())
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut dyn ExternalUpscalerBackend> {
        self.backends
            .get_mut(&id)
            .map(|b| b as &mut dyn ExternalUpscalerBackend)
    }

    pub fn reset_device(&mut self, epoch: GpuEpoch) {
        if let Some(session) = &self.session {
            session.reset(epoch);
        }
        for backend in self.backends.values_mut() {
            backend.reset_device(epoch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    thread_local! {static RESET: std::cell::Cell<Option<GpuEpoch>>= const {std::cell::Cell::new(None)};}
    struct Local(Rc<u64>);
    impl ExternalUpscalerBackend for Local {
        fn id(&self) -> u64 {
            *self.0
        }
        fn probe(
            &self,
            _: &ExternalUpscalerRequest,
        ) -> Result<ExternalUpscalerSupport, ExternalUpscalerError> {
            Err(ExternalUpscalerError::Unsupported)
        }
        fn prepare(
            &mut self,
            _: &wgpu::Device,
            _: &ExternalUpscalerPlan,
        ) -> Result<ExternalUpscalerInstance, ExternalUpscalerError> {
            unreachable!()
        }
        fn encode(
            &mut self,
            _: ExternalUpscalerInstance,
            _: &mut wgpu::CommandEncoder,
            _: ExternalUpscalerFrame<'_>,
        ) -> Result<ExternalUpscalerAttempt, ExternalUpscalerError> {
            unreachable!()
        }
        fn settle(&mut self, _: ExternalUpscalerAttempt, _: ExternalUpscalerOutcome) {
            unreachable!()
        }
        fn retire_view(&mut self, _: ExternalUpscalerInstance) {
            unreachable!()
        }
        fn reset_device(&mut self, epoch: GpuEpoch) {
            RESET.with(|value| value.set(Some(epoch)));
        }
    }

    #[test]
    fn lost_device_resets_the_installed_dispatcher() {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let gpu = nara_render_core::gpu::GpuContext::request(wgpu::Instance::new(descriptor), None)
            .unwrap();
        let epoch = gpu.epoch();
        let mut renderer = nara_render_core::gpu::Renderer::new(gpu);
        let mut registry = ExternalUpscalerRegistry::new();
        registry.register(Box::new(Local(Rc::new(42)))).unwrap();
        registry.install(renderer.passes_mut()).unwrap();
        let mut passes = renderer.retire_lost();
        assert_eq!(RESET.with(|v| v.take()), Some(epoch));
        assert_eq!(
            passes
                .native_reconstruction_mut()
                .unwrap()
                .backend(42)
                .unwrap()
                .id(),
            42
        );
    }
    #[test]
    fn local_backends_follow_registry_ownership() {
        let mut passes = RenderPassRegistry::default();
        assert!(passes.supports_pipelined_execution());
        let mut pending = RenderPassRegistry::default();
        let id = Rc::new(42);
        let mut registry = ExternalUpscalerRegistry::new();
        registry.register(Box::new(Local(id.clone()))).unwrap();
        assert_eq!(
            registry.register(Box::new(Local(id.clone()))),
            Err(ExternalUpscalerError::DuplicateBackend(42))
        );
        registry.install(&mut pending).unwrap();
        passes.append(&mut pending).unwrap();
        assert!(!passes.supports_pipelined_execution());
        assert!(ExternalUpscalerRegistry::get(&mut pending).is_none());
        assert_eq!(
            ExternalUpscalerRegistry::get(&mut passes)
                .unwrap()
                .backend(42)
                .unwrap()
                .id(),
            42
        );
        ExternalUpscalerRegistry::new()
            .install(&mut pending)
            .unwrap();
        assert!(passes.append(&mut pending).is_err());
        assert!(ExternalUpscalerRegistry::get(&mut pending).is_some());
        drop(passes);
        assert_eq!(Rc::strong_count(&id), 1);
    }
}
