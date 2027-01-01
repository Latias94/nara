use super::{
    GpuContext, GpuEpoch, WgpuRenderError, check_epoch, core_limits, invalid, validated_creation,
};

/// A storage or uniform binding owned by one GPU epoch.
#[derive(Debug, Clone)]
pub struct ComputeBuffer {
    raw: wgpu::Buffer,
    epoch: GpuEpoch,
}

impl ComputeBuffer {
    /// Uses WebGPU core limits, reduced to the limits of the supplied device.
    pub fn validate(
        size: u64,
        usage: wgpu::BufferUsages,
        limits: &wgpu::Limits,
    ) -> Result<(), WgpuRenderError> {
        use wgpu::BufferUsages as Usage;
        let bindable = Usage::STORAGE | Usage::UNIFORM;
        let supported = bindable
            | Usage::COPY_SRC
            | Usage::COPY_DST
            | Usage::VERTEX
            | Usage::INDEX
            | Usage::INDIRECT
            | Usage::QUERY_RESOLVE;
        if !usage.intersects(bindable) || !supported.contains(usage) {
            return Err(invalid(
                "compute buffer requires storage or uniform usage and compatible WebGPU usages",
            ));
        }
        if size == 0 || !size.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT) {
            return Err(invalid(
                "compute buffer size must be a nonzero multiple of 4 bytes",
            ));
        }
        let limits = core_limits(limits);
        // A uniform or storage arena can exceed the binding limit. Check that limit
        // against each bound range when creating a pass.
        if size > limits.max_buffer_size {
            return Err(WgpuRenderError::Capacity("compute buffer size"));
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::new_async(gpu, label, size, usage))
    }

    /// Allocates a buffer and waits for the device's creation errors on native or WebGPU.
    pub async fn new_async(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Self::validate(size, usage, &gpu.device().limits())?;
        let raw = validated_creation(gpu, || {
            gpu.record_compute_buffer_creation();
            gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        })
        .await?;
        Ok(Self::from_validated(raw, gpu.epoch()))
    }

    pub(super) fn from_validated(raw: wgpu::Buffer, epoch: GpuEpoch) -> Self {
        Self { raw, epoch }
    }

    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    /// Borrows the buffer for copies, rendering, or indirect commands. Keep the allocation live
    /// for all recorded commands and let the device manage destruction through the handles.
    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.raw
    }

    /// Queues a write for the next submission. The offset and length must be multiples of four.
    pub fn write_bytes(
        &self,
        gpu: &GpuContext,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), WgpuRenderError> {
        check_epoch(gpu, self.epoch)?;
        self.require_usage(wgpu::BufferUsages::COPY_DST)?;
        let length = bytes.len() as u64;
        if !offset.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            || !length.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > self.raw.size())
        {
            return Err(invalid(
                "compute buffer write must be 4-byte aligned and in bounds",
            ));
        }
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        if !bytes.is_empty() {
            gpu.queue().write_buffer(&self.raw, offset, bytes);
        }
        owner.check_live()
    }

    pub fn write_pod<T: bytemuck::Pod>(
        &self,
        gpu: &GpuContext,
        offset: u64,
        values: &[T],
    ) -> Result<(), WgpuRenderError> {
        self.write_bytes(gpu, offset, bytemuck::cast_slice(values))
    }

    pub(super) fn require_usage(&self, usage: wgpu::BufferUsages) -> Result<(), WgpuRenderError> {
        if self.raw.usage().contains(usage) {
            Ok(())
        } else {
            Err(invalid(format!("compute buffer requires {usage:?} usage")))
        }
    }
}

/// Two equal allocations that can alternate as input and output of successive passes.
#[derive(Debug)]
pub struct ComputePingPongBuffer {
    current: ComputeBuffer,
    next: ComputeBuffer,
}

impl ComputePingPongBuffer {
    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::new_async(gpu, label, size, usage))
    }

    pub async fn new_async(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            current: ComputeBuffer::new_async(gpu, &format!("{label} A"), size, usage).await?,
            next: ComputeBuffer::new_async(gpu, &format!("{label} B"), size, usage).await?,
        })
    }

    pub const fn current(&self) -> &ComputeBuffer {
        &self.current
    }

    pub const fn next(&self) -> &ComputeBuffer {
        &self.next
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.current, &mut self.next);
    }
}
