//! Shared GI tracing policy. A scene snapshot lives only for extraction and recording.
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::PipelineTarget;
use nara_render_core::gpu::{GpuContext, ray_tracing::ActiveRtScene};
use std::sync::{Arc, Mutex, MutexGuard};

// Match RtSceneCollector's lossy high-layer encoding. An empty view sees nothing.
pub(super) fn ray_mask(bits: u64) -> u8 {
    match bits as u8 {
        0 if bits != 0 => u8::MAX,
        low => low,
    }
}

#[derive(Clone)]
pub(super) struct Status<T>(Arc<Mutex<Option<T>>>);
impl<T> Default for Status<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}
impl<T> Status<T> {
    pub(super) fn lock(&self) -> MutexGuard<'_, Option<T>> {
        self.0.lock().unwrap_or_else(|error| {
            let mut guard = error.into_inner();
            *guard = None;
            self.0.clear_poison();
            guard
        })
    }
}

pub(super) struct TracePipeline {
    portable: wgpu::ComputePipeline,
    portable_workgroup: [u32; 3],
    #[cfg(not(target_family = "wasm"))]
    hardware: Option<nara_render_3d::RtTracePipeline>,
}

#[cfg(not(target_family = "wasm"))]
pub(super) struct RayQuery<'a> {
    pub label: &'static str,
    pub source: fn() -> &'static str,
    pub inputs: &'static [wgpu::BindGroupLayoutEntry],
    pub scene: &'a [wgpu::BindGroupLayoutEntry],
    pub workgroup: [u32; 3],
    pub shared_bytes: u32,
}

pub(super) struct Selected<'a> {
    pub pipeline: &'a wgpu::ComputePipeline,
    pub workgroup: [u32; 3],
    pub scene: Option<wgpu::BindGroup>,
    pub backend: Result<(u32, u32), &'static str>,
}

impl TracePipeline {
    pub(super) fn new(portable: wgpu::ComputePipeline, portable_workgroup: [u32; 3]) -> Self {
        Self {
            portable,
            portable_workgroup,
            #[cfg(not(target_family = "wasm"))]
            hardware: None,
        }
    }
    pub(super) fn prune(&mut self, active: Option<&ActiveRtScene>) {
        #[cfg(target_family = "wasm")]
        let _ = active;
        #[cfg(not(target_family = "wasm"))]
        if let Some(hw) = &mut self.hardware {
            hw.begin_frame();
            hw.retain_scene(active.map(|a| a.0.as_ref()));
        }
    }
    pub(super) fn select(
        &mut self,
        gpu: &GpuContext,
        active: Option<&ActiveRtScene>,
        #[cfg(not(target_family = "wasm"))] spec: RayQuery<'_>,
    ) -> Selected<'_> {
        let fallback = |reason| Selected {
            pipeline: &self.portable,
            workgroup: self.portable_workgroup,
            scene: None,
            backend: Err(reason),
        };
        #[cfg(target_family = "wasm")]
        {
            let _ = (gpu, active);
            fallback("inline ray queries unavailable on WebGPU")
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if !gpu.supports_inline_ray_query() {
                return fallback("inline ray queries unavailable on this device");
            }
            let Some(active) = active else {
                return fallback("no active ray tracing scene");
            };
            let Some(scene) = active.snapshot(gpu.epoch()) else {
                return fallback("empty scene or mismatched GPU epoch");
            };
            if self.hardware.is_none()
                && PipelineTarget::admit_compute(
                    gpu,
                    spec.label,
                    &[spec.inputs, spec.scene],
                    spec.workgroup,
                    spec.shared_bytes,
                )
                .is_err()
            {
                return fallback("ray query layout exceeds the device contract");
            }
            let hw = self.hardware.get_or_insert_with(|| {
                nara_render_3d::RtTracePipeline::new(
                    gpu.device(),
                    spec.label,
                    spec.scene.len() == 2,
                    |layout| {
                        crate::compute_pipeline_with_groups(
                            gpu.device(),
                            gpu.pipeline_cache(),
                            spec.label,
                            (spec.source)(),
                            [&self.portable.get_bind_group_layout(0), layout],
                        )
                    },
                )
            });
            let (group, _) = hw.group(gpu.device(), &scene);
            Selected {
                pipeline: &hw.pipeline,
                workgroup: spec.workgroup,
                scene: Some(group),
                backend: Ok((scene.instance_count, scene.blas_count)),
            }
        }
    }
}

#[test]
fn ray_masks_match_instance_encoding() {
    assert_eq!(
        [0, 1, 0x109, 128, 256, u64::MAX].map(ray_mask),
        [0, 1, 9, 128, 255, 255]
    );
}
#[test]
fn poison_discards_the_uncommitted_backend_and_recovers() {
    let status = Status::default();
    let _ = std::panic::catch_unwind(|| {
        let mut guard = status.lock();
        *guard = Some(3);
        panic!("interrupted");
    });
    assert_eq!(*status.lock(), None);
    *status.lock() = Some(4);
    assert_eq!(*status.lock(), Some(4));
}
