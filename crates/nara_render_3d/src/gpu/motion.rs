use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Weak},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_core::{
    ExtractedView, RenderViewId,
    gpu::{GraphPass, RenderPassContext, WgpuRenderError},
};

use crate::{CameraShading3d, MsaaSamples, ViewJitter3d, ViewTemporalContext, WorldWind3d};

use super::{
    DeviceData, DrawBatch, DrawPass, MeshKey, ViewDraws, ViewRecord,
    custom_bindings::PreparedResourceKey,
    frame::{Binding, append, append_storage, nonempty},
    instances::{DrawData, InstanceTable},
    pipeline::{DEPTH_FORMAT, Pipelines},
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
    pub(super) history: crate::motion::ViewHistory<Snapshot>,
    previous_morphs: HashMap<(RenderViewId, u32), [u32; 4]>,
    previous_poses: Vec<DrawData>,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    poses: HashMap<(Entity, MeshKey, Option<usize>), Pose>,
    joints: Vec<Matrix>,
    morph_weights: Vec<u32>,
    wind: (WorldWind3d, f32),
    material_origin: Vec3,
    material_wind_phase: [f32; 4],
}

struct Pose {
    data: DrawData,
    teleport_generation: u64,
    multi_history: Option<(usize, usize, u64)>,
    material: Option<([u8; 32], Arc<PreparedResourceKey>)>,
    draw_index: u32,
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
            origin: camera.relative_origin(settings),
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
    previous_wind: [f32; 4],
    previous_wind_motion: [f32; 4],
    previous_wind_uv: [f32; 4],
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
        let (wind, time) = previous.map_or(
            (
                inputs.wind.0,
                (temporal.time_seconds - temporal.delta_seconds).max(0.0),
            ),
            |previous| previous.wind,
        );
        Self {
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.to_cols_array_2d(),
            sky_from_clip: sky.to_cols_array_2d(),
            surface_from_clip: surface.to_cols_array_2d(),
            previous_material_origin: previous
                .map_or(inputs.origin, |previous| previous.material_origin)
                .extend(0.0)
                .to_array(),
            previous_wind: [
                wind.direction.x,
                wind.direction.y,
                wind.speed,
                wind.gust_strength,
            ],
            previous_wind_motion: [wind.gust_frequency, wind.noise_scale, time, wind.turbulence],
            previous_wind_uv: previous.map_or([0.0; 4], |sample| sample.material_wind_phase),
            previous_clip_to_view_depth: previous_clip_to_view_depth.to_array(),
            jitter: inputs.jitter.current_ndc.extend(0.0).extend(0.0).to_array(),
            first_instance_and_reset: [
                first_instance,
                u32::from(temporal.history_reset),
                u32::from(orthographic),
                0,
            ],
        }
    }
}

struct MotionUpload {
    buffer: wgpu::Buffer,
    residency: Weak<()>,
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
        next.joints.clear();
        next.morph_weights.clear();
        next.wind = inputs.wind;
        next.material_origin = inputs.origin;
        next.material_wind_phase = crate::wind::vertex_wind_phase(
            inputs.temporal.world_position_f64(inputs.origin).to_array(),
            inputs.wind.0,
            inputs.wind.1,
        );
        let previous = self.history.previous(context.frame, view, inputs.temporal);
        self.previous_poses.clear();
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
                let first = data.skin_offset as usize;
                let joints = &table.joints[first..first + data.skin_count as usize];
                data.skin_offset =
                    u32::try_from(next.joints.len()).map_err(|_| HISTORY_CAPACITY)?;
                next.joints
                    .try_reserve(joints.len())
                    .map_err(|_| HISTORY_CAPACITY)?;
                next.joints.extend_from_slice(joints);
                let material = pipelines.motion_material(draw.entity);
                if !inputs.temporal.history_reset {
                    // Replay uses the submitted pose and camera origin in their original basis.
                    let mut old = DrawData::zeroed();
                    old.skin_offset = CAMERA_ONLY;
                    if let Some(pose) = previous.and_then(|sample| sample.poses.get(&key)) {
                        if pose.teleport_generation == draw.teleport_generation
                            && pose.multi_history == multi_history
                            && pose.material == material
                        {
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
            if inputs.temporal.history_reset {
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
                            previous.map_or(&[], |frame| frame.joints.as_slice()),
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
            context.upload_buffer_with_residency("3D motion frame", usage, &self.bytes)?;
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
}

type GroupKey = (wgpu::BindGroupLayout, [Option<(u32, ResourceKey)>; 4]);
type Residency = [Option<Weak<()>>; 2];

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
                    _ => unreachable!("motion bindings use only buffers and texture views"),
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
                    (Some(a), Some(b)) => a.ptr_eq(b) && a.strong_count() != 0,
                    (None, None) => true,
                    _ => false,
                })
        {
            cached.used = frame;
            return cached.group.clone();
        }
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout,
                entries,
            });
        if label == "nara_3d_motion_geometry" {
            context.record_geometry_bind_group_creation();
        } else {
            context.record_post_process_bind_group_creation();
        }
        if residency
            .iter()
            .flatten()
            .all(|token| token.strong_count() != 0)
        {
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
                    .all(|token| token.strong_count() != 0)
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
        graph: GraphPass<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, group) = self.fullscreen(
            context,
            Fullscreen::Resolve,
            &[
                texture_entry(0, graph.read(0)?.target.view),
                texture_entry(1, graph.read(1)?.target.view),
            ],
            [graph.read_residency(0), graph.read_residency(1)],
            frame,
        );
        let mut pass = begin_motion(
            context,
            graph.write(0)?.target.view,
            None,
            graph.read(2).is_ok(),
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
        graph: GraphPass<'_>,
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
            graph.write(0)?.target.view,
            None,
            graph.read(0).is_ok(),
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
        graph: GraphPass<'_>,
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
        let geometry = if let Some((poses, joints)) = upload.geometry {
            let scene_color = (!record.batches.scene_color_opaque().is_empty())
                .then(|| graph.read(1).map(|read| read.target.view))
                .transpose()?;
            self.prepare_commands(
                context,
                record,
                batches,
                DrawPass::Motion(
                    record.samples,
                    record.batches.shading == CameraShading3d::Wireframe,
                ),
                scene_color,
                false,
            )?;
            Some(self.motion.groups.group(
                context,
                self.pipelines.motion_view_layout(),
                (
                    "nara_3d_motion_geometry",
                    &[
                        record.data.view_uniform_entry(record.view.id)?,
                        upload.uniform.entry(VIEW_BINDING, &upload.buffer),
                        poses.entry(POSE_BINDING, &upload.buffer),
                        joints.entry(JOINT_BINDING, &upload.buffer),
                    ],
                ),
                [Some(upload.residency.clone()), None],
                record.frame,
            ))
        } else {
            None
        };
        let depth = graph.read(0)?.target.view;
        let (mode, binding) = match record.samples {
            MsaaSamples::Off => (Fullscreen::Surface, 2),
            MsaaSamples::X4 => (Fullscreen::SurfaceMsaa, 1),
        };
        let (pipeline, group) = self.motion.fullscreen(
            context,
            mode,
            &[
                upload.uniform.entry(VIEW_BINDING, &upload.buffer),
                texture_entry(binding, depth),
            ],
            [Some(upload.residency), graph.read_residency(0)],
            record.frame,
        );
        let mut pass = begin_motion(context, graph.write(0)?.target.view, Some(depth), preserve);
        set_viewport(&mut pass, record.view.viewport);
        draw_fullscreen(&mut pass, &pipeline, &group);
        let mut draws = 1;
        if let Some(geometry) = &geometry {
            pass.set_bind_group(0, geometry, &[]);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            for (command, batch) in self.commands.iter().zip(batches) {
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
    context
        .encoder
        .begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nara_3d_motion_vectors"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: velocity,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: depth.map(|view| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: None,
                stencil_ops: None,
            }),
            ..Default::default()
        })
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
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
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_3d_motion_fullscreen"),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vertex),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(FORMAT.into())],
        }),
        primitive: Default::default(),
        depth_stencil: samples.map(|_| wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: samples.unwrap_or(MsaaSamples::Off).count(),
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}
