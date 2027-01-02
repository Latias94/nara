//! Pass-owned dynamic uniform buffer pages reused across views and frames.

use nara_render_core::gpu::{
    GpuAllocationId, MeteredAllocation, RenderPassContext, WgpuRenderError,
};

// Queue writes precede every encoded pass. Each invocation gets a distinct aligned
// range, and growth keeps all earlier allocation owners alive until frame settlement.
pub(crate) struct UniformPages<T = MeteredAllocation<wgpu::Buffer>> {
    current: Option<T>,
    earlier: Vec<T>,
    pub(crate) offset: u64,
}

impl<T> UniformPages<T> {
    pub(crate) const EMPTY: Self = Self {
        current: None,
        earlier: Vec::new(),
        offset: 0,
    };

    pub(crate) fn grow(&mut self, page: T) {
        if let Some(old) = self.current.replace(page) {
            self.earlier.push(old);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.earlier.clear();
        self.offset = 0;
    }
}

pub(crate) struct UniformSlice<'a> {
    pub(crate) buffer: &'a wgpu::Buffer,
    pub(crate) id: GpuAllocationId,
    pub(crate) dynamic_offset: u32,
}

impl UniformPages {
    pub(crate) fn aligned_stride(device: &wgpu::Device, uniform_size: u64) -> u64 {
        let alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
        uniform_size.next_multiple_of(alignment)
    }

    pub(crate) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        label: &'static str,
        stride: u64,
        bytes: &[u8],
    ) -> Result<UniformSlice<'_>, WgpuRenderError> {
        debug_assert!((bytes.len() as u64) <= stride);
        let dynamic_offset = u32::try_from(self.offset)
            .map_err(|_| WgpuRenderError::Capacity("post-process uniform offsets"))?;
        let end = self
            .offset
            .checked_add(stride)
            .ok_or(WgpuRenderError::Capacity("post-process uniform buffer"))?;
        let limit = context.device.limits().max_buffer_size;
        if end > limit {
            return Err(WgpuRenderError::Capacity("post-process uniform buffer"));
        }
        if self.current.as_ref().is_none_or(|page| page.bytes() < end) {
            let size = end
                .checked_next_power_of_two()
                .map_or(limit, |pow2| pow2.min(limit));
            let page = context.uploads().create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?;
            self.grow(page);
        }
        let page = self
            .current
            .as_ref()
            .ok_or(WgpuRenderError::Capacity("post-process uniforms"))?;
        let buffer = page.get(context.epoch)?;
        context.uploads().write_buffer(buffer, self.offset, bytes);
        self.offset = end;
        Ok(UniformSlice {
            buffer,
            id: page.id(),
            dynamic_offset,
        })
    }
}
