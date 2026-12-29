use bytemuck::{Pod, Zeroable};

/// One storage-array element per instance, addressed by the 24-bit custom index.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct RtGeometryMeta {
    /// Linear base color and roughness.
    pub albedo_roughness: [f32; 4],
    /// Linear emitted radiance and metallic fraction.
    pub emissive_metallic: [f32; 4],
    /// World-space front normal (zero for no hint) and double-sided flag.
    pub normal_flags: [f32; 4],
    /// Page, first vertex, first index and triangle count.
    pub geometry_refs: [u32; 4],
}

pub struct RtGeometryMetaTable {
    buffer: wgpu::Buffer,
    rows: Vec<RtGeometryMeta>,
}

impl RtGeometryMetaTable {
    pub(super) fn new(device: &wgpu::Device, capacity: u32) -> Self {
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_rt_geometry_metadata"),
                size: u64::from(capacity) * size_of::<RtGeometryMeta>() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            rows: Vec::with_capacity(capacity as usize),
        }
    }

    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }

    pub fn vram_bytes(&self) -> u64 {
        self.buffer.size()
    }

    pub(super) fn upload(
        &mut self,
        queue: &wgpu::Queue,
        rows: impl Iterator<Item = RtGeometryMeta>,
    ) {
        self.rows.clear();
        self.rows.extend(rows);
        queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(&self.rows));
    }
}
