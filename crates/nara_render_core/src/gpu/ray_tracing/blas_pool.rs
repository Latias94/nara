use std::collections::HashMap;

use super::{BlasGeometryDesc, RayTracingDescriptorError, RtSceneError};
use crate::gpu::{GpuContext, GpuEpoch, mesh_asset::MeshKey};

/// An already uploaded mesh. Offsets are in vertices and u32 indices, not bytes.
pub struct PooledMeshRtGeometry<'a> {
    pub vertex_buffer: &'a wgpu::Buffer,
    pub index_buffer: &'a wgpu::Buffer,
    pub base_vertex: u32,
    pub vertex_count: u32,
    pub vertex_stride: u64,
    pub first_index: u32,
    pub index_count: u32,
    pub(crate) key: &'a MeshKey,
    pub(crate) device_generation: u64,
}

/// Identifies immutable geometry. Change the standalone ID or invalidate before
/// replacing data in place. MeshKey already distinguishes edited mesh assets.
#[derive(Clone, Eq, PartialEq, Hash)]
pub enum BlasMeshKey {
    Mesh(MeshKey),
    Standalone(u64),
}

struct Inputs {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    first_vertex: u32,
    stride: u64,
    first_index: u32,
}

struct Geometry {
    blas: wgpu::Blas,
    size: wgpu::BlasTriangleGeometrySizeDescriptor,
    pending: Option<Inputs>,
}

impl Geometry {
    fn build_entry(&self) -> Option<wgpu::BlasBuildEntry<'_>> {
        let inputs = self.pending.as_ref()?;
        Some(wgpu::BlasBuildEntry {
            blas: &self.blas,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &self.size,
                vertex_buffer: &inputs.vertices,
                first_vertex: inputs.first_vertex,
                vertex_stride: inputs.stride,
                index_buffer: Some(&inputs.indices),
                first_index: Some(inputs.first_index),
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        })
    }
}

// Separate the CPU residency policy from the device allocation and build handles.
pub(super) struct Residency<T>(HashMap<BlasMeshKey, (BlasGeometryDesc, T)>);

impl<T> Default for Residency<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T> Residency<T> {
    pub(super) fn ensure(
        &mut self,
        key: &BlasMeshKey,
        desc: BlasGeometryDesc,
        create: impl FnOnce() -> T,
    ) {
        if self.0.get(key).is_none_or(|(old, _)| *old != desc) {
            self.0.insert(key.clone(), (desc, create()));
        }
    }

    pub(super) fn invalidate(&mut self, key: &BlasMeshKey) -> bool {
        self.0.remove(key).is_some()
    }
}

/// Static opaque BLAS cache for one device. Source handles are released after encoding.
#[derive(Default)]
pub struct BlasPool {
    epoch: Option<GpuEpoch>,
    resident: Residency<Geometry>,
}

impl BlasPool {
    /// The supplied buffers must contain the Float32x3 positions and u32 indices
    /// validated by the descriptor, starting at offset zero on this device.
    pub fn insert_standalone(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        desc: BlasGeometryDesc,
        vertices: &wgpu::Buffer,
        indices: &wgpu::Buffer,
    ) -> Result<BlasMeshKey, RtSceneError> {
        self.insert(
            gpu,
            BlasMeshKey::Standalone(id),
            desc,
            Inputs {
                vertices: vertices.clone(),
                indices: indices.clone(),
                first_vertex: 0,
                first_index: 0,
                stride: 12,
            },
        )
    }

    /// Build in the submission that owns the pooled spans, before pruning the mesh pool.
    pub fn insert_pooled(
        &mut self,
        gpu: &GpuContext,
        mesh: PooledMeshRtGeometry<'_>,
    ) -> Result<BlasMeshKey, RtSceneError> {
        if mesh.device_generation != gpu.epoch().get() {
            return Err(RtSceneError::StaleEpoch);
        }
        // MeshAsset has already validated every index. Upload widens u16 to u32 unchanged.
        let desc = BlasGeometryDesc::from_counts(
            mesh.vertex_count,
            mesh.index_count,
            BlasGeometryDesc::OPAQUE,
        )?;
        self.insert(
            gpu,
            BlasMeshKey::Mesh(mesh.key.clone()),
            desc,
            Inputs {
                vertices: mesh.vertex_buffer.clone(),
                indices: mesh.index_buffer.clone(),
                first_vertex: mesh.base_vertex,
                first_index: mesh.first_index,
                stride: mesh.vertex_stride,
            },
        )
    }

    fn insert(
        &mut self,
        gpu: &GpuContext,
        key: BlasMeshKey,
        desc: BlasGeometryDesc,
        inputs: Inputs,
    ) -> Result<BlasMeshKey, RtSceneError> {
        if !gpu.supports_inline_ray_query() {
            return Err(RtSceneError::Unsupported);
        }
        if self.epoch.is_some_and(|epoch| epoch != gpu.epoch()) {
            return Err(RtSceneError::StaleEpoch);
        }
        if desc.flags() != BlasGeometryDesc::OPAQUE {
            return Err(RayTracingDescriptorError::InvalidFlags.into());
        }
        if desc.triangle_count().max(desc.vertex_count())
            > gpu.device().limits().max_blas_primitive_count
        {
            return Err(RtSceneError::Capacity);
        }
        let covers = |buffer: &wgpu::Buffer, start: u32, count: u32, stride: u64| {
            buffer.usage().contains(wgpu::BufferUsages::BLAS_INPUT)
                && (u64::from(start) + u64::from(count))
                    .checked_mul(stride)
                    .is_some_and(|end| end <= buffer.size())
        };
        if inputs.stride < 12
            || !inputs.stride.is_multiple_of(4)
            || !covers(
                &inputs.vertices,
                inputs.first_vertex,
                desc.vertex_count(),
                inputs.stride,
            )
            || !covers(&inputs.indices, inputs.first_index, desc.index_count(), 4)
            || inputs.first_index.checked_mul(4).is_none()
            || desc.index_count().checked_mul(4).is_none()
        {
            return Err(RtSceneError::InvalidBuffers);
        }
        self.epoch = Some(gpu.epoch());
        self.resident.ensure(&key, desc, || {
            let size = wgpu::BlasTriangleGeometrySizeDescriptor {
                vertex_format: wgpu::VertexFormat::Float32x3,
                vertex_count: desc.vertex_count(),
                index_format: Some(wgpu::IndexFormat::Uint32),
                index_count: Some(desc.index_count()),
                flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
            };
            let blas = gpu.device().create_blas(
                &wgpu::CreateBlasDescriptor {
                    label: Some("nara_rt_static_opaque_blas"),
                    flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
                    update_mode: wgpu::AccelerationStructureUpdateMode::Build,
                },
                wgpu::BlasGeometrySizeDescriptors::Triangles {
                    descriptors: vec![size.clone()],
                },
            );
            Geometry {
                blas,
                size,
                pending: Some(inputs),
            }
        });
        Ok(key)
    }

    pub fn resident_blas_count(&self) -> usize {
        self.resident.0.len()
    }
    pub fn dirty_blas_count(&self) -> usize {
        self.resident
            .0
            .values()
            .filter(|(_, g)| g.pending.is_some())
            .count()
    }

    /// Budget estimate of one 64-byte leaf and one 64-byte internal node per triangle.
    /// wgpu exposes no native AS allocation size. Excludes source pages and scratch.
    pub fn estimated_vram_bytes(&self) -> u64 {
        self.resident
            .0
            .values()
            .map(|(desc, _)| estimated_bytes(*desc))
            .sum()
    }

    pub fn invalidate(&mut self, key: &BlasMeshKey) -> bool {
        self.resident.invalidate(key)
    }

    /// Evict unused keys between submissions. Existing TLAS instances retain their BLAS.
    pub fn retain(&mut self, mut active: impl FnMut(&BlasMeshKey) -> bool) {
        self.resident.0.retain(|key, _| active(key));
    }

    pub(super) fn lookup(
        &self,
        epoch: GpuEpoch,
        key: &BlasMeshKey,
    ) -> Result<(&wgpu::Blas, u64), RtSceneError> {
        if self.epoch.is_some_and(|current| current != epoch) {
            return Err(RtSceneError::StaleEpoch);
        }
        let (desc, geometry) = self.resident.0.get(key).ok_or(RtSceneError::MissingBlas)?;
        Ok((&geometry.blas, estimated_bytes(*desc)))
    }

    pub(super) fn encode(&mut self, encoder: &mut wgpu::CommandEncoder, tlas: &wgpu::Tlas) {
        let pending: Vec<_> = self
            .resident
            .0
            .values()
            .filter_map(|(_, g)| g.build_entry())
            .collect();
        encoder.build_acceleration_structures(&pending, [tlas]);
        for (_, geometry) in self.resident.0.values_mut() {
            geometry.pending = None;
        }
    }
}

fn estimated_bytes(desc: BlasGeometryDesc) -> u64 {
    u64::from(desc.triangle_count()) * 128
}
