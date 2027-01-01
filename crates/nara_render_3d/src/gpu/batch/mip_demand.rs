//! Projected material coverage and texture mip requests.

use super::*;

pub(super) fn projected_screen_extent_px(bounds: Aabb3d, clip: Mat4, viewport: [f32; 2]) -> f32 {
    let min = bounds.min();
    let max = bounds.max();
    let max_vp = viewport[0].max(viewport[1]).max(1.0);
    let mut ndc_min = [f32::INFINITY; 2];
    let mut ndc_max = [f32::NEG_INFINITY; 2];
    for ix in 0..2 {
        let x = if ix == 0 { min.x } else { max.x };
        for iy in 0..2 {
            let y = if iy == 0 { min.y } else { max.y };
            for iz in 0..2 {
                let z = if iz == 0 { min.z } else { max.z };
                let p = clip * Vec3::new(x, y, z).extend(1.0);
                if !p.w.is_finite() || p.w <= 1e-4 {
                    // Straddling or behind the near plane: conservatively request full resolution
                    // without clamping close-up 4K surfaces to a single viewport width.
                    return max_vp * 16.0;
                }
                let inv_w = p.w.recip();
                let nx = (p.x * inv_w).clamp(-16.0, 16.0);
                let ny = (p.y * inv_w).clamp(-16.0, 16.0);
                ndc_min[0] = ndc_min[0].min(nx);
                ndc_min[1] = ndc_min[1].min(ny);
                ndc_max[0] = ndc_max[0].max(nx);
                ndc_max[1] = ndc_max[1].max(ny);
            }
        }
    }
    let px_w = ((ndc_max[0] - ndc_min[0]) * 0.5 * viewport[0]).max(0.0);
    let px_h = ((ndc_max[1] - ndc_min[1]) * 0.5 * viewport[1]).max(0.0);
    px_w.max(px_h).max(1.0)
}

pub(super) fn material_slot_uv_scale(material: &Material, slot_index: usize) -> f32 {
    let Some(asset) = material.source.as_deref() else {
        return 1.0;
    };
    let d = asset.descriptor();
    let binding = if d.shading_model == nara_asset::model::ShadingModel3d::MToon {
        nara_render_data_3d::surface_packing::mtoon_texture_slots(d)
            .get(slot_index)
            .copied()
            .flatten()
    } else {
        d.texture_slots().get(slot_index).and_then(|&(_, map)| map)
    };
    binding.map_or(1.0, |b| {
        let max_s = b
            .uv_transform
            .scale
            .x
            .abs()
            .max(b.uv_transform.scale.y.abs());
        if max_s.is_finite() && max_s > 1.0 {
            max_s
        } else {
            1.0
        }
    })
}

pub(super) fn dense_instance_bounds(
    bounds: &crate::gpu::gpu_driven::InstanceBounds,
    cull: &RelativeViewCull,
    camera_forward: Vec3,
    screen_outline_width: f32,
) -> Option<nara_core::Aabb3d> {
    let aabb = bounds.aabb().and_then(|b| cull.relative(b))?;
    Some(
        crate::gpu::instances::screen_outline_bounds(
            aabb,
            cull.clip,
            camera_forward,
            screen_outline_width,
        )
        .unwrap_or(aabb),
    )
}

fn image_demand(
    image: &nara_asset::image::ImageAsset,
    pinned: bool,
    scale: f32,
    screen_px: f32,
) -> ImageMipDemand {
    let hash = image.content_hash();
    if pinned || image.mip_level_count() <= 1 {
        return ImageMipDemand::pinned(hash);
    }
    let extent = image.extent();
    let pixels = extent.width.max(extent.height) as f32 * scale;
    let lod = (pixels / screen_px).max(1.0).log2();
    let priority = screen_px.clamp(1.0, 65_535.0) as u32;
    ImageMipDemand::from_lod(hash, lod, image.mip_level_count() - 1, priority)
}

pub(super) fn record_draw_mip_demands(
    draw: &Draw,
    dense_bounds: Option<&[crate::gpu::gpu_driven::InstanceBounds]>,
    cull: &RelativeViewCull,
    material: &Material,
    camera_forward: Vec3,
    (viewport, min_distance): ([f32; 2], f32),
    demands: &mut HashMap<ImageContentHash, ImageMipDemand>,
) {
    let fallback_px = viewport[0].max(viewport[1]).max(1.0);
    // A near instance of the high-detail mesh must not pin the atlas of the distant instances.
    let extent = |bounds: Aabb3d| {
        if min_distance > 0. && bounds.center().length() < min_distance {
            0.
        } else {
            projected_screen_extent_px(bounds, cull.clip, viewport)
        }
    };
    let dense_px = dense_bounds
        .into_iter()
        .flatten()
        .map(|bounds| {
            let Some(bounds) = dense_instance_bounds(
                bounds,
                cull,
                camera_forward,
                draw.route.screen_outline_width,
            ) else {
                return fallback_px;
            };
            if cull.frustum.intersects_aabb(bounds) {
                extent(bounds)
            } else {
                0.0
            }
        })
        .fold(0.0, f32::max);
    let screen_px = if dense_bounds.is_some() {
        dense_px
    } else {
        draw.effective_bounds(cull, camera_forward)
            .map_or(fallback_px, extent)
    };
    if screen_px == 0. {
        return;
    }
    let mut request = |image: &nara_asset::image::ImageAsset, pinned, scale: f32| {
        let hash = image.content_hash();
        let demand = image_demand(image, pinned, scale, screen_px);
        demands
            .entry(hash)
            .and_modify(|d| *d = d.merge(demand))
            .or_insert(demand);
    };
    let tier = material.tier();
    for (slot_index, slot) in material.images.slots.iter().enumerate() {
        let Some(image) = slot.image.as_ref() else {
            continue;
        };
        let is_scalar = tier == crate::material::MaterialLayoutTier::FullPbr
            && nara_render_data_3d::surface_packing::SCALAR_MAPS
                .iter()
                .any(|&(s, _)| s == slot_index);
        let pinned = is_scalar || slot.sampler.mipmap_filter == MipmapFilterMode::BaseOnly;
        request(image, pinned, material_slot_uv_scale(material, slot_index));
    }
    if let Some(custom) = material.custom.as_ref() {
        let scale = material
            .source
            .as_ref()
            .and_then(|m| m.descriptor().custom_shader.as_deref())
            .and_then(nara_pbr_shader::OctahedralImpostorParameters::from_binding)
            .map_or(1., |layout| (layout.grid_size as f32).recip());
        for entry in custom.resource_layout().bindings() {
            let Some(resource) = custom.resource(entry.binding) else {
                continue;
            };
            let mut push_custom = |image: &nara_asset::image::ImageAsset| {
                request(image, custom_base_only(custom, entry.binding), scale)
            };
            match resource {
                crate::material::CustomResource::Texture { source, resident } => {
                    if let nara_asset::TextureRef::Image(slot) = source
                        && let Some(image) = slot
                            .inline_asset()
                            .map(std::sync::Arc::as_ref)
                            .or(resident.as_ref())
                    {
                        push_custom(image);
                    }
                }
                crate::material::CustomResource::ImageArray(layers) => {
                    for layer in layers.iter() {
                        push_custom(layer);
                    }
                }
                crate::material::CustomResource::Storage { .. }
                | crate::material::CustomResource::Sampler(_) => {}
            }
        }
    }
}
pub(super) fn custom_base_only(custom: &ShaderMaterial3d, binding: u32) -> bool {
    if let Some(sampler_binding) = custom
        .resource_layout()
        .sampler_binding_for_texture(binding)
    {
        return matches!(
            custom.resource(sampler_binding),
            Some(crate::material::CustomResource::Sampler(s))
                if s.mipmap_filter == MipmapFilterMode::BaseOnly
        );
    }
    // Conservative fallback for mixed layouts (e.g. Texture2dArray or ambiguous sampler counts):
    // pin if any bound custom sampler requests BaseOnly so residency never drops mip 0.
    custom.resource_layout().bindings().iter().any(|entry| {
        matches!(
            custom.resource(entry.binding),
            Some(crate::material::CustomResource::Sampler(s))
                if s.mipmap_filter == MipmapFilterMode::BaseOnly
        )
    })
}

#[cfg(all(test, feature = "shader-reflect"))]
#[path = "../../../tests/unit/gpu/batch/mip_demand.rs"]
mod tests;
