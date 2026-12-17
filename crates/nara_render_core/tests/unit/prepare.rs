#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use crate as render_core;

// This existing test module is attached at the library root.
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
#[path = "../support/gpu.rs"]
pub(crate) mod gpu;

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub(crate) mod gpu_fixtures {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use crate::gpu::{GpuContext, wgpu};

    use super::gpu::{SharedGpu, instance_descriptor, request_shared_gpu};

    static NO_BC_GPU: OnceLock<SharedGpu> = OnceLock::new();
    static ERROR_SCOPE_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn no_bc_gpu() -> GpuContext {
        NO_BC_GPU
            .get_or_init(|| {
                request_shared_gpu(instance_descriptor(None), Some(wgpu::Features::empty()))
                    .unwrap()
            })
            .context()
    }

    pub(crate) fn lock_error_scopes() -> MutexGuard<'static, ()> {
        ERROR_SCOPE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}
