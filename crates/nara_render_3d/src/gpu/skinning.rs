//! Compute deformation for consumers of local-space vertex streams. The existing
//! multi-palette indirect path continues to resolve its palette per instance.
use crate::gpu::GpuResult;
use crate::gpu::bindings;
use crate::shader::builtin::culling::{DEFORM_PRE_SKIN, DEFORM_PRE_SKIN_PRE_SKIN_REFLECTION};
use nara_core::{Mat4, Vec3, Vec4};
use nara_render_core::gpu::{
    ComputeBinding, ComputeBuffer, ComputePipelineSpec, ComputeShader, GpuComputeGraph, GpuContext,
    SubmissionTicket, WgpuRenderError,
    compute::{
        ComputeJob,
        deformed_pool::{DeformationKey, DeformedAllocation, DeformedVertexPool},
    },
    mesh_asset::MeshKey,
};
use nara_render_data_3d::{
    morph_packing::MorphMesh,
    skinning::{SkinWinding, skin_joint_range},
};
use std::collections::HashMap;

struct Source<B = ComputeBuffer> {
    owners: HashSet<DeformationKey>,
    pending_owners: HashSet<DeformationKey>,
    rest: B,
    morph: B,
}

async fn upload<T: bytemuck::Pod>(
    gpu: &GpuContext,
    label: &str,
    values: &[T],
) -> GpuResult<ComputeBuffer> {
    let buffer = ComputeBuffer::new_async(
        gpu,
        label,
        std::mem::size_of_val(values) as u64,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
    )
    .await?;
    buffer.write_pod(gpu, 0, values)?;
    Ok(buffer)
}

impl Source {
    fn pack(mesh: &MeshKey) -> GpuResult<(Vec<u32>, Vec<u32>)> {
        let streams = mesh.0.attributes();
        let mut words = Vec::with_capacity(mesh.0.positions().len() * 16);
        for (i, p) in mesh.0.positions().iter().enumerate() {
            let normal = streams.normals.as_ref().map_or(Vec3::ZERO, |v| v[i]);
            let tangent = streams.tangents.as_ref().map_or(Vec4::ZERO, |v| v[i]);
            let skin = streams.skin.as_ref().map(|v| v[i]);
            words.extend(p.to_array().map(f32::to_bits));
            words.extend(normal.to_array().map(f32::to_bits));
            words.extend(tangent.to_array().map(f32::to_bits));
            let joints = skin.map_or([0; 4], |v| v.joints);
            for pair in joints.as_chunks::<2>().0 {
                words.push(u32::from(pair[0]) | (u32::from(pair[1]) << 16));
            }
            words.extend(skin.map_or([0.; 4], |v| v.weights).map(f32::to_bits));
        }
        let mut morph = MorphMesh::pack(&mesh.0)
            .ok_or(WgpuRenderError::Capacity("pre-skin morph streams"))?
            .words;
        if morph.is_empty() {
            morph.push(0);
        }
        Ok((words, morph))
    }
    async fn new(gpu: &GpuContext, mesh: &MeshKey) -> GpuResult<Self> {
        let (words, morph) = Self::pack(mesh)?;
        Ok(Self {
            owners: HashSet::new(),
            pending_owners: HashSet::new(),
            rest: upload(gpu, "nara_skin_rest", &words).await?,
            morph: upload(gpu, "nara_skin_morph", &morph).await?,
        })
    }
}

/// Owns immutable source data and a ticket-retired output arena. Record once per
/// distinct host/slot into a fresh graph, submit it and commit the resulting ticket.
pub struct PreSkinPass<P = ComputeShader, B = ComputeBuffer> {
    shader: P,
    sources: HashMap<MeshKey, Source<B>>,
    pool: DeformedVertexPool,
}
impl<P, B> PreSkinPass<P, B> {
    pub fn release(&mut self, key: &DeformationKey) -> GpuResult {
        self.pool.release(key)?;
        if let Some(source) = self.sources.get_mut(&key.mesh) {
            source.owners.remove(key);
            source.pending_owners.remove(key);
            if source.owners.is_empty() && source.pending_owners.is_empty() {
                self.sources.remove(&key.mesh);
            }
        }
        Ok(())
    }
    pub fn commit(&mut self, ticket: SubmissionTicket) -> GpuResult {
        self.pool.commit(ticket)?;
        for source in self.sources.values_mut() {
            source.owners.extend(source.pending_owners.drain());
        }
        self.sources.retain(|_, source| !source.owners.is_empty());
        Ok(())
    }
    pub fn discard(&mut self) {
        self.pool.discard();
        for source in self.sources.values_mut() {
            source.pending_owners.clear();
        }
        self.sources.retain(|_, source| !source.owners.is_empty());
    }
}
impl PreSkinPass {
    pub async fn new(gpu: &GpuContext, budget: u64) -> GpuResult<Self> {
        let reflection = &DEFORM_PRE_SKIN_PRE_SKIN_REFLECTION;
        let shader = ComputePipelineSpec {
            label: "nara_deform_pre_skin",
            source: DEFORM_PRE_SKIN(),
            entry_point: reflection.entry_point,
        }
        .compile_prereflected_async(gpu, reflection)
        .await?;
        let mut pool = DeformedVertexPool::new(gpu.epoch(), budget, &gpu.device().limits())?;
        pool.prepare_async(gpu).await?;
        Ok(Self {
            shader,
            pool,
            sources: HashMap::new(),
        })
    }
    pub fn output(&self) -> &ComputeBuffer {
        self.pool.buffer().expect("initialized pre-skin pool")
    }
    /// Supply the palette for this slot only. Uniform reflections use the first
    /// referenced joint, exactly as in SkinnedMultiMesh3d instance extraction.
    pub async fn record(
        &mut self,
        gpu: &GpuContext,
        graph: &mut GpuComputeGraph,
        key: &DeformationKey,
        palette: &[Mat4],
        weights: &[f32],
    ) -> GpuResult<DeformedAllocation> {
        if gpu.epoch() != self.shader.epoch() {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let mesh = &key.mesh.0;
        let count = u32::try_from(mesh.positions().len())
            .map_err(|_| WgpuRenderError::Capacity("pre-skin vertices"))?;
        let winding = SkinWinding::from_palette(palette, || {
            mesh.attributes()
                .skin
                .as_deref()
                .map_or(0..0, skin_joint_range)
        });
        let mut params = match winding {
            SkinWinding::UniformReflection(joint) => vec![joint as u32, 1, 8],
            _ => vec![0, palette.len() as u32, 0],
        };
        params.extend(
            mesh.default_morph_weights()
                .iter()
                .enumerate()
                .map(|(i, &default)| {
                    weights
                        .get(i)
                        .copied()
                        .filter(|w| w.is_finite())
                        .unwrap_or(default)
                        .to_bits()
                }),
        );
        let params = upload(gpu, "nara_skin_pose", &params).await?;
        let mut matrices: Vec<_> = palette.iter().map(Mat4::to_cols_array).collect();
        if matrices.is_empty() {
            matrices.push(Mat4::IDENTITY.to_cols_array());
        }
        let joints = upload(gpu, "nara_skin_joints", &matrices).await?;
        let new_source = if self.sources.contains_key(&key.mesh) {
            None
        } else {
            Some(Source::new(gpu, &key.mesh).await?)
        };
        self.pool
            .retire_completed(gpu.callbacks().completed_serial());
        let allocation = self.pool.allocate(key.clone(), count)?;
        if let Some(source) = new_source {
            self.sources.insert(key.mesh.clone(), source);
        }
        let source = self
            .sources
            .get_mut(&key.mesh)
            .expect("pre-skin source prepared");
        let range = &allocation.current;
        let result = ComputeJob::new(&self.shader, "nara_pre_skin")
            .bind_group(
                0,
                &[
                    ComputeBinding::StorageBuffer {
                        binding: 0,
                        buffer: &source.rest,
                        read_only: true,
                    },
                    ComputeBinding::StorageBuffer {
                        binding: 1,
                        buffer: &params,
                        read_only: true,
                    },
                    ComputeBinding::StorageBufferSlice {
                        binding: 2,
                        buffer: self.pool.buffer().expect("prepared pool"),
                        offset: range.start,
                        size: Some(range.end - range.start),
                        read_only: false,
                    },
                ],
            )
            .bind_group(
                1,
                &[
                    ComputeBinding::StorageBuffer {
                        binding: 1,
                        buffer: &joints,
                        read_only: true,
                    },
                    ComputeBinding::StorageBuffer {
                        binding: 4,
                        buffer: &source.morph,
                        read_only: true,
                    },
                ],
            )
            .dispatch_for_count_1d(count)
            .record_async(gpu, graph)
            .await;
        if let Err(error) = result {
            self.pool.cancel(key);
            if source.owners.is_empty() && source.pending_owners.is_empty() {
                self.sources.remove(&key.mesh);
            }
            return Err(error);
        }
        source.pending_owners.insert(key.clone());
        Ok(allocation)
    }
}

use super::{Gpu3dPass, instances::InstanceTable, pipeline::VertexStream};
use nara_render_core::gpu::{RenderPassContext, buffer_binding};
use std::{
    collections::HashSet,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub(super) fn supported(limits: &nara_render_core::gpu::DeviceCapabilityLimits) -> bool {
    // Baking changes the instance upload for every pass. Leave room for the
    // history stream and the custom material group even on a rest-pose frame.
    limits.compute
        && limits.vertex_attributes >= 15
        && limits.vertex_buffers >= 4
        && limits.max_bind_groups_plus_vertex_buffers >= 4 + limits.bind_groups.min(4)
}

type RasterPass =
    PreSkinPass<wgpu::ComputePipeline, (wgpu::Buffer, nara_render_core::gpu::GpuAllocation)>;

struct RasterBindings {
    epoch: nara_render_core::gpu::GpuEpoch,
    layouts: [wgpu::BindGroupLayout; 2],
    output_allocation: nara_render_core::gpu::GpuAllocation,
    groups: bindings::PassBindings,
}

impl RasterBindings {
    fn new(epoch: nara_render_core::gpu::GpuEpoch, pipeline: &wgpu::ComputePipeline) -> Self {
        Self {
            epoch,
            layouts: [
                pipeline.get_bind_group_layout(0),
                pipeline.get_bind_group_layout(1),
            ],
            output_allocation: nara_render_core::gpu::GpuAllocation::default(),
            groups: bindings::PassBindings::rotating(512),
        }
    }
}

impl RasterPass {
    fn in_frame(context: &mut RenderPassContext<'_>) -> GpuResult<Self> {
        let limits = context.device.limits();
        let reflection = &DEFORM_PRE_SKIN_PRE_SKIN_REFLECTION;
        let spec = ComputePipelineSpec {
            label: "nara_deform_pre_skin",
            source: DEFORM_PRE_SKIN(),
            entry_point: reflection.entry_point,
        };
        spec.validate_prereflected(&limits, reflection)?;
        let mut pool =
            DeformedVertexPool::new(context.epoch, limits.max_buffer_size.min(32 << 20), &limits)?;
        pool.prepare_in_frame(context)?;
        let module = bindings::shader(context.device, spec.label, spec.source);
        let shader = nara_render_core::gpu::create_compute_pipeline(
            context.device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(spec.label),
                layout: None,
                module: &module,
                entry_point: Some(spec.entry_point),
                compilation_options: Default::default(),
                cache: context.pipeline_cache(),
            },
        );
        Ok(Self {
            shader,
            pool,
            sources: HashMap::new(),
        })
    }

    fn prepare_dispatch(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &DeformationKey,
        table: &InstanceTable,
        slot: usize,
        bytes: &mut Vec<u8>,
    ) -> GpuResult<(DeformedAllocation, Dispatch)> {
        let draw = table.data[slot];
        let count = key.mesh.0.positions().len() as u32;
        let limits = context.device.limits();
        let groups = count.div_ceil(DEFORM_PRE_SKIN_PRE_SKIN_REFLECTION.workgroup_size[0]);
        let max = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if groups > limits.max_compute_workgroups_per_dimension
            || u64::from(count) * 64 > max
            || u64::from(draw.skin_count.max(1)) * 64 > max
            || (3 + u64::from(draw.morph[2])) * 4 > max
        {
            return Err(WgpuRenderError::Capacity("pre-skin inputs"));
        }
        let allocation = self.pool.allocate(key.clone(), count)?;
        match self.sources.entry(key.mesh.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let (rest, morph) = Source::pack(&key.mesh)?;
                if morph.len() as u64 * 4 > max {
                    return Err(WgpuRenderError::Capacity("pre-skin morph"));
                }
                let mut upload = |label, words: &[u32]| {
                    let bytes = bytemuck::cast_slice(words);
                    let buffer = bindings::buffer(
                        context,
                        label,
                        bytes.len() as u64,
                        bindings::STORAGE_UPLOAD,
                    );
                    context.write_buffer(&buffer, 0, bytes);
                    (buffer, nara_render_core::gpu::GpuAllocation::default())
                };
                e.insert(Source {
                    owners: HashSet::new(),
                    pending_owners: HashSet::new(),
                    rest: upload("nara_skin_rest", &rest),
                    morph: upload("nara_skin_morph", &morph),
                })
            }
        };
        // Extraction has already reduced uniform reflections to the referenced joint.
        let mut params = vec![0, draw.skin_count, draw.skin_flags()];
        if draw.morph[2] != 0 {
            let first = table.morph.weight_index(draw.morph[1]);
            params.extend_from_slice(&table.morph.words[first..first + draw.morph[2] as usize]);
        }
        let first = draw.skin_offset as usize;
        let palette = &table.joints[first..first + draw.skin_count as usize];
        let identity = [Mat4::IDENTITY.to_cols_array_2d()];
        let joints = if palette.is_empty() {
            &identity[..]
        } else {
            palette
        };
        let params = super::frame::append_storage(bytes, bytemuck::cast_slice(&params), &limits)?;
        let joints = super::frame::append_storage(bytes, bytemuck::cast_slice(joints), &limits)?;
        if bytes.len() as u64 > limits.max_buffer_size {
            return Err(WgpuRenderError::Capacity("pre-skin pose buffer"));
        }
        let job = Dispatch {
            mesh: key.mesh.clone(),
            params,
            joints,
            groups,
            range: allocation.current.clone(),
        };
        Ok((allocation, job))
    }

    fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        bindings_cache: &mut RasterBindings,
        jobs: &[Dispatch],
        bytes: &[u8],
    ) -> GpuResult {
        if jobs.is_empty() {
            return Ok(());
        }
        let (pose, pose_residency) = context.upload_buffer_with_allocation(
            "nara_skin_pose",
            wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        let output_residency = bindings_cache.output_allocation.id();
        context.record_scope("3d.skinning", |context| {
            let device = context.device;
            let mut pass = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_deform_pre_skin"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.shader);
            for job in jobs {
                let source = &self.sources[&job.mesh];
                let range = &job.range;
                let output = self.pool.buffer().expect("prepared arena").buffer();
                let data = bindings_cache.groups.group(
                    device,
                    &bindings_cache.layouts[0],
                    (
                        nara_render_core::gpu::BindGroupKind::Geometry,
                        "nara_skin_bindings",
                        &[
                            buffer_binding(0, &source.rest.0, 0, None),
                            job.params.entry(1, &pose),
                            buffer_binding(
                                2,
                                output,
                                range.start,
                                wgpu::BufferSize::new(range.end - range.start),
                            ),
                        ],
                    ),
                    [
                        Some(source.rest.1.id()),
                        Some(pose_residency),
                        Some(output_residency),
                    ],
                );
                let inputs = bindings_cache.groups.group(
                    device,
                    &bindings_cache.layouts[1],
                    (
                        nara_render_core::gpu::BindGroupKind::Geometry,
                        "nara_skin_bindings",
                        &[
                            job.joints.entry(1, &pose),
                            buffer_binding(4, &source.morph.0, 0, None),
                        ],
                    ),
                    [Some(pose_residency), Some(source.morph.1.id())],
                );
                pass.set_bind_group(0, &data, &[]);
                pass.set_bind_group(1, &inputs, &[]);
                pass.dispatch_workgroups(job.groups, 1, 1);
            }
        });
        Ok(())
    }
}

struct Dispatch {
    mesh: MeshKey,
    params: super::frame::Binding,
    joints: super::frame::Binding,
    groups: u32,
    range: Range<u64>,
}

type Stamp = (
    nara_render_core::RenderTarget,
    nara_render_core::RenderPresentationStamp,
);

#[derive(Default)]
pub(super) struct PreSkinRuntime {
    pass: Option<RasterPass>,
    bindings: Option<RasterBindings>,
    recorded: Option<u64>,
    owner: Option<Stamp>,
    completed: Arc<AtomicU64>,
    allocations: HashMap<usize, DeformedAllocation>,
    dispatches: usize,
    pub(super) history_matches: bool,
    history_draws: usize,
}

pub(super) struct Streams {
    buffer: wgpu::Buffer,
    current: Range<u64>,
    previous: Option<Range<u64>>,
}
impl Streams {
    pub(super) fn layout(&self) -> VertexStream {
        if self.previous.is_some() {
            VertexStream::History
        } else {
            VertexStream::Deformed
        }
    }
    pub(super) fn bind(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_vertex_buffer(1, self.buffer.slice(self.current.clone()));
        if let Some(previous) = &self.previous {
            pass.set_vertex_buffer(3, self.buffer.slice(previous.clone()));
        }
    }
}
impl PreSkinRuntime {
    pub(super) fn begin_frame(&mut self) {
        if let Some(bindings) = &mut self.bindings {
            bindings.groups.begin_frame();
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &InstanceTable,
        frame: u64,
        enabled: bool,
    ) -> GpuResult {
        if self
            .bindings
            .as_ref()
            .is_some_and(|b| b.epoch != context.epoch)
        {
            self.pass = None;
            self.bindings = None;
        }
        let mut jobs = Vec::new();
        let mut bytes = Vec::new();
        self.allocations.clear();
        self.history_draws = 0;
        self.dispatches = 0;
        let mut distinct = HashMap::new();
        let mut active = HashSet::new();
        if enabled {
            for (slot, draw) in table.draws.iter().enumerate() {
                let data = table.data[slot];
                if draw.multi.is_some() || (data.skin_count == 0 && data.morph[2] == 0) {
                    continue;
                }
                let key = DeformationKey {
                    mesh: draw.mesh.clone(),
                    lod: 0,
                    palette_owner: draw.entity.to_bits(),
                    palette_generation: draw.teleport_generation,
                    palette_slot: 0,
                    morph_signature: 0,
                    output_layout: 0,
                    winding: 0,
                };
                if let Some(&other) = distinct.get(&key) {
                    self.allocations
                        .insert(slot, self.allocations[&other].clone());
                    continue;
                }
                let pass = match &mut self.pass {
                    Some(pass) => pass,
                    None => {
                        let Ok(pass) = RasterPass::in_frame(context) else {
                            break;
                        };
                        self.bindings = Some(RasterBindings::new(context.epoch, &pass.shader));
                        self.pass.insert(pass)
                    }
                };
                let offset = bytes.len();
                match pass.prepare_dispatch(context, &key, table, slot, &mut bytes) {
                    Ok((allocation, job)) => {
                        jobs.push(job);
                        self.allocations.insert(slot, allocation);
                        active.insert(draw.mesh.clone());
                        distinct.insert(key, slot);
                    }
                    Err(WgpuRenderError::Capacity(_)) => {
                        bytes.truncate(offset);
                        pass.pool.cancel(&key);
                    }
                    Err(error) => return Err(error),
                }
            }
        }

        self.dispatches = distinct.len();
        if let Some(pass) = &mut self.pass {
            let bindings = self
                .bindings
                .get_or_insert_with(|| RasterBindings::new(context.epoch, &pass.shader));
            pass.dispatch(context, bindings, &jobs, &bytes)?;
            pass.sources.retain(|mesh, _| active.contains(mesh));
            let completed = self.completed.clone();
            context.encoder.on_submitted_work_done(move || {
                completed.fetch_max(frame, Ordering::Release);
            });
        }
        Ok(())
    }

    pub(super) fn submit_target(&mut self, stamp: Stamp) {
        if self.owner == Some(stamp) {
            self.owner = None;
        }
    }

    pub(super) fn discard_pending(&mut self) -> bool {
        if self.owner.is_none() {
            return false;
        }
        self.discard_frame();
        true
    }

    pub(super) fn discard_target(&mut self, stamp: Stamp) -> bool {
        if self.owner != Some(stamp) {
            return false;
        }
        self.discard_frame();
        true
    }

    fn discard_frame(&mut self) {
        if let Some(pass) = &mut self.pass {
            pass.pool.discard();
        }
        self.owner = None;
        self.recorded = None;
        self.allocations.clear();
        self.dispatches = 0;
        self.history_matches = false;
        self.history_draws = 0;
    }

    pub(super) fn has_streams(&self, slots: &[u32]) -> bool {
        !self.allocations.is_empty()
            && slots
                .iter()
                .any(|s| self.allocations.contains_key(&(*s as usize)))
    }
    pub(super) fn streams(&mut self, slot: usize, motion: bool) -> Option<Streams> {
        let allocation = self.allocations.get(&slot)?;
        let previous = allocation
            .previous
            .clone()
            .filter(|_| motion && self.history_matches);
        self.history_draws += usize::from(previous.is_some());
        Some(Streams {
            buffer: self.pass.as_ref()?.pool.buffer()?.buffer().clone(),
            current: allocation.current.clone(),
            previous,
        })
    }
}

impl Gpu3dPass {
    pub fn set_pre_skin_enabled(&mut self, enabled: bool) {
        self.disable_pre_skin = !enabled;
    }
    fn last_pre_skin(&self) -> Option<&PreSkinRuntime> {
        self.gpu
            .as_ref()
            .map(|gpu| &gpu.pre_skin)
            .filter(|runtime| runtime.recorded == Some(self.frame))
    }
    pub fn pre_skin_dispatches_last_frame(&self) -> usize {
        self.last_pre_skin().map_or(0, |r| r.dispatches)
    }
    pub fn pre_skinned_draw_count(&self) -> usize {
        self.last_pre_skin().map_or(0, |r| r.allocations.len())
    }
    pub fn pre_skin_history_draw_count(&self) -> usize {
        self.last_pre_skin().map_or(0, |r| r.history_draws)
    }

    pub(super) fn prepare_skinning(&mut self, context: &mut RenderPassContext<'_>) -> GpuResult {
        let gpu = self.gpu.as_mut().expect("3D device prepared");
        let runtime = &mut gpu.pre_skin;
        let frame = self.frame;
        if runtime.recorded == Some(frame) {
            return Ok(());
        }
        let table = &mut self.scene.instances;
        // Frame numbers form an arena-local ticket sequence. A failed recording can
        // still flush queue writes, so only the frame settlement hook promotes it.
        if let Some(last) = runtime.recorded
            && let Some(pass) = &mut runtime.pass
        {
            if self.motion.history.submitted_frame == Some(last) {
                pass.pool.commit_frame(SubmissionTicket {
                    epoch: context.epoch,
                    serial: last,
                })?;
            } else {
                pass.pool.discard();
            }
            pass.pool
                .retire_completed(runtime.completed.load(Ordering::Acquire));
        }
        runtime.recorded = None;
        runtime.owner = None;
        let enabled = !self.disable_pre_skin
            && table.has_deformed_meshes()
            && supported(&gpu.pipelines.limits);
        let result = runtime.record(context, table, frame, enabled);
        if let Err(error) = result {
            runtime.discard_frame();
            gpu.instances.set_baked(table, Default::default());
            self.motion.history.recording = None;
            return Err(error);
        }
        runtime.recorded = Some(frame);
        runtime.owner = Some((
            context.frame.target().logical_id(),
            context.frame.presentation_stamp(),
        ));
        self.motion.history.recording = Some(frame);
        gpu.instances
            .set_baked(table, runtime.allocations.keys().copied().collect());
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<PreSkinRuntime>();
    assert_send::<PreSkinPass>();
    assert_send::<super::frame::InstanceBuffer>();
    assert_send::<super::motion::MotionHistory>();
    assert_send::<Streams>();
    assert_send::<super::draw::DrawCommand>();
    assert_send::<super::pipeline::MeshPipeline>();
};

#[cfg(test)]
#[path = "../../tests/unit/gpu/skinning.rs"]
mod tests;
