//! Compute deformation for consumers of local-space vertex streams. The existing
//! multi-palette indirect path continues to resolve its palette per instance.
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

struct Source {
    rest: ComputeBuffer,
    morph: ComputeBuffer,
}

async fn upload<T: bytemuck::Pod>(
    gpu: &GpuContext,
    label: &str,
    values: &[T],
) -> Result<ComputeBuffer, WgpuRenderError> {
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
    async fn new(gpu: &GpuContext, mesh: &MeshKey) -> Result<Self, WgpuRenderError> {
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
        Ok(Self {
            rest: upload(gpu, "nara_skin_rest", &words).await?,
            morph: upload(gpu, "nara_skin_morph", &morph).await?,
        })
    }
}

/// Owns immutable source data and a ticket-retired output arena. Record once per
/// distinct host/slot into a fresh graph, submit it and commit the resulting ticket.
pub struct PreSkinPass {
    shader: ComputeShader,
    sources: HashMap<MeshKey, Source>,
    pool: DeformedVertexPool,
}
impl PreSkinPass {
    pub async fn new(gpu: &GpuContext, budget: u64) -> Result<Self, WgpuRenderError> {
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
    pub fn commit(&mut self, ticket: SubmissionTicket) -> Result<(), WgpuRenderError> {
        self.pool.commit(ticket)
    }
    pub fn discard(&mut self) {
        self.pool.discard();
    }
    pub fn release(&mut self, key: &DeformationKey) -> Result<(), WgpuRenderError> {
        self.pool.release(key)?;
        self.sources.remove(&key.mesh);
        Ok(())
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
    ) -> Result<DeformedAllocation, WgpuRenderError> {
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
        let source = match self.sources.entry(key.mesh.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Source::new(gpu, &key.mesh).await?)
            }
        };
        let params = upload(gpu, "nara_skin_pose", &params).await?;
        let mut matrices: Vec<_> = palette.iter().map(Mat4::to_cols_array).collect();
        if matrices.is_empty() {
            matrices.push(Mat4::IDENTITY.to_cols_array());
        }
        let joints = upload(gpu, "nara_skin_joints", &matrices).await?;
        self.pool
            .retire_completed(gpu.callbacks().completed_serial());
        let allocation = self.pool.allocate(key.clone(), count)?;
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
            return Err(error);
        }
        Ok(allocation)
    }
}
