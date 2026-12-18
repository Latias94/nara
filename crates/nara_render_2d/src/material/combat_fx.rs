//! Stock straight-alpha sprite effects. Insert the returned [`Material2dBinding`] on the
//! sprite entity. Rebinding with new parameters reuses the same immutable shader generation.
//! All colors are linear. Use full-texture UVs for effects that sample neighboring texels.

use std::{collections::BTreeMap, sync::OnceLock};

use nara_core::{Color, Vec2};

use super::{
    AlphaMode, BlendMode, Material2dBinding, Material2dDeclaration, Material2dGeneration,
    MaterialParameters, SpriteMaterialAssetError, shader::decode_with_interface,
};

fn bind<T: MaterialParameters>(
    cache: &'static OnceLock<Material2dGeneration>,
    id: &str,
    product: &[u8],
    interface: &[u8; 32],
    parameters: &T,
) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    let generation = if let Some(generation) = cache.get() {
        generation
    } else {
        let declaration = Material2dDeclaration::from_parameters::<T>(
            id,
            1,
            AlphaMode::Blend(BlendMode::Straight),
            Vec::new(),
        )?;
        let shader = decode_with_interface(&declaration, product, interface)?;
        cache.get_or_init(|| Material2dGeneration::standalone(declaration, shader))
    };
    Ok(generation.bind(parameters, BTreeMap::new())?)
}

macro_rules! preset {
    ($name:literal, $parameters:expr) => {{
        static GENERATION: OnceLock<Material2dGeneration> = OnceLock::new();
        bind(
            &GENERATION,
            concat!("nara.combat.", $name),
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".ns2s")),
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".blake3")),
            &$parameters,
        )
    }};
}

// Let the material encoder report non-finite values with their semantic field IDs.
fn bounded(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        value
    }
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct FlashWhite {
    pub flash_color: Color,
    pub flash_amount: f32,
}

/// Mixes towards the flash color at a clamped intensity while preserving sprite coverage.
pub fn flash_white(mut params: FlashWhite) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    params.flash_amount = bounded(params.flash_amount, 0.0, 1.0);
    preset!("flash_white", params)
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct Outline {
    pub outline_color: Color,
    /// Horizontal and vertical UV steps. Use reciprocal texture dimensions for one texel.
    pub thickness_uv: Vec2,
}

/// Draws a four-neighbor silhouette inside the sprite quad. Leave transparent padding.
pub fn outline(mut params: Outline) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    params.thickness_uv.x = bounded(params.thickness_uv.x, 0.0, 1.0);
    params.thickness_uv.y = bounded(params.thickness_uv.y, 0.0, 1.0);
    preset!("outline", params)
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct Dissolve {
    pub progress: f32,
    pub edge_width: f32,
    pub edge_color: Color,
}

/// Dissolves from intact to invisible. A zero edge width disables the additive burn band.
pub fn dissolve(mut params: Dissolve) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    params.progress = bounded(params.progress, 0.0, 1.0);
    params.edge_width = bounded(params.edge_width, 0.0, 1.0);
    preset!("dissolve", params)
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct HsvShift {
    /// Hue rotation in turns.
    pub hue_shift: f32,
    pub saturation_scale: f32,
    pub value_scale: f32,
}

/// Rotates the sampled palette before sprite tinting. Both scales are nonnegative.
pub fn hsv_shift(mut params: HsvShift) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    params.hue_shift = params.hue_shift.rem_euclid(1.0);
    params.saturation_scale = bounded(params.saturation_scale, 0.0, f32::MAX);
    params.value_scale = bounded(params.value_scale, 0.0, f32::MAX);
    preset!("hsv_shift", params)
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct UvScroll {
    pub uv_offset: Vec2,
    pub uv_scale: Vec2,
}

/// Tiles the whole texture. Animate the offset in UV units and use negative scales to flip.
pub fn uv_scroll(params: UvScroll) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    preset!("uv_scroll", params)
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct BackBufferDistort {
    /// Signed displacement in UV units.
    pub strength: f32,
    /// Radians per UV unit.
    pub ripple_freq: f32,
    /// Animated angle in radians.
    pub phase: f32,
    pub tint: Color,
}

/// Attach to a [`crate::BackBufferSprite2d`] after a [`crate::BackBufferCopy2d`] in painter order.
/// The copy replaces the sprite texture in group zero and contains premultiplied color.
pub fn back_buffer_distort(
    mut params: BackBufferDistort,
) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    params.strength = bounded(params.strength, -1.0, 1.0);
    preset!("back_buffer_distort", params)
}

#[cfg(test)]
pub(crate) fn samples() -> [Material2dBinding; 6] {
    [
        flash_white(FlashWhite {
            flash_color: Color::WHITE,
            flash_amount: 2.0,
        })
        .unwrap(),
        outline(Outline {
            outline_color: Color::GREEN,
            thickness_uv: Vec2::new(-0.5, 0.25),
        })
        .unwrap(),
        dissolve(Dissolve {
            progress: -1.0,
            edge_width: 0.25,
            edge_color: Color::RED,
        })
        .unwrap(),
        hsv_shift(HsvShift {
            hue_shift: -0.25,
            saturation_scale: 0.5,
            value_scale: -1.0,
        })
        .unwrap(),
        uv_scroll(UvScroll {
            uv_offset: Vec2::new(0.5, 0.25),
            uv_scale: Vec2::new(2.0, -1.0),
        })
        .unwrap(),
        back_buffer_distort(BackBufferDistort {
            strength: 0.125,
            ripple_freq: 16.0,
            phase: 0.5,
            tint: Color::BLUE,
        })
        .unwrap(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_pack_clamped_uniforms_and_share_generations() {
        let expected: [&[f32]; 6] = [
            &[1., 1., 1., 1., 1., 0., 0., 0.],
            &[0., 1., 0., 1., 0., 0.25, 0., 0.],
            &[0., 0.25, 0., 0., 1., 0., 0., 1.],
            &[0.75, 0.5, 0.],
            &[0.5, 0.25, 2., -1.],
            &[0.125, 16., 0.5, 0., 0., 0., 1., 1.],
        ];
        for ((binding, other), fields) in samples().into_iter().zip(samples()).zip(expected) {
            assert_eq!(binding.generation(), other.generation());
            assert!(binding.textures().is_empty());
            let bytes: Vec<_> = fields
                .iter()
                .flat_map(|field| field.to_le_bytes())
                .collect();
            assert_eq!(binding.uniform_bytes(), bytes);
        }
    }

    #[test]
    fn rejects_non_finite_parameters() {
        assert!(
            flash_white(FlashWhite {
                flash_color: Color::WHITE,
                flash_amount: f32::INFINITY,
            })
            .is_err()
        );
        assert!(
            uv_scroll(UvScroll {
                uv_offset: Vec2::splat(f32::NAN),
                uv_scale: Vec2::ONE,
            })
            .is_err()
        );
    }
}
