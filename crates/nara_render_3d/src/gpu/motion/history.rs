use super::*;

/// The renderer settles this hook once for the complete submission, including
/// aborted encoders and frames with no motion-vector consumers.
#[derive(Default)]
pub(in crate::gpu) struct MotionHistory {
    views: crate::gpu::history::Producer<Snapshot>,
    pub(in crate::gpu) recording: Option<u64>,
    pub(in crate::gpu) submitted_frame: Option<u64>,
}
impl std::ops::Deref for MotionHistory {
    type Target = crate::gpu::history::Producer<Snapshot>;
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
    pub(in crate::gpu) fn finish_retirements(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
        if let Some(frame) = self.recording.take()
            && submitted
        {
            self.submitted_frame = Some(frame);
        }
    }
}

#[derive(Default)]
pub(in crate::gpu) struct MotionFrame {
    #[cfg(test)]
    pub(super) displaced_run_reuses: usize,
    pub(in crate::gpu) pose_upload_bytes: usize,
    pub(super) pending_morph_bytes: usize,
    pub(in crate::gpu) history: MotionHistory,
    previous_morphs: HashMap<(RenderViewId, u32), [u32; 4]>,
    pub(super) previous_poses: Vec<DrawData>,
    pub(super) revisions: Vec<u64>,
    pub(super) previous_parameters: HashMap<crate::gpu::instances::MaterialId, Arc<[u8]>>,
    payload: Option<FrameUploadBuilder>,
}

type DisplacementPage = (wgpu::Buffer, Arc<nara_render_core::gpu::GpuAllocation>);

#[derive(Default)]
pub(in crate::gpu) struct Snapshot {
    pub(in crate::gpu) frame: Option<u64>,
    pub(super) poses: Vec<Pose>,
    rigid: Vec<RigidRun>,
    recycle: Option<Arc<std::sync::Mutex<Option<RetiredPoses>>>>,
    lookup: HashMap<PoseKey, usize>,
    // Pose keys use pointer identity. Pin each distinct allocation until this sample retires.
    meshes: HashMap<usize, MeshKey>,
    materials: HashMap<crate::gpu::instances::MaterialId, Option<MotionMaterial>>,
    // Each slot is the effective material of one admitted LOD, in distance order.
    admitted_lods: HashMap<Entity, [Option<crate::gpu::instances::MaterialVariantKey>; 3]>,
    pub(super) skin: SkinUniforms,
    // Only views with custom vertex displacement need a submitted appearance snapshot.
    pub(super) displacement: Option<DisplacementPage>,
    displacement_pages: Option<Arc<std::sync::Mutex<Vec<DisplacementPage>>>>,
    morph_weights: Vec<u32>,
    pub(super) globals: nara_render_data::GlobalShaderParams,
    pub(super) material_origin: Vec3,
}

// Transactional histories retain snapshots until both publication and physical retirement
// release them. Keep one spare CPU destination in that chain, without retaining any GPU leases.
struct RetiredPoses {
    poses: Vec<Pose>,
    rigid: Vec<RigidRun>,
    lookup: HashMap<PoseKey, usize>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Some(pool) = &self.recycle {
            let retired = RetiredPoses {
                poses: std::mem::take(&mut self.poses),
                rigid: std::mem::take(&mut self.rigid),
                lookup: std::mem::take(&mut self.lookup),
            };
            // Drop any displaced storage after releasing the lock.
            let _previous = pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replace(retired);
        }
    }
}

/// Packed palettes for one submitted view. `ViewHistory` stages this alongside the previous
/// view and publishes it only after submission. GPU bytes use the completion-aware upload ring.
#[derive(Default)]
pub(super) struct SkinUniforms {
    pub(super) matrices: Vec<Matrix>,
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

pub(super) type PoseKey = (Entity, usize, Option<usize>);

fn pose_key(draw: &crate::gpu::instances::Draw) -> PoseKey {
    (
        draw.entity,
        Arc::as_ptr(&draw.mesh.0) as usize,
        draw.instance_ordinal(),
    )
}

pub(super) fn history_size(joints: u64, appearances: u64, limit: u64) -> GpuResult<u64> {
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
        // The pool belongs to this view's transaction chain. A page remains pinned
        // while any committed, speculative or aborted snapshot still owns its lease.
        let mut pages = self.displacement_pages.as_ref().map(|pool| {
            pool.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if let Some(pages) = pages.as_mut() {
            pages.retain(|(buffer, lease)| buffer.size() >= needed || Arc::strong_count(lease) > 1);
            self.displacement = pages
                .iter()
                .find(|(_, lease)| Arc::strong_count(lease) == 1)
                .cloned();
        }
        let (buffer, _) = self.displacement.get_or_insert_with(|| {
            let page = (
                crate::gpu::bindings::buffer(
                    context,
                    "nara_3d_displacement_history",
                    needed.next_power_of_two().min(limit),
                    crate::gpu::bindings::STORAGE_UPLOAD,
                ),
                Arc::new(nara_render_core::gpu::GpuAllocation::default()),
            );
            if let Some(mut pages) = pages {
                pages.push(page.clone());
            }
            page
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
    pub(super) key: PoseKey,
    teleport: u64,
    history: (usize, usize, u64),
    revision: u64,
}

pub(super) struct Pose {
    revision: u64,
    pub(super) key: PoseKey,
    pub(super) data: DrawData,
    teleport_generation: u64,
    multi_history: Option<(usize, usize, u64)>,
    pub(super) draw_index: u32,
}

pub(in crate::gpu) struct MotionMaterial {
    pub(in crate::gpu) shader: [u8; 32],
    pub(in crate::gpu) resources: Arc<PreparedResourceKey>,
    pub(in crate::gpu) parameters: Option<Arc<[u8]>>,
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
pub(super) struct MotionDraws<'a> {
    pub(super) table: &'a InstanceTable,
    pub(super) batches: &'a crate::gpu::batch::ViewBatches,
    pub(super) indices: &'a [u32],
    pub(super) first: u32,
}

impl MotionFrame {
    /// Packs previous weights into the same stream as the current mesh before the frame upload.
    pub(in crate::gpu) fn prepare_morphs(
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
            if !views.get(&view.id).is_some_and(|s| s.motion_vectors)
                && !context
                    .view_plan(view.id)
                    .is_some_and(|p| crate::gpu::scene::temporal_kernel(&p))
            {
                continue;
            }
            let batches = draws.view(view.id)?;
            let temporal = context
                .view_frame_context_3d(view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "missing morph camera metadata",
                ))?
                .temporal;
            let Some(previous) = self
                .history
                .prior(context, view, temporal)
                .filter(|history| !history.morph_weights.is_empty())
            else {
                continue;
            };
            let Some(range) = instance_range(batches.surface_batches(true)) else {
                continue;
            };
            for (position, &index) in draws.instances[range.start as usize..range.end as usize]
                .iter()
                .enumerate()
            {
                let draw = &table.draws[index as usize];
                if draw.mesh.0.morph_targets().is_empty() {
                    continue;
                }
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

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        inputs: MotionInputs,
        draws: Option<MotionDraws<'_>>,
        appearances: Option<&wgpu::Buffer>,
        pipelines: &Pipelines,
    ) -> GpuResult<MotionUpload> {
        nara_app::profile_scope!("nara.render3d.motion_upload");
        #[cfg(test)]
        {
            self.displaced_run_reuses = 0;
        }
        let mut next = self.history.take_recycled(view.id).unwrap_or_default();
        let transaction = context.view_plan(view.id).and_then(|p| p.transaction);
        let parent = transaction.and_then(|handle| self.history.parent(handle));
        let recycle = parent.and_then(|snapshot| snapshot.recycle.clone());
        if let Some(pool) = &recycle
            && let Some(retired) = pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            next.poses = retired.poses;
            next.rigid = retired.rigid;
            next.lookup = retired.lookup;
        }
        next.frame = self.history.recording;
        next.meshes.clear();
        next.materials.clear();
        next.admitted_lods.clear();
        next.skin.clear();
        next.morph_weights.clear();
        next.material_origin = inputs.origin;
        next.globals = inputs.wind.globals(inputs.wind_origin);
        let previous = self.history.prior(context, view, inputs.temporal);
        let replay = draws
            .filter(|_| !inputs.temporal.reset_geometry)
            .map_or(0, |draws| draws.indices.len());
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
        let uniform = MotionUniform::new(inputs, previous, draws.map_or(0, |draws| draws.first));
        let uniform = payload.push_uniform(&uniform)?.into();
        let mut replay_bytes = 0;
        let joints = if let Some(MotionDraws {
            table,
            indices,
            batches,
            ..
        }) = draws
        {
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
                let entity_key = (&draw.material_id, draw.multi.map(|_| draw.entity));
                if last_entity != Some(entity_key) {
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
                    // All geometry choices share a pose slot. Keep a separate displacement
                    // snapshot for each override and invalidate a stale pose as a unit.
                    if draw.multi.is_some() {
                        // A pending replacement can leave the old shader selected while
                        // admission truncates the LOD chain. Both replay paths need the
                        // material choices that were actually available to this view.
                        let mut admitted = [const { None }; 3];
                        for (slot, level) in admitted
                            .iter_mut()
                            .zip(table.multi_lods(draw.entity).take(batches.lod_limit(draw)))
                        {
                            *slot =
                                Some(level.material_id().unwrap_or(&draw.material_id).1.clone());
                            let Some(id) = level.material_id() else {
                                continue;
                            };
                            let current = next
                                .materials
                                .entry(id.clone())
                                .or_insert_with(|| pipelines.motion_material(id));
                            let prior = previous
                                .and_then(|s| s.materials.get(id))
                                .and_then(Option::as_ref);
                            displaced |= current.is_some();
                            compatible &= compatible_material(prior, current.as_ref());
                            if compatible
                                && let Some(bytes) = prior.and_then(|m| m.parameters.as_ref())
                            {
                                self.previous_parameters
                                    .insert(id.clone(), Arc::clone(bytes));
                            }
                        }
                        compatible &= previous.and_then(|s| s.admitted_lods.get(&draw.entity))
                            == Some(&admitted);
                        next.admitted_lods.insert(draw.entity, admitted);
                    }
                    last_entity = Some(entity_key);
                }
                if displaced {
                    appearance_slots = appearance_slots.max(index as usize + 1);
                }
                if data.skin_count == 0
                    && draw.multi.is_none_or(|m| !m.skinned)
                    && let Some(history) = multi_history
                    && let Some(run) = table
                        .dense_run(index, &indices[position..])
                        .filter(|run| !run.is_empty())
                {
                    let count = run.len();
                    if displaced {
                        appearance_slots = appearance_slots.max(index as usize + count);
                    }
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
                    let reuse = !inputs.temporal.reset_geometry
                        && compatible
                        && next.rigid.get(runs) == Some(&run)
                        && previous.and_then(|p| p.rigid.get(runs)) == Some(&run);
                    if runs < next.rigid.len() {
                        next.rigid[runs] = run;
                    } else {
                        next.rigid.push(run);
                    }
                    runs += 1;
                    if reuse {
                        #[cfg(test)]
                        if displaced {
                            self.displaced_run_reuses += 1;
                        }
                        if let Some(parameters) = parameters.take() {
                            self.previous_parameters
                                .entry(draw.material_id.clone())
                                .or_insert_with(|| Arc::clone(parameters));
                        }
                        let range = position..position + count;
                        if &self.revisions[range.clone()] != revisions || revisions.contains(&0) {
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
                    old.skin_offset = INVALID_POSE;
                    if let Some(pose) = previous.and_then(|sample| sample.pose(key, position))
                        && pose.teleport_generation == draw.teleport_generation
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
                next.displacement_pages = transaction.map(|_| {
                    parent
                        .and_then(|s| s.displacement_pages.clone())
                        .unwrap_or_default()
                });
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
        // Never recycle a partially written run if packing or uploading failed.
        if transaction.is_some() && !next.rigid.is_empty() {
            next.recycle = Some(recycle.unwrap_or_default());
        }
        self.history.record(context, view, inputs.temporal, next)?;
        Ok(MotionUpload {
            buffer,
            residency,
            uniform,
            joints,
        })
    }
}
