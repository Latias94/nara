use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use bytemuck::Pod;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::gpu::{GpuEpoch, WgpuRenderError};

use crate::gpu::immutable_buffer;

use nara_asset::Heightfield3dAsset;

/// Immutable sample buffers shared by terrain and foliage in one 3D pass.
#[derive(Clone, Default)]
pub(crate) struct SharedHeightfieldBuffers(Arc<Mutex<HeightfieldBuffers>>);

#[derive(Default)]
struct HeightfieldBuffers {
    epoch: Option<GpuEpoch>,
    heights: SampleBuffers<f32>,
    splats: SampleBuffers<[u8; 4]>,
    default_splat: Option<wgpu::Buffer>,
}

type SampleBuffers<T> = HashMap<(usize, usize), (Weak<[T]>, wgpu::Buffer)>;

impl SharedHeightfieldBuffers {
    pub(crate) fn clear(&self) {
        let retired = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        drop(retired);
    }

    pub(crate) fn get(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        asset: &Heightfield3dAsset,
    ) -> Result<(wgpu::Buffer, wgpu::Buffer), WgpuRenderError> {
        let mut buffers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let epoch = Some(gpu.gpu_context().epoch());
        if buffers.epoch != epoch {
            *buffers = HeightfieldBuffers {
                epoch,
                ..HeightfieldBuffers::default()
            };
        }
        let heights = resident_samples(
            &mut buffers.heights,
            asset.heights(),
            gpu,
            "nara_world3d_heights",
        )?;
        let splats = if let Some(source) = asset.splat_weights() {
            resident_samples(&mut buffers.splats, source, gpu, "nara_world3d_splats")?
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

    pub(crate) fn prune(&self) {
        let mut buffers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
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
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let key = (Arc::as_ptr(source) as *const T as usize, source.len());
    let weak = Arc::downgrade(source);
    if let Some((cached, buffer)) = cache.get(&key)
        && Weak::ptr_eq(cached, &weak)
    {
        return Ok(buffer.clone());
    }
    let buffer = immutable_buffer(
        gpu,
        label,
        wgpu::BufferUsages::STORAGE,
        bytemuck::cast_slice(source),
    )?;
    cache.insert(key, (weak, buffer.clone()));
    Ok(buffer)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../tests/unit/heightfield_cache.rs"]
mod gpu_tests;
