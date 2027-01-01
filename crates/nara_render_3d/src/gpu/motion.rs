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

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg16Float;
// Alias the 4x HDR color slot after transparent resolve instead of allocating a
// separate 4x Rg16Float attachment on 4K MSAA views.
pub(super) const MSAA_FORMAT: wgpu::TextureFormat = super::reflectance::FORMAT;
pub(super) const FEATURE_VELOCITY: super::schedule::SurfaceOutput = (
    crate::FeatureSurfaceOutputs::Velocity,
    crate::Render3dShared::VELOCITY_LABEL,
    FORMAT,
);
pub(super) const VIEW_BINDING: u32 = 18;
pub(super) const POSE_BINDING: u32 = 19;
pub(super) const JOINT_BINDING: u32 = 20;
const CAMERA_ONLY: u32 = u32::MAX;
const INVALID_POSE: u32 = u32::MAX - 1;
const HISTORY_CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D motion history");

/// The renderer settles this hook once for the complete submission, including
/// aborted encoders and frames with no motion-vector consumers.
#[derive(Default)]
pub(super) struct MotionHistory {
    views: nara_render_core::gpu::ViewHistory<Snapshot>,
    pub(super) recording: Option<u64>,
    pub(super) submitted_frame: Option<u64>,
}
impl std::ops::Deref for MotionHistory {
    type Target = nara_render_core::gpu::ViewHistory<Snapshot>;
    fn deref(&self) -> &Self::Target {
        &self.views
    }
}
impl std::ops::DerefMut for MotionHistory {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.views
    }
}
impl MotionHistory {
    pub(super) fn finish_retirements(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
        if let Some(frame) = self.recording.take()
            && submitted
        {
            self.submitted_frame = Some(frame);
        }
    }
}

#[derive(Default)]
pub(super) struct MotionFrame {
    pub(super) pose_upload_bytes: usize,
    pending_morph_bytes: usize,
    pub(super) history: MotionHistory,
    previous_morphs: HashMap<(RenderViewId, u32), [u32; 4]>,
    previous_poses: Vec<DrawData>,
    revisions: Vec<u64>,
    previous_parameters: HashMap<super::instances::MaterialId, Arc<[u8]>>,
    payload: Option<FrameUploadBuilder>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub(super) frame: Option<u64>,
    poses: Vec<Pose>,
    rigid: Vec<RigidRun>,
    lookup: HashMap<PoseKey, usize>,
    // Pose keys use pointer identity. Pin each distinct allocation until this sample retires.
    meshes: HashMap<usize, MeshKey>,
    materials: HashMap<super::instances::MaterialId, Option<MotionMaterial>>,
    skin: SkinUniforms,
    // Only views with custom vertex displacement need a submitted appearance snapshot.
    displacement: Option<(wgpu::Buffer, Arc<nara_render_core::gpu::GpuAllocation>)>,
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

    fn capture(&mut self, joints: &[Matrix], draw: &mut DrawData) -> GpuResult {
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

type PoseKey = (Entity, usize, Option<usize>);

fn pose_key(draw: &super::instances::Draw) -> PoseKey {
    (
        draw.entity,
        Arc::as_ptr(&draw.mesh.0) as usize,
        draw.instance_ordinal(),
    )
}

fn history_size(joints: u64, appearances: u64, limit: u64) -> GpuResult<u64> {
    joints
        .checked_add(appearances)
        .and_then(|bytes| bytes.checked_next_multiple_of(size_of::<Matrix>() as u64))
        .filter(|&bytes| bytes <= limit)
        .ok_or(HISTORY_CAPACITY)
}

impl Snapshot {
    // Binding 20 holds joint matrices followed by two appearance records per matrix.
    // Copy directly on the GPU so a tint-driven displacement never dirties CPU poses.
    fn capture_displacement(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: &wgpu::Buffer,
        bytes: u64,
    ) -> GpuResult<usize> {
        let joints = bytemuck::cast_slice(&self.skin.matrices);
        let limits = context.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        let needed = history_size(joints.len() as u64, bytes, limit)?;
        if self
            .displacement
            .as_ref()
            .is_some_and(|(b, _)| b.size() < needed)
        {
            self.displacement = None;
        }
        let (buffer, _) = self.displacement.get_or_insert_with(|| {
            (
                crate::gpu::bindings::buffer(
                    context,
                    "nara_3d_displacement_history",
                    needed.next_power_of_two().min(limit),
                    crate::gpu::bindings::STORAGE_UPLOAD,
                ),
                Arc::new(nara_render_core::gpu::GpuAllocation::default()),
            )
        });
        if !joints.is_empty() {
            context.write_buffer(buffer, 0, joints);
        }
        context
            .encoder
            .copy_buffer_to_buffer(source, 0, buffer, joints.len() as u64, bytes);
        Ok(joints.len())
    }

    fn pose(&self, key: PoseKey, position: usize) -> Option<&Pose> {
        // Ordinary LOD variants can share a key. Preserve last-insertion semantics there.
        if key.2.is_some()
            && let Some(pose) = self.poses.get(position)
            && pose.key == key
        {
            return Some(pose);
        }
        self.lookup.get(&key).map(|&i| &self.poses[i])
    }
}

// Dense rigid hosts have consecutive ordinals and slots. Each changed slot gets a
// globally increasing revision, so any write in the same interval advances its maximum.
#[derive(PartialEq)]
struct RigidRun {
    position: usize,
    first: u32,
    key: PoseKey,
    teleport: u64,
    history: (usize, usize, u64),
    revision: u64,
}

struct Pose {
    revision: u64,
    key: PoseKey,
    data: DrawData,
    teleport_generation: u64,
    multi_history: Option<(usize, usize, u64)>,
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
    camera: ViewGeometry,
    origin: Vec3,
    jitter: ViewJitter3d,
    temporal: ViewTemporalContext,
    wind: ExtractedWind3d,
}

impl MotionInputs {
    pub(super) fn new(
        camera: ViewGeometry,
        settings: Option<&ViewSettings>,
        jitter: ViewJitter3d,
        temporal: ViewTemporalContext,
        wind: ExtractedWind3d,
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
                    inputs.wind.previous_globals(
                        temporal.delta_seconds,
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
                previous
                    .filter(|p| p.displacement.is_some())
                    .map_or(0, |p| p.skin.matrices.len() as u32 + 1),
            ],
        }
    }
}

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

impl MotionFrame {
    /// Packs previous weights into the same stream as the current mesh before the frame upload.
    pub(super) fn prepare_morphs(
        &mut self,
        context: &mut RenderPassContext<'_>,
        views: &HashMap<RenderViewId, ViewSettings>,
        table: &mut InstanceTable,
        draws: &ViewDraws,
    ) -> GpuResult {
        self.previous_morphs.clear();
        table.morph.reset_previous();
        let current_words = table.morph.words.len();
        for view in context.frame.views() {
            let Some(settings) = views
                .get(&view.id)
                .filter(|settings| settings.motion_vectors)
            else {
                continue;
            };
            let batches = draws.view(view.id)?;
            let temporal = super::scene::prepare_temporal(
                batches.camera,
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
            for (position, &index) in draws.instances[range.start as usize..range.end as usize]
                .iter()
                .enumerate()
            {
                let draw = &table.draws[index as usize];
                let key = pose_key(draw);
                let Some(old) = previous
                    .pose(key, position)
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
        self.pending_morph_bytes = std::mem::size_of_val(&table.morph.words[current_words..]);
        Ok(())
    }

    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        inputs: MotionInputs,
        draws: Option<(&InstanceTable, &[u32], u32)>,
        appearances: Option<&wgpu::Buffer>,
        pipelines: &Pipelines,
    ) -> GpuResult<MotionUpload> {
        let mut next = self.history.take_recycled(view.id).unwrap_or_default();
        next.frame = self.history.recording;
        next.meshes.clear();
        next.materials.clear();
        next.skin.clear();
        next.morph_weights.clear();
        next.material_origin = inputs.origin;
        next.globals = inputs
            .wind
            .globals(inputs.temporal.world_position_f64(inputs.origin).to_array());
        let previous = self.history.previous(context.frame, view, inputs.temporal);
        let replay = draws
            .filter(|_| !inputs.temporal.reset_geometry)
            .map_or(0, |(_, slots, _)| slots.len());
        self.previous_poses
            .try_reserve(replay.saturating_sub(self.previous_poses.len()))
            .map_err(|_| HISTORY_CAPACITY)?;
        self.previous_poses.resize(replay, DrawData::zeroed());
        self.revisions.resize(replay, 0);
        self.previous_parameters.clear();
        let payload = self
            .payload
            .get_or_insert_with(|| FrameUploadBuilder::new(&context.device.limits()));
        payload.clear();
        let uniform = MotionUniform::new(inputs, previous, draws.map_or(0, |(_, _, first)| first));
        let uniform = payload.push_uniform(&uniform)?.into();
        let mut replay_bytes = 0;
        let joints = if let Some((table, indices, _)) = draws {
            let mut rebuild = next.poses.len() != indices.len();
            next.poses.truncate(indices.len());
            next.poses
                .try_reserve(indices.len() - next.poses.len())
                .map_err(|_| HISTORY_CAPACITY)?;
            let mut runs = 0;
            let mut last_mesh = None;
            let mut last_entity = None;
            let mut compatible = false;
            let mut displaced = false;
            let mut appearance_slots = 0;
            let mut parameters = None;
            let mut position = 0;
            while position < indices.len() {
                let index = indices[position];
                let draw = &table.draws[index as usize];
                let key = pose_key(draw);
                let multi_history = draw.multi.map(|multi| multi.history);
                let mut data = table.data[index as usize];
                next.skin.capture(&table.joints, &mut data)?;
                if last_mesh != Some(key.1) {
                    next.meshes
                        .entry(key.1)
                        .or_insert_with(|| draw.mesh.clone());
                    last_mesh = Some(key.1);
                }
                if last_entity != Some(&draw.material_id) {
                    let material = next
                        .materials
                        .entry(draw.material_id.clone())
                        .or_insert_with(|| pipelines.motion_material(&draw.material_id));
                    let old = previous
                        .and_then(|sample| sample.materials.get(&draw.material_id))
                        .and_then(Option::as_ref);
                    compatible = compatible_material(old, material.as_ref());
                    displaced = material.is_some();
                    parameters = old.and_then(|m| m.parameters.as_ref());
                    last_entity = Some(&draw.material_id);
                }
                if displaced {
                    appearance_slots = appearance_slots.max(index as usize + 1);
                } else if data.skin_count == 0
                    && draw.multi.is_none_or(|m| !m.skinned)
                    && let Some(history) = multi_history
                    && let Some(run) = table
                        .dense_run(index, &indices[position..])
                        .filter(|run| !run.is_empty())
                {
                    let count = run.len();
                    let slots = &indices[position..position + count];
                    let start = index as usize;
                    let revisions = &table.pose_revisions[start..start + count];
                    let run = RigidRun {
                        position,
                        first: index,
                        key,
                        teleport: draw.teleport_generation,
                        history,
                        revision: revisions.iter().copied().max().ok_or(HISTORY_CAPACITY)?,
                    };
                    // Require both the submitted sample and recycled destination to match.
                    // The queue mirror still independently validates writes after an abort.
                    let reuse = compatible
                        && next.rigid.get(runs) == Some(&run)
                        && previous.and_then(|p| p.rigid.get(runs)) == Some(&run);
                    if runs < next.rigid.len() {
                        next.rigid[runs] = run;
                    } else {
                        next.rigid.push(run);
                    }
                    runs += 1;
                    if reuse {
                        let range = position..position + count;
                        if &self.revisions[range.clone()] != revisions {
                            self.revisions[range.clone()].copy_from_slice(revisions);
                            for (pose, &slot) in self.previous_poses[range].iter_mut().zip(slots) {
                                *pose = table.data[slot as usize];
                                pose.skin_offset = 0;
                                pose.morph = [0, 0, 0, slot];
                            }
                        }
                        position += count;
                        continue;
                    }
                }
                if !inputs.temporal.reset_geometry {
                    // Replay uses the submitted pose and camera origin in their original basis.
                    let mut revision = 0;
                    let mut old = DrawData::zeroed();
                    old.skin_offset = CAMERA_ONLY;
                    if let Some(pose) = previous.and_then(|sample| sample.pose(key, position)) {
                        if pose.teleport_generation == draw.teleport_generation
                            && pose.multi_history == multi_history
                            && compatible
                        {
                            if let Some(parameters) = parameters.take() {
                                self.previous_parameters
                                    .entry(draw.material_id.clone())
                                    .or_insert_with(|| Arc::clone(parameters));
                            }
                            old = pose.data;
                            // Palette offsets and previous morph weights are repacked per view.
                            if old.skin_count == 0 && old.morph[2] == 0 {
                                revision = pose.revision;
                            }
                            old.morph = if old.morph[2] == 0 {
                                [0; 4]
                            } else {
                                self.previous_morphs
                                    .get(&(view.id, index))
                                    .copied()
                                    .unwrap_or_default()
                            };
                            // The replay only uses the first three lanes for morphing.
                            old.morph[3] = pose.draw_index;
                        } else {
                            old.skin_offset = INVALID_POSE;
                        }
                    }
                    self.previous_poses[position] = old;
                    self.revisions[position] = revision;
                }
                if data.morph[2] != 0 {
                    let first = table.morph.weight_index(data.morph[1]);
                    let weights = &table.morph.words[first..first + data.morph[2] as usize];
                    data.morph[1] =
                        u32::try_from(next.morph_weights.len()).map_err(|_| HISTORY_CAPACITY)?;
                    next.morph_weights
                        .try_reserve(weights.len())
                        .map_err(|_| HISTORY_CAPACITY)?;
                    next.morph_weights.extend_from_slice(weights);
                }
                let pose = Pose {
                    revision: table.pose_revisions[index as usize],
                    key,
                    data,
                    teleport_generation: draw.teleport_generation,
                    multi_history,
                    draw_index: index,
                };
                if let Some(slot) = next.poses.get_mut(position) {
                    rebuild |= slot.key != key;
                    *slot = pose;
                } else {
                    next.poses.push(pose);
                }
                position += 1;
            }
            next.rigid.truncate(runs);
            if rebuild {
                next.lookup.clear();
                next.lookup
                    .try_reserve(indices.len())
                    .map_err(|_| HISTORY_CAPACITY)?;
                next.lookup
                    .extend(next.poses.iter().enumerate().map(|(i, p)| (p.key, i)));
            }
            if appearance_slots != 0 {
                self.pose_upload_bytes += next.capture_displacement(
                    context,
                    appearances.ok_or(HISTORY_CAPACITY)?,
                    std::mem::size_of_val(&table.appearances[..appearance_slots]) as u64,
                )?;
            } else {
                next.displacement = None;
            }
            if inputs.temporal.reset_geometry {
                None
            } else if let Some((buffer, alloc)) = previous.and_then(|p| p.displacement.as_ref()) {
                Some(MotionPalette::Displaced(buffer.clone(), alloc.id()))
            } else {
                let palette = previous.map_or(&[][..], |frame| frame.skin.matrices.as_slice());
                replay_bytes = std::mem::size_of_val(palette);
                let empty = [Matrix::zeroed()];
                let slice =
                    payload.push_storage(if palette.is_empty() { &empty } else { palette })?;
                Some(MotionPalette::Frame(slice.into()))
            }
        } else {
            next.displacement = None;
            next.poses.clear();
            next.rigid.clear();
            next.lookup.clear();
            None
        };
        let usage = wgpu::BufferUsages::UNIFORM
            | if draws.is_some() {
                wgpu::BufferUsages::STORAGE
            } else {
                wgpu::BufferUsages::empty()
            };
        let (buffer, residency) =
            context.upload_buffer_with_allocation("3D motion frame", usage, payload.bytes())?;
        self.pose_upload_bytes += replay_bytes;
        self.history
            .stage(context.frame, view, inputs.temporal, next);
        Ok(MotionUpload {
            buffer,
            residency,
            uniform,
            joints,
        })
    }
}

// Unlike submitted history, this mirror tracks actual queue writes, including writes
// made before a recording was rejected. The next replay compares against those bytes.
#[derive(Default)]
struct PoseBuffer {
    used: u64,
    buffer: Option<ResidentBuffer>,
    dirty: DirtyRangePolicy,
    mirror: PoseMirror,
}

#[derive(Default)]
struct PoseMirror {
    resident: Vec<DrawData>,
    revisions: Vec<u64>,
    stats: PoseUploadStats,
}

#[derive(Default, Debug, PartialEq)]
struct PoseUploadStats {
    uploaded_bytes: usize,
    write_calls: usize,
}

fn pose_changes(
    resident: &[DrawData],
    next: &[DrawData],
    mut hints: Option<(&mut [u64], &[u64])>,
) -> Vec<Range<usize>> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut count = 0;
    let hints_valid = hints
        .as_ref()
        .is_some_and(|(old, new)| old.len() == next.len() && new.len() == next.len());
    if !hints_valid {
        hints = None;
    }
    for (chunk, data) in next.chunks(64).enumerate() {
        let start = 64 * chunk;
        let range = start..start + data.len();
        if let Some((old, new)) = hints.as_mut() {
            let old_chunk = &mut old[range.clone()];
            let new_chunk = &new[range.clone()];
            let matched = old_chunk == new_chunk;
            if !matched {
                old_chunk.copy_from_slice(new_chunk);
            }
            if matched && !new_chunk.contains(&0) {
                continue;
            }
        } else if let Some(old) = resident.get(range)
            && bytemuck::cast_slice::<_, u8>(old) == bytemuck::cast_slice::<_, u8>(data)
        {
            continue;
        }
        for (offset, pose) in data.iter().enumerate() {
            let i = start + offset;
            if resident
                .get(i)
                .is_some_and(|old| bytemuck::bytes_of(old) == bytemuck::bytes_of(pose))
            {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && i <= last.end + 4
            {
                count += i + 1 - last.end;
                last.end = i + 1;
            } else {
                spans.push(i..i + 1);
                count += 1;
            }
            if spans.len() > 16 || count > next.len() / 2 {
                if let Some((old, new)) = hints.as_mut() {
                    let tail = start + data.len();
                    old[tail..].copy_from_slice(&new[tail..]);
                }
                return std::iter::once(0..next.len()).collect();
            }
        }
    }
    spans
}

impl PoseBuffer {
    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        frame: u64,
        data: &[DrawData],
        revisions: &[u64],
    ) -> GpuResult<(&wgpu::Buffer, Option<GpuAllocationId>)> {
        self.used = frame;
        let bytes = std::mem::size_of_val(data) as u64;
        let limits = context.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if bytes == 0 || bytes > limit {
            return Err(HISTORY_CAPACITY);
        }
        if self.buffer.is_none() {
            // PoseMirror already bounds the span count and decides when to refresh
            // the entire stream. Keep its byte counters exact.
            self.dirty = DirtyRangePolicy::new(1.0);
            self.buffer = Some(ResidentBuffer::new(
                "nara_3d_previous_poses",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            )?);
        }
        let buffer = self.buffer.as_mut().ok_or(HISTORY_CAPACITY)?;
        if buffer.capacity_bytes() < bytes {
            self.mirror.resident.clear();
            self.mirror.revisions.clear();
        }
        self.mirror.update(data, revisions, |offset, bytes| {
            let start = offset as usize;
            self.dirty.mark(start..start + bytes.len());
        })?;
        buffer.upload(context, data, &mut self.dirty)?;
        Ok((
            buffer.buffer().ok_or(HISTORY_CAPACITY)?,
            buffer.allocation_id(),
        ))
    }
}

impl PoseMirror {
    fn update(
        &mut self,
        data: &[DrawData],
        revisions: &[u64],
        mut write: impl FnMut(u64, &[u8]),
    ) -> GpuResult {
        self.resident
            .try_reserve(data.len().saturating_sub(self.resident.len()))
            .map_err(|_| HISTORY_CAPACITY)?;
        let spans = if self.revisions.len() == revisions.len() && revisions.len() == data.len() {
            pose_changes(&self.resident, data, Some((&mut self.revisions, revisions)))
        } else {
            let spans = pose_changes(&self.resident, data, None);
            self.revisions.clear();
            self.revisions.extend_from_slice(revisions);
            spans
        };
        self.resident.resize(data.len(), DrawData::zeroed());
        self.stats = PoseUploadStats::default();
        for span in spans {
            let bytes = bytemuck::cast_slice(&data[span.clone()]);
            write((span.start * size_of::<DrawData>()) as u64, bytes);
            self.stats.uploaded_bytes += bytes.len();
            self.stats.write_calls += 1;
            self.resident[span.clone()].copy_from_slice(&data[span]);
        }
        Ok(())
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
        let batches = record.batches.all_opaque();
        let instances = instance_range(batches).map(|range| {
            (
                record.scene.instances,
                &record.draw_indices[range.start as usize..range.end as usize],
                range.start,
            )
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
        seed_mrt: bool,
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
        let replay = !seed_mrt && geometry.poses.is_some();
        let batches = record.batches.all_opaque();
        let mut views = super::frame::PbrViewGroups::default();
        if replay {
            let scene_color = super::raster::opaque_scene_color(
                graph,
                !record.batches.scene_color_opaque().is_empty(),
            )?;
            self.prepare_commands(
                context,
                record,
                batches,
                DrawPass::Motion(
                    record.samples,
                    record.batches.shading == CameraShading3d::Wireframe,
                ),
                (scene_color, None),
            )?;
            let view = record.data.view_uniform_entry(record.view.id)?;
            let wind = &record.data.wind;
            views.prepare(self.commands.iter().map(|command| command.view), |key| {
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
            })?;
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
