use super::{
    GpuAllocationId, GpuContext, GpuImageCache, ImageAsset, ImageContentHash,
    PhysicalImageRevision, PublishedEntry, UploadKey, WgpuNativeWorkStats, WgpuRenderError,
};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ImageArrayKey {
    pub(super) first_layer: ImageContentHash,
    pub(super) digest: [u8; 32],
}

impl ImageArrayKey {
    pub(super) fn new(first: &ImageAsset, layers: &[ImageAsset]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.image.array.v1\0");
        for layer in layers {
            hasher.update(&layer.content_hash().as_bytes());
        }
        Self {
            first_layer: first.content_hash(),
            digest: *hasher.finalize().as_bytes(),
        }
    }
}

/// Returns whether `(width, height, layers)` hits `wgpu`'s OpenGL 2D-array ambiguity
/// (single-layer arrays or square cube-compatible multiples of 6).
#[must_use]
pub const fn is_gl_cube_ambiguous_d2_array(width: u32, height: u32, layers: u32) -> bool {
    layers == 1 || (width == height && layers > 0 && layers.is_multiple_of(6))
}

/// Returns a layer count `>= layers` safe to sample as `TextureViewDimension::D2Array` on
/// `backend`. On `Backend::Gl`, single-layer arrays pad to 2 and square multiples of 6 pad by 1.
#[must_use]
pub const fn gl_safe_d2_array_layers(
    backend: wgpu::Backend,
    width: u32,
    height: u32,
    layers: u32,
) -> u32 {
    if !matches!(backend, wgpu::Backend::Gl) {
        return layers;
    }
    let min_two = if layers < 2 { 2 } else { layers };
    if width == height && min_two.is_multiple_of(6) {
        min_two + 1
    } else {
        min_two
    }
}

impl GpuImageCache {
    pub(in crate::gpu) fn array_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        layers: &Arc<[ImageAsset]>,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.array_view_with_residency(context, work, layers, frame)
            .map(|(view, _, _)| view)
    }

    pub fn array_view_with_residency(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        layers: &Arc<[ImageAsset]>,
        frame: u64,
    ) -> Result<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision), WgpuRenderError> {
        self.check_upload_epoch(context)?;
        let (first, layer_count) = validate_layers(layers, &context.device().limits())?;
        let key = ImageArrayKey::new(first, layers);
        if let Some(entry) = self.arrays.resident(&key, frame) {
            return Ok((entry.view, entry.allocation.id(), entry.revision));
        }
        let extent = first.extent();
        if is_gl_cube_ambiguous_d2_array(extent.width, extent.height, layer_count)
            && context.adapter().get_info().backend == wgpu::Backend::Gl
        {
            return Err(WgpuRenderError::InvalidTarget(
                "wgpu's OpenGL backend cannot sample single-layer or cube-compatible 2D arrays",
            ));
        }

        match self.upload_entry(context, work, UploadKey::Array(key), layers, frame, false)? {
            PublishedEntry::Array(entry) => Ok((entry.view, entry.allocation.id(), entry.revision)),
            PublishedEntry::Image(_) => unreachable!("array upload returned image entry"),
        }
    }

    /// Current resident base mip level for a cached 2D image array.
    #[must_use]
    pub fn array_resident_base_mip(&self, layers: &[ImageAsset]) -> Option<u32> {
        let first = layers.first()?;
        let key = ImageArrayKey::new(first, layers);
        self.arrays.get(&key).map(|entry| entry.resident_base_mip)
    }

    /// Current monotonic physical revision for a cached 2D image array.
    #[must_use]
    pub fn array_physical_revision(&self, layers: &[ImageAsset]) -> Option<PhysicalImageRevision> {
        let first = layers.first()?;
        let key = ImageArrayKey::new(first, layers);
        self.arrays.get(&key).map(|entry| entry.revision)
    }
}

pub(super) fn array_texture_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

fn validate_layers<'a>(
    layers: &'a [ImageAsset],
    limits: &wgpu::Limits,
) -> Result<(&'a ImageAsset, u32), WgpuRenderError> {
    let (first, rest) = layers.split_first().ok_or(WgpuRenderError::InvalidTarget(
        "sampled image array requires at least one layer",
    ))?;
    let layer_count = u32::try_from(layers.len())
        .ok()
        .filter(|&count| count <= limits.max_texture_array_layers)
        .ok_or(WgpuRenderError::Capacity("sampled image array layers"))?;
    let extent = first.extent();
    if extent.width.max(extent.height) > limits.max_texture_dimension_2d {
        return Err(WgpuRenderError::Capacity("sampled image array extent"));
    }
    for (index, layer) in rest.iter().enumerate() {
        if layer.extent() != extent
            || layer.format() != first.format()
            || layer.color_space() != first.color_space()
            || layer.mip_level_count() != first.mip_level_count()
        {
            return Err(WgpuRenderError::Validation(format!(
                "sampled image array layer {} must match layer 0's extent, format, color space, and mip count",
                index + 1
            )));
        }
    }
    Ok((first, layer_count))
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/cache/array.rs"]
mod tests;
