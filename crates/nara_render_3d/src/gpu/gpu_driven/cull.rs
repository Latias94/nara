use crate::gpu::GpuResult;
use crate::gpu::bindings;
use nara_render_core::gpu::mesh_asset::index_ranges;
use nara_render_core::gpu::sampled_texture_layout;
use std::mem::size_of;

use crate::shader::builtin::culling::PBR_CULL;
use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::{
    ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
};
use wgpu::util::DrawIndexedIndirectArgs;

use super::{CommandLayout, IndirectBatch, RunBuffer, missing_cull_data};

pub(super) const ARG_STRIDE: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;
use crate::shader::builtin::culling::{
    PBR_CULL_CULL_MAIN_WORKGROUP_SIZE, PBR_CULL_CULL_RECOVER_WORKGROUP_SIZE, dispatch,
};
pub(super) const WORKGROUP_SIZE: u32 = PBR_CULL_CULL_MAIN_WORKGROUP_SIZE[0];
const _: () = assert!(WORKGROUP_SIZE == PBR_CULL_CULL_RECOVER_WORKGROUP_SIZE[0]);

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Params {
    viewport_origin: [u32; 2],
    instance_count: u32,
    argument_count: u32,
    current_clip: [[f32; 4]; 4],
    previous_clip: [[f32; 4]; 4],
    camera_origin: [f32; 3],
    min_screen_pixels: f32,
    viewport_size: [f32; 2],
    flags: u32,
    slot_stride: u32,
}

const SHARED_FIRST_INSTANCE: u32 = 8;

impl Params {
    pub(super) fn new(
        viewport: ViewportRect,
        clip: Mat4,
        (previous_clip, lod_history_valid): (Option<Mat4>, bool),
        (multi_draw, shared_first_instance): (bool, bool),
        camera_origin: Vec3,
        min_screen_pixels: f32,
        (instance_count, argument_count, slot_stride): (u32, u32, u32),
    ) -> Self {
        Self {
            viewport_origin: [viewport.physical_x, viewport.physical_y],
            instance_count,
            argument_count,
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.unwrap_or(clip).to_cols_array_2d(),
            camera_origin: camera_origin.to_array(),
            min_screen_pixels,
            viewport_size: [
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            flags: u32::from(previous_clip.is_some())
                | (u32::from(lod_history_valid) << 1)
                | (u32::from(multi_draw) << 2)
                | (u32::from(shared_first_instance) * SHARED_FIRST_INSTANCE),
            slot_stride,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct InstanceBounds {
    minimum: [f32; 3],
    draw_slot: u32,
    maximum: [f32; 3],
    lod_group_plus_one: u32,
}

impl InstanceBounds {
    /// Stamp the view-local argument index without modifying the shared host rows.
    pub(in crate::gpu) fn with_lod_group(self, lod_group_plus_one: u32) -> Self {
        Self {
            lod_group_plus_one,
            ..self
        }
    }

    pub(in crate::gpu) fn shadow(self, group_index: u32) -> super::ShadowInstanceBounds {
        super::ShadowInstanceBounds {
            minimum: self.minimum,
            maximum: self.maximum,
            draw_slot: self.draw_slot,
            group_index,
        }
    }

    /// Packs an axis-aligned bounding box with its draw slot and LOD group index.
    pub(in crate::gpu) fn from_aabb(
        bounds: Aabb3d,
        draw_slot: u32,
        lod_group_plus_one: u32,
    ) -> Self {
        Self {
            minimum: bounds.min().to_array(),
            maximum: bounds.max().to_array(),
            draw_slot,
            lod_group_plus_one,
        }
    }

    /// Reconstructs the world-space AABB for CPU frustum checks (e.g. mip demand estimation).
    pub(in crate::gpu) fn aabb(self) -> Option<Aabb3d> {
        Aabb3d::new(
            Vec3::from_array(self.minimum),
            Vec3::from_array(self.maximum),
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DrawTemplate {
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    bounds_base: u32,
    slot_base: u32,
    instance_count: u32,
    submesh_count: u32,
    view_instance_base: u32,
    lod_level: u32,
    lod_count: u32,
    lod_hysteresis: f32,
    lod_transition_width: f32,
    lod1_transition: [f32; 2],
    lod2_transition: [f32; 2],
    lod3_transition: [f32; 2],
    max_distance: f32,
    surface_index_override: u32,
}

#[derive(Default)]
pub(in crate::gpu) struct CullScratch {
    pub(in crate::gpu) bounds: Vec<InstanceBounds>,
    templates: Vec<DrawTemplate>,
    pub(in crate::gpu) slot_stride: u32,
    pub(in crate::gpu) layout_signature: u64,
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct LodTemplateConfig {
    pub(in crate::gpu) level: u32,
    pub(in crate::gpu) count: u32,
    pub(in crate::gpu) transitions: [[f32; 2]; 3],
    pub(in crate::gpu) max_distance: f32,
    pub(in crate::gpu) surface_index_override: u32,
    pub(in crate::gpu) hysteresis: f32,
    pub(in crate::gpu) transition_width: f32,
}

impl CullScratch {
    pub(in crate::gpu) fn clear_templates(&mut self) {
        self.templates.clear();
    }

    pub(in crate::gpu) fn reserve_templates(&mut self, count: usize) -> GpuResult {
        self.templates
            .try_reserve(count)
            .map_err(|_| WgpuRenderError::Capacity("3D indexed indirect commands"))
    }

    pub(in crate::gpu) fn write_commands(
        &mut self,
        mesh: &nara_asset::model::MeshAsset,
        id: IndirectBatch,
        bounds_base: u32,
        instances: std::ops::Range<u32>,
        (base, vertex): (u32, i32),
        lod: LodTemplateConfig,
    ) {
        let submeshes = index_ranges(mesh).count();
        let start = id.argument as usize;
        self.templates.resize(
            self.templates.len().max(start + submeshes),
            DrawTemplate::zeroed(),
        );
        for (index, range) in index_ranges(mesh).enumerate() {
            self.templates[start + index] = DrawTemplate {
                index_count: range.end - range.start,
                first_index: base + range.start,
                base_vertex: vertex,
                bounds_base,
                slot_base: id.instance_base,
                instance_count: instances.len() as u32,
                submesh_count: if index == 0 { submeshes as u32 } else { 0 },
                view_instance_base: instances.start,
                lod_level: lod.level,
                lod_count: lod.count,
                lod_hysteresis: lod.hysteresis,
                lod_transition_width: lod.transition_width,
                lod1_transition: lod.transitions[0],
                lod2_transition: lod.transitions[1],
                lod3_transition: lod.transitions[2],
                max_distance: lod.max_distance,
                // Keep the one-based surface and impostor bit. The compactor supplies
                // the actual emitted level for both halves of a transition.
                surface_index_override: lod.surface_index_override & 0x04ff_ffff,
            };
        }
    }

    pub(in crate::gpu) fn argument_count(&self) -> u32 {
        self.templates.len() as u32
    }
}

pub(super) const INSTANCE_STRIDE: u64 = size_of::<InstanceBounds>() as u64;
// The primary and recovery streams each reserve the same worst-case budget.
pub(super) fn argument_stride(layout: CommandLayout) -> u64 {
    (2 * layout.stride()).max(size_of::<DrawTemplate>() as u64)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Capacities {
    instances: u64,
    slots: u64,
    arguments: u64,
}

pub(super) fn storage_limit(device: &wgpu::Device) -> u64 {
    let limits = device.limits();
    limits
        .max_buffer_size
        .min(limits.max_storage_buffer_binding_size)
}

pub(super) fn grow(
    storage: u64,
    required: u32,
    stride: u64,
    current: u64,
    floor: u64,
) -> GpuResult<u64> {
    let required = u64::from(required);
    let max = storage / stride;
    if required > max || max == 0 {
        return Err(WgpuRenderError::Capacity("3D culling buffers"));
    }
    Ok(current.max(required.max(floor).next_power_of_two().min(max)))
}

impl Capacities {
    fn grow(
        self,
        storage: u64,
        instances: u32,
        slots: u32,
        arguments: u32,
        layout: CommandLayout,
    ) -> GpuResult<Self> {
        let capacity = |required, stride, current| grow(storage, required, stride, current, 64);
        Ok(Self {
            instances: capacity(instances, INSTANCE_STRIDE, self.instances)?,
            slots: capacity(slots, 2 * super::INDIRECT_INSTANCE_STRIDE, self.slots)?,
            arguments: capacity(arguments, argument_stride(layout), self.arguments)?,
        })
    }
}

#[derive(Default)]
pub(super) struct UploadCache {
    pub(super) bytes: Vec<u8>,
    #[cfg(test)]
    writes: usize,
}

impl UploadCache {
    pub(super) fn write(
        &mut self,
        context: &mut RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
        bytes: &[u8],
    ) {
        if self.bytes != bytes {
            context.write_buffer(buffer, 0, bytes);
            self.bytes.clear();
            self.bytes.extend_from_slice(bytes);
            #[cfg(test)]
            {
                self.writes += 1;
            }
        }
    }
}

// Grow each stream independently. A cache belongs to the allocation it initialized.
pub(super) struct CullInput {
    pub(super) buffer: wgpu::Buffer,
    pub(super) upload: UploadCache,
}
impl CullInput {
    pub(super) fn reuse(&mut self) -> Self {
        Self {
            buffer: self.buffer.clone(),
            upload: std::mem::take(&mut self.upload),
        }
    }
    pub(super) fn write<T: Pod>(&mut self, context: &mut RenderPassContext<'_>, data: &[T]) {
        self.upload
            .write(context, &self.buffer, bytemuck::cast_slice(data));
    }
}

pub(super) struct CullAllocator<'a, 'frame>(pub(super) &'a mut RenderPassContext<'frame>);
impl CullAllocator<'_, '_> {
    pub(super) fn input<T>(
        &mut self,
        label: &str,
        count: u64,
        old: Option<CullInput>,
    ) -> CullInput {
        let bytes = count * size_of::<T>() as u64;
        old.filter(|i| i.buffer.size() == bytes)
            .unwrap_or_else(|| self.make(label, bytes, bindings::STORAGE_UPLOAD))
    }
    pub(super) fn make(&mut self, label: &str, bytes: u64, usage: wgpu::BufferUsages) -> CullInput {
        CullInput {
            buffer: bindings::buffer(self.0, label, bytes, usage),
            upload: UploadCache::default(),
        }
    }
    pub(super) fn output(
        &mut self,
        label: &str,
        bytes: u64,
        usage: wgpu::BufferUsages,
        old: Option<wgpu::Buffer>,
    ) -> wgpu::Buffer {
        use wgpu::BufferUsages as U;
        old.filter(|b| b.size() == bytes).unwrap_or_else(|| {
            bindings::buffer(self.0, label, bytes, U::STORAGE | U::COPY_SRC | usage)
        })
    }
}

pub(super) struct CullBuffers {
    pub(super) runs: Option<RunBuffer>,
    capacities: Capacities,
    bounds: CullInput,
    templates: CullInput,
    pub(super) params: CullInput,
    pub(super) arguments: wgpu::Buffer,
    pub(super) flags: wgpu::Buffer,
    pub(super) slots: wgpu::Buffer,
    pub(super) lod_history: wgpu::Buffer,
    pub(super) lod_history_generation: u64,
    bind_group: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl CullBuffers {
    #[cfg(test)]
    pub(super) fn static_upload_counts(&self) -> (usize, usize) {
        (self.bounds.upload.writes, self.templates.upload.writes)
    }

    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        instances: u32,
        slots: u32,
        arguments: u32,
        layout: CommandLayout,
    ) -> GpuResult<(&'a mut Self, bool)> {
        let old = slot
            .as_ref()
            .map_or(Capacities::default(), |buffers| buffers.capacities);
        let capacity = old.grow(
            storage_limit(context.device),
            instances,
            slots,
            arguments,
            layout,
        )?;
        if capacity == old {
            return Ok((slot.as_mut().ok_or(missing_cull_data())?, false));
        }
        use wgpu::BufferUsages as U;
        let history_reset = slot.is_none() || capacity.instances != old.instances;
        let generation = slot.as_ref().map_or(0, |b| b.lod_history_generation);
        let buffers = resize_cull!(slot, context, capacity, arguments, "nara_3d_cull_", Params,
            inputs {
                bounds: InstanceBounds => capacity.instances,
                templates: DrawTemplate => capacity.arguments,
            }
            outputs {
                flags: U::empty() => capacity.instances * 4,
                lod_history: U::empty() => capacity.instances * 4,
                slots: U::VERTEX => capacity.slots * 2 * super::INDIRECT_INSTANCE_STRIDE,
                arguments: U::INDIRECT => capacity.arguments * 2 * layout.stride(),
            }
            lod_history_generation: generation.wrapping_add(u64::from(history_reset)),
        );
        Ok((buffers, history_reset))
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scratch: &CullScratch,
        params: Params,
    ) {
        self.params.write(context, &[params]);
        self.bounds.write(context, &scratch.bounds);
        self.templates.write(context, &scratch.templates);
    }

    pub(super) fn bind(
        &mut self,
        device: &wgpu::Device,
        pipeline: &CullPipeline,
        pyramid: &wgpu::TextureView,
    ) {
        if self
            .bind_group
            .as_ref()
            .is_some_and(|(bound, _)| bound == pyramid)
        {
            return;
        }
        use nara_render_core::gpu::{bind_group, binding};
        let group = bind_group(
            device,
            "nara_3d_culling",
            &pipeline.layout,
            &[
                binding(0, self.params.buffer.as_entire_binding()),
                binding(1, self.bounds.buffer.as_entire_binding()),
                binding(2, self.templates.buffer.as_entire_binding()),
                binding(3, self.arguments.as_entire_binding()),
                binding(4, self.flags.as_entire_binding()),
                binding(5, wgpu::BindingResource::TextureView(pyramid)),
                binding(6, self.slots.as_entire_binding()),
                binding(7, self.lod_history.as_entire_binding()),
            ],
        );
        self.bind_group = Some((pyramid.clone(), group));
    }
}

pub(super) type CullPipeline = super::CullProgram<4, false>;

impl CullPipeline {
    pub(super) fn entries() -> [wgpu::BindGroupLayoutEntry; 8] {
        use super::{BufferBindingType::Uniform, READ, WRITE, cull_buffer};
        [
            cull_buffer(0, Uniform, size_of::<Params>() as u64),
            cull_buffer(1, READ, size_of::<InstanceBounds>() as u64),
            cull_buffer(2, READ, size_of::<DrawTemplate>() as u64),
            cull_buffer(3, WRITE, ARG_STRIDE),
            cull_buffer(4, WRITE, size_of::<u32>() as u64),
            sampled_texture_layout(
                5,
                wgpu::TextureSampleType::Float { filterable: false },
                false,
            ),
            cull_buffer(6, WRITE, super::INDIRECT_INSTANCE_STRIDE),
            cull_buffer(7, WRITE, size_of::<u32>() as u64),
        ]
    }
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        Self::create(
            device,
            cache,
            "nara_3d_culling",
            PBR_CULL(),
            &Self::entries(),
        )
    }
    pub(super) fn pipeline(&self, device: &wgpu::Device, index: usize) -> &wgpu::ComputePipeline {
        let entry = [
            "cull_main",
            "cull_recover",
            "compact_main",
            "compact_recovered",
        ][index];
        self.stage(device, index, entry).0
    }
    pub(super) fn resident(&self, index: usize) -> bool {
        self.variants[index].get().is_some()
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &CullBuffers,
        (instances, arguments): (u32, u32),
        recover: bool,
    ) -> GpuResult {
        let (_, group) = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let classify = self.pipeline(context.device, usize::from(recover));
        let compact = self.pipeline(context.device, 2 + usize::from(recover));
        let classify_groups =
            dispatch::dispatch_workgroups_1d(instances, PBR_CULL_CULL_MAIN_WORKGROUP_SIZE)[0];
        self.dispatch_stages(
            context,
            "nara_3d_cull",
            group,
            &[(classify, classify_groups), (compact, arguments)],
            buffers.runs.as_ref(),
            (recover, 1),
        );
        Ok(())
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/cull.rs"]
mod tests;
