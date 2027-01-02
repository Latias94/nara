use super::cull::CullInput;
use crate::gpu::GpuResult;
use crate::gpu::bindings;
use std::mem::size_of;

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::shader::builtin::culling::{
    PBR_SHADOW_CULL, PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_REFLECTION,
    PBR_SHADOW_CULL_CULL_SHADOW_REFLECTION, PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_REFLECTION,
    dispatch,
};

use super::{
    ARG_STRIDE, CommandLayout, INDIRECT_INSTANCE_STRIDE, RunBuffer, UploadCache, missing_cull_data,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum ShadowCullStage {
    Clear,
    Cull,
    Finalize,
}

impl ShadowCullStage {
    pub(in crate::gpu) const ALL: [Self; 3] = [Self::Clear, Self::Cull, Self::Finalize];

    pub(in crate::gpu) fn reflection(self) -> &'static nara_render_core::ComputeEntryReflection {
        match self {
            Self::Clear => &PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_REFLECTION,
            Self::Cull => &PBR_SHADOW_CULL_CULL_SHADOW_REFLECTION,
            Self::Finalize => &PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_REFLECTION,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gpu) enum ShadowTarget {
    Csm,
    Atlas,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowCullParams {
    pub(in crate::gpu) instance_count: u32,
    pub(in crate::gpu) command_count: u32,
    pub(in crate::gpu) layer_count: u32,
    pub(in crate::gpu) slots_per_layer: u32,
    pub(in crate::gpu) camera_origin: [f32; 3],
    pub(in crate::gpu) lod_distance_scale: f32,
    pub(super) multi_draw: u32,
    pub(super) shared_first_instance: u32,
    pub(super) run_count: u32,
    pub(super) padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowLayerCamera {
    pub(in crate::gpu) clip: [[f32; 4]; 4],
    pub(in crate::gpu) origin: [f32; 3],
    pub(in crate::gpu) min_texels: f32,
    pub(in crate::gpu) resolution: [f32; 2],
    pub(in crate::gpu) lod_bias: u32,
    pub(in crate::gpu) source_layer: u32,
}

impl ShadowLayerCamera {
    pub(in crate::gpu) fn new(
        source_layer: u32,
        clip: Mat4,
        origin: Vec3,
        resolution: [f32; 2],
        min_texels: f32,
        lod_bias: u32,
    ) -> Self {
        Self {
            clip: clip.to_cols_array_2d(),
            origin: origin.to_array(),
            min_texels,
            resolution,
            lod_bias,
            source_layer,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowInstanceBounds {
    pub(in crate::gpu) minimum: [f32; 3],
    pub(in crate::gpu) draw_slot: u32,
    pub(in crate::gpu) maximum: [f32; 3],
    pub(in crate::gpu) group_index: u32,
}

impl ShadowInstanceBounds {
    pub(in crate::gpu) fn new(bounds: Aabb3d, draw_slot: u32, group_index: u32) -> Self {
        Self {
            minimum: bounds.min().to_array(),
            draw_slot,
            maximum: bounds.max().to_array(),
            group_index,
        }
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowHostGroup {
    pub(in crate::gpu) lod_commands: [u32; 4],
    pub(in crate::gpu) lod_slot_bases: [u32; 4],
    pub(in crate::gpu) lod_thresholds: [f32; 3],
    pub(in crate::gpu) max_lod_flags: u32,
    pub(in crate::gpu) proxy_command: u32,
    pub(in crate::gpu) proxy_slot_base: u32,
    pub(in crate::gpu) max_distance: f32,
    pub(in crate::gpu) proxy_padding: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowDrawTemplate {
    pub(in crate::gpu) index_count: u32,
    pub(in crate::gpu) first_index: u32,
    pub(in crate::gpu) base_vertex: i32,
    pub(in crate::gpu) submesh_count: u32,
    pub(in crate::gpu) slot_base: u32,
    pub(in crate::gpu) surface_index_override: u32,
}

#[derive(Default)]
pub(in crate::gpu) struct ShadowCullScratch {
    pub(in crate::gpu) key: Option<crate::gpu::shadow_pass::RosterKey>,
    pub(in crate::gpu) direct_slots: Vec<usize>,
    pub(in crate::gpu) dynamic_start: usize,
    pub(in crate::gpu) generation: u64,
    pub(in crate::gpu) cached_caster_revision: u64,
    pub(in crate::gpu) runs: Vec<super::MegaIndirectRun>,
    pub(in crate::gpu) order: crate::gpu::batch::IndirectOrder,
    pub(in crate::gpu) layers: Vec<ShadowLayerCamera>,
    pub(in crate::gpu) bounds: Vec<ShadowInstanceBounds>,
    pub(in crate::gpu) groups: Vec<ShadowHostGroup>,
    pub(in crate::gpu) templates: Vec<ShadowDrawTemplate>,
    pub(in crate::gpu) slots_per_layer: u32,
    pub(in crate::gpu) capacity_layers: u32,
}

impl ShadowCullScratch {
    pub(in crate::gpu) fn is_empty(&self) -> bool {
        self.bounds.is_empty() || self.templates.is_empty() || self.layers.is_empty()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ShadowCapacities {
    layers: u64,
    instances: u64,
    groups: u64,
    templates: u64,
    flat_commands: u64,
    total_slots: u64,
}

impl ShadowCapacities {
    fn grow(
        self,
        storage: u64,
        layout: CommandLayout,
        [
            layers,
            instances,
            groups,
            templates,
            flat_commands,
            total_slots,
        ]: [u32; 6],
    ) -> GpuResult<Self> {
        let cap = |required, stride, current, floor| {
            super::cull::grow(storage, required, stride, current, floor)
        };
        Ok(Self {
            layers: cap(
                layers,
                size_of::<ShadowLayerCamera>() as u64,
                self.layers,
                4,
            )?,
            instances: cap(
                instances,
                size_of::<ShadowInstanceBounds>() as u64,
                self.instances,
                64,
            )?,
            groups: cap(groups, size_of::<ShadowHostGroup>() as u64, self.groups, 16)?,
            templates: cap(
                templates,
                size_of::<ShadowDrawTemplate>() as u64,
                self.templates,
                32,
            )?,
            flat_commands: cap(flat_commands, layout.stride(), self.flat_commands, 64)?,
            total_slots: cap(total_slots, INDIRECT_INSTANCE_STRIDE, self.total_slots, 64)?,
        })
    }
}

#[derive(Default)]
struct ShadowUploads {
    revisions: Option<(u64, u64)>,
    #[cfg(test)]
    first_tail_write: Option<u64>,
}

pub(super) struct ShadowCullBuffers {
    uploaded: ShadowUploads,
    pub(super) runs: Option<RunBuffer>,
    capacities: ShadowCapacities,
    pub(super) params: CullInput,
    layers: CullInput,
    bounds: CullInput,
    groups: CullInput,
    templates: CullInput,
    pub(super) arguments: wgpu::Buffer,
    pub(super) slots: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
}

impl CullInput {
    fn write_rows<T: Pod>(&mut self, context: &mut RenderPassContext<'_>, rows: &[T]) {
        self.upload.write_rows(rows, |offset, bytes| {
            context.write_buffer(&self.buffer, offset, bytes)
        });
    }
}

impl UploadCache {
    // Each mirror belongs to a single allocation. Growth and device changes
    // recreate all mirrors alongside the buffers.
    fn write_rows<T: Pod>(&mut self, rows: &[T], write: impl FnMut(u64, &[u8])) {
        self.write_rows_from_offset(rows, 0, write);
    }

    fn write_rows_from_offset<T: Pod>(
        &mut self,
        rows: &[T],
        start: usize,
        mut write: impl FnMut(u64, &[u8]),
    ) {
        let bytes: &[u8] = bytemuck::cast_slice(rows);
        let start = start * size_of::<T>();
        if self.bytes.len() == bytes.len() && self.bytes[start..] == bytes[start..] {
            return;
        }
        if self.bytes.len() != bytes.len() {
            if !bytes.is_empty() {
                write(0, bytes);
            }
            self.bytes.clear();
            self.bytes.extend_from_slice(bytes);
            return;
        }
        // Skip clean blocks in bulk. Within dirty blocks compare aligned words
        // bytewise, preserving signed zeros and NaN payloads across record boundaries.
        // Fall back to a single tail upload if a bulk animated crowd exceeds the sparse
        // write budget so we never emit tens of thousands of tiny `queue.write_buffer` calls.
        const WORD: usize = wgpu::COPY_BUFFER_ALIGNMENT as usize;
        const BLOCK: usize = 64 * WORD;
        const MAX_SPARSE_WRITES: usize = 32;
        debug_assert!(size_of::<T>().is_multiple_of(WORD));
        let mut offset = start;
        let mut writes = 0usize;
        while offset < bytes.len() {
            let end = (offset + BLOCK).min(bytes.len());
            if self.bytes[offset..end] == bytes[offset..end] {
                offset = end;
                continue;
            }
            while offset < end {
                let first = offset;
                while offset < bytes.len()
                    && self.bytes[offset..offset + WORD] != bytes[offset..offset + WORD]
                {
                    offset += WORD;
                }
                if offset > first {
                    if writes >= MAX_SPARSE_WRITES {
                        write(first as u64, &bytes[first..]);
                        self.bytes[first..].copy_from_slice(&bytes[first..]);
                        return;
                    }
                    write(first as u64, &bytes[first..offset]);
                    self.bytes[first..offset].copy_from_slice(&bytes[first..offset]);
                    writes += 1;
                }
                offset += WORD;
            }
        }
    }
}

impl ShadowCullBuffers {
    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        scratch: &ShadowCullScratch,
        layout: CommandLayout,
    ) -> GpuResult<&'a mut Self> {
        let count =
            |n: usize, label| u32::try_from(n).map_err(|_| WgpuRenderError::Capacity(label));
        let layers = count(scratch.layers.len(), "3D shadow cull layers")?;
        // Reserve capacity for the full shadow pass layer count so cascade cadence
        // ticks (e.g. far cascades refreshing on later frames) never reallocate in steady state.
        let capacity_layers = layers.max(scratch.capacity_layers);
        let instances = count(scratch.bounds.len(), "3D shadow cull instances")?;
        let groups = count(scratch.groups.len(), "3D shadow cull groups")?;
        let templates = count(scratch.templates.len(), "3D shadow cull templates")?;
        let flat_commands = capacity_layers
            .checked_mul(templates)
            .ok_or(WgpuRenderError::Capacity("3D shadow cull commands"))?;
        let total_slots = capacity_layers
            .checked_mul(scratch.slots_per_layer)
            .ok_or(WgpuRenderError::Capacity("3D shadow cull slots"))?;

        let old = slot
            .as_ref()
            .map_or(ShadowCapacities::default(), |b| b.capacities);
        let counts = [
            capacity_layers,
            instances,
            groups,
            templates,
            flat_commands,
            total_slots,
        ];
        let cap = old.grow(super::cull::storage_limit(context.device), layout, counts)?;
        if cap == old {
            return slot.as_mut().ok_or(missing_cull_data());
        }
        use wgpu::BufferUsages as U;
        Ok(
            resize_cull!(slot, context, cap, flat_commands, "nara_3d_shadow_cull_", ShadowCullParams,
                inputs {
                    layers: ShadowLayerCamera => cap.layers,
                    bounds: ShadowInstanceBounds => cap.instances,
                    groups: ShadowHostGroup => cap.groups,
                    templates: ShadowDrawTemplate => cap.templates,
                }
                outputs {
                    slots: U::VERTEX => cap.total_slots * INDIRECT_INSTANCE_STRIDE,
                    arguments: U::INDIRECT => cap.flat_commands * layout.stride(),
                }
                uploaded: ShadowUploads::default(),
            ),
        )
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scratch: &ShadowCullScratch,
        params: ShadowCullParams,
    ) {
        self.params.write(context, &[params]);
        self.layers.write_rows(context, &scratch.layers);
        let next = (scratch.generation, scratch.cached_caster_revision);
        #[cfg(test)]
        {
            self.uploaded.first_tail_write = None;
        }
        if self.uploaded.revisions.is_none_or(|old| old.0 != next.0) {
            self.bounds.write_rows(context, &scratch.bounds);
            self.groups.write_rows(context, &scratch.groups);
            self.templates.write_rows(context, &scratch.templates);
        } else if self.uploaded.revisions != Some(next) {
            self.bounds.upload.write_rows_from_offset(
                &scratch.bounds,
                scratch.dynamic_start,
                |offset, bytes| {
                    #[cfg(test)]
                    self.uploaded.first_tail_write.get_or_insert(offset);
                    context.write_buffer(&self.bounds.buffer, offset, bytes)
                },
            );
        }
        self.uploaded.revisions = Some(next);
    }

    #[cfg(all(test, feature = "shader-reflect", not(target_family = "wasm")))]
    pub(super) fn first_tail_write(&self) -> Option<u64> {
        self.uploaded.first_tail_write
    }

    pub(super) fn bind(&mut self, device: &wgpu::Device, pipeline: &ShadowCullPipeline) {
        if self.bind_group.is_some() {
            return;
        }
        use nara_render_core::gpu::{bind_group, binding};
        self.bind_group = Some(bind_group(
            device,
            "nara_3d_shadow_culling",
            &pipeline.layout,
            &[
                binding(0, self.params.buffer.as_entire_binding()),
                binding(1, self.layers.buffer.as_entire_binding()),
                binding(2, self.bounds.buffer.as_entire_binding()),
                binding(3, self.groups.buffer.as_entire_binding()),
                binding(4, self.templates.buffer.as_entire_binding()),
                binding(5, self.arguments.as_entire_binding()),
                binding(6, self.slots.as_entire_binding()),
            ],
        ));
    }
}

pub(super) type ShadowCullPipeline = super::CullProgram<3, true>;

impl ShadowCullPipeline {
    pub(super) fn entries() -> [wgpu::BindGroupLayoutEntry; 7] {
        use super::{BufferBindingType::Uniform, READ, WRITE, cull_buffer};
        [
            cull_buffer(0, Uniform, size_of::<ShadowCullParams>() as u64),
            cull_buffer(1, READ, size_of::<ShadowLayerCamera>() as u64),
            cull_buffer(2, READ, size_of::<ShadowInstanceBounds>() as u64),
            cull_buffer(3, READ, size_of::<ShadowHostGroup>() as u64),
            cull_buffer(4, READ, size_of::<ShadowDrawTemplate>() as u64),
            cull_buffer(5, WRITE, ARG_STRIDE),
            cull_buffer(6, WRITE, INDIRECT_INSTANCE_STRIDE),
        ]
    }
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        Self::create(
            device,
            cache,
            "nara_3d_shadow_culling",
            PBR_SHADOW_CULL(),
            &Self::entries(),
        )
    }
    pub(super) fn pipeline(
        &self,
        device: &wgpu::Device,
        stage: ShadowCullStage,
    ) -> (&wgpu::ComputePipeline, bool) {
        self.stage(device, stage as usize, stage.reflection().entry_point)
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &ShadowCullBuffers,
        params: ShadowCullParams,
    ) -> GpuResult {
        let group = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let stages = ShadowCullStage::ALL.map(|stage| {
            let count = match stage {
                ShadowCullStage::Clear | ShadowCullStage::Finalize => {
                    params.layer_count * params.command_count
                }
                ShadowCullStage::Cull => params.instance_count,
            };
            let workgroups =
                dispatch::dispatch_workgroups_1d(count, stage.reflection().workgroup_size)[0];
            (self.pipeline(context.device, stage).0, workgroups)
        });
        context.record_scope("3d.cull.shadow", |context| {
            self.dispatch_stages(
                context,
                "nara_3d_shadow_cull",
                group,
                &stages,
                buffers.runs.as_ref(),
                (false, params.layer_count),
            );
        });
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ShadowIndirectView<'a> {
    pub(in crate::gpu) runs: &'a [super::MegaIndirectRun],
    pub(in crate::gpu) cascade_work: [[u32; 3]; 3],
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    command_count: u32,
    layer_count: u32,
    slots_per_layer: u32,
    pub(in crate::gpu) clear_custom_group: bool,
    multi_draw: bool,
    shared_first_instance: bool,
}

impl<'a> ShadowIndirectView<'a> {
    pub(super) fn new(
        buffers: &'a ShadowCullBuffers,
        params: ShadowCullParams,
        scratch: &'a ShadowCullScratch,
        clear_custom_group: bool,
    ) -> Self {
        let ShadowCullParams {
            command_count,
            layer_count,
            slots_per_layer,
            instance_count,
            ..
        } = params;
        let mut cascade_work = [[0; 3]; 3];
        for layer in &scratch.layers {
            if let Some(work) = cascade_work.get_mut(layer.source_layer as usize) {
                work[0] += command_count;
                work[1] += instance_count;
                work[2] += command_count;
            }
        }
        Self {
            runs: &scratch.runs,
            cascade_work,
            args: &buffers.arguments,
            slots: &buffers.slots,
            command_count,
            layer_count,
            slots_per_layer,
            clear_custom_group,
            multi_draw: params.multi_draw != 0,
            shared_first_instance: params.shared_first_instance != 0,
        }
    }

    pub(in crate::gpu) fn draw_run(
        self,
        state: &mut crate::gpu::draw::DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        layer: u32,
        index: usize,
        instance_capacity: u32,
    ) -> usize {
        let run = &self.runs[index];
        let slot = layer * self.slots_per_layer + run.slot_base;
        let base = layer * self.command_count + run.command_range.start;
        super::draw_indirect(
            state,
            pass,
            self.args,
            (self.slots, self.shared_first_instance),
            slot..slot + instance_capacity,
            base..base + run.command_range.len() as u32,
            self.multi_draw.then_some((
                self.layer_count * self.command_count,
                layer * self.runs.len() as u32 + index as u32,
            )),
        )
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/shadow_cull_tests.rs"]
mod tests;
