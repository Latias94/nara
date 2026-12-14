use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    Camera3d, CameraShading3d, FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite,
    Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    RenderFeature3dView, ScreenLightingFallbacks, ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{GpuAllocationId, GraphResourceKey, PooledTextureDescriptor, ViewGraph, WgpuRenderError},
};
use nara_render_data::RenderLayers;

use crate::{
    DdgiVolume3d, compute_entry, sampled,
    screen::{ScreenCamera, viewport_extent},
    shader, storage, uniform,
};

mod influences;
mod lattice;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/probe_history.rs"]
mod probe_history;
mod resources;
use influences::{ExtractedInfluences, Influences};
use lattice::{FORMAT, LatticeUniform, Layout, State};
use resources::{TextureBinding, ViewGpu};

const UPDATE: &str = "nara_3d_ddgi_update";
const RESOLVE: &str = "nara_3d_ddgi_resolve";
const FLOAT: wgpu::BindingType = sampled(wgpu::TextureSampleType::Float { filterable: false });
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
pub(super) const RESOLVE_ENTRIES: [wgpu::BindGroupLayoutEntry; 8] = [
    compute_entry(0, uniform::<Resolve>()),
    compute_entry(1, DEPTH),
    compute_entry(2, FLOAT),
    compute_entry(3, FLOAT),
    compute_entry(4, FLOAT),
    compute_entry(5, FLOAT),
    compute_entry(6, FLOAT),
    compute_entry(7, storage(FORMAT)),
];
type ViewKey = (RenderTarget, RenderViewId);

#[derive(Default)]
pub(super) struct DiffuseProbes {
    settings: HashMap<RenderViewId, (DdgiVolume3d, RenderLayers)>,
    influences: ExtractedInfluences,
    committed: HashMap<ViewKey, Committed>,
    pending: HashMap<ViewKey, [State; 2]>,
    retired: Vec<(ViewKey, RenderPresentationStamp)>,
    gpu: Option<Pipelines>,
    gpu_views: HashMap<ViewKey, ViewGpu>,
}

struct Committed {
    camera: Entity,
    stamp: RenderPresentationStamp,
    states: [State; 2],
}

struct Pipelines {
    update: wgpu::ComputePipeline,
    resolve: wgpu::ComputePipeline,
    neutral: ScreenLightingFallbacks,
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
}

impl RenderFeature3d for DiffuseProbes {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::SCREEN_DEPTH
                | FeatureFlags::COMPUTE_ONLY
                | FeatureFlags::OPAQUE_HISTORY,
            shared_writes: &[FeatureTextureWrite {
                key: Render3dShared::SCREEN_INDIRECT,
                hook: FeatureHook::Compute,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    if view.mapping_3d().is_none()
                        || world
                            .get::<Camera3d>(view.camera_entity)
                            .is_some_and(|camera| camera.shading != CameraShading3d::Lit)
                    {
                        return None;
                    }
                    let settings = world.get::<DdgiVolume3d>(view.camera_entity)?.sanitized();
                    let layers = world
                        .get::<RenderLayers>(view.camera_entity)
                        .copied()
                        .unwrap_or_default();
                    (settings.enabled && settings.intensity > 0.0)
                        .then_some((view.id, (settings, layers)))
                }),
        );
        self.influences.capture(world, !self.settings.is_empty());
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.pending.clear();
        self.retired.clear();
        self.gpu_views.retain(|&(target, id), view| {
            view.prune_bindings();
            world.get_entity(view.camera).is_ok()
                && (!complete
                    || frames.iter().any(|frame| {
                        frame.temporal_target() == target
                            && frame.views().iter().any(|view| view.id == id)
                    }))
        });
        self.retired
            .extend(self.committed.iter().filter_map(|(&key, sample)| {
                let (target, id) = key;
                let missing = world.get_entity(sample.camera).is_err()
                    || (complete
                        && !frames.iter().any(|frame| {
                            frame.temporal_target() == target
                                && frame.views().iter().any(|view| view.id == id)
                        }));
                missing.then_some((key, sample.stamp))
            }));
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
        graph.history_textures(textures(self.settings[&view.id].0), true);
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments().clone();
        let (output, output_id) = board.write(Render3dShared::SCREEN_INDIRECT)?;
        let output = (output, Some(output_id));
        let (volume, layers) = self.settings[&view.view.id];
        let key = (view.temporal.target, view.view.id);
        let pipelines = self.gpu.get_or_insert_with(|| Pipelines {
            update: super::compute_pipeline(
                gpu.device(),
                UPDATE,
                shader::DDGI_UPDATE,
                &UPDATE_ENTRIES,
            ),
            resolve: super::compute_pipeline(
                gpu.device(),
                RESOLVE,
                shader::DDGI_RESOLVE,
                &RESOLVE_ENTRIES,
            ),
            neutral: ScreenLightingFallbacks::new(gpu.device(), gpu.queue()),
        });
        let camera = view.view.camera_entity;
        let stamp = gpu.frame_packet().presentation_stamp();
        let resources = self
            .gpu_views
            .entry(key)
            .or_insert_with(|| ViewGpu::new(gpu, camera, stamp));
        resources.camera = camera;
        resources.stamp = stamp;
        let requests = textures(volume)
            .map(|(slot, descriptor)| (slot, descriptor, view.temporal.reset_lighting));
        let neutral = (&pipelines.neutral.indirect, None);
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
                    ([LatticeUniform::zeroed(); 2], [0.0; 4]),
                );
            }
            Err(error) => return Err(error),
        };
        let current = current.each_ref().map(|(view, id)| (view, *id));
        let scene_history = match scene_history(gpu, &view) {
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
        resources.write_influences(gpu, self.influences.pack(volume, layers, origin, eye));
        // Debug frames leave both probe and radiance slots unwritten. The core history
        // pool requires consecutive writes, so returning to Lit starts fresh.
        let committed = self
            .committed
            .get(&key)
            .filter(|sample| sample.camera == view.view.camera_entity)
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
                pipelines,
                resources,
                &view,
                UpdateDispatch {
                    cascade: index,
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
        resolve(
            gpu,
            pipelines,
            resources,
            &view,
            output,
            &current,
            (
                pairs.map(|(_, uniform)| uniform),
                [volume.normal_bias, volume.view_bias, volume.intensity, 0.0],
            ),
        )?;
        self.pending.insert(key, pairs.map(|(state, _)| state));
        Ok(())
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let target = frame.temporal_target();
        if submitted {
            self.committed.retain(|&(other, id), _| {
                other != target || frame.views().iter().any(|view| view.id == id)
            });
            self.gpu_views.retain(|&(other, id), _| {
                other != target
                    || (self.settings.contains_key(&id)
                        && frame.views().iter().any(|view| view.id == id))
            });
        }
        for view in frame.views() {
            let key = (target, view.id);
            if let Some(state) = self.pending.remove(&key)
                && submitted
            {
                self.committed
                    .retain(|&(other, id), _| id != view.id || other == target);
                self.committed.insert(
                    key,
                    Committed {
                        camera: view.camera_entity,
                        stamp: frame.presentation_stamp(),
                        states: state,
                    },
                );
            } else if submitted {
                self.committed.remove(&key);
            }
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted {
            for &(key, stamp) in &self.retired {
                if self
                    .committed
                    .get(&key)
                    .is_some_and(|sample| sample.stamp == stamp)
                {
                    self.committed.remove(&key);
                }
            }
        }
        self.retired.clear();
        if !submitted {
            self.pending.clear();
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.committed
            .retain(|&(target, _), sample| !retired(target, sample.stamp));
        self.gpu_views
            .retain(|&(target, _), view| !retired(target, view.stamp));
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.gpu_views.clear();
        self.pending.clear();
        self.committed.clear();
        self.retired.clear();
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
    use nara_render_3d::Projection3d;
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
        let camera = world.spawn(Camera3d::default()).id();
        let id = RenderViewId::try_acquire().unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            id,
            camera,
            target,
            viewport,
            Projection3d::default()
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let frame = build_image_render_frame_packet(generation, i, &views, image)
            .unwrap()
            .unwrap();
        feature.begin_frame_extraction(&world, &[&frame], false);
        feature.pending.insert((target, id), states);
        feature.finish_frame_extraction(false);
        assert!(feature.pending.is_empty());
        assert_eq!(feature.committed.len(), usize::from(last_camera.is_some()));

        feature.begin_frame_extraction(&world, &[&frame], false);
        feature.pending.insert((target, id), states);
        feature.finish_frame_extraction(true);
        feature.finish_target(&frame, true);
        assert_eq!(feature.committed.len(), 1);
        assert_eq!(feature.committed[&(target, id)].camera, camera);
        last_camera = Some(camera);
    }
}

struct UpdateDispatch<'a> {
    cascade: usize,
    lattice: LatticeUniform,
    maps: [TextureBinding<'a>; 4],
    scene: Option<[TextureBinding<'a>; 2]>,
    counts: [u32; 3],
}

fn update(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipelines: &Pipelines,
    resources: &mut ViewGpu,
    view: &RenderFeature3dView<'_>,
    UpdateDispatch {
        cascade,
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
            .extend(0.0)
            .to_array(),
        sky_horizon: lighting.sky_horizon.to_vec3().extend(0.0).to_array(),
        sky_zenith: lighting.sky_zenith.to_vec3().extend(0.0).to_array(),
        ambient: lighting.ambient_color.to_vec3().extend(0.0).to_array(),
    };
    let [radiance, previous_depth] = scene.unwrap_or([(&pipelines.neutral.indirect, None); 2]);
    resources.update(
        gpu,
        &pipelines.update,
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
    pipelines: &Pipelines,
    resources: &mut ViewGpu,
    view: &RenderFeature3dView<'_>,
    output: TextureBinding<'_>,
    maps: &[TextureBinding<'_>; 4],
    ([near, far], settings): ([LatticeUniform; 2], [f32; 4]),
) -> Result<(), WgpuRenderError> {
    let uniform = Resolve {
        camera: ScreenCamera::new(view),
        near,
        far,
        settings,
    };
    let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
        "DDGI requires resolved depth",
    ))?;
    let extent = viewport_extent(view.view)
        .ok_or(WgpuRenderError::InvalidTarget("invalid DDGI viewport"))?;
    resources.resolve(
        gpu,
        &pipelines.resolve,
        &uniform,
        [
            (depth, view.opaque_depth_residency),
            (
                view.screen_indirect_ao
                    .unwrap_or(&pipelines.neutral.indirect),
                view.screen_indirect_ao_residency,
            ),
            maps[0],
            maps[1],
            maps[2],
            maps[3],
            output,
        ],
        [extent.width.div_ceil(8), extent.height.div_ceil(8), 1],
    );
    Ok(())
}
