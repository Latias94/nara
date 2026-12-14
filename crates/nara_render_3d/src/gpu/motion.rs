use super::schedule::texture;
use nara_render_core::gpu::{GpuAllocationId, mesh_asset::MeshKey};
use std::{collections::HashMap, ops::Range, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_core::{
    ExtractedView, RenderViewId,
    gpu::{
        RenderPassContext, ViewPassResources, WgpuRenderError, begin_raster_pass, bind_group,
        color_attachment, depth_attachment, texture_binding,
    },
};

use crate::{CameraShading3d, MsaaSamples, ViewJitter3d, ViewTemporalContext};
use nara_scene::WorldWind3d;

use super::{
    DeviceData, DrawPass, ViewDraws, ViewRecord,
    batch::DrawBatch,
    custom_bindings::PreparedResourceKey,
    frame::{Binding, append, append_storage, nonempty},
    instances::{DrawData, InstanceTable},
    pipeline::{DEPTH_FORMAT, Pipelines, RasterPipeline, depth_state},
    scene::{Camera, Matrix, ViewSettings},
    set_viewport,
};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg16Float;
pub(super) const VIEW_BINDING: u32 = 18;
pub(super) const POSE_BINDING: u32 = 19;
pub(super) const JOINT_BINDING: u32 = 20;
const CAMERA_ONLY: u32 = u32::MAX;
const INVALID_POSE: u32 = u32::MAX - 1;
const HISTORY_CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D motion history");

#[derive(Default)]
pub(super) struct MotionFrame {
    pub(super) history: nara_render_core::gpu::ViewHistory<Snapshot>,
    previous_morphs: HashMap<(RenderViewId, u32), [u32; 4]>,
    previous_poses: Vec<DrawData>,
    previous_parameters: HashMap<Entity, Arc<[u8]>>,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    poses: HashMap<(Entity, MeshKey, Option<usize>), Pose>,
    skin: SkinUniforms,
    morph_weights: Vec<u32>,
    globals: nara_render_data::GlobalShaderParams,
    material_origin: Vec3,
}

/// Packed palettes for one submitted view. `ViewHistory` stages this alongside the previous
/// view and publishes it only after submission. GPU bytes use the completion-aware upload ring.
#[derive(Default)]
struct SkinUniforms {
    matrices: Vec<Matrix>,
    offsets: HashMap<(u32, u32), u32>,
}

impl SkinUniforms {
    fn clear(&mut self) {
        self.matrices.clear();
        self.offsets.clear();
    }

    fn capture(&mut self, joints: &[Matrix], draw: &mut DrawData) -> Result<(), WgpuRenderError> {
        if draw.skin_count == 0 {
            draw.skin_offset = 0;
            return Ok(());
        }
        let key = (draw.skin_offset, draw.skin_count);
        if let Some(&offset) = self.offsets.get(&key) {
            draw.skin_offset = offset;
            return Ok(());
        }
        let first = draw.skin_offset as usize;
        let palette = &joints[first..first + draw.skin_count as usize];
        let offset = u32::try_from(self.matrices.len()).map_err(|_| HISTORY_CAPACITY)?;
        offset
            .checked_add(draw.skin_count)
            .ok_or(HISTORY_CAPACITY)?;
        self.matrices
            .try_reserve(palette.len())
            .map_err(|_| HISTORY_CAPACITY)?;
        self.offsets.try_reserve(1).map_err(|_| HISTORY_CAPACITY)?;
        self.matrices.extend_from_slice(palette);
        self.offsets.insert(key, offset);
        draw.skin_offset = offset;
        Ok(())
    }
}

struct Pose {
    data: DrawData,
    teleport_generation: u64,
    multi_history: Option<(usize, usize, u64)>,
    material: Option<MotionMaterial>,
    draw_index: u32,
}

pub(super) struct MotionMaterial {
    pub(super) shader: [u8; 32],
    pub(super) resources: Arc<PreparedResourceKey>,
    pub(super) parameters: Option<Arc<[u8]>>,
}

fn compatible_material(
    previous: Option<&MotionMaterial>,
    current: Option<&MotionMaterial>,
) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => {
            previous.shader == current.shader && previous.resources == current.resources
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy)]
pub(super) struct MotionInputs {
    camera: Camera,
    origin: Vec3,
    jitter: ViewJitter3d,
    temporal: ViewTemporalContext,
    wind: (WorldWind3d, f32),
}

impl MotionInputs {
    pub(super) fn new(
        camera: Camera,
        settings: Option<&ViewSettings>,
        jitter: ViewJitter3d,
        temporal: ViewTemporalContext,
        wind: (WorldWind3d, f32),
    ) -> Self {
        Self {
            camera,
            origin: camera.relative_origin(settings.and_then(|settings| settings.camera_position)),
            jitter,
            temporal,
            wind,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct MotionUniform {
    current_clip: Matrix,
    previous_clip: Matrix,
    sky_from_clip: Matrix,
    surface_from_clip: Matrix,
    previous_material_origin: [f32; 4],
    previous_globals: nara_render_data::GlobalShaderParams,
    previous_clip_to_view_depth: [f32; 4],
    jitter: [f32; 4],
    first_instance_and_reset: [u32; 4],
}

impl MotionUniform {
    fn new(inputs: MotionInputs, previous: Option<&Snapshot>, first_instance: u32) -> Self {
        let temporal = inputs.temporal;
        let clip = inputs.camera.relative_clip(inputs.origin);
        let previous_clip = temporal.prev_relative_world_to_clip;
        let orthographic = inputs.camera.eye.w == 0.0;
        let clip_to_relative = clip.inverse();
        let sky = if orthographic || previous_clip == clip {
            // An orthographic sky uses one direction across the whole view.
            Mat4::IDENTITY
        } else {
            // Reverse-Z far clip reconstructs an eye-relative ray. Project it as a
            // direction (w=0) so movement of the camera origin never moves the sky.
            let mut sky = previous_clip;
            sky.w_axis = Vec4::ZERO;
            sky * clip_to_relative
        };
        let previous_clip_to_view_depth = if orthographic {
            previous_clip.inverse().transpose() * temporal.prev_forward.extend(0.0)
        } else {
            Vec4::ZERO
        };
        let surface = if previous_clip == clip && temporal.prev_origin == inputs.origin {
            Mat4::IDENTITY
        } else {
            let delta = inputs.origin.as_dvec3() - temporal.prev_origin.as_dvec3();
            let translation = (previous_clip.as_dmat4() * delta.extend(1.0)).as_vec4();
            Mat4::from_cols(
                previous_clip.x_axis,
                previous_clip.y_axis,
                previous_clip.z_axis,
                translation,
            ) * clip_to_relative
        };
        Self {
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.to_cols_array_2d(),
            sky_from_clip: sky.to_cols_array_2d(),
            surface_from_clip: surface.to_cols_array_2d(),
            previous_material_origin: previous
                .map_or(inputs.origin, |previous| previous.material_origin)
                .extend(0.0)
                .to_array(),
            previous_globals: previous.map_or_else(
                || {
                    nara_render_data::GlobalShaderParams::new(
                        inputs.wind.0,
                        (temporal.time_seconds - temporal.delta_seconds).max(0.0),
                        temporal.world_position_f64(inputs.origin).to_array(),
                    )
                },
                |sample| sample.globals,
            ),
            previous_clip_to_view_depth: previous_clip_to_view_depth.to_array(),
            jitter: inputs.jitter.current_ndc.extend(0.0).extend(0.0).to_array(),
            first_instance_and_reset: [
                first_instance,
                u32::from(temporal.reset_geometry),
                u32::from(orthographic),
                0,
            ],
        }
    }
}

struct MotionUpload {
    buffer: wgpu::Buffer,
    residency: GpuAllocationId,
    uniform: Binding,
    geometry: Option<(Binding, Binding)>,
}

impl MotionFrame {
    /// Packs previous weights into the same stream as the current mesh before the frame upload.
    pub(super) fn prepare_morphs(
        &mut self,
        context: &mut RenderPassContext<'_>,
        views: &HashMap<RenderViewId, ViewSettings>,
        table: &mut InstanceTable,
        draws: &ViewDraws,
    ) -> Result<(), WgpuRenderError> {
        self.previous_morphs.clear();
        table.morph.reset_previous();
        for view in context.frame.views() {
            let Some(settings) = views
                .get(&view.id)
                .filter(|settings| settings.motion_vectors)
            else {
                continue;
            };
            let batches = draws.view(view.id)?;
            let temporal = batches.camera.prepare_temporal(
                context,
                view,
                context.target.extent,
                Some(settings),
            );
            let Some(previous) = self
                .history
                .previous(context.frame, view, temporal)
                .filter(|history| !history.morph_weights.is_empty())
            else {
                continue;
            };
            let Some(range) = instance_range(batches.all_opaque()) else {
                continue;
            };
            for &index in &draws.instances[range.start as usize..range.end as usize] {
                let draw = &table.draws[index as usize];
                let key = (draw.entity, draw.mesh.clone(), draw.instance_ordinal());
                let Some(old) = previous
                    .poses
                    .get(&key)
                    .filter(|pose| {
                        pose.data.morph[2] != 0
                            && pose.teleport_generation == draw.teleport_generation
                            && pose.multi_history == draw.multi.map(|multi| multi.history)
                    })
                    .map(|pose| pose.data)
                else {
                    continue;
                };
                let first = old.morph[1] as usize;
                let weights = &previous.morph_weights[first..first + old.morph[2] as usize];
                let packed = table
                    .morph
                    .append_previous(&draw.mesh, weights)
                    .ok_or(HISTORY_CAPACITY)?;
                self.previous_morphs
                    .try_reserve(1)
                    .map_err(|_| HISTORY_CAPACITY)?;
                self.previous_morphs.insert((view.id, index), packed);
            }
        }
        Ok(())
    }

    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        inputs: MotionInputs,
        draws: Option<(&InstanceTable, &[u32], u32)>,
        pipelines: &Pipelines,
    ) -> Result<MotionUpload, WgpuRenderError> {
        let mut next = self.history.take_recycled(view.id).unwrap_or_default();
        next.poses.clear();
        next.skin.clear();
        next.morph_weights.clear();
        next.material_origin = inputs.origin;
        next.globals = nara_render_data::GlobalShaderParams::new(
            inputs.wind.0,
            inputs.wind.1,
            inputs.temporal.world_position_f64(inputs.origin).to_array(),
        );
        let previous = self.history.previous(context.frame, view, inputs.temporal);
        self.previous_poses.clear();
        self.previous_parameters.clear();
        self.bytes.clear();
        let uniform = MotionUniform::new(inputs, previous, draws.map_or(0, |(_, _, first)| first));
        let uniform = append(&mut self.bytes, bytemuck::bytes_of(&uniform), 1)?;
        let geometry = if let Some((table, indices, _)) = draws {
            next.poses
                .try_reserve(indices.len())
                .map_err(|_| HISTORY_CAPACITY)?;
            self.previous_poses
                .try_reserve(indices.len())
                .map_err(|_| HISTORY_CAPACITY)?;
            for &index in indices {
                let draw = &table.draws[index as usize];
                let key = (draw.entity, draw.mesh.clone(), draw.instance_ordinal());
                let multi_history = draw.multi.map(|multi| multi.history);
                let mut data = table.data[index as usize];
                next.skin.capture(&table.joints, &mut data)?;
                let material = pipelines.motion_material(draw.entity);
                if !inputs.temporal.reset_geometry {
                    // Replay uses the submitted pose and camera origin in their original basis.
                    let mut old = DrawData::zeroed();
                    old.skin_offset = CAMERA_ONLY;
                    if let Some(pose) = previous.and_then(|sample| sample.poses.get(&key)) {
                        if pose.teleport_generation == draw.teleport_generation
                            && pose.multi_history == multi_history
                            && compatible_material(pose.material.as_ref(), material.as_ref())
                        {
                            if let Some(parameters) = pose
                                .material
                                .as_ref()
                                .and_then(|old| old.parameters.as_ref())
                            {
                                self.previous_parameters
                                    .entry(draw.entity)
                                    .or_insert_with(|| Arc::clone(parameters));
                            }
                            old = pose.data;
                            old.morph = self
                                .previous_morphs
                                .get(&(view.id, index))
                                .copied()
                                .unwrap_or_default();
                            // The replay only uses the first three lanes for morphing.
                            old.morph[3] = pose.draw_index;
                        } else {
                            old.skin_offset = INVALID_POSE;
                        }
                    }
                    self.previous_poses.push(old);
                }
                if data.morph[2] != 0 {
                    let first = data.morph[1] as usize;
                    let weights = &table.morph.words[first..first + data.morph[2] as usize];
                    data.morph[1] =
                        u32::try_from(next.morph_weights.len()).map_err(|_| HISTORY_CAPACITY)?;
                    next.morph_weights
                        .try_reserve(weights.len())
                        .map_err(|_| HISTORY_CAPACITY)?;
                    next.morph_weights.extend_from_slice(weights);
                }
                next.poses.insert(
                    key,
                    Pose {
                        data,
                        teleport_generation: draw.teleport_generation,
                        multi_history,
                        material,
                        draw_index: index,
                    },
                );
            }
            if inputs.temporal.reset_geometry {
                None
            } else {
                let limits = context.device.limits();
                Some((
                    append_storage(
                        &mut self.bytes,
                        bytemuck::cast_slice(&self.previous_poses),
                        &limits,
                    )?,
                    append_storage(
                        &mut self.bytes,
                        nonempty(
                            previous.map_or(&[], |frame| frame.skin.matrices.as_slice()),
                            &Matrix::zeroed(),
                        ),
                        &limits,
                    )?,
                ))
            }
        } else {
            None
        };
        let usage = wgpu::BufferUsages::UNIFORM
            | if geometry.is_some() {
                wgpu::BufferUsages::STORAGE
            } else {
                wgpu::BufferUsages::empty()
            };
        let (buffer, residency) =
            context.upload_buffer_with_allocation("3D motion frame", usage, &self.bytes)?;
        self.history
            .stage(context.frame, view, inputs.temporal, next);
        Ok(MotionUpload {
            buffer,
            residency,
            uniform,
            geometry,
        })
    }
}

#[derive(Default)]
pub(super) struct MotionPipelines {
    shader: Option<wgpu::ShaderModule>,
    fullscreen: [Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>; 4],
    groups: MotionBindings,
}

#[derive(Clone, Copy)]
enum Fullscreen {
    Sky,
    Surface,
    SurfaceMsaa,
    Resolve,
}

#[derive(PartialEq, Eq, Hash)]
enum ResourceKey {
    Buffer(wgpu::Buffer, u64, Option<wgpu::BufferSize>),
    Texture(wgpu::TextureView),
    Sampler(wgpu::Sampler),
}

type GroupKey = (wgpu::BindGroupLayout, [Option<(u32, ResourceKey)>; 6]);
type Residency = [Option<GpuAllocationId>; 2];

struct CachedGroup {
    group: wgpu::BindGroup,
    residency: Residency,
    used: u64,
}

#[derive(Default)]
pub(super) struct MotionBindings {
    entries: HashMap<GroupKey, CachedGroup>,
}

impl MotionBindings {
    pub(super) fn group(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        (label, entries): (&str, &[wgpu::BindGroupEntry<'_>]),
        residency: Residency,
        frame: u64,
    ) -> wgpu::BindGroup {
        let key = (
            layout.clone(),
            std::array::from_fn(|index| {
                let entry = entries.get(index)?;
                let resource = match &entry.resource {
                    wgpu::BindingResource::Buffer(buffer) => {
                        ResourceKey::Buffer(buffer.buffer.clone(), buffer.offset, buffer.size)
                    }
                    wgpu::BindingResource::TextureView(view) => {
                        ResourceKey::Texture((*view).clone())
                    }
                    wgpu::BindingResource::Sampler(sampler) => {
                        ResourceKey::Sampler((*sampler).clone())
                    }
                    _ => unreachable!("unexpected motion binding resource"),
                };
                Some((entry.binding, resource))
            }),
        );
        if let Some(cached) = self.entries.get_mut(&key)
            && cached
                .residency
                .iter()
                .zip(&residency)
                .all(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => a == b && a.is_live(),
                    (None, None) => true,
                    _ => false,
                })
        {
            cached.used = frame;
            return cached.group.clone();
        }
        let group = bind_group(context.device, label, layout, entries);
        if label == "nara_3d_motion_geometry" {
            context.record_geometry_bind_group_creation();
        } else {
            context.record_post_process_bind_group_creation();
        }
        if residency.iter().flatten().all(|token| token.is_live()) {
            self.entries.insert(
                key,
                CachedGroup {
                    group: group.clone(),
                    residency,
                    used: frame,
                },
            );
        }
        group
    }
    pub(super) fn prune(&mut self, frame: u64) {
        self.entries.retain(|_, cached| {
            frame.saturating_sub(cached.used) <= 3
                && cached
                    .residency
                    .iter()
                    .flatten()
                    .all(|token| token.is_live())
        });
    }
}

impl MotionPipelines {
    pub(super) fn prune(&mut self, frame: u64) {
        self.groups.prune(frame);
    }

    fn fullscreen(
        &mut self,
        context: &mut RenderPassContext<'_>,
        mode: Fullscreen,
        entries: &[wgpu::BindGroupEntry<'_>],
        residency: Residency,
        frame: u64,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroup) {
        let device = context.device;
        let (pipeline, layout) = self.fullscreen[mode as usize].get_or_insert_with(|| {
            let shader = self.shader.get_or_insert_with(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_3d_motion_fullscreen"),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader::builtin::MOTION_FULLSCREEN.into(),
                    ),
                })
            });
            let pipeline = fullscreen_pipeline(device, shader, mode);
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        let group = self.groups.group(
            context,
            layout,
            ("nara_3d_motion_fullscreen", entries),
            residency,
            frame,
        );
        (pipeline.clone(), group)
    }

    pub(super) fn resolve(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        graph: ViewPassResources<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, group) = self.fullscreen(
            context,
            Fullscreen::Resolve,
            &[
                texture_binding(0, graph.read(texture::VELOCITY_SAMPLES)?.target.view),
                texture_binding(1, graph.read(texture::DEPTH)?.target.view),
            ],
            [
                graph
                    .read(texture::VELOCITY_SAMPLES)
                    .ok()
                    .and_then(|binding| binding.allocation_id),
                graph
                    .read(texture::DEPTH)
                    .ok()
                    .and_then(|binding| binding.allocation_id),
            ],
            frame,
        );
        let mut pass = begin_motion(
            context,
            graph.write(texture::VELOCITY)?.target.view,
            None,
            graph.read(texture::PREVIOUS_VELOCITY).is_ok(),
        );
        set_viewport(&mut pass, view.viewport);
        draw_fullscreen(&mut pass, &pipeline, &group);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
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
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let upload = motion.upload(context, view, inputs, None, &self.pipelines)?;
        let (pipeline, group) = self.motion.fullscreen(
            context,
            Fullscreen::Sky,
            &[upload.uniform.entry(VIEW_BINDING, &upload.buffer)],
            [Some(upload.residency), None],
            frame,
        );
        let mut pass = begin_motion(
            context,
            graph.write(texture::VELOCITY)?.target.view,
            None,
            graph.read(texture::VELOCITY).is_ok(),
        );
        set_viewport(&mut pass, view.viewport);
        draw_fullscreen(&mut pass, &pipeline, &group);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    pub(super) fn record_motion(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        inputs: MotionInputs,
        motion: &mut MotionFrame,
        preserve: bool,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.all_opaque();
        let instances = instance_range(batches).map(|range| {
            (
                &record.scene.instances,
                &record.draw_indices[range.start as usize..range.end as usize],
                range.start,
            )
        });
        let upload = motion.upload(context, record.view, inputs, instances, &self.pipelines)?;
        let mut views = super::frame::PbrViewGroups::default();
        if let Some((poses, joints)) = upload.geometry {
            self.custom_bindings.prepare_previous(
                context,
                record.view.id,
                &motion.previous_parameters,
                record.frame,
            );
            let scene_color = (!record.batches.scene_color_opaque().is_empty())
                .then(|| {
                    graph
                        .read(texture::OPAQUE_COLOR)
                        .map(|read| read.target.view)
                })
                .transpose()?;
            self.prepare_commands(
                context,
                record,
                batches,
                DrawPass::Motion(
                    record.samples,
                    record.batches.shading == CameraShading3d::Wireframe,
                ),
                (scene_color, None),
                false,
            )?;
            let view = record.data.view_uniform_entry(record.view.id)?;
            let wind = &record.data.wind;
            views.prepare(self.commands.iter().map(|command| command.view), |key| {
                let mut entries = vec![
                    view.clone(),
                    upload.uniform.entry(VIEW_BINDING, &upload.buffer),
                    poses.entry(POSE_BINDING, &upload.buffer),
                    joints.entry(JOINT_BINDING, &upload.buffer),
                ];
                if key.wind_field {
                    entries.extend(wind.entries());
                }
                Ok(self.motion.groups.group(
                    context,
                    self.pipelines.view_layout(key),
                    ("nara_3d_motion_geometry", &entries),
                    [
                        Some(upload.residency),
                        key.wind_field.then_some(wind.residency),
                    ],
                    record.frame,
                ))
            })?;
        }
        let depth = graph.read(texture::DEPTH)?.target.view;
        let (mode, binding) = match record.samples {
            MsaaSamples::Off => (Fullscreen::Surface, 2),
            MsaaSamples::X4 => (Fullscreen::SurfaceMsaa, 1),
        };
        let (pipeline, group) = self.motion.fullscreen(
            context,
            mode,
            &[
                upload.uniform.entry(VIEW_BINDING, &upload.buffer),
                texture_binding(binding, depth),
            ],
            [
                Some(upload.residency),
                graph
                    .read(texture::DEPTH)
                    .ok()
                    .and_then(|binding| binding.allocation_id),
            ],
            record.frame,
        );
        let mut pass = begin_motion(
            context,
            graph.write(texture::VELOCITY)?.target.view,
            Some(depth),
            preserve,
        );
        set_viewport(&mut pass, record.view.viewport);
        draw_fullscreen(&mut pass, &pipeline, &group);
        let mut draws = 1;
        if upload.geometry.is_some() {
            pass.set_bind_group(1, &record.data.geometry, &[]);
            let mut bound_view = None;
            for (command, batch) in self.commands.iter().zip(batches) {
                if bound_view != Some(command.view) {
                    pass.set_bind_group(0, views.get(command.view)?, &[]);
                    bound_view = Some(command.view);
                }
                // Indirect draws have already populated depth. Replaying the original
                // instance ranges lets the equal-depth test select the visible surface.
                draws += command.draw(&mut pass, record.scene, batch.instances.clone());
            }
        }
        drop(pass);
        self.commands.clear();
        context.record_draw_calls(draws);
        Ok(())
    }
}

fn instance_range(batches: &[DrawBatch]) -> Option<Range<u32>> {
    Some(batches.first()?.instances.start..batches.last()?.instances.end)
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
        context.encoder,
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

fn fullscreen_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    mode: Fullscreen,
) -> wgpu::RenderPipeline {
    let (fragment, samples) = match mode {
        Fullscreen::Sky => ("fs_background", None),
        Fullscreen::Surface => ("fs_surface", Some(MsaaSamples::Off)),
        Fullscreen::SurfaceMsaa => ("fs_surface_msaa", Some(MsaaSamples::X4)),
        Fullscreen::Resolve => ("fs_resolve", None),
    };
    let vertex = if samples == Some(MsaaSamples::X4) {
        "vs_fullscreen_msaa"
    } else {
        "vs_fullscreen"
    };
    RasterPipeline {
        vertex: (shader, vertex),
        depth: samples.map(|_| depth_state(DEPTH_FORMAT, false, wgpu::CompareFunction::Always)),
        samples: samples.unwrap_or(MsaaSamples::Off).count(),
        ..RasterPipeline::fullscreen(
            "nara_3d_motion_fullscreen",
            shader,
            fragment,
            &[Some(FORMAT.into())],
        )
    }
    .create(device)
}
