use std::sync::{Arc, Mutex};

use super::{UPDATE_ENTRIES, compute_entry, shader};
use nara_render_core::gpu::{
    GpuContext, bind_group,
    ray_tracing::{ActiveRtScene, RtGeometryMeta, RtSceneSnapshot},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DdgiTracingBackend {
    HardwareRayQuery {
        instance_count: u32,
        blas_count: u32,
    },
    ScreenAndProxyFallback {
        reason: &'static str,
    },
}

/// Backend of the last recorded DDGI update across views. The renderer extracts
/// through a shared World, so clones publish to the same world-local status.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct DdgiRuntimeStatus(Arc<Mutex<Option<DdgiTracingBackend>>>);

impl DdgiRuntimeStatus {
    /// None until a view has actually dispatched a probe update.
    pub fn backend(&self) -> Option<DdgiTracingBackend> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn publish(&self, backend: DdgiTracingBackend) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    }
}

pub(super) struct UpdatePipeline<'a> {
    pub pipeline: &'a wgpu::ComputePipeline,
    pub scene: Option<&'a wgpu::BindGroup>,
    pub backend: DdgiTracingBackend,
}

pub(super) struct HardwareUpdate {
    pipeline: wgpu::ComputePipeline,
    // The builder pairs each table with one TLAS for its entire lifetime.
    groups: Vec<(wgpu::Buffer, wgpu::BindGroup)>,
}

impl HardwareUpdate {
    fn new(gpu: &GpuContext) -> Self {
        let entries = [
            compute_entry(
                0,
                wgpu::BindingType::AccelerationStructure {
                    vertex_return: false,
                },
            ),
            compute_entry(
                1,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(size_of::<RtGeometryMeta>() as u64),
                },
            ),
        ];
        let pipeline = crate::compute_pipeline_with_groups(
            gpu.device(),
            gpu.pipeline_cache(),
            "nara_3d_ddgi_update_rt",
            shader::DDGI_UPDATE_RT(),
            [&UPDATE_ENTRIES, &entries],
        );
        Self {
            pipeline,
            groups: Vec::with_capacity(2),
        }
    }

    fn bind(&mut self, gpu: &GpuContext, scene: &RtSceneSnapshot) -> UpdatePipeline<'_> {
        let index = self
            .groups
            .iter()
            .position(|(buffer, _)| buffer == &scene.meta_buffer)
            .unwrap_or_else(|| {
                let group = bind_group(
                    gpu.device(),
                    "nara_3d_ddgi_rt_scene",
                    &self.pipeline.get_bind_group_layout(1),
                    &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: scene.tlas.as_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: scene.meta_buffer.as_entire_binding(),
                        },
                    ],
                );
                if self.groups.len() == 2 {
                    self.groups.remove(0);
                }
                self.groups.push((scene.meta_buffer.clone(), group));
                self.groups.len() - 1
            });
        UpdatePipeline {
            pipeline: &self.pipeline,
            scene: Some(&self.groups[index].1),
            backend: DdgiTracingBackend::HardwareRayQuery {
                instance_count: scene.instance_count,
                blas_count: scene.blas_count,
            },
        }
    }
}

pub(super) fn select<'a>(
    gpu: &GpuContext,
    active: Option<&ActiveRtScene>,
    update: &'a wgpu::ComputePipeline,
    update_rt: &'a mut Option<HardwareUpdate>,
) -> UpdatePipeline<'a> {
    let reason = match active {
        None => "no active ray tracing scene",
        Some(_) if !gpu.supports_inline_ray_query() => {
            "inline ray queries unavailable on this device"
        }
        Some(active) => {
            if let Some(scene) = active.snapshot(gpu.epoch()) {
                return update_rt
                    .get_or_insert_with(|| HardwareUpdate::new(gpu))
                    .bind(gpu, &scene);
            } else {
                "empty scene or mismatched GPU epoch"
            }
        }
    };
    if let Some(rt) = update_rt {
        rt.groups.clear();
    }
    UpdatePipeline {
        pipeline: update,
        scene: None,
        backend: DdgiTracingBackend::ScreenAndProxyFallback { reason },
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn hardware_update_preserves_the_probe_abi_and_lowers_on_metal() {
    use wgpu::naga::{
        self, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let source = shader::DDGI_UPDATE_RT();
    let module = naga::front::wgsl::parse_str(source).unwrap();
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    assert_eq!(module.entry_points.len(), 1);
    assert_eq!(module.entry_points[0].workgroup_size, [64, 1, 1]);
    let mut bindings = 0;
    for (handle, var) in module.global_variables.iter() {
        let Some(binding) = var.binding else { continue };
        assert!(!info.get_entry_point(0)[handle].is_empty());
        bindings += 1;
        let ty = &module.types[var.ty].inner;
        match (binding.group, binding.binding) {
            (0, slot) => assert_eq!(UPDATE_ENTRIES[slot as usize].binding, slot),
            (1, 0) => assert!(matches!(
                ty,
                TypeInner::AccelerationStructure {
                    vertex_return: false
                }
            )),
            (1, 1) => assert!(matches!(ty, TypeInner::Array { stride: 64, .. })),
            _ => panic!("unexpected RT binding {binding:?}"),
        }
    }
    assert_eq!(bindings, UPDATE_ENTRIES.len() + 2);

    #[cfg(target_os = "macos")]
    {
        use naga::back::msl;
        let mut resources = msl::EntryPointResources {
            sizes_buffer: Some(4),
            ..Default::default()
        };
        for binding in module
            .global_variables
            .iter()
            .filter_map(|(_, v)| v.binding)
        {
            let mut target = msl::BindTarget::default();
            match (binding.group, binding.binding) {
                (0, 0) => target.buffer = Some(0),
                (0, 8) => target.buffer = Some(1),
                (1, slot) => target.buffer = Some(2 + slot as u8),
                (_, slot) => target.texture = Some(slot as u8),
            }
            resources.resources.insert(binding, target);
        }
        let options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            per_entry_point_map: [("main".into(), resources)].into(),
            ..Default::default()
        };
        let (_, translation) =
            msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        translation.entry_point_names[0].as_ref().unwrap();
    }
}
