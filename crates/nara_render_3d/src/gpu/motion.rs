use super::schedule::texture;
use crate::gpu::GpuResult;
use nara_render_core::gpu::{
    DirtyRangePolicy, FrameUploadBuilder, GpuAllocationId, ResidentBuffer, mesh_asset::MeshKey,
};
use std::{collections::HashMap, ops::Range, sync::Arc};

use crate::gpu::bindings::PassBindings;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_core::{
    ExtractedView, RenderViewId,
    gpu::{
        BindGroupKind, RenderPassContext, ViewPassResources, WgpuRenderError, begin_raster_pass,
        buffer_binding, color_attachment, depth_attachment, texture_binding,
    },
};

use crate::wind::ExtractedWind3d;
use crate::{CameraShading3d, MsaaSamples, ViewJitter3d, ViewTemporalContext};

use super::{
    DeviceData, DrawPass, ViewDraws, ViewRecord,
    batch::DrawBatch,
    custom_bindings::PreparedResourceKey,
    frame::Binding,
    instances::{DrawData, InstanceTable},
    pipeline::Pipelines,
    scene::{Matrix, ViewGeometry, ViewSettings},
    set_viewport,
};

mod history;
mod pose_buffer;
mod uniform;

#[cfg(not(target_family = "wasm"))]
pub(super) use history::MotionHistory;
use history::Snapshot;
#[cfg(test)]
use history::history_size;
pub(super) use history::{MotionFrame, MotionMaterial};
use pose_buffer::{PoseBuffer, PoseUploadStats};
#[cfg(test)]
use pose_buffer::{PoseMirror, pose_changes};
pub(super) use uniform::{MotionInputs, MotionUniform};

pub(super) const FORMAT: wgpu::TextureFormat = nara_render_core::gpu::TEMPORAL_VELOCITY_FORMAT;
// Alias the 4x HDR color slot after transparent resolve instead of allocating a
// separate 4x velocity attachment on 4K MSAA views.
pub(super) const MSAA_FORMAT: wgpu::TextureFormat = FORMAT;
pub(super) const FEATURE_VELOCITY: super::schedule::SurfaceOutput = (
    crate::FeatureSurfaceOutputs::Velocity,
    crate::Render3dShared::VELOCITY_LABEL,
    FORMAT,
);
pub(super) const VIEW_BINDING: u32 = 18;
pub(super) const POSE_BINDING: u32 = 19;
pub(super) const JOINT_BINDING: u32 = 20;
const INVALID_POSE: u32 = u32::MAX - 1;
const HISTORY_CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D motion history");

#[derive(Clone)]
struct MotionUpload {
    buffer: wgpu::Buffer,
    residency: GpuAllocationId,
    uniform: Binding,
    joints: Option<MotionPalette>,
}

#[derive(Clone)]
enum MotionPalette {
    Frame(Binding),
    Displaced(wgpu::Buffer, GpuAllocationId),
}

#[derive(Clone)]
pub(super) struct MotionGeometry {
    upload: MotionUpload,
    poses: Option<(wgpu::Buffer, u64, Option<GpuAllocationId>)>,
}

impl MotionGeometry {
    pub(super) fn view(&self) -> wgpu::BindGroupEntry<'_> {
        self.upload.uniform.entry(VIEW_BINDING, &self.upload.buffer)
    }

    pub(super) fn residency(&self) -> GpuAllocationId {
        self.upload.residency
    }

    pub(super) fn residencies(&self) -> [Option<GpuAllocationId>; 3] {
        [
            Some(self.upload.residency),
            self.poses.as_ref().and_then(|(_, _, id)| *id),
            match &self.upload.joints {
                Some(MotionPalette::Displaced(_, id)) => Some(*id),
                _ => None,
            },
        ]
    }

    pub(super) fn entries(&self) -> [wgpu::BindGroupEntry<'_>; 3] {
        let upload = &self.upload;
        // On reset the vertex shader skips both history reads. Bind valid read-only ranges
        // from the same upload so the pipeline and layout stay resident across cuts.
        let pose = match &self.poses {
            Some((buffer, size, _)) => {
                buffer_binding(POSE_BINDING, buffer, 0, wgpu::BufferSize::new(*size))
            }
            None => upload.uniform.entry(POSE_BINDING, &upload.buffer),
        };
        [
            upload.uniform.entry(VIEW_BINDING, &upload.buffer),
            pose,
            match &upload.joints {
                Some(MotionPalette::Displaced(buffer, _)) => {
                    buffer_binding(JOINT_BINDING, buffer, 0, None)
                }
                Some(MotionPalette::Frame(binding)) => binding.entry(JOINT_BINDING, &upload.buffer),
                None => upload.uniform.entry(JOINT_BINDING, &upload.buffer),
            },
        ]
    }
}

#[derive(Default)]
pub(super) struct MotionPipelines {
    poses: HashMap<(nara_render_core::RenderTarget, RenderViewId), PoseBuffer>,
    shader: Option<wgpu::ShaderModule>,
    fullscreen: [Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>; 4],
    groups: PassBindings,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Fullscreen {
    Sky,
    Surface,
    SurfaceMsaa,
    Resolve,
}

type Residency = [Option<GpuAllocationId>; 2];

impl MotionPipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.groups.begin_frame();
        self.poses
            .retain(|_, poses| frame.saturating_sub(poses.used) <= 3);
    }

    pub(super) fn prewarm_surface(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        mode: Fullscreen,
    ) -> bool {
        let hit = self.fullscreen[mode as usize].is_some();
        self.prepare_fullscreen(device, cache, mode);
        hit
    }

    fn prepare_fullscreen(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        mode: Fullscreen,
    ) {
        self.fullscreen[mode as usize].get_or_insert_with(|| {
            let shader = self.shader.get_or_insert_with(|| {
                crate::gpu::bindings::shader(
                    device,
                    "nara_3d_motion_fullscreen",
                    crate::shader::builtin::MOTION_FULLSCREEN(),
                )
            });
            super::pso_delivery::Auxiliary::Motion(mode).build(device, cache, shader)
        });
    }

    fn fullscreen(
        &mut self,
        context: &mut RenderPassContext<'_>,
        mode: Fullscreen,
        entries: &[wgpu::BindGroupEntry<'_>],
        residency: Residency,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroup) {
        self.prepare_fullscreen(context.device, context.pipeline_cache(), mode);
        let (pipeline, layout) = self.fullscreen[mode as usize]
            .as_ref()
            .expect("prepared fullscreen pipeline");
        let group = self.groups.group(
            context.device,
            layout,
            (
                BindGroupKind::PostProcess,
                "nara_3d_motion_fullscreen",
                entries,
            ),
            residency,
        );
        (pipeline.clone(), group)
    }

    pub(super) fn resolve(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        graph: ViewPassResources<'_>,
    ) -> GpuResult {
        let velocity = graph.read(texture::VELOCITY_SAMPLES)?;
        let depth = graph.read(texture::DEPTH)?;
        let (pipeline, group) = self.fullscreen(
            context,
            Fullscreen::Resolve,
            &[
                texture_binding(0, velocity.target.view),
                texture_binding(1, depth.target.view),
            ],
            [velocity.allocation_id, depth.allocation_id],
        );
        record_fullscreen(
            context,
            view,
            graph,
            texture::PREVIOUS_VELOCITY,
            pipeline,
            group,
        )
    }
}

impl DeviceData {
    pub(super) fn record_motion_background(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        graph: ViewPassResources<'_>,
        inputs: MotionInputs,
        motion: &mut MotionFrame,
    ) -> GpuResult {
        let upload = motion.upload(context, view, inputs, None, None, &self.pipelines)?;
        let (pipeline, group) = self.motion.fullscreen(
            context,
            Fullscreen::Sky,
            &[upload.uniform.entry(VIEW_BINDING, &upload.buffer)],
            [Some(upload.residency), None],
        );
        record_fullscreen(context, view, graph, texture::VELOCITY, pipeline, group)
    }

    fn prepare_motion(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        inputs: MotionInputs,
        motion: &mut MotionFrame,
    ) -> GpuResult<MotionGeometry> {
        // FrameData has uploaded the shared weights for all views of this target.
        motion.pose_upload_bytes += std::mem::take(&mut motion.pending_morph_bytes);
        let batches = record.batches.surface_batches(true);
        let instances = instance_range(batches).map(|range| history::MotionDraws {
            table: record.scene.instances,
            batches: record.batches,
            indices: &record.draw_indices[range.start as usize..range.end as usize],
            first: range.start,
        });
        let upload = motion.upload(
            context,
            record.view,
            inputs,
            instances,
            self.instances.appearances(),
            &self.pipelines,
        )?;
        let key = (inputs.temporal.target, record.view.id);
        if upload.joints.is_none()
            && let Some(poses) = self.motion.poses.get_mut(&key)
        {
            poses.mirror.revisions.clear();
            poses.mirror.stats = PoseUploadStats::default();
        }
        let poses = if upload.joints.is_some() {
            self.custom_bindings.prepare_previous(
                context,
                record.view.id,
                &motion.previous_parameters,
                record.frame,
            );
            let buffer = self.motion.poses.entry(key).or_default();
            let (poses, pose_residency) = buffer.upload(
                context,
                record.frame,
                &motion.previous_poses,
                &motion.revisions,
            )?;
            let poses = poses.clone();
            motion.pose_upload_bytes += buffer.mirror.stats.uploaded_bytes;
            Some((
                poses,
                std::mem::size_of_val(motion.previous_poses.as_slice()) as u64,
                pose_residency,
            ))
        } else {
            None
        };
        Ok(MotionGeometry { upload, poses })
    }

    pub(super) fn record_motion(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        inputs: MotionInputs,
        motion: &mut MotionFrame,
        step: nara_render_core::gpu::ViewStepId,
    ) -> GpuResult {
        let geometry = if let Some(cached) = record.recording.motion.borrow().clone() {
            cached
        } else {
            let prepared = self.prepare_motion(context, record, inputs, motion)?;
            *record.recording.motion.borrow_mut() = Some(prepared.clone());
            prepared
        };
        let upload = &geometry.upload;
        // MRT only needs the fullscreen sky/depth seed. Geometry consumes the same upload
        // in the color pass, including the reset variant with no previous palette.
        let replay = step != super::schedule::MOTION_SEED && geometry.poses.is_some();
        let batches = record
            .batches
            .surface_replay(step == super::schedule::MOTION, false);
        let mut views = super::frame::PbrViewGroups::default();
        if replay {
            let scene_color = super::raster::opaque_scene_color(
                graph,
                !record.batches.scene_color_opaque().is_empty(),
            )?;
            self.prepare_commands(
                context,
                record,
                batches.clone(),
                DrawPass::Motion(
                    record.samples,
                    record.batches.shading == CameraShading3d::Wireframe,
                ),
                (scene_color, None),
            )?;
            let view = record.data.view_uniform_entry(record.view.id)?;
            let wind = &record.data.wind;
            views.prepare(
                self.commands.iter().flat_map(|command| command.views()),
                |key| {
                    let [motion, pose, joints] = geometry.entries();
                    let [noise, sampler] = wind.entries();
                    let entries = [view.clone(), motion, pose, joints, noise, sampler];
                    let entries = &entries[..if key.wind_field { 6 } else { 4 }];
                    Ok(self.motion.groups.group(
                        context.device,
                        self.pipelines.view_layout(key),
                        (BindGroupKind::Geometry, "nara_3d_motion_geometry", entries),
                        geometry_residencies(
                            geometry.residencies(),
                            record.data.buffer_residency,
                            key.wind_field.then_some(wind.residency),
                        ),
                    ))
                },
            )?;
        }
        let depth = graph.read(texture::DEPTH)?;
        let (mode, binding) = match record.samples {
            MsaaSamples::Off => (Fullscreen::Surface, 2),
            MsaaSamples::X4 => (Fullscreen::SurfaceMsaa, 1),
        };
        let (pipeline, group) = self.motion.fullscreen(
            context,
            mode,
            &[
                upload.uniform.entry(VIEW_BINDING, &upload.buffer),
                texture_binding(binding, depth.target.view),
            ],
            [Some(upload.residency), depth.allocation_id],
        );
        let mut pass = begin_motion(
            context,
            graph.write(texture::VELOCITY)?.target.view,
            Some(depth.target.view),
            graph.has_read(texture::VELOCITY),
        );
        let executor = super::mesh_replay::MeshReplayExecutor::begin(
            &mut pass,
            record,
            &self.commands,
            &views,
        );
        draw_fullscreen(&mut pass, &pipeline, &group);
        let mut draws = 1;
        if replay {
            draws += executor.draw_batches(&mut pass, batches)?;
        }
        drop(pass);
        self.finish_replay(context, draws);
        Ok(())
    }
}

fn instance_range(batches: &[DrawBatch]) -> Option<Range<u32>> {
    Some(batches.first()?.instances.start..batches.last()?.instances.end)
}

fn record_fullscreen(
    context: &mut RenderPassContext<'_>,
    view: &ExtractedView,
    graph: ViewPassResources<'_>,
    prior: nara_render_core::gpu::GraphResourceKey,
    pipeline: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
) -> GpuResult {
    let mut pass = begin_motion(
        context,
        graph.write(texture::VELOCITY)?.target.view,
        None,
        graph.has_read(prior),
    );
    set_viewport(&mut pass, view.viewport);
    draw_fullscreen(&mut pass, &pipeline, &group);
    drop(pass);
    context.record_draw_calls(1);
    Ok(())
}

fn begin_motion<'a>(
    context: &'a mut RenderPassContext<'_>,
    velocity: &wgpu::TextureView,
    depth: Option<&wgpu::TextureView>,
    preserve: bool,
) -> wgpu::RenderPass<'a> {
    let load = if preserve {
        wgpu::LoadOp::Load
    } else {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    };
    begin_raster_pass(
        context,
        "nara_3d_motion_vectors",
        &[color_attachment(velocity, load, None)],
        depth.map(|view| depth_attachment(view, None, wgpu::StoreOp::Store)),
    )
}

fn draw_fullscreen(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    group: &wgpu::BindGroup,
) {
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.draw(0..3, 0..1);
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/motion_tests.rs"]
mod tests;

fn geometry_residencies(
    motion: [Option<GpuAllocationId>; 3],
    view: GpuAllocationId,
    wind: Option<GpuAllocationId>,
) -> [Option<GpuAllocationId>; 5] {
    [motion[0], motion[1], motion[2], Some(view), wind]
}

#[test]
fn geometry_tracks_external_residencies() {
    use nara_render_core::gpu::GpuAllocation;
    let upload = GpuAllocation::default();
    let pose = GpuAllocation::default();
    let displaced = GpuAllocation::default();
    let view = GpuAllocation::default();
    let wind = GpuAllocation::default();
    let motion = [Some(upload.id()), Some(pose.id()), Some(displaced.id())];
    for field in [None, Some(wind.id())] {
        assert_eq!(
            geometry_residencies(motion, view.id(), field),
            [
                Some(upload.id()),
                Some(pose.id()),
                Some(displaced.id()),
                Some(view.id()),
                field,
            ]
        );
    }
}
