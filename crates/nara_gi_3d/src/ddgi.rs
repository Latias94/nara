use nara_render_core::gpu::{ViewResourceMap, ViewTarget, ray_tracing::ActiveRtScene};
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    Camera, CameraShading3d, FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite,
    Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    RenderFeature3dView, ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{GpuAllocationId, GraphResourceKey, PooledTextureDescriptor, ViewGraph, WgpuRenderError},
};
use nara_render_data::RenderLayers;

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
use environment::{Coverage, Environment};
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
    settings: HashMap<RenderViewId, ViewSettings>,
    scene: Option<ActiveRtScene>,
    status: Option<DdgiRuntimeStatus>,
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
    layers: RenderLayers,
    mode: GiDebugViewMode,
    environment: Environment,
}

impl ViewSettings {
    fn probes_active(&self) -> bool {
        self.volume.enabled && self.volume.intensity > 0.0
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
    hardware: bool,
    mode: GiDebugViewMode,
    camera: Entity,
    stamp: RenderPresentationStamp,
    states: [State; 2],
}

struct ProbePipelines {
    update_rt: Option<tracing::HardwareUpdate>,
    update: wgpu::ComputePipeline,
}
struct ResolveGpu {
    update_admitted: bool,
    probes: Option<ProbePipelines>,
    resolve: wgpu::ComputePipeline,
    sampler: wgpu::Sampler,
    neutral: wgpu::TextureView,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Update {
    camera: ScreenCamera,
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

impl RenderFeature3d for DiffuseProbes {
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
        self.scene = world.get_resource::<ActiveRtScene>().cloned();
        self.status = world.get_resource::<DdgiRuntimeStatus>().cloned();
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    if view.mapping_3d().is_none()
                        || world
                            .get::<Camera>(view.camera_entity)
                            .and_then(Camera::pbr)
                            .is_some_and(|camera| camera.shading != CameraShading3d::Lit)
                    {
                        return None;
                    }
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
                    let layers = RenderLayers::from_mask(view.view_layers);
                    Some((
                        view.id,
                        ViewSettings {
                            volume,
                            layers,
                            mode,
                            environment: Environment::capture(world, view.camera_entity, layers),
                        },
                    ))
                }),
        );
        self.influences.capture(
            world,
            self.settings.values().any(ViewSettings::probes_active),
        );
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        let targets = world.get_resource::<nara_render_core::RenderImageTargets>();
        let retained = |target| targets.is_some_and(|targets| targets.is_retained_target(target));
        self.gpu_views.begin_retaining(
            ViewTarget::Temporal,
            frames,
            complete,
            |view| {
                view.prune_bindings();
                world.get_entity(view.camera).is_ok()
            },
            retained,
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
        let settings = &self.settings[&view.id];
        if settings.probes_active() && self.gpu.as_ref().is_none_or(|gpu| gpu.update_admitted) {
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
        let settings = &self.settings[&view.view.id];
        let (volume, layers, mode) = (settings.volume, settings.layers, settings.mode);
        let coverage = settings.environment.pack(
            view.raster_origin(),
            view.temporal.world_origin_offset,
            view.lighting.ambient_color.to_vec3(),
        );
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
                        },
                        None,
                    )?;
                    let texture = texture.get(gpu.gpu_context().epoch())?;
                    gpu.uploads().write_texture(
                        texture.as_image_copy(),
                        bytemuck::bytes_of(&[0u16, 0, 0, 0x3c00]),
                        Default::default(),
                        texture.size(),
                    );
                    texture.create_view(&Default::default())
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
        let neutral = (&pipelines.neutral, None);
        let fallback = (
            [LatticeUniform::zeroed(); 2],
            settings.resolve_settings(false),
            coverage,
        );
        if !settings.probes_active() || !pipelines.update_admitted {
            board.report_ddgi_active(false);
            return resolve(
                gpu,
                pipelines,
                resources,
                &view,
                output,
                &[neutral; 4],
                fallback,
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
                board.report_ddgi_history_budget(false);
                return resolve(
                    gpu,
                    pipelines,
                    resources,
                    &view,
                    output,
                    &[neutral; 4],
                    fallback,
                );
            }
            Err(error) => return Err(error),
        };
        let updates = pipelines.probes.get_or_insert_with(|| ProbePipelines {
            update_rt: None,
            update: super::compute_pipeline(
                gpu.device(),
                gpu.pipeline_cache(),
                UPDATE,
                shader::DDGI_UPDATE(),
                &UPDATE_ENTRIES,
            ),
        });
        if resources.probes.is_none() {
            resources.probes = Some(resources::ProbeUpdateGpu::new(gpu)?);
        }
        let probes = resources
            .probes
            .as_mut()
            .ok_or(WgpuRenderError::Capacity("DDGI probe buffers"))?;
        let current = current.each_ref().map(|(view, id)| (view, *id));
        let tracing = tracing::select(
            gpu.gpu_context(),
            self.scene.as_ref(),
            &updates.update,
            &mut updates.update_rt,
        );
        let hardware = tracing.scene.is_some();
        // Diagnostic colors must never enter the next lit frame's radiance history.
        let previous_mode = self
            .committed
            .get(&key)
            .filter(|sample| sample.hardware == hardware)
            .map(|sample| sample.mode);
        let history = if mode != GiDebugViewMode::Off || previous_mode != Some(mode) {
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
        probes.write_influences(gpu, self.influences.pack(volume, layers, origin, eye));
        // Each diagnostic representation starts with freshly seeded toroidal slots.
        let committed = self
            .committed
            .get(&key)
            .filter(|sample| {
                sample.camera == view.view.camera_entity
                    && sample.mode == mode
                    && sample.hardware == hardware
            })
            .map(|sample| &sample.states);
        let pairs = std::array::from_fn::<_, 2, _>(|index| {
            let valid = previous[index * 2..index * 2 + 2]
                .iter()
                .all(Option::is_some);
            State::advance(
                layouts[index],
                view.temporal.world_origin_offset,
                origin,
                eye,
                committed.filter(|_| valid).map(|states| states[index]),
                volume.hysteresis,
            )
        });
        for (index, (_, mut lattice)) in pairs.into_iter().enumerate() {
            lattice.set_adaptive_strength(volume.adaptive_hysteresis_strength);
            let maps = index * 2;
            let input = [
                previous[maps]
                    .as_ref()
                    .map_or(neutral, |(view, id)| (view, Some(*id))),
                previous[maps + 1]
                    .as_ref()
                    .map_or(neutral, |(view, id)| (view, Some(*id))),
                current[maps],
                current[maps + 1],
            ];
            update(
                gpu,
                &tracing,
                &pipelines.neutral,
                probes,
                &view,
                UpdateDispatch {
                    cascade: index,
                    mode,
                    lattice,
                    maps: input,
                    scene: scene_history
                        .as_ref()
                        .map(|inputs| inputs.each_ref().map(|(view, id)| (view, *id))),
                    counts: layouts[index].cascade.counts.to_array(),
                },
            )?;
            gpu.mark_history_written(view.view.id, requests[maps].0);
            gpu.mark_history_written(view.view.id, requests[maps + 1].0);
        }
        if let Some(status) = &self.status {
            status.publish(tracing.backend);
        }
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
                hardware,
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
            self.committed
                .retain(|&(resident, _), sample| resident != target || sample.stamp == stamp);
            self.gpu_views.retain(|&(resident, id), view| {
                if resident != target {
                    return true;
                }
                view.stamp = stamp;
                self.settings.contains_key(&id) && frame.views().iter().any(|v| v.id == id)
            });
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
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

fn scene_history(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    view: &RenderFeature3dView<'_>,
) -> Result<Option<SceneHistory>, WgpuRenderError> {
    let requests = Render3dShared::opaque_history_descriptors(view.attachment_extent)
        .map(|(slot, descriptor)| (slot, descriptor, false));
    let [radiance, depth] = gpu.prepare_history_group(view.view.id, requests)?;
    if view.temporal.reset_lighting {
        return Ok(None);
    }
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
    use nara_render_3d::CameraProjection;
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
                .view_mapping(Mat4::IDENTITY, viewport)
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
                hardware: false,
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
                hardware: false,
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

struct UpdateDispatch<'a> {
    cascade: usize,
    mode: GiDebugViewMode,
    lattice: LatticeUniform,
    maps: [TextureBinding<'a>; 4],
    scene: Option<[TextureBinding<'a>; 2]>,
    counts: [u32; 3],
}

fn update(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    tracing: &tracing::UpdatePipeline<'_>,
    neutral: &wgpu::TextureView,
    resources: &mut resources::ProbeUpdateGpu,
    view: &RenderFeature3dView<'_>,
    UpdateDispatch {
        cascade,
        mode,
        lattice,
        maps,
        scene,
        counts,
    }: UpdateDispatch<'_>,
) -> Result<(), WgpuRenderError> {
    let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
        "DDGI requires resolved depth",
    ))?;
    let delta = (view.raster_origin().as_dvec3() - view.temporal.prev_origin.as_dvec3()).as_vec3();
    let current_to_previous =
        view.prev_raster_relative_world_to_clip * Mat4::from_translation(delta);
    let lighting = view.lighting;
    // Reuse the three padding lanes of the shared lighting ABI for the RT ray origin.
    let anchor = if tracing.scene.is_some() {
        view.raster_origin()
    } else {
        Vec3::ZERO
    };
    let uniform = Update {
        camera: ScreenCamera::new(view),
        lattice,
        current_to_previous: current_to_previous.to_cols_array_2d(),
        sun_direction_history: (-lighting.sun_direction)
            .extend(f32::from(u8::from(scene.is_some())))
            .to_array(),
        sun_radiance: lighting
            .sun_radiance
            .to_vec3()
            .min(Vec3::splat(16.0))
            .extend(anchor.x)
            .to_array(),
        sky_horizon: lighting.sky_horizon.to_vec3().extend(anchor.y).to_array(),
        sky_zenith: lighting.sky_zenith.to_vec3().extend(anchor.z).to_array(),
        ambient: lighting
            .ambient_color
            .to_vec3()
            .extend(mode.flag())
            .to_array(),
    };
    let [radiance, previous_depth] = scene.unwrap_or([(neutral, None); 2]);
    resources.update(
        gpu,
        tracing,
        cascade,
        &uniform,
        [
            maps[0],
            maps[1],
            maps[2],
            maps[3],
            (depth, view.opaque_depth_residency),
            radiance,
            previous_depth,
        ],
        counts,
    );
    Ok(())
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
            (
                view.screen_indirect_ao.unwrap_or(&pipelines.neutral),
                view.screen_indirect_ao_residency,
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
    );
    Ok(())
}

// Two 64-lane vec4 arrays, 256 scratch vectors and a 16-byte aligned dirty flag.
const UPDATE_SHARED_BYTES: u32 = (2 * 64 + 256 + 1) * 16;
