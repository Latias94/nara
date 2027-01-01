use crate::{Shader3dAsset, Shader3dAssetError};
use nara_asset_formats::model::CustomShaderParamValue3d;
use nara_core::Vec4;

pub const IMPOSTOR_OCTAHEDRAL_SHADER_SOURCE: &str =
    include_str!("../shaders/pbr/impostor_octahedral.3d.wesl");

/// Cell dimensions include the inset gutter on both sides.
#[derive(Clone, Copy, Debug)]
pub struct OctahedralImpostorParameters {
    pub grid_size: u32,
    pub cell_size: u32,
    pub gutter_px: u32,
    pub full_sphere: bool,
}
impl OctahedralImpostorParameters {
    /// Recover the authored grid without interpreting uniform-buffer padding.
    pub fn from_binding(
        binding: &nara_asset_formats::model::CustomShaderBinding3d,
    ) -> Option<Self> {
        let CustomShaderParamValue3d::Vec4([grid, cell, gutter, full]) =
            *binding.parameters.get("impostor_layout")?
        else {
            return None;
        };
        if [grid, cell, gutter, full]
            .into_iter()
            .any(|v| !v.is_finite() || v < 0. || v.fract() != 0.)
            || !(2.0..=64.0).contains(&grid)
            || !(1.0..=1024.0).contains(&cell)
            || !(cell as u32).is_power_of_two()
            || grid * cell > 4096.
            || gutter * 2. >= cell
            || full > 1.
        {
            return None;
        }
        Some(Self {
            grid_size: grid as u32,
            cell_size: cell as u32,
            gutter_px: gutter as u32,
            full_sphere: full == 1.,
        })
    }

    pub fn parameters(self) -> std::collections::BTreeMap<String, CustomShaderParamValue3d> {
        self.parameters_with_foliage([Vec4::ONE; 4], [Vec4::ONE; 4], Vec4::ZERO)
    }

    /// Fragment-only seasonal linear tints, densities and snow weights.
    pub fn parameters_with_foliage(
        self,
        leaves: [Vec4; 4],
        blossoms: [Vec4; 4],
        snow: Vec4,
    ) -> std::collections::BTreeMap<String, CustomShaderParamValue3d> {
        let layout = Vec4::new(
            self.grid_size as f32,
            self.cell_size as f32,
            self.gutter_px as f32,
            f32::from(self.full_sphere),
        );
        [
            ("impostor_layout", layout),
            ("leaf_spring", leaves[0]),
            ("leaf_summer", leaves[1]),
            ("leaf_autumn", leaves[2]),
            ("leaf_winter", leaves[3]),
            ("blossom_spring", blossoms[0]),
            ("blossom_summer", blossoms[1]),
            ("blossom_autumn", blossoms[2]),
            ("blossom_winter", blossoms[3]),
            ("snow", snow),
        ]
        .map(|(name, value)| {
            (
                name.to_owned(),
                CustomShaderParamValue3d::Vec4(value.to_array()),
            )
        })
        .into()
    }
}

/// Cooked with the stock bases so shipping profiles need no runtime reflection.
pub fn builtin_octahedral_impostor_material() -> Result<Shader3dAsset, Shader3dAssetError> {
    Shader3dAsset::from_cooked(include_bytes!("impostor.nm3s"))
}

#[cfg(all(test, feature = "shader-reflect"))]
#[test]
fn builtin_impostor_matches_cook_and_core_budget() {
    let shader = crate::compile_material_3d(
        IMPOSTOR_OCTAHEDRAL_SHADER_SOURCE,
        None,
        crate::Material3dOptions {
            tier: crate::MaterialLayoutTier::LeanPbr,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(shader.previous_parameters_binding(), None);
    assert!(shader.view_resources().wind_field);
    assert!(shader.hooks().shadow_receiver_offset);
    assert!(shader.hooks().direct_light_custom);
    assert!(shader.hooks().shadow_coverage);
    assert!(!shader.view_resources().cloud_slot_occupied);
    for cloud in [false, true] {
        crate::binding_budget::assert_webgpu_core("octahedral", &shader.gpu_source(cloud), true);
    }
    let bytes = Shader3dAsset::from_compiled(shader)
        .encode_cooked()
        .unwrap();
    assert_eq!(bytes, include_bytes!("impostor.nm3s"));
    builtin_octahedral_impostor_material().unwrap();
}

#[cfg(test)]
#[test]
fn cooked_impostor_motion_needs_no_parameter_replay() {
    let asset = builtin_octahedral_impostor_material().unwrap();
    let shader = asset.compiled();
    assert_eq!(shader.previous_parameters_binding(), None);
    assert!(shader.hooks().vertex_displace);
    for cloud in [false, true] {
        let source = shader.gpu_source(cloud);
        assert!(source.contains("fn vertex_displace("));
        assert!(source.contains("fn blended_color("));
    }
}
