use super::Pick2dPolicy;
use nara_asset::image::{ImageAsset, ImageFormat, f16_to_f32};
use nara_asset::{AssetServer, AssetSlot, Assets, TextureRef};
use nara_core::{Affine2, Vec2};
use nara_render_2d::camera::parallax;
use nara_render_2d::sprite::Sprite;
use nara_render_data::ClipMask2d;
use nara_scene::spatial::GlobalTransform;

pub(super) fn finite_xy_affine(global: &GlobalTransform) -> Option<Affine2> {
    let (origin, x, y, _) = global.affine_2d_axes();
    (origin.is_finite() && x.is_finite() && y.is_finite()).then(|| Affine2::from_cols(x, y, origin))
}

pub(super) fn projected_affine(global: &GlobalTransform) -> Option<Affine2> {
    let affine = finite_xy_affine(global)?;
    let basis = affine.matrix2.as_dmat2();
    (basis.determinant() != 0.0).then_some(affine)
}

pub(super) fn placed_affine(
    mut affine: Affine2,
    placement: Option<parallax::ParallaxPlacement>,
) -> Affine2 {
    if let Some(pose) = placement {
        affine.translation = pose.presented;
    }
    affine
}

pub(super) fn sprite_obb_hit(
    sprite: &Sprite,
    affine: Affine2,
    world_position: Vec2,
) -> Option<(Vec2, Vec2)> {
    let half_size = sprite.visible_size().abs() * 0.5;
    if !half_size.is_finite() || half_size.min_element() <= 0.0 {
        return None;
    }
    let relative = (affine.matrix2.as_dmat2().inverse()
        * (world_position.as_dvec2() - affine.translation.as_dvec2()))
    .as_vec2()
        - sprite.local_center();
    (relative.is_finite() && relative.abs().cmple(half_size).all()).then_some((relative, half_size))
}

pub(super) fn sprite_alpha_allows(
    sprite: &Sprite,
    relative: Vec2,
    half_size: Vec2,
    images: Option<&Assets<ImageAsset>>,
    server: Option<&AssetServer>,
    policy: Pick2dPolicy,
) -> bool {
    policy.alpha_threshold.is_none_or(|threshold| {
        sprite_alpha_passes(sprite, relative, half_size, threshold, images, server)
    })
}

fn sprite_alpha_passes(
    sprite: &Sprite,
    relative: Vec2,
    half_size: Vec2,
    threshold: f32,
    images: Option<&Assets<ImageAsset>>,
    server: Option<&AssetServer>,
) -> bool {
    if !threshold.is_finite() || threshold <= 0.0 {
        return true;
    }
    let Some(TextureRef::Image(slot)) = sprite.material.texture.as_ref() else {
        return true;
    };
    let image = match slot {
        AssetSlot::Inline(image) => Some(image.as_ref()),
        AssetSlot::Handle(handle) => images.and_then(|assets| assets.get(*handle)),
        AssetSlot::Product(product) => server
            .and_then(|server| server.get_product_handle::<ImageAsset>(*product))
            .and_then(|handle| images?.get(handle)),
    };
    let Some(image) = image else {
        return true;
    };
    if !image.format().is_uncompressed() {
        return true;
    }
    let logical_extent = image.extent();
    if logical_extent.width == 0 || logical_extent.height == 0 {
        return true;
    }
    let mip = image.resident_base_mip();
    if mip.extent.width == 0 || mip.extent.height == 0 {
        return true;
    }
    let bytes_per_pixel = usize::from(image.format().bytes_per_block() as u8);
    let expected = (mip.extent.width as usize)
        .checked_mul(mip.extent.height as usize)
        .and_then(|count| count.checked_mul(bytes_per_pixel));
    if expected.is_none_or(|len| mip.bytes.len() < len) {
        return true;
    }
    let local = Vec2::new(relative.x, -relative.y) / half_size * sprite.visible_size().signum();
    let uv = sprite
        .texture_uv_at(local, logical_extent)
        .clamp(Vec2::ZERO, Vec2::ONE);
    let [u, v] = uv.to_array();
    let px = ((u * mip.extent.width as f32).floor() as i64)
        .clamp(0, i64::from(mip.extent.width) - 1) as usize;
    let py = ((v * mip.extent.height as f32).floor() as i64)
        .clamp(0, i64::from(mip.extent.height) - 1) as usize;
    let texel = py * mip.extent.width as usize + px;
    let texel_alpha = match image.format() {
        ImageFormat::Rgba8 => f32::from(mip.bytes[texel * 4 + 3]) / 255.0,
        ImageFormat::Rgba16Float => {
            let offset = texel * 8 + 6;
            let value = f16_to_f32(u16::from_le_bytes([
                mip.bytes[offset],
                mip.bytes[offset + 1],
            ]));
            if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
        _ => 1.0,
    };
    let effective_alpha = texel_alpha * sprite.material.tint.a.clamp(0.0, 1.0);
    effective_alpha >= threshold
}

pub(super) fn mask_contains_point(
    clip: ClipMask2d,
    global: &GlobalTransform,
    world_position: Vec2,
    placement: Option<parallax::ParallaxPlacement>,
) -> bool {
    let Some(affine) = finite_xy_affine(global).map(|affine| placed_affine(affine, placement))
    else {
        return false;
    };
    if !affine.is_finite() || !world_position.is_finite() || !clip.size.is_finite() {
        return false;
    }
    let half = clip.size.as_dvec2() * 0.5;
    let basis = affine.matrix2.as_dmat2();
    if basis.determinant() == 0. {
        // A collapsed mask is empty. An intact 3D plane viewed edge-on
        // has no valid XY projection and cannot participate in 2D picking.
        let axes = global.affine().matrix3;
        return axes.x_axis.cross(axes.y_axis) == nara_core::Vec3::ZERO.into() && clip.inverted;
    }
    if half.min_element() <= 0.0 {
        return clip.inverted;
    }
    let local = basis.inverse() * (world_position.as_dvec2() - affine.translation.as_dvec2());
    if !local.is_finite() {
        return false;
    }
    let radius = if clip.corner_radius.is_finite() {
        f64::from(clip.corner_radius).clamp(0.0, half.min_element())
    } else {
        0.0
    };
    let inner = half - Vec2::ONE.as_dvec2() * radius;
    let q = local.abs() - inner;
    let distance = q.max(Vec2::ZERO.as_dvec2()).length() + q.max_element().min(0.0) - radius;
    (distance <= 0.0) != clip.inverted
}
