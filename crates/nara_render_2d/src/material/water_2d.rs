#![forbid(unsafe_code)]

use super::{
    Material2dAssetError, Material2dGeneration, MaterialParameters, ShaderMaterial2d,
    combat_fx::{bind, bounded},
};
use nara_core::Color;
use std::sync::OnceLock;

/// Linear colors. Shallow and deep alpha control absorption of the captured scene.
#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
pub struct Water2dParams {
    pub shallow_color: Color,
    pub deep_color: Color,
    pub foam_color: Color,
    pub refraction_strength: f32,
    pub reflection_strength: f32,
    pub caustics_strength: f32,
    pub foam_thickness: f32,
    pub wave_freq: f32,
    pub phase: f32,
    /// Rest line measured down from the viewport top.
    pub surface_screen_y: f32,
    /// Projected depth as a fraction of the viewport height.
    pub screen_height_uv: f32,
}

impl Default for Water2dParams {
    fn default() -> Self {
        Self {
            shallow_color: Color::rgba(0.04, 0.65, 0.68, 0.32),
            deep_color: Color::rgba(0.008, 0.06, 0.21, 0.94),
            foam_color: Color::rgba(0.76, 1.0, 0.97, 0.96),
            refraction_strength: 0.008,
            reflection_strength: 0.42,
            caustics_strength: 0.12,
            foam_thickness: 0.025,
            wave_freq: 38.0,
            phase: 0.0,
            surface_screen_y: 0.5,
            screen_height_uv: 0.5,
        }
    }
}

static GENERATION: OnceLock<Material2dGeneration> = OnceLock::new();

#[cfg(feature = "sprites")]
impl ShaderMaterial2d {
    pub(crate) fn is_water(&self) -> bool {
        GENERATION.get() == Some(self.generation())
    }
}

/// Use with `BackBufferSprite2d` after a `BackBufferCopy2d`. Local V runs from crest to floor.
pub fn water_2d(mut params: Water2dParams) -> Result<ShaderMaterial2d, Material2dAssetError> {
    params.refraction_strength = bounded(params.refraction_strength, -1., 1.);
    params.reflection_strength = bounded(params.reflection_strength, 0., 1.);
    params.caustics_strength = bounded(params.caustics_strength, 0., 1.);
    params.foam_thickness = bounded(params.foam_thickness, 0., 1.);
    params.surface_screen_y = bounded(params.surface_screen_y, 0., 1.);
    params.screen_height_uv = bounded(params.screen_height_uv, 0., 1.);
    bind(
        &GENERATION,
        "nara.water_2d",
        include_bytes!(concat!(env!("OUT_DIR"), "/water_2d.ns2s")),
        include_bytes!(concat!(env!("OUT_DIR"), "/water_2d.blake3")),
        &params,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgpu_core_water_uniform_and_stock_bindings() {
        let params = Water2dParams {
            shallow_color: Color::RED,
            deep_color: Color::BLUE,
            foam_color: Color::WHITE,
            refraction_strength: 0.1,
            reflection_strength: 0.2,
            caustics_strength: 0.3,
            foam_thickness: 0.4,
            wave_freq: 25.,
            phase: 3.,
            surface_screen_y: 0.7,
            screen_height_uv: 0.8,
        };
        let water = water_2d(params).unwrap();
        assert!(water.textures().is_empty());
        let fields: [f32; 20] = [
            1., 0., 0., 1., 0., 0., 1., 1., 1., 1., 1., 1., 0.1, 0.2, 0.3, 0.4, 25., 3., 0.7, 0.8,
        ];
        assert_eq!(
            water.uniform_bytes(),
            fields.map(f32::to_le_bytes).as_flattened()
        );
        assert_eq!(
            water.generation(),
            water_2d(Water2dParams::default()).unwrap().generation()
        );
        assert!(
            water_2d(Water2dParams {
                phase: f32::NAN,
                ..params
            })
            .is_err()
        );
        #[cfg(feature = "shader-reflect")]
        {
            let generation = water.generation();
            let shader = super::super::MaterialShaderArtifact::compile(
                generation.declaration(),
                generation.shader().user_source(),
            )
            .unwrap();
            assert_eq!(
                shader.interface_digest(),
                generation.shader().interface_digest()
            );
            let module = naga::front::wgsl::parse_str(shader.source()).unwrap();
            let mut bindings: Vec<_> = module
                .global_variables
                .iter()
                .filter_map(|(_, v)| v.binding.as_ref().map(|b| (b.group, b.binding)))
                .collect();
            bindings.sort_unstable();
            assert_eq!(bindings, [(0, 0), (0, 1), (1, 0), (2, 0)]);
        }
    }
}
