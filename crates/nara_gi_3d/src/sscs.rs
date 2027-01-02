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

use crate::tracing::{Status, TracePipeline, ray_mask};
use nara_render_core::gpu::ray_tracing::ActiveRtScene;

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
pub struct SscsRuntimeStatus(Status<SscsTracingBackend>);

impl SscsRuntimeStatus {
    /// Backend of the last submitted dispatch across views, or None before first use.
    pub fn backend(&self) -> Option<SscsTracingBackend> {
        *self.0.lock()
    }

    fn publish(&self, backend: SscsTracingBackend) {
        *self.0.lock() = Some(backend);
    }
}

const LABEL: &str = "nara_3d_contact_shadows";
#[cfg(any(test, not(target_family = "wasm")))]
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
    uniform: nara_render_core::gpu::MeteredAllocation<wgpu::Buffer>,
    backend: SscsTracingBackend,
    groups: ResidencyBindGroupCache<SscsGroupKey>,
}

#[derive(Default)]
pub(super) struct ContactShadows {
    settings: HashMap<RenderViewId, SscsSettings>,
    pipeline: Option<TracePipeline>,
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
    scene: Option<ActiveRtScene>,
    anchor: nara_render_3d::RtSceneAnchor,
    status: Option<SscsRuntimeStatus>,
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

impl ContactShadows {
    fn bind_world(&mut self, world: &World) {
        if self
            .world
            .replace(world.id())
            .is_some_and(|id| id != world.id())
        {
            self.views.clear();
            if let Some(pipeline) = &mut self.pipeline {
                pipeline.prune(None);
            }
        }
    }
}
impl RenderFeature3d for ContactShadows {
    fn name(&self) -> &'static str {
        "3d.sscs"
    }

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
        self.bind_world(world);
        self.scene = None;
        self.status = world.get_resource::<SscsRuntimeStatus>().cloned();
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| crate::screen::is_lit_view(world, view))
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
    fn extract_inspected(&mut self, world: &World, _frames: &[&RenderFramePacket]) {
        self.anchor = nara_render_3d::RtSceneAnchor::capture(world);
        self.scene = if self.settings.is_empty() {
            None
        } else {
            world.get_resource::<ActiveRtScene>().cloned()
        };
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.prune(self.scene.as_ref());
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.bind_world(world);
        let targets = world.get_resource::<nara_render_core::RenderImageTargets>();
        let retained = |target| targets.is_some_and(|targets| targets.is_retained_target(target));
        self.views
            .begin_retaining(ViewTarget::Output, frames, complete, |_| true, retained);
        crate::ddgi::prune_targets(
            &mut self.views,
            ViewTarget::Output,
            frames,
            |view| view.groups.begin_frame(),
            |view| view.groups.prune_retired(),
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
        if self.views.bind_epoch(gpu.epoch) {
            self.pipeline = None;
        }
        let settings = self
            .settings
            .get(&view.view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing contact shadow settings",
            ))?;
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
            toward_light: caster
                .toward_light
                .extend(f32::from(ray_mask(view.view.view_layers.bits())))
                .to_array(),
            settings: [
                settings.max_distance,
                settings.thickness,
                settings.fade_start,
                settings.intensity,
            ],
            caster: [caster.index + 1, settings.step_count, 0, 0],
        };
        let context = gpu.gpu_context();
        let workgroup = crate::shader::SSCS_MAIN_WORKGROUP_SIZE;
        if self.pipeline.is_none() {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                context,
                LABEL,
                &[&ENTRIES],
                workgroup,
                0,
            )?;
        }
        let selected = self
            .pipeline
            .get_or_insert_with(|| {
                TracePipeline::new(
                    super::compute_pipeline(
                        context.device(),
                        context.pipeline_cache(),
                        LABEL,
                        crate::shader::SSCS(),
                        &ENTRIES,
                    ),
                    workgroup,
                )
            })
            .select(
                context,
                self.scene.as_ref(),
                #[cfg(not(target_family = "wasm"))]
                crate::tracing::RayQuery {
                    label: "nara_3d_contact_shadows_rt",
                    source: crate::shader::SSCS_RT,
                    inputs: &ENTRIES,
                    scene: &RT_ENTRIES,
                    workgroup: crate::shader::SSCS_RT_MAIN_WORKGROUP_SIZE,
                    shared_bytes: 0,
                },
            );
        let pipeline = selected.pipeline;
        let backend = match selected.backend {
            Ok((instance_count, blas_count)) => {
                uniform_data.caster[1..].copy_from_slice(
                    &self
                        .anchor
                        .relative(view.raster_origin())
                        .to_array()
                        .map(f32::to_bits),
                );
                SscsTracingBackend::HardwareRayQuery {
                    instance_count,
                    blas_count,
                }
            }
            Err(reason) => SscsTracingBackend::ScreenSpaceFallback { reason },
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
                    uniform: gpu.uploads().create_buffer(
                        &wgpu::BufferDescriptor {
                            label: Some(LABEL),
                            size: size_of::<ContactView>() as u64,
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        },
                        None,
                    )?,
                    backend,
                    groups: ResidencyBindGroupCache::rotating(12),
                })
            },
        )?;
        view_gpu.recording_stamp = stamp;
        view_gpu.backend = backend;
        let uniform_buf = view_gpu.uniform.get(epoch)?;
        gpu.write_buffer(uniform_buf, 0, bytemuck::bytes_of(&uniform_data));
        let group_key: SscsGroupKey = [
            (depth.clone(), view.opaque_depth_residency),
            (output.clone(), Some(output_id)),
        ];
        let device = gpu.device();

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
        gpu.record_scope("3d.sscs.trace", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(LABEL),
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            if let Some(group) = &selected.scene {
                pass.set_bind_group(1, group, &[]);
            }
            let [x, y, z] = crate::shader::dispatch::dispatch_workgroups_2d(
                [extent.width, extent.height],
                selected.workgroup,
            );
            pass.dispatch_workgroups(x, y, z);
        });
        Ok(())
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if self
            .views
            .finish_target(ViewTarget::Output, frame, submitted)
        {
            let target = frame.target().logical_id();
            let stamp = frame.presentation_stamp();
            if let Some(status) = &self.status
                && let Some(view) = frame
                    .views()
                    .iter()
                    .rev()
                    .filter_map(|v| self.views.get(&(target, v.id)))
                    .find(|v| v.recording_stamp == stamp)
            {
                status.publish(view.backend);
            }
            self.views.retain(|&(resident, id), view| {
                if resident != target {
                    return true;
                }
                if view.recording_stamp == stamp && self.settings.contains_key(&id) {
                    view.published_stamp = Some(stamp);
                    true
                } else {
                    false
                }
            });
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.scene = None;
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
    let extent = Extent2d::new(8, 8).unwrap();
    let views = Default::default();
    let mut builder = nara_render_core::RenderFrameBuilder::new(stamp.source_generation, 1, &views);
    builder.add_image(RenderImagePacket::new(image, extent).unwrap());
    let packets = builder.build().unwrap();
    let mut resources = nara_render_core::gpu::GpuFrameResources::new(&gpu);
    let mut work = Default::default();
    let mut encoder = gpu.create_command_encoder(LABEL);
    let format = wgpu::TextureFormat::R32Float;
    let target = gpu
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: Some(LABEL),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default());
    let mut context = nara_render_core::gpu::RenderPassContext::new(
        &gpu,
        &mut encoder,
        nara_render_core::gpu::RenderTargetView {
            view: &target,
            extent,
            format,
        },
        &packets.packets()[0],
        &mut work,
        &mut resources,
    );
    shadows.views.prepare(
        key,
        stamp,
        |_| false,
        || SscsViewGpu {
            recording_stamp: stamp,
            published_stamp: Some(stamp),
            backend: SscsTracingBackend::ScreenSpaceFallback { reason: "test" },
            uniform: context
                .uploads()
                .create_buffer(
                    &wgpu::BufferDescriptor {
                        label: Some(LABEL),
                        size: 16,
                        usage: wgpu::BufferUsages::UNIFORM,
                        mapped_at_creation: false,
                    },
                    None,
                )
                .unwrap(),
            groups: ResidencyBindGroupCache::rotating(12),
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
