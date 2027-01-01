#[cfg(feature = "gpu-resource-stats")]
use std::cell::RefCell;

pub use nara_render_settings::WgpuNativeWorkStats;

/// Combine independent encoder observations, including direct upload accounting.
#[cfg(any(not(target_family = "wasm"), feature = "gpu-resource-stats"))]
pub fn merge_work_stats(dst: &mut WgpuNativeWorkStats, src: WgpuNativeWorkStats) {
    macro_rules! add {
        ($($field:ident),+ $(,)?) => {
            $(dst.$field = dst.$field.saturating_add(src.$field);)+
        };
    }
    add!(
        pass_allocation_bytes,
        created_buffer_calls,
        created_texture_calls,
        created_geometry_bind_group_calls,
        created_post_process_bind_group_calls,
        created_other_bind_group_calls,
        created_pipeline_calls,
        issued_buffer_write_calls,
        issued_texture_write_calls,
        total_uploaded_bytes,
        static_morph_uploaded_bytes,
        draw_data_uploaded_bytes,
        dirty_draw_slots
    );
}

/// Scoped tasks may run on the calling thread. Always restore its previous observer.
#[cfg(not(target_family = "wasm"))]
pub fn record_with_work_scope<T>(
    _device: &wgpu::Device,
    f: impl FnOnce() -> T,
) -> (T, WgpuNativeWorkStats) {
    #[cfg(feature = "gpu-resource-stats")]
    let scope = FrameWorkScope::begin(_device);
    let result = f();
    #[cfg(feature = "gpu-resource-stats")]
    {
        let mut stats = WgpuNativeWorkStats::default();
        scope.collect(&mut stats);
        (result, stats)
    }
    #[cfg(not(feature = "gpu-resource-stats"))]
    (result, WgpuNativeWorkStats::default())
}

#[cfg(all(test, feature = "gpu-resource-stats", not(target_family = "wasm")))]
#[test]
fn worker_scopes_restore_parent_and_merge_once() {
    let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
        label: Some("nara_test_work"),
        ..Default::default()
    });
    let ((), stats) = record_with_work_scope(&device, || {
        observe_bind_group(&device, BindGroupKind::Geometry);
        let workers = nara_app::tasks::compute_pool().scope(|scope| {
            for size in [4, 8] {
                let device = &device;
                scope.spawn(async move {
                    record_with_work_scope(device, || {
                        observe_bind_group(device, BindGroupKind::PostProcess);
                        observe_work(device, |work| {
                            work.record_upload(size);
                            work.dirty_draw_slots += 1;
                        });
                    })
                    .1
                });
            }
        });
        for worker in workers {
            observe_work(&device, |parent| merge_work_stats(parent, worker));
        }
        observe_bind_group(&device, BindGroupKind::Other);
    });
    assert_eq!(stats.total_bind_group_calls(), 4);
    assert_eq!(stats.created_post_process_bind_group_calls, 2);
    assert_eq!(stats.total_uploaded_bytes, 12);
    assert_eq!(stats.dirty_draw_slots, 2);
}

/// The renderer budget charged for a bind group allocation.
#[derive(Clone, Copy, Debug, Default)]
pub enum BindGroupKind {
    Geometry,
    PostProcess,
    #[default]
    Other,
}

// Shared descriptor helpers take a device and are used by passes in several crates. Attribute
// their calls to the active render submission on its recording thread, including cache misses.
#[cfg(feature = "gpu-resource-stats")]
thread_local! {
    static FRAME_WORK: RefCell<Option<ObservedWork>> = const { RefCell::new(None) };
}

#[cfg(feature = "gpu-resource-stats")]
struct ObservedWork {
    device: wgpu::Device,
    stats: WgpuNativeWorkStats,
    next_kind: BindGroupKind,
}

#[cfg(feature = "gpu-resource-stats")]
pub(in crate::gpu) struct FrameWorkScope(Option<ObservedWork>);

#[cfg(feature = "gpu-resource-stats")]
impl FrameWorkScope {
    pub(in crate::gpu) fn begin(device: &wgpu::Device) -> Self {
        Self(FRAME_WORK.replace(Some(ObservedWork {
            device: device.clone(),
            stats: WgpuNativeWorkStats::default(),
            next_kind: BindGroupKind::Other,
        })))
    }

    pub(in crate::gpu) fn collect(self, work: &mut WgpuNativeWorkStats) {
        let observed = FRAME_WORK.with_borrow(|active| active.as_ref().unwrap().stats);
        merge_work_stats(work, observed);
    }
}

#[cfg(feature = "gpu-resource-stats")]
pub(in crate::gpu) fn classify_next_bind_group(device: &wgpu::Device, kind: BindGroupKind) {
    FRAME_WORK.with_borrow_mut(|active| {
        if let Some(active) = active.as_mut().filter(|active| &active.device == device) {
            active.next_kind = kind;
        }
    });
}

#[cfg(feature = "gpu-resource-stats")]
pub(in crate::gpu) fn next_bind_group(device: &wgpu::Device) -> BindGroupKind {
    FRAME_WORK.with_borrow_mut(|active| {
        active
            .as_mut()
            .filter(|active| &active.device == device)
            .map_or(BindGroupKind::Other, |active| {
                std::mem::take(&mut active.next_kind)
            })
    })
}

#[cfg(feature = "gpu-resource-stats")]
pub(in crate::gpu) fn observe_bind_group(device: &wgpu::Device, kind: BindGroupKind) {
    observe_work(device, |work| match kind {
        BindGroupKind::Geometry => work.created_geometry_bind_group_calls += 1,
        BindGroupKind::PostProcess => work.created_post_process_bind_group_calls += 1,
        BindGroupKind::Other => work.created_other_bind_group_calls += 1,
    });
}

#[cfg(feature = "gpu-resource-stats")]
impl Drop for FrameWorkScope {
    fn drop(&mut self) {
        FRAME_WORK.replace(self.0.take());
    }
}

#[cfg(feature = "gpu-resource-stats")]
pub(in crate::gpu) fn observe_work(
    device: &wgpu::Device,
    record: impl FnOnce(&mut WgpuNativeWorkStats),
) {
    FRAME_WORK.with_borrow_mut(|active| {
        if let Some(active) = active.as_mut().filter(|active| &active.device == device) {
            record(&mut active.stats);
        }
    });
}

#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(in crate::gpu) fn classify_next_bind_group(_: &wgpu::Device, _: BindGroupKind) {}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(in crate::gpu) fn next_bind_group(_: &wgpu::Device) -> BindGroupKind {
    BindGroupKind::Other
}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(in crate::gpu) fn observe_bind_group(_: &wgpu::Device, _: BindGroupKind) {}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(in crate::gpu) fn observe_work(_: &wgpu::Device, _: impl FnOnce(&mut WgpuNativeWorkStats)) {}

/// Logs a GPU resource allocation when `NARA_TRACE_GPU_ALLOCS=1` is set on native builds
/// with `gpu-resource-stats`. Compiles to a no-op otherwise.
#[inline]
pub fn trace_gpu_alloc(kind: &str, label: Option<&str>, detail: std::fmt::Arguments<'_>) {
    #[cfg(all(feature = "gpu-resource-stats", not(target_family = "wasm")))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ENABLED
            .get_or_init(|| std::env::var_os("NARA_TRACE_GPU_ALLOCS").is_some_and(|v| v == "1"))
        {
            eprintln!(
                "[nara_gpu_alloc] kind={kind} label={} {detail}",
                label.unwrap_or("<unnamed>")
            );
        }
    }
    #[cfg(not(all(feature = "gpu-resource-stats", not(target_family = "wasm"))))]
    let _ = (kind, label, detail);
}

/// Creates a compute pipeline and records the call during a Nara render submission.
pub fn create_compute_pipeline(
    device: &wgpu::Device,
    descriptor: &wgpu::ComputePipelineDescriptor<'_>,
) -> wgpu::ComputePipeline {
    observe_work(device, |work| work.created_pipeline_calls += 1);
    device.create_compute_pipeline(descriptor)
}

// A second value in this namespace makes the disabled test build fail if
// the production TLS declaration ever loses its feature gate.
#[cfg(all(test, not(feature = "gpu-resource-stats")))]
const FRAME_WORK: () = ();
#[cfg(all(test, not(feature = "gpu-resource-stats")))]
#[test]
fn disabled_profiler_has_no_frame_work_tls() {
    let () = FRAME_WORK;
}
