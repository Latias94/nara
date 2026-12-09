use std::sync::{Arc, atomic::Ordering};

use super::{
    GpuContext, GpuImageCache, ImageAsset, ImageContentHash, ImageFormat, StagedImage,
    StripProgress, WgpuNativeWorkStats, WgpuRenderError, bc, create_image_texture, image_format,
    make_pending_space, upload_image_layer,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ImageArrayKey {
    pub(super) first_layer: ImageContentHash,
    digest: [u8; 32],
}

impl ImageArrayKey {
    fn new(first: &ImageAsset, layers: &[ImageAsset]) -> Self {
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

impl GpuImageCache {
    pub(in crate::gpu) fn array_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        layers: &Arc<[ImageAsset]>,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        self.report_strip_writes(work);
        let (first, layer_count) = validate_layers(layers, &context.device().limits())?;
        let key = ImageArrayKey::new(first, layers);
        if let Some(view) = self.arrays.resident(&key, frame) {
            return Ok(view);
        }
        let extent = first.extent();
        if (layer_count == 1 || (extent.width == extent.height && layer_count.is_multiple_of(6)))
            && context.adapter().get_info().backend == wgpu::Backend::Gl
        {
            return Err(WgpuRenderError::InvalidTarget(
                "wgpu's OpenGL backend cannot sample single-layer or cube-compatible 2D arrays",
            ));
        }

        let bc = context
            .device()
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
        let format = image_format(first.format(), first.color_space(), bc);
        let texture = if bc || first.format() == ImageFormat::Rgba8 {
            let texture =
                create_image_texture(context, work, self.label, first, format, layer_count)?;
            for (index, image) in layers.iter().enumerate() {
                upload_image_layer(
                    context,
                    work,
                    &texture,
                    image,
                    index as u32,
                    self.asset_source.as_ref(),
                )?;
            }
            texture
        } else {
            let pitch = self.start_strip_upload(first, format, frame)?;
            let mut staged = if let Some(staged) = self.pending_arrays.remove(&key) {
                staged
            } else {
                if self.remaining < pitch {
                    return Err(WgpuRenderError::TargetsBusy);
                }
                make_pending_space(
                    &mut self.pending_arrays,
                    self.arrays.capacity,
                    frame,
                    |key| key.digest,
                )?;
                StagedImage {
                    image: Arc::clone(layers),
                    texture: create_image_texture(
                        context,
                        work,
                        self.label,
                        first,
                        format,
                        layer_count,
                    )?,
                    progress: StripProgress::default(),
                    used_at: frame,
                }
            };
            staged.used_at = frame;
            let advanced =
                self.advance_strips(&staged.texture, &staged.image, &mut staged.progress);
            self.report_strip_writes(work);
            if !advanced? {
                self.pending_arrays.insert(key, staged);
                return Err(WgpuRenderError::TargetsBusy);
            }
            staged.texture
        };
        self.check_upload_epoch(context)?;
        self.arrays
            .get_or_try_create(key, frame, || Ok(array_texture_view(&texture)))
    }

    pub(super) fn advance_previous_arrays(&mut self, previous: u64) {
        if self.pending_arrays.is_empty() {
            return;
        }
        let mut requested: Vec<_> = self
            .pending_arrays
            .iter()
            .filter_map(|(&key, staged)| (staged.used_at == previous).then_some(key))
            .collect();
        requested.sort_unstable_by_key(|key| key.digest);
        for key in requested {
            if self.remaining < bc::ROW_ALIGNMENT {
                break;
            }
            let Some(mut staged) = self.pending_arrays.remove(&key) else {
                continue;
            };
            match self.advance_strips(&staged.texture, &staged.image, &mut staged.progress) {
                Ok(true) if !self.unavailable.load(Ordering::Acquire) => {
                    let _ = self.arrays.get_or_try_create(key, staged.used_at, || {
                        Ok(array_texture_view(&staged.texture))
                    });
                }
                Err(WgpuRenderError::DeviceUnavailable) => {
                    self.clear();
                    break;
                }
                Ok(_) | Err(_) => {
                    self.pending_arrays.insert(key, staged);
                }
            }
        }
    }
}

fn array_texture_view(texture: &wgpu::Texture) -> wgpu::TextureView {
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
