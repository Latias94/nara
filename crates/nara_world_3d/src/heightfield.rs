use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use bytemuck::Pod;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::gpu::{GpuEpoch, WgpuRenderError};

use crate::gpu::immutable_buffer;

use nara_asset::Heightfield3dAsset;

/// Immutable sample buffers shared by terrain and foliage in one 3D pass.
#[derive(Clone, Default)]
pub(crate) struct SharedHeightfieldBuffers(Arc<crate::gpu::CacheSlot<HeightfieldBuffers>>);

#[derive(Default)]
struct HeightfieldBuffers {
    epoch: Option<GpuEpoch>,
    heights: SampleBuffers<f32>,
    splats: SampleBuffers<[u8; 4]>,
    default_splat: Option<wgpu::Buffer>,
    indexed: HashMap<nara_ecs::Entity, Weak<IndexedSplat>>,
}

pub(crate) struct IndexedSplat {
    pub(crate) source: Arc<nara_render_data_3d::TerrainMaterialSplat3d>,
    pub(crate) buffer: wgpu::Buffer,
    pub(crate) residency: nara_render_core::gpu::GpuAllocation,
}

impl HeightfieldBuffers {
    fn resolve_indexed(
        &mut self,
        entity: nara_ecs::Entity,
        source: &Arc<nara_render_data_3d::TerrainMaterialSplat3d>,
        create: impl FnOnce() -> Result<wgpu::Buffer, WgpuRenderError>,
    ) -> Result<Arc<IndexedSplat>, WgpuRenderError> {
        if let Some(record) = self.indexed.get(&entity).and_then(Weak::upgrade)
            && (Arc::ptr_eq(&record.source, source) || record.source == *source)
        {
            return Ok(record);
        }
        let record = Arc::new(IndexedSplat {
            source: source.clone(),
            buffer: create()?,
            residency: Default::default(),
        });
        self.indexed.insert(entity, Arc::downgrade(&record));
        Ok(record)
    }
}

type SampleBuffers<T> = HashMap<(usize, usize), (Weak<[T]>, wgpu::Buffer)>;

impl SharedHeightfieldBuffers {
    pub(crate) fn clear(&self) {
        self.0.clear();
    }

    pub(crate) fn heights(
        &self,
        gpu: &mut nara_render_core::gpu::SubmissionPassContext<'_>,
        source: &Arc<[f32]>,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let mut cache = self.0.checkout();
        let epoch = gpu.gpu_context().epoch();
        if cache.epoch != Some(epoch) {
            *cache = HeightfieldBuffers {
                epoch: Some(epoch),
                ..Default::default()
            };
        }
        resident_samples(&mut cache.heights, source, || {
            let bytes = bytemuck::cast_slice(source);
            let size = bytes.len() as u64;
            let limits = gpu.device().limits();
            if size
                > limits
                    .max_storage_buffer_binding_size
                    .min(limits.max_buffer_size)
            {
                return Err(WgpuRenderError::Capacity("terrain height export samples"));
            }
            let mut uploads = gpu.uploads();
            let buffer = uploads.create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_world3d_heights"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?;
            let buffer = buffer.get(epoch)?;
            uploads.write_buffer(buffer, 0, bytes);
            Ok(buffer.clone())
        })
    }
    pub(crate) fn get(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        asset: &Heightfield3dAsset,
    ) -> Result<(wgpu::Buffer, wgpu::Buffer), WgpuRenderError> {
        self.terrain_samples(gpu, asset, asset.heights())
    }

    pub(crate) fn terrain_samples(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        asset: &Heightfield3dAsset,
        samples: &Arc<[f32]>,
    ) -> Result<(wgpu::Buffer, wgpu::Buffer), WgpuRenderError> {
        let mut buffers = self.0.checkout();
        let epoch = Some(gpu.gpu_context().epoch());
        if buffers.epoch != epoch {
            *buffers = HeightfieldBuffers {
                epoch,
                ..HeightfieldBuffers::default()
            };
        }
        let heights = resident_samples(&mut buffers.heights, samples, || {
            immutable_buffer(
                gpu,
                "nara_world3d_heights",
                wgpu::BufferUsages::STORAGE,
                bytemuck::cast_slice(samples),
            )
        })?;
        let splats = if let Some(source) = asset.splat_weights() {
            resident_samples(&mut buffers.splats, source, || {
                immutable_buffer(
                    gpu,
                    "nara_world3d_splats",
                    wgpu::BufferUsages::STORAGE,
                    bytemuck::cast_slice(source),
                )
            })?
        } else if let Some(buffer) = &buffers.default_splat {
            buffer.clone()
        } else {
            let buffer = immutable_buffer(
                gpu,
                "nara_world3d_default_splat",
                wgpu::BufferUsages::STORAGE,
                &[255, 0, 0, 0],
            )?;
            buffers.default_splat = Some(buffer.clone());
            buffer
        };
        Ok((heights, splats))
    }

    pub(crate) fn indexed(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: nara_ecs::Entity,
        source: &Arc<nara_render_data_3d::TerrainMaterialSplat3d>,
    ) -> Result<Arc<IndexedSplat>, WgpuRenderError> {
        let mut cache = self.0.checkout();
        if cache.epoch != Some(gpu.epoch) {
            *cache = HeightfieldBuffers {
                epoch: Some(gpu.epoch),
                ..Default::default()
            };
        }
        cache.resolve_indexed(entity, source, || {
            immutable_buffer(
                gpu,
                "nara_terrain3d_material_splats",
                wgpu::BufferUsages::STORAGE,
                bytemuck::cast_slice(&source.texels.0),
            )
        })
    }
    pub(crate) fn prune(&self) {
        let mut buffers = self.0.checkout();
        buffers
            .indexed
            .retain(|_, record| record.strong_count() > 0);
        buffers
            .heights
            .retain(|_, (source, _)| source.strong_count() > 0);
        buffers
            .splats
            .retain(|_, (source, _)| source.strong_count() > 0);
    }
}

fn resident_samples<T: Pod>(
    cache: &mut SampleBuffers<T>,
    source: &Arc<[T]>,
    create: impl FnOnce() -> Result<wgpu::Buffer, WgpuRenderError>,
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let key = (Arc::as_ptr(source) as *const T as usize, source.len());
    let weak = Arc::downgrade(source);
    if let Some((cached, buffer)) = cache.get(&key)
        && Weak::ptr_eq(cached, &weak)
    {
        return Ok(buffer.clone());
    }
    let buffer = create()?;
    cache.insert(key, (weak, buffer.clone()));
    Ok(buffer)
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/heightfield_cache.rs"]
mod gpu_tests;
