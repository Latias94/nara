use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_ecs::World;
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{
        GpuAllocationId, GraphResourceKey, PooledTextureDescriptor, ResidencyBindGroupCache,
        ViewResourceMap, ViewTarget, WgpuRenderError, bind_group, buffer_binding, texture_binding,
    },
};

use crate::{
    SscsSettings,
    screen::{ScreenCamera, viewport_extent},
};

use nara_render_core::gpu::ray_tracing::ActiveRtScene;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SscsTracingBackend {
    HardwareRayQuery {
        instance_count: u32,
        blas_count: u32,
    },
    ScreenSpaceFallback {
        reason: &'static str,
    },
}

/// World-local diagnostics shared with the renderer during read-only extraction.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct SscsRuntimeStatus(Arc<Mutex<Option<SscsTracingBackend>>>);

impl SscsRuntimeStatus {
    /// Backend of the last recorded dispatch across views, or None before first use.
    pub fn backend(&self) -> Option<SscsTracingBackend> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, backend: SscsTracingBackend) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    }
}

const LABEL: &str = "nara_3d_contact_shadows";
pub(super) const RT_ENTRIES: [wgpu::BindGroupLayoutEntry; 1] = [super::compute_entry(
    0,
    wgpu::BindingType::AccelerationStructure {
        vertex_return: false,
    },
)];
pub(super) const ENTRIES: [wgpu::BindGroupLayoutEntry; 3] = [
    super::compute_entry(0, super::uniform::<ContactView>()),
    super::compute_entry(1, super::sampled(wgpu::TextureSampleType::Depth)),
    super::compute_entry(2, super::storage(wgpu::TextureFormat::R32Float)),
];

type SscsViewKey = (RenderTarget, RenderViewId);
type SscsGroupKey = [(wgpu::TextureView, Option<GpuAllocationId>); 2];

struct SscsViewGpu {
    recording_stamp: RenderPresentationStamp,
    published_stamp: Option<RenderPresentationStamp>,
    uniform: wgpu::Buffer,
    groups: ResidencyBindGroupCache<SscsGroupKey>,
}

#[derive(Default)]
pub(super) struct ContactShadows {
    settings: HashMap<RenderViewId, SscsSettings>,
    pipeline: Option<wgpu::ComputePipeline>,
    pipeline_rt: Option<wgpu::ComputePipeline>,
    scene: Option<ActiveRtScene>,
    status: Option<SscsRuntimeStatus>,
    scene_groups: nara_render_core::gpu::post_process::BindingCache<wgpu::Buffer, wgpu::BindGroup>,
    frame: u64,
    views: ViewResourceMap<SscsViewKey, SscsViewGpu>,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ContactView {
    camera: ScreenCamera,
    toward_light: [f32; 4],
    settings: [f32; 4],
    caster: [u32; 4],
}

impl RenderFeature3d for ContactShadows {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::SCREEN_DEPTH
                | FeatureFlags::COMPUTE_ONLY
                | FeatureFlags::REQUIRE_SHADOW_CASCADES,
            shared_writes: &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Compute,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.scene = world.get_resource::<ActiveRtScene>().cloned();
        self.status = world.get_resource::<SscsRuntimeStatus>().cloned();
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    let settings = world.get::<SscsSettings>(view.camera_entity)?.sanitized();
                    settings.is_active().then_some((view.id, settings))
                }),
        );
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.frame = self.frame.saturating_add(1);
        self.scene_groups.prune(self.frame);
        let targets = world.get_resource::<nara_render_core::RenderImageTargets>();
        let retained = |target| targets.is_some_and(|targets| targets.is_retained_target(target));
        self.views.begin_retaining(
            ViewTarget::Output,
            frames,
            complete,
            |v| {
                v.groups.begin_frame();
                true
            },
            retained,
        );
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.settings.contains_key(&view.id)
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        Some(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            ..PooledTextureDescriptor::target(viewport_extent(view)?, wgpu::TextureFormat::R32Float)
        })
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let settings = self.settings[&view.view.id];
        let caster = view
            .directional_shadow_caster
            .ok_or(WgpuRenderError::InvalidTarget(
                "contact shadows require a directional caster",
            ))?;
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "contact shadows require resolved depth",
        ))?;
        let (output, output_id) = board.write(Render3dShared::CONTACT_SHADOWS)?;
        let extent = crate::screen::dispatch_extent(view.view).ok_or(
            WgpuRenderError::InvalidTarget("invalid contact shadow viewport"),
        )?;
        let mut uniform_data = ContactView {
            camera: ScreenCamera::new(view),
            toward_light: caster.toward_light.extend(0.0).to_array(),
            settings: [
                settings.max_distance,
                settings.thickness,
                settings.fade_start,
                settings.intensity,
            ],
            caster: [caster.index + 1, settings.step_count, 0, 0],
        };
        let context = gpu.gpu_context();
        let rt = if !context.supports_inline_ray_query() {
            Err("inline ray queries unavailable on this device")
        } else {
            self.scene
                .as_ref()
                .ok_or("no active ray tracing scene")
                .and_then(|active| {
                    active
                        .snapshot(context.epoch())
                        .ok_or("empty scene or mismatched GPU epoch")
                })
        };
        let (pipeline, scene_group, backend, workgroup) = match rt {
            Ok(scene) => {
                uniform_data.caster[1..]
                    .copy_from_slice(&view.raster_origin().to_array().map(f32::to_bits));
                if self.pipeline_rt.is_none() {
                    nara_render_core::gpu::PipelineTarget::admit_compute(
                        context,
                        "nara_3d_contact_shadows_rt",
                        &[&ENTRIES, &RT_ENTRIES],
                        crate::shader::SSCS_RT_MAIN_WORKGROUP_SIZE,
                        0,
                    )?;
                }
                let pipeline = self.pipeline_rt.get_or_insert_with(|| {
                    super::compute_pipeline_with_groups(
                        gpu.device(),
                        gpu.pipeline_cache(),
                        "nara_3d_contact_shadows_rt",
                        crate::shader::SSCS_RT(),
                        [&ENTRIES[..], &RT_ENTRIES],
                    )
                });
                let group = self
                    .scene_groups
                    .get_or_create(&scene.meta_buffer, self.frame, || {
                        bind_group(
                            gpu.device(),
                            "nara_sscs_rt_scene",
                            &pipeline.get_bind_group_layout(1),
                            &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: scene.tlas.as_binding(),
                            }],
                        )
                    });
                (
                    pipeline,
                    Some(group),
                    SscsTracingBackend::HardwareRayQuery {
                        instance_count: scene.instance_count,
                        blas_count: scene.blas_count,
                    },
                    crate::shader::SSCS_RT_MAIN_WORKGROUP_SIZE,
                )
            }
            Err(reason) => {
                self.scene_groups.clear();
                if self.pipeline.is_none() {
                    nara_render_core::gpu::PipelineTarget::admit_compute(
                        context,
                        LABEL,
                        &[&ENTRIES],
                        crate::shader::SSCS_MAIN_WORKGROUP_SIZE,
                        0,
                    )?;
                }
                let pipeline = self.pipeline.get_or_insert_with(|| {
                    super::compute_pipeline(
                        gpu.device(),
                        gpu.pipeline_cache(),
                        LABEL,
                        crate::shader::SSCS(),
                        &ENTRIES,
                    )
                });
                (
                    pipeline,
                    None,
                    SscsTracingBackend::ScreenSpaceFallback { reason },
                    crate::shader::SSCS_MAIN_WORKGROUP_SIZE,
                )
            }
        };
        let stamp = gpu.frame_packet().presentation_stamp();
        let key = (gpu.frame_packet().target().logical_id(), view.view.id);
        let epoch = gpu.epoch;
        let view_gpu = self.views.try_prepare(
            key,
            stamp,
            |_| true,
            || {
                Ok::<_, WgpuRenderError>(SscsViewGpu {
                    recording_stamp: stamp,
                    published_stamp: None,
                    uniform: gpu
                        .uploads()
                        .create_buffer(
                            &wgpu::BufferDescriptor {
                                label: Some(LABEL),
                                size: size_of::<ContactView>() as u64,
                                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                                mapped_at_creation: false,
                            },
                            None,
                        )?
                        .get(epoch)?
                        .clone(),
                    groups: ResidencyBindGroupCache::new(8, 3),
                })
            },
        )?;
        view_gpu.recording_stamp = stamp;
        gpu.write_buffer(&view_gpu.uniform, 0, bytemuck::bytes_of(&uniform_data));
        let group_key: SscsGroupKey = [
            (depth.clone(), view.opaque_depth_residency),
            (output.clone(), Some(output_id)),
        ];
        let device = gpu.device();
        let uniform_buf = &view_gpu.uniform;
        let group = view_gpu.groups.optional(
            group_key,
            [view.opaque_depth_residency, Some(output_id)],
            || {
                bind_group(
                    device,
                    LABEL,
                    &pipeline.get_bind_group_layout(0),
                    &[
                        buffer_binding(
                            0,
                            uniform_buf,
                            0,
                            wgpu::BufferSize::new(size_of::<ContactView>() as u64),
                        ),
                        texture_binding(1, depth),
                        texture_binding(2, output),
                    ],
                )
            },
        );
        gpu.insert_debug_marker("3d.sscs");
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(LABEL),
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        if let Some(group) = scene_group {
            pass.set_bind_group(1, group, &[]);
        }
        let [x, y, z] = crate::shader::dispatch::dispatch_workgroups_2d(
            [extent.width, extent.height],
            workgroup,
        );
        pass.dispatch_workgroups(x, y, z);
        if let Some(status) = &self.status {
            status.publish(backend);
        }
        Ok(())
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if self
            .views
            .finish_target(ViewTarget::Output, frame, submitted)
        {
            let target = frame.target().logical_id();
            let stamp = frame.presentation_stamp();
            self.views.retain(|&(resident, id), view| {
                if resident != target {
                    return true;
                }
                if view.recording_stamp == stamp
                    && self.settings.contains_key(&id)
                    && frame.views().iter().any(|v| v.id == id)
                {
                    view.published_stamp = Some(stamp);
                    true
                } else {
                    false
                }
            });
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.views.retain(|&(target, _), view| {
            view.published_stamp
                .is_none_or(|stamp| !retired(target, stamp))
        });
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.pipeline_rt = None;
        self.scene_groups.clear();
        self.scene = None;
        self.views.clear();
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn retained_contact_shadows_survive_only_until_release() {
    use nara_render_core::{
        Extent2d, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderImageTargets,
    };
    let gpu = nara_render_core::gpu::GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        }),
        None,
    )
    .unwrap();
    let mut world = World::new();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, Extent2d::new(8, 8).unwrap()).unwrap());
    targets.retain_target(image);
    world.insert_resource(targets);
    let mut shadows = ContactShadows::default();
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let key = (
        RenderTarget::Image(image),
        RenderViewId::try_acquire().unwrap(),
    );
    shadows.views.prepare(
        key,
        stamp,
        |_| false,
        || SscsViewGpu {
            recording_stamp: stamp,
            published_stamp: Some(stamp),
            uniform: gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM,
                mapped_at_creation: false,
            }),
            groups: ResidencyBindGroupCache::new(8, 3),
        },
    );
    shadows.views.finish(key, stamp, true);
    for retained in [true, false] {
        shadows.begin_frame_extraction(&world, &[], true);
        shadows.finish_frame_extraction(true);
        assert_eq!(shadows.views.contains_key(&key), retained);
        world
            .resource_mut::<RenderImageTargets>()
            .release_retained_target(image);
    }
}
