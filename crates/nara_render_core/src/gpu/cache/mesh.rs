use std::hash::Hash;

use nara_asset::model::MeshAuxVertex;

use super::{CacheEntries, RenderPassContext, WgpuRenderError, require_device};
use crate::gpu::mesh_asset::AuxVertex;

/// Tightly packed vertices and optional tightly packed indices for one mesh.
pub struct GpuMeshUpload<'a> {
    pub vertices: &'a [u8],
    pub vertex_stride: wgpu::BufferAddress,
    pub indices: Option<(&'a [u8], wgpu::IndexFormat)>,
    pub aux: Option<&'a [MeshAuxVertex]>,
}

/// Immutable GPU buffers and draw counts for one mesh.
#[derive(Clone, Debug)]
pub struct GpuMesh {
    pub vertex_buffer: wgpu::Buffer,
    /// Bind at slot 1 only when the pipeline declares [`AuxVertex::LAYOUT`].
    pub aux_buffer: Option<wgpu::Buffer>,
    pub vertex_count: u32,
    pub indices: Option<GpuMeshIndexBuffer>,
    /// Optional line indices sharing the original vertex buffer.
    pub wireframe_indices: Option<GpuMeshIndexBuffer>,
}

/// An index buffer and the metadata required to bind and draw it.
#[derive(Clone, Debug)]
pub struct GpuMeshIndexBuffer {
    pub buffer: wgpu::Buffer,
    pub format: wgpu::IndexFormat,
    pub count: u32,
}

impl GpuMeshIndexBuffer {
    /// Uploads nonempty, tightly packed indices without creating a vertex buffer.
    pub fn upload(
        ctx: &mut RenderPassContext<'_>,
        label: &'static str,
        bytes: &[u8],
        format: wgpu::IndexFormat,
    ) -> Result<Self, WgpuRenderError> {
        let layout = buffer_layout(
            bytes,
            u64::from(format.byte_size()),
            ctx.device.limits().max_buffer_size,
            label,
        )?;
        create_indices(ctx, label, bytes, format, layout)
    }
}

/// Bounded, device-local residency for immutable vertex and index buffers.
///
/// Keys must distinguish edits to the vertex and index data and their formats. A content digest
/// or a mesh identity paired with its source generation and revision can serve as the key.
pub struct GpuMeshCache<K> {
    device: wgpu::Device,
    meshes: CacheEntries<K, GpuMesh>,
}

impl<K: Clone + Eq + Hash> GpuMeshCache<K> {
    /// A zero capacity disables retention.
    pub fn new(device: &wgpu::Device, capacity: usize) -> Self {
        Self {
            device: device.clone(),
            meshes: CacheEntries::new(capacity),
        }
    }

    /// Checks that `device` owns the cached handles before using [`Self::resident`].
    pub fn check_device(&self, device: &wgpu::Device) -> Result<(), WgpuRenderError> {
        require_device(&self.device, device)
    }

    /// Releases cached buffers. The cache stays bound to its original device.
    pub fn clear(&mut self) {
        self.meshes.clear();
    }

    /// Returns an existing mesh from this cache's device and marks it used in `frame`.
    pub fn resident(&mut self, key: &K, frame: u64) -> Option<GpuMesh> {
        self.meshes.resident(key, frame)
    }

    /// Uploads buffers on a miss and marks the mesh as used in `frame`.
    pub fn get_or_upload(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        key: K,
        upload: GpuMeshUpload<'_>,
        frame: u64,
    ) -> Result<GpuMesh, WgpuRenderError> {
        self.check_device(ctx.device)?;
        self.meshes
            .get_or_try_create(key, frame, || upload_mesh(ctx, upload))
    }

    /// Creates line indices once per resident mesh. They share the mesh's eviction lifetime.
    ///
    /// Requires a nonzero cache capacity so the mesh remains resident after [`Self::get_or_upload`];
    /// returns [`WgpuRenderError::Validation`] if `key` is not currently resident.
    pub fn wireframe_indices(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        key: &K,
        frame: u64,
        create: impl FnOnce(
            &mut RenderPassContext<'_>,
            &GpuMesh,
        ) -> Result<GpuMeshIndexBuffer, WgpuRenderError>,
    ) -> Result<GpuMeshIndexBuffer, WgpuRenderError> {
        self.check_device(ctx.device)?;
        let mesh = self.meshes.resident_mut(key, frame).ok_or_else(|| {
            WgpuRenderError::Validation("wireframe requires a resident mesh".into())
        })?;
        if let Some(indices) = &mesh.wireframe_indices {
            return Ok(indices.clone());
        }
        let indices = create(ctx, mesh)?;
        mesh.wireframe_indices = Some(indices.clone());
        Ok(indices)
    }

    /// Releases cache-owned handles to meshes outside the given frame window.
    pub fn prune(&mut self, frame: u64, grace_frames: u64) {
        self.meshes
            .retain(|_, used_at| frame.saturating_sub(used_at) <= grace_frames);
    }
}

fn upload_mesh(
    ctx: &mut RenderPassContext<'_>,
    upload: GpuMeshUpload<'_>,
) -> Result<GpuMesh, WgpuRenderError> {
    const VERTICES: &str = "nara_mesh_vertices";
    const INDICES: &str = "nara_mesh_indices";

    let limits = ctx.device.limits();
    if upload.vertex_stride > u64::from(limits.max_vertex_buffer_array_stride) {
        return Err(WgpuRenderError::Capacity("mesh vertex stride"));
    }
    if !upload.vertex_stride.is_multiple_of(wgpu::VERTEX_ALIGNMENT) {
        return Err(WgpuRenderError::Validation(
            "mesh vertex stride must be aligned to four bytes".into(),
        ));
    }
    let vertex = buffer_layout(
        upload.vertices,
        upload.vertex_stride,
        limits.max_buffer_size,
        VERTICES,
    )?;
    let indices = upload
        .indices
        .map(|(bytes, format)| {
            buffer_layout(
                bytes,
                u64::from(format.byte_size()),
                limits.max_buffer_size,
                INDICES,
            )
            .map(|layout| (bytes, format, layout))
        })
        .transpose()?;
    let aux_buffer = upload
        .aux
        .map(|aux| {
            if aux.len() != vertex.count as usize {
                return Err(WgpuRenderError::Validation(
                    "mesh auxiliary vertex count mismatch".into(),
                ));
            }
            let size = u64::from(vertex.count) * AuxVertex::LAYOUT.array_stride;
            if size > limits.max_buffer_size {
                return Err(WgpuRenderError::Capacity("mesh auxiliary vertex buffer"));
            }
            let packed = aux.iter().map(AuxVertex::from).collect::<Vec<_>>();
            create_buffer(
                ctx,
                "nara_mesh_aux_vertices",
                wgpu::BufferUsages::VERTEX,
                size,
                bytemuck::cast_slice(&packed),
            )
        })
        .transpose()?;

    let vertex_buffer = create_buffer(
        ctx,
        VERTICES,
        wgpu::BufferUsages::VERTEX,
        vertex.size,
        upload.vertices,
    )?;
    let indices = indices
        .map(|(bytes, format, layout)| create_indices(ctx, INDICES, bytes, format, layout))
        .transpose()?;
    Ok(GpuMesh {
        vertex_buffer,
        aux_buffer,
        vertex_count: vertex.count,
        indices,
        wireframe_indices: None,
    })
}

fn create_indices(
    ctx: &mut RenderPassContext<'_>,
    label: &'static str,
    bytes: &[u8],
    format: wgpu::IndexFormat,
    layout: BufferLayout,
) -> Result<GpuMeshIndexBuffer, WgpuRenderError> {
    let buffer = create_buffer(ctx, label, wgpu::BufferUsages::INDEX, layout.size, bytes)?;
    Ok(GpuMeshIndexBuffer {
        buffer,
        format,
        count: layout.count,
    })
}

struct BufferLayout {
    count: u32,
    size: u64,
}

fn buffer_layout(
    bytes: &[u8],
    stride: u64,
    limit: u64,
    label: &'static str,
) -> Result<BufferLayout, WgpuRenderError> {
    let len = bytes.len() as u64;
    if len == 0 || stride == 0 || !len.is_multiple_of(stride) {
        return Err(WgpuRenderError::Validation(format!(
            "{label}: expected nonempty, tightly packed elements"
        )));
    }
    let count = u32::try_from(len / stride).map_err(|_| WgpuRenderError::Capacity(label))?;
    let size = len
        .checked_next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
        .filter(|size| *size <= limit)
        .ok_or(WgpuRenderError::Capacity(label))?;
    Ok(BufferLayout { count, size })
}

fn create_buffer(
    ctx: &mut RenderPassContext<'_>,
    label: &str,
    usage: wgpu::BufferUsages,
    size: u64,
    bytes: &[u8],
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let buffer = ctx.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: true,
    });
    {
        let mut mapped = buffer.get_mapped_range_mut(..).map_err(|error| {
            WgpuRenderError::Validation(format!("{label}: mesh upload map: {error}"))
        })?;
        mapped.slice(..bytes.len()).copy_from_slice(bytes);
    }
    buffer.unmap();
    crate::gpu::work::observe_work(ctx.device, |work| work.record_upload(bytes.len()));
    Ok(buffer)
}
