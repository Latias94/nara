use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView,
    ScreenLightingFallbacks, ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{
        GraphResourceKey, PooledTextureDescriptor, ViewGraph, WgpuRenderError, bind_group,
        buffer_binding, texture_binding,
    },
};

use crate::{
    DdgiVolume3d,
    screen::{ScreenCamera, viewport_extent},
    shader,
};

mod lattice;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/probe_history.rs"]
mod probe_history;
use lattice::{FORMAT, LatticeUniform, Layout, State};

const UPDATE: &str = "nara_3d_ddgi_update";
const RESOLVE: &str = "nara_3d_ddgi_resolve";
type ViewKey = (RenderTarget, RenderViewId);

#[derive(Default)]
pub(super) struct DiffuseProbes {
    settings: HashMap<RenderViewId, DdgiVolume3d>,
    committed: HashMap<ViewKey, (RenderPresentationStamp, [State; 2])>,
    pending: HashMap<ViewKey, [State; 2]>,
    gpu: Option<Pipelines>,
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
                    let settings = world.get::<DdgiVolume3d>(view.camera_entity)?.sanitized();
                    (settings.enabled && settings.intensity > 0.0).then_some((view.id, settings))
                }),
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
        graph.history_textures(textures(self.settings[&view.id]), true);
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let output = board.write(Render3dShared::SCREEN_INDIRECT)?.0;
        let volume = self.settings[&view.view.id];
        let key = (view.temporal.target, view.view.id);
        let pipelines = self.gpu.get_or_insert_with(|| Pipelines {
            update: super::compute_pipeline(gpu.device(), UPDATE, shader::DDGI_UPDATE),
            resolve: super::compute_pipeline(gpu.device(), RESOLVE, shader::DDGI_RESOLVE),
            neutral: ScreenLightingFallbacks::new(gpu.device(), gpu.queue()),
        });
        let requests = textures(volume)
            .map(|(slot, descriptor)| (slot, descriptor, view.temporal.reset_lighting));
        let neutral = &pipelines.neutral.indirect;
        let (previous, current) = match gpu.prepare_history_group(view.view.id, requests) {
            Ok(history) => (
                history.each_ref().map(|pair| pair.prev.cloned()),
                history.map(|pair| pair.current.clone()),
            ),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => {
                return resolve(
                    gpu,
                    pipelines,
                    view,
                    output,
                    &[neutral; 4],
                    [LatticeUniform::zeroed(); 2],
                    [0.0; 4],
                );
            }
            Err(error) => return Err(error),
        };
        let scene_history = scene_history(gpu, view)?;
        let layouts = Layout::pair(volume);
        let committed = self.committed.get(&key).map(|(_, states)| states);
        let pairs = std::array::from_fn::<_, 2, _>(|index| {
            let valid = previous[index * 2..index * 2 + 2]
                .iter()
                .all(Option::is_some);
            State::advance(
                layouts[index],
                view.temporal.world_origin_offset,
                view.raster_origin(),
                if view.eye.w == 0.0 {
                    view.raster_origin()
                } else {
                    view.eye.truncate()
                },
                committed.filter(|_| valid).map(|states| states[index]),
                volume.hysteresis,
            )
        });
        for (index, (_, lattice)) in pairs.iter().enumerate() {
            let maps = index * 2;
            let input = [
                previous[maps].as_ref().unwrap_or(neutral),
                previous[maps + 1].as_ref().unwrap_or(neutral),
                &current[maps],
                &current[maps + 1],
            ];
            update(
                gpu,
                pipelines,
                view,
                *lattice,
                input,
                scene_history.as_ref(),
                layouts[index],
            )?;
            gpu.mark_history_written(view.view.id, requests[maps].0);
            gpu.mark_history_written(view.view.id, requests[maps + 1].0);
        }
        resolve(
            gpu,
            pipelines,
            view,
            output,
            &current.each_ref(),
            pairs.map(|(_, uniform)| uniform),
            [volume.normal_bias, volume.view_bias, volume.intensity, 0.0],
        )?;
        self.pending.insert(key, pairs.map(|(state, _)| state));
        Ok(())
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let target = frame.temporal_target();
        for view in frame.views() {
            let key = (target, view.id);
            if let Some(state) = self.pending.remove(&key)
                && submitted
            {
                self.committed
                    .retain(|&(other, id), _| id != view.id || other == target);
                self.committed
                    .insert(key, (frame.presentation_stamp(), state));
            } else if submitted {
                self.committed.remove(&key);
            }
        }
    }

    fn finish_frame_extraction(&mut self, _: bool) {
        self.pending.clear();
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.committed
            .retain(|&(target, _), (stamp, _)| !retired(target, *stamp));
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.pending.clear();
        self.committed.clear();
    }
}

fn textures(volume: DdgiVolume3d) -> [(&'static str, PooledTextureDescriptor); 4] {
    let [near, far] = Layout::pair(volume);
    let [a, b] = near.textures(0);
    let [c, d] = far.textures(1);
    [a, b, c, d]
}

fn scene_history(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    view: &RenderFeature3dView<'_>,
) -> Result<Option<[wgpu::TextureView; 2]>, WgpuRenderError> {
    if view.temporal.reset_lighting {
        return Ok(None);
    }
    let requests = Render3dShared::opaque_history_descriptors(view.attachment_extent)
        .map(|(slot, descriptor)| (slot, descriptor, false));
    match gpu.prepare_history_group(view.view.id, requests) {
        Ok([radiance, depth]) => Ok(radiance
            .prev
            .zip(depth.prev)
            .map(|(radiance, depth)| [radiance.clone(), depth.clone()])),
        Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => Ok(None),
        Err(error) => Err(error),
    }
}

fn update(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipelines: &Pipelines,
    view: &RenderFeature3dView<'_>,
    lattice: LatticeUniform,
    maps: [&wgpu::TextureView; 4],
    scene: Option<&[wgpu::TextureView; 2]>,
    layout: Layout,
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
    let uniform = gpu.upload_buffer(
        UPDATE,
        wgpu::BufferUsages::UNIFORM,
        bytemuck::bytes_of(&uniform),
    )?;
    let [radiance, previous_depth] =
        scene.map_or([&pipelines.neutral.indirect; 2], |scene| scene.each_ref());
    let entries = [
        buffer_binding(
            0,
            &uniform,
            0,
            wgpu::BufferSize::new(size_of::<Update>() as u64),
        ),
        texture_binding(1, maps[0]),
        texture_binding(2, maps[1]),
        texture_binding(3, maps[2]),
        texture_binding(4, maps[3]),
        texture_binding(5, depth),
        texture_binding(6, radiance),
        texture_binding(7, previous_depth),
    ];
    let counts = layout.cascade.counts;
    dispatch(
        gpu,
        UPDATE,
        &pipelines.update,
        &entries,
        [counts.x, counts.y, counts.z],
    );
    Ok(())
}

fn resolve(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipelines: &Pipelines,
    view: &RenderFeature3dView<'_>,
    output: &wgpu::TextureView,
    maps: &[&wgpu::TextureView; 4],
    [near, far]: [LatticeUniform; 2],
    settings: [f32; 4],
) -> Result<(), WgpuRenderError> {
    let uniform = Resolve {
        camera: ScreenCamera::new(view),
        near,
        far,
        settings,
    };
    let uniform = gpu.upload_buffer(
        RESOLVE,
        wgpu::BufferUsages::UNIFORM,
        bytemuck::bytes_of(&uniform),
    )?;
    let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
        "DDGI requires resolved depth",
    ))?;
    let extent = viewport_extent(view.view)
        .ok_or(WgpuRenderError::InvalidTarget("invalid DDGI viewport"))?;
    let entries = [
        buffer_binding(
            0,
            &uniform,
            0,
            wgpu::BufferSize::new(size_of::<Resolve>() as u64),
        ),
        texture_binding(1, depth),
        texture_binding(
            2,
            view.ambient_visibility
                .unwrap_or(&pipelines.neutral.indirect),
        ),
        texture_binding(3, maps[0]),
        texture_binding(4, maps[1]),
        texture_binding(5, maps[2]),
        texture_binding(6, maps[3]),
        texture_binding(7, output),
    ];
    dispatch(
        gpu,
        RESOLVE,
        &pipelines.resolve,
        &entries,
        [extent.width.div_ceil(8), extent.height.div_ceil(8), 1],
    );
    Ok(())
}

fn dispatch(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    pipeline: &wgpu::ComputePipeline,
    entries: &[wgpu::BindGroupEntry<'_>],
    [x, y, z]: [u32; 3],
) {
    let group = bind_group(
        gpu.device(),
        label,
        &pipeline.get_bind_group_layout(0),
        entries,
    );
    let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &group, &[]);
    pass.dispatch_workgroups(x, y, z);
}
