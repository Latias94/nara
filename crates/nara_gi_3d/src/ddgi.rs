use nara_render_core::gpu::{ViewResourceMap, ViewTarget, ray_tracing::ActiveRtScene};
use std::collections::HashMap;

use crate::tracing::{TracePipeline, ray_mask};
use bytemuck::{Pod, Zeroable};
use nara_core::Vec3;
use nara_ecs::{Entity, World};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView,
    ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{GpuAllocationId, GraphResourceKey, PooledTextureDescriptor, ViewGraph, WgpuRenderError},
};
use nara_render_data_3d::ViewVisibility;

use crate::{
    DdgiVolume3d, GiDebugViewMode, compute_entry, sampled,
    screen::{ScreenCamera, viewport_extent},
    shader, storage, uniform,
};

mod environment;
mod influences;
mod lattice;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/probe_history.rs"]
mod probe_history;
mod resources;
mod tracing;
pub use tracing::{DdgiRuntimeStatus, DdgiTracingBackend};
#[cfg(test)]
#[path = "../tests/unit/ddgi_views.rs"]
mod view_tests;
use environment::{Coverage, ExtractedEnvironment, camera_has_environment};
use influences::{ExtractedInfluences, Influences};
use lattice::{FORMAT, LatticeUniform, Layout, State};
use resources::{TextureBinding, ViewGpu};

const UPDATE: &str = "nara_3d_ddgi_update";
const RESOLVE: &str = "nara_3d_ddgi_resolve";
const FLOAT: wgpu::BindingType = sampled(wgpu::TextureSampleType::Float { filterable: false });
const FILTERABLE_FLOAT: wgpu::BindingType =
    sampled(wgpu::TextureSampleType::Float { filterable: true });
const DEPTH: wgpu::BindingType = sampled(wgpu::TextureSampleType::Depth);
pub(super) const UPDATE_ENTRIES: [wgpu::BindGroupLayoutEntry; 9] = [
    compute_entry(0, uniform::<Update>()),
    compute_entry(1, FLOAT),
    compute_entry(2, FLOAT),
    compute_entry(3, storage(FORMAT)),
    compute_entry(4, storage(FORMAT)),
    compute_entry(5, DEPTH),
    compute_entry(6, FLOAT),
    compute_entry(7, FLOAT),
    compute_entry(
        8,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(size_of::<Influences>() as u64),
        },
    ),
];
pub(super) const RESOLVE_ENTRIES: [wgpu::BindGroupLayoutEntry; 9] = [
    compute_entry(0, uniform::<Resolve>()),
    compute_entry(1, DEPTH),
    compute_entry(2, FLOAT),
    compute_entry(3, FILTERABLE_FLOAT),
    compute_entry(4, FILTERABLE_FLOAT),
    compute_entry(5, FILTERABLE_FLOAT),
    compute_entry(6, FILTERABLE_FLOAT),
    compute_entry(7, storage(FORMAT)),
    compute_entry(
        8,
        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
    ),
];
type ViewKey = (RenderTarget, RenderViewId);

#[derive(Default)]
pub(super) struct DiffuseProbes {
    ambient_only: bool,
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
    settings: HashMap<RenderViewId, ViewSettings>,
    scene: Option<ActiveRtScene>,
    anchor: nara_render_3d::RtSceneAnchor,
    status: Option<DdgiRuntimeStatus>,
    environment: ExtractedEnvironment,
    influences: ExtractedInfluences,
    committed: ViewResourceMap<ViewKey, Committed>,
    gpu: Option<ResolveGpu>,
    gpu_views: ViewResourceMap<ViewKey, ViewGpu>,
}

impl DiffuseProbes {
    pub(super) fn ambient() -> Self {
        Self {
            ambient_only: true,
            ..Default::default()
        }
    }
}

struct ViewSettings {
    volume: DdgiVolume3d,
    visibility: ViewVisibility,
    mode: GiDebugViewMode,
    camera_map: bool,
}

impl ViewSettings {
    fn probes_active(&self) -> bool {
        self.volume.enabled && self.volume.intensity > 0.0
    }

    fn needs_environment_when_active(&self) -> bool {
        matches!(
            self.mode,
            GiDebugViewMode::SourceAttribution | GiDebugViewMode::FallbackOnly
        )
    }

    fn resolve_settings(&self, active: bool) -> [f32; 4] {
        let volume = self.volume;
        [
            volume.normal_bias,
            volume.view_bias,
            if active { volume.intensity } else { 0.0 },
            self.mode.flag(),
        ]
    }
}

struct Committed {
    backend: DdgiTracingBackend,
    mode: GiDebugViewMode,
    camera: Entity,
    stamp: RenderPresentationStamp,
    states: [State; 2],
}

impl Committed {
    fn hardware(&self) -> bool {
        matches!(self.backend, DdgiTracingBackend::HardwareRayQuery { .. })
    }
}
struct ResolveGpu {
    update_admitted: bool,
    probes: Option<TracePipeline>,
    resolve: wgpu::ComputePipeline,
    sampler: wgpu::Sampler,
    neutral: (
        nara_render_core::gpu::MeteredAllocation<wgpu::Texture>,
        wgpu::TextureView,
    ),
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Update {
    camera: ScreenCamera,
    previous_region: nara_render_core::gpu::RegionUniform,
    lattice: LatticeUniform,
    current_to_previous: [[f32; 4]; 4],
    sun_direction_history: [f32; 4],
    sun_radiance: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    ambient: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Resolve {
    camera: ScreenCamera,
    near: LatticeUniform,
    far: LatticeUniform,
    settings: [f32; 4],
    environment: Coverage,
}

impl DiffuseProbes {
    fn bind_world(&mut self, world: &World) {
        if self
            .world
            .replace(world.id())
            .is_some_and(|id| id != world.id())
        {
            self.environment = ExtractedEnvironment::default();
            self.committed.clear();
            self.gpu_views.clear();
            if let Some(tracing) = self.gpu.as_mut().and_then(|gpu| gpu.probes.as_mut()) {
                tracing.prune(None);
            }
        }
    }
}
impl RenderFeature3d for DiffuseProbes {
    fn name(&self) -> &'static str {
        "3d.ddgi"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::SCREEN_DEPTH
                | FeatureFlags::COMPUTE_ONLY
                | if self.ambient_only {
                    FeatureFlags::empty()
                } else {
                    FeatureFlags::OPAQUE_HISTORY
                },
            shared_writes: &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Compute,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.bind_world(world);
        self.status = world.get_resource::<DdgiRuntimeStatus>().cloned();
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| crate::screen::is_lit_view(world, view))
                .filter_map(|view| {
                    let mode = world
                        .get::<GiDebugViewMode>(view.camera_entity)
                        .copied()
                        .unwrap_or_default();
                    let volume = match world.get::<DdgiVolume3d>(view.camera_entity) {
                        Some(volume) => volume.sanitized(),
                        None if mode == GiDebugViewMode::Off => return None,
                        None => DdgiVolume3d {
                            enabled: false,
                            ..Default::default()
                        },
                    };
                    if (volume.enabled && volume.intensity > 0.) == self.ambient_only {
                        return None;
                    }
                    let visibility = ViewVisibility::capture(world, view);
                    Some((
                        view.id,
                        ViewSettings {
                            volume,
                            mode,
                            camera_map: camera_has_environment(world, view.camera_entity),
                            visibility,
                        },
                    ))
                }),
        );
        self.environment.capture(world, !self.settings.is_empty());
        let active = self.settings.values().any(ViewSettings::probes_active);
        self.anchor = nara_render_3d::RtSceneAnchor::capture(world);
        self.scene = if active {
            world.get_resource::<ActiveRtScene>().cloned()
        } else {
            None
        };
        if let Some(tracing) = self.gpu.as_mut().and_then(|gpu| gpu.probes.as_mut()) {
            tracing.prune(self.scene.as_ref());
        }
        self.influences.capture(world, active);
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
        self.gpu_views.begin_retaining(
            ViewTarget::Temporal,
            frames,
            complete,
            |view| world.get_entity(view.camera).is_ok(),
            retained,
        );
        prune_targets(
            &mut self.gpu_views,
            ViewTarget::Temporal,
            frames,
            ViewGpu::prune_bindings,
            ViewGpu::prune_retired_bindings,
        );
        self.committed.begin_retaining(
            ViewTarget::Temporal,
            frames,
            complete,
            |sample| world.get_entity(sample.camera).is_ok(),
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
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(viewport_extent(view)?, FORMAT)
        })
    }

    fn declare_history(&self, view: &ExtractedView, graph: &mut ViewGraph<'_>) {
        if let Some(settings) = self.settings.get(&view.id).filter(|s| s.probes_active())
            && self.gpu.as_ref().is_none_or(|gpu| gpu.update_admitted)
        {
            graph.history_textures(textures(settings.volume), true);
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments().clone();
        let (output, output_id) = board.write(Render3dShared::SCREEN_INDIRECT)?;
        let output = (output, Some(output_id));
        if self.gpu_views.bind_epoch(gpu.epoch) {
            self.gpu = None;
        }
        self.committed.bind_epoch(gpu.epoch);
        let settings = self
            .settings
            .get(&view.view.id)
            .ok_or(WgpuRenderError::InvalidTarget("missing DDGI settings"))?;
        let (volume, mode) = (settings.volume, settings.mode);
        let offset = if view.camera_origin_exempt {
            [0.; 3]
        } else {
            view.temporal.world_origin_offset
        };
        let pack_environment = || {
            self.environment.pack(
                settings.camera_map,
                &settings.visibility,
                view.raster_origin(),
                view.temporal.world_origin_offset,
                view.lighting.ambient_color.to_vec3(),
            )
        };
        let key = (view.temporal.target, view.view.id);
        if self.gpu.is_none() {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                gpu.gpu_context(),
                RESOLVE,
                &[&RESOLVE_ENTRIES],
                crate::shader::DDGI_RESOLVE_MAIN_WORKGROUP_SIZE,
                0,
            )?;
            self.gpu = Some(ResolveGpu {
                update_admitted: !self.ambient_only
                    && nara_render_core::gpu::PipelineTarget::admit_compute(
                        gpu.gpu_context(),
                        UPDATE,
                        &[&UPDATE_ENTRIES],
                        crate::shader::DDGI_UPDATE_MAIN_WORKGROUP_SIZE,
                        UPDATE_SHARED_BYTES,
                    )
                    .is_ok(),
                probes: None,
                resolve: super::compute_pipeline(
                    gpu.device(),
                    gpu.pipeline_cache(),
                    RESOLVE,
                    shader::DDGI_RESOLVE(),
                    &RESOLVE_ENTRIES,
                ),
                sampler: gpu.device().create_sampler(&wgpu::SamplerDescriptor {
                    label: Some("nara_3d_ddgi_probe_sampler"),
                    mag_filter: wgpu::FilterMode::Linear,
                    min_filter: wgpu::FilterMode::Linear,
                    ..Default::default()
                }),
                neutral: {
                    let texture = gpu.uploads().create_texture(
                        &wgpu::TextureDescriptor {
                            label: Some("nara_ddgi_neutral"),
                            size: wgpu::Extent3d::default(),
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: FORMAT,
                            usage: wgpu::TextureUsages::TEXTURE_BINDING
                                | wgpu::TextureUsages::COPY_DST,
                            view_formats: &[],
                            texture_binding_view_dimension: None,
                        },
                        None,
                    )?;
                    let handle = texture.get(gpu.epoch)?;
                    gpu.uploads().write_texture(
                        handle.as_image_copy(),
                        bytemuck::bytes_of(&[0u16, 0, 0, 0x3c00]),
                        Default::default(),
                        handle.size(),
                    );
                    let view = handle.create_view(&Default::default());
                    (texture, view)
                },
            });
        }
        let pipelines = self
            .gpu
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("DDGI resolve pipeline"))?;
        let camera = view.view.camera_entity;
        let stamp = gpu.frame_packet().presentation_stamp();
        let resources = self.gpu_views.try_prepare(
            key,
            stamp,
            |v| v.camera == camera,
            || ViewGpu::new(gpu, camera, stamp),
        )?;
        let requests = textures(volume)
            .map(|(slot, descriptor)| (slot, descriptor, view.temporal.reset_lighting));
        resources.recording_stamp = stamp;
        resources.fallback = None;
        pipelines.neutral.0.get(gpu.epoch)?;
        let neutral = (&pipelines.neutral.1, Some(pipelines.neutral.0.id()));
        if !settings.probes_active() || !pipelines.update_admitted {
            resources.fallback = Some(if settings.probes_active() {
                "probe updates exceed the device contract"
            } else {
                "probe updates disabled"
            });
            board.report_ddgi_active(false);
            return resolve(
                gpu,
                pipelines,
                resources,
                &view,
                output,
                &[neutral; 4],
                (
                    [LatticeUniform::zeroed(); 2],
                    settings.resolve_settings(false),
                    pack_environment(),
                ),
            );
        }
        let (previous, current) = match gpu.prepare_history_group(view.view.id, requests) {
            Ok(history) => (
                history
                    .each_ref()
                    .map(|pair| pair.prev.cloned().zip(pair.prev_residency)),
                history.map(|pair| (pair.current.clone(), Some(pair.current_residency))),
            ),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => {
                resources.fallback = Some("probe history unavailable");
                board.report_ddgi_history_budget(false);
                return resolve(
                    gpu,
                    pipelines,
                    resources,
                    &view,
                    output,
                    &[neutral; 4],
                    (
                        [LatticeUniform::zeroed(); 2],
                        settings.resolve_settings(false),
                        pack_environment(),
                    ),
                );
            }
            Err(error) => return Err(error),
        };
        let updates = pipelines.probes.get_or_insert_with(|| {
            TracePipeline::new(
                super::compute_pipeline(
                    gpu.device(),
                    gpu.pipeline_cache(),
                    UPDATE,
                    shader::DDGI_UPDATE(),
                    &UPDATE_ENTRIES,
                ),
                shader::DDGI_UPDATE_MAIN_WORKGROUP_SIZE,
            )
        });
        if resources.probes.is_none() {
            resources.probes = Some(resources::ProbeUpdateGpu::new(gpu)?);
        }
        let probes = resources
            .probes
            .as_mut()
            .ok_or(WgpuRenderError::Capacity("DDGI probe buffers"))?;
        let current = current.each_ref().map(|(view, id)| (view, *id));
        let tracing = updates.select(
            gpu.gpu_context(),
            self.scene.as_ref(),
            #[cfg(not(target_family = "wasm"))]
            crate::tracing::RayQuery {
                label: "nara_3d_ddgi_update_rt",
                source: shader::DDGI_UPDATE_RT,
                inputs: &UPDATE_ENTRIES,
                scene: &nara_render_core::gpu::ray_tracing::scene_layout_entries(),
                workgroup: shader::DDGI_UPDATE_RT_MAIN_WORKGROUP_SIZE,
                shared_bytes: UPDATE_SHARED_BYTES,
            },
        );
        let backend = match tracing.backend {
            Ok((instance_count, blas_count)) => DdgiTracingBackend::HardwareRayQuery {
                instance_count,
                blas_count,
            },
            Err(reason) => DdgiTracingBackend::ScreenAndProxyFallback { reason },
        };
        let hardware = tracing.scene.is_some();
        // Diagnostic colors must never enter the next lit frame's radiance history.
        let previous_mode = self
            .committed
            .get(&key)
            .filter(|sample| sample.hardware() == hardware)
            .map(|sample| sample.mode);
        let history =
            if !should_read_scene_history(view.temporal.reset_lighting, mode, previous_mode) {
                Ok(None)
            } else {
                scene_history(gpu, &view)
            };
        let scene_history = match history {
            Ok(history) => history,
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => {
                board.report_ddgi_history_budget(true);
                None
            }
            Err(error) => return Err(error),
        };
        let layouts = Layout::pair(volume);
        let origin = view.raster_origin();
        let eye = if view.eye.w == 0.0 {
            origin
        } else {
            view.eye.truncate()
        };
        probes.write_influences(
            gpu,
            self.influences
                .pack(volume, &settings.visibility, origin, eye),
        )?;
        // Each diagnostic representation starts with freshly seeded toroidal slots.
        let committed = self
            .committed
            .get(&key)
            .filter(|sample| {
                sample.camera == view.view.camera_entity
                    && sample.mode == mode
                    && sample.hardware() == hardware
            })
            .map(|sample| &sample.states);
        let pairs = std::array::from_fn::<_, 2, _>(|index| {
            let valid = previous[index * 2..index * 2 + 2]
                .iter()
                .all(Option::is_some);
            State::advance(
                layouts[index],
                offset,
                origin,
                eye,
                committed
                    .filter(|_| valid && !view.temporal.reset_lighting)
                    .map(|states| states[index]),
                volume.hysteresis,
            )
        });
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "DDGI requires resolved depth",
        ))?;
        let [radiance, previous_depth] = scene_history
            .as_ref()
            .map(|textures| textures.each_ref().map(|(tex, id)| (tex, *id)))
            .unwrap_or([neutral; 2]);
        let cascades = std::array::from_fn(|index| {
            let mut lattice = pairs[index].1;
            lattice.set_adaptive_strength(volume.adaptive_hysteresis_strength);
            lattice.set_tracing(
                ray_mask(settings.visibility.layers.bits()),
                view.temporal.frame_index,
            );
            let maps = index * 2;
            let history = |i: usize| {
                previous[i]
                    .as_ref()
                    .map_or(neutral, |(tex, id)| (tex, Some(*id)))
            };
            resources::CascadeDispatch {
                uniform: update_uniform(
                    &view,
                    lattice,
                    mode,
                    hardware.then_some(self.anchor),
                    scene_history.is_some(),
                ),
                textures: [
                    history(maps),
                    history(maps + 1),
                    current[maps],
                    current[maps + 1],
                    (depth, view.opaque_depth_residency),
                    radiance,
                    previous_depth,
                ],
                counts: layouts[index].cascade.counts.to_array(),
            }
        });
        probes.update(gpu, &tracing, cascades)?;
        for (slot, ..) in requests {
            gpu.mark_history_written(view.view.id, slot);
        }
        let coverage = if settings.needs_environment_when_active() {
            pack_environment()
        } else {
            Coverage::zeroed()
        };
        resolve(
            gpu,
            pipelines,
            resources,
            &view,
            output,
            &current,
            (
                pairs.map(|(_, uniform)| uniform),
                settings.resolve_settings(true),
                coverage,
            ),
        )?;
        self.committed.prepare(
            key,
            stamp,
            |_| false,
            || Committed {
                backend,
                mode,
                camera,
                stamp,
                states: pairs.map(|(state, _)| state),
            },
        );
        Ok(())
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.gpu_views
            .finish_target(ViewTarget::Temporal, frame, submitted);
        if self
            .committed
            .finish_target(ViewTarget::Temporal, frame, submitted)
        {
            let target = frame.temporal_target();
            let stamp = frame.presentation_stamp();
            if let Some(status) = &self.status
                && let Some(sample) = frame.views().iter().rev().find_map(|v| {
                    let key = (target, v.id);
                    self.gpu_views
                        .get(&key)
                        .filter(|gpu| gpu.recording_stamp == stamp)
                        .and_then(|gpu| gpu.fallback)
                        .map(|reason| DdgiTracingBackend::ScreenAndProxyFallback { reason })
                        .or_else(|| {
                            self.committed
                                .get(&key)
                                .filter(|sample| sample.stamp == stamp)
                                .map(|s| s.backend)
                        })
                })
            {
                status.publish(stamp, self.ambient_only, sample);
            }
            self.committed
                .retain(|&(resident, _), sample| resident != target || sample.stamp == stamp);
            self.gpu_views.retain(|&(resident, id), view| {
                if resident != target {
                    return true;
                }
                if view.recording_stamp != stamp || !self.settings.contains_key(&id) {
                    return false;
                }
                view.stamp = stamp;
                true
            });
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.scene = None;
        self.gpu_views.finish_retirements(submitted);
        self.committed.finish_retirements(submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.committed
            .retain(|&(target, _), sample| !retired(target, sample.stamp));
        self.gpu_views
            .retain(|&(target, _), view| !retired(target, view.stamp));
    }

    fn clear_caches(&mut self) {
        self.scene = None;
        self.gpu = None;
        self.gpu_views.clear();
        self.committed.clear();
    }
}

fn textures(volume: DdgiVolume3d) -> [(&'static str, PooledTextureDescriptor); 4] {
    let [near, far] = Layout::pair(volume);
    let [a, b] = near.textures(0);
    let [c, d] = far.textures(1);
    [a, b, c, d]
}

type SceneHistory = [(wgpu::TextureView, Option<GpuAllocationId>); 2];

fn should_read_scene_history(
    reset_lighting: bool,
    mode: GiDebugViewMode,
    previous_mode: Option<GiDebugViewMode>,
) -> bool {
    !reset_lighting && mode == GiDebugViewMode::Off && previous_mode == Some(mode)
}

pub(crate) fn prune_targets<T>(
    views: &mut ViewResourceMap<(RenderTarget, RenderViewId), T>,
    scope: ViewTarget,
    frames: &[&RenderFramePacket],
    mut prune_active: impl FnMut(&mut T),
    mut prune_idle: impl FnMut(&mut T),
) {
    if views.is_empty() {
        return;
    }
    views.retain(|&(target, _), view| {
        if frames.iter().any(|frame| scope.of(frame) == target) {
            prune_active(view);
        } else {
            prune_idle(view);
        }
        true
    });
}

fn scene_history(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    view: &RenderFeature3dView<'_>,
) -> Result<Option<SceneHistory>, WgpuRenderError> {
    debug_assert!(!view.temporal.reset_lighting);
    let requests = Render3dShared::opaque_history_descriptors(view.attachment_extent)
        .map(|(slot, descriptor)| (slot, descriptor, false));
    let [radiance, depth] = gpu.prepare_history_group(view.view.id, requests)?;
    Ok(radiance.prev.zip(depth.prev).map(|(color, z)| {
        [
            (color.clone(), radiance.prev_residency),
            (z.clone(), depth.prev_residency),
        ]
    }))
}

#[cfg(test)]
#[test]
fn committed_probes_prune_destroyed_cameras_across_image_targets() {
    use nara_core::Color;
    use nara_render_3d::{Camera, CameraProjection};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        ViewportRect, build_image_render_frame_packet,
    };

    let mut world = World::new();
    let mut feature = DiffuseProbes::default();
    let layout = Layout::pair(DdgiVolume3d::default());
    let states =
        layout.map(|layout| State::advance(layout, [0.0; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut last_camera = None;
    for i in 0..80 {
        if let Some(camera) = last_camera {
            world.despawn(camera);
        }
        let camera = world.spawn(Camera::pbr_3d()).id();
        let id = RenderViewId::try_acquire().unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            id,
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            target,
            viewport,
            CameraProjection::default()
                .view_mapping(nara_core::Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let frame = build_image_render_frame_packet(generation, i, &views, image)
            .unwrap()
            .unwrap();
        feature.begin_frame_extraction(&world, &[&frame], false);
        feature.committed.prepare(
            (target, id),
            frame.presentation_stamp(),
            |_| false,
            || Committed {
                backend: DdgiTracingBackend::ScreenAndProxyFallback { reason: "test" },
                mode: GiDebugViewMode::Off,
                camera,
                stamp: frame.presentation_stamp(),
                states,
            },
        );
        feature.finish_frame_extraction(false);
        assert!(feature.committed.recording(&(target, id)).is_none());
        assert_eq!(feature.committed.len(), usize::from(last_camera.is_some()));

        feature.begin_frame_extraction(&world, &[&frame], false);
        feature.committed.prepare(
            (target, id),
            frame.presentation_stamp(),
            |_| false,
            || Committed {
                backend: DdgiTracingBackend::ScreenAndProxyFallback { reason: "test" },
                mode: GiDebugViewMode::Off,
                camera,
                stamp: frame.presentation_stamp(),
                states,
            },
        );
        feature.finish_frame_extraction(true);
        feature.finish_target(&frame, true);
        assert_eq!(feature.committed.len(), 1);
        assert_eq!(feature.committed[&(target, id)].camera, camera);
        let mut targets = nara_render_core::RenderImageTargets::default();
        targets.insert(image);
        targets.retain_target(image.image());
        world.insert_resource(targets);
        feature.begin_frame_extraction(&world, &[], true);
        feature.finish_frame_extraction(true);
        assert!(feature.committed.contains_key(&(target, id)));
        last_camera = Some(camera);
    }
}

fn radiance(rgb: Vec3) -> Vec3 {
    rgb.map(|v| {
        if v.is_finite() {
            v.clamp(0., nara_core::MAX_HALF_FLOAT)
        } else {
            0.
        }
    })
}

fn update_uniform(
    view: &RenderFeature3dView<'_>,
    lattice: LatticeUniform,
    mode: GiDebugViewMode,
    hardware: Option<nara_render_3d::RtSceneAnchor>,
    history: bool,
) -> Update {
    let delta = view.raster_origin().as_dvec3() - view.temporal.prev_origin.as_dvec3();
    let mut current_to_previous = view.prev_raster_relative_world_to_clip;
    current_to_previous.w_axis = (current_to_previous.as_dmat4() * delta.extend(1.)).as_vec4();
    let previous_region = view.plan.sampling.previous.map_or_else(
        || view.render_region(),
        |p| {
            nara_render_core::gpu::RegionUniform::try_from(nara_render_core::ImageRegion {
                active: p.resolution.render_rect,
                allocation: p.resolution.render_allocation,
            })
            .expect("admitted previous DDGI region")
        },
    );
    let lighting = view.lighting;
    // Reuse the three padding lanes of the shared lighting ABI for the RT ray origin.
    let anchor = hardware.map_or(Vec3::ZERO, |tile| tile.relative(view.raster_origin()));
    Update {
        camera: ScreenCamera::new(view),
        previous_region,
        lattice,
        current_to_previous: current_to_previous.to_cols_array_2d(),
        sun_direction_history: (-lighting.sun_direction)
            .normalize_or_zero()
            .extend(f32::from(history))
            .to_array(),
        sun_radiance: radiance(lighting.sun_radiance.to_vec3())
            .min(Vec3::splat(16.))
            .extend(anchor.x)
            .to_array(),
        sky_horizon: radiance(lighting.sky_horizon.to_vec3())
            .extend(anchor.y)
            .to_array(),
        sky_zenith: radiance(lighting.sky_zenith.to_vec3())
            .extend(anchor.z)
            .to_array(),
        ambient: radiance(lighting.ambient_color.to_vec3())
            .extend(mode.flag())
            .to_array(),
    }
}

fn resolve(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipelines: &ResolveGpu,
    resources: &mut ViewGpu,
    view: &RenderFeature3dView<'_>,
    output: TextureBinding<'_>,
    maps: &[TextureBinding<'_>; 4],
    ([near, far], settings, environment): ([LatticeUniform; 2], [f32; 4], Coverage),
) -> Result<(), WgpuRenderError> {
    let uniform = Resolve {
        camera: ScreenCamera::new(view),
        near,
        far,
        settings,
        environment,
    };
    let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
        "DDGI requires resolved depth",
    ))?;
    let extent = crate::screen::dispatch_extent(view.view)
        .ok_or(WgpuRenderError::InvalidTarget("invalid DDGI viewport"))?;
    resources.resolve(
        gpu,
        &pipelines.resolve,
        &pipelines.sampler,
        &uniform,
        [
            (depth, view.opaque_depth_residency),
            view.screen_indirect_ao.map_or(
                (&pipelines.neutral.1, Some(pipelines.neutral.0.id())),
                |texture| (texture, view.screen_indirect_ao_residency),
            ),
            maps[0],
            maps[1],
            maps[2],
            maps[3],
            output,
        ],
        shader::dispatch::dispatch_workgroups_2d(
            [extent.width, extent.height],
            shader::DDGI_RESOLVE_MAIN_WORKGROUP_SIZE,
        ),
    )
}

// Two 64-lane vec4 arrays, 256 scratch vectors and a 16-byte aligned dirty flag.
const MAX_OCT_SIZE: u32 = 16;
const UPDATE_SHARED_BYTES: u32 = (2 * 64 + MAX_OCT_SIZE * MAX_OCT_SIZE + 1) * 16;
