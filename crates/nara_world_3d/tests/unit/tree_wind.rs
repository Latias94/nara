use super::*;
use nara_pbr_shader::{
    Material3dBinding, Material3dBindingKind, Material3dHooks, MaterialLayoutTier,
};

#[test]
fn builtin_tree_wind_shader_loads_with_typed_phenology() {
    let asset = ProceduralTree3d::wind_sway_shader().unwrap();
    assert!(Arc::ptr_eq(
        &asset,
        &ProceduralTree3d::wind_sway_shader().unwrap()
    ));

    let shader = asset.compiled();
    let layout = TreePhenologyParameters::parameter_layout().unwrap();
    assert_eq!(shader.parameter_layout(), Some(&layout));
    assert!(shader.generated_parameters());
    assert_eq!(
        shader.resource_layout().bindings(),
        &[Material3dBinding {
            binding: 0,
            kind: Material3dBindingKind::Uniform {
                min_size: u64::from(layout.byte_size()),
            },
        }],
    );
    assert_eq!(
        shader.hooks(),
        Material3dHooks {
            vertex_displace: true,
            surface_override: true,
            direct_light_custom: true,
            ..Default::default()
        },
    );
    assert_eq!(shader.options().tier, MaterialLayoutTier::LeanPbr);
    assert!(shader.view_resources().wind_field);
    assert_eq!(shader.previous_parameters_binding(), None);
    assert_eq!(shader.options().vertex_bounds_padding, WIND_BOUNDS_PADDING);

    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Pine, 8)).unwrap();
    let material = tree.wind_sway_material().unwrap();
    assert_eq!(material.digest(), shader.digest());
    assert!(
        material
            .read_parameters::<TreePhenologyParameters>()
            .is_ok()
    );
}

#[cfg(feature = "shader-reflect")]
#[test]
fn builtin_tree_wind_shader_matches_dynamic_compilation() {
    let builtin = ProceduralTree3d::wind_sway_shader().unwrap();
    let dynamic = nara_pbr_shader::compile_material_3d(
        include_str!("../../src/trees/seasonal.3d.wesl"),
        Some(&TreePhenologyParameters::parameter_layout().unwrap()),
        nara_pbr_shader::Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: WIND_BOUNDS_PADDING,
            ..Default::default()
        },
    )
    .unwrap();

    let shader = builtin.compiled();
    assert_eq!(shader.digest(), dynamic.digest());
    assert_eq!(shader.view_resources(), dynamic.view_resources());
    assert_eq!(
        shader.previous_parameters_binding(),
        dynamic.previous_parameters_binding()
    );
    for cloud in [false, true] {
        assert_eq!(shader.gpu_source(cloud), dynamic.gpu_source(cloud));
    }
    let dynamic = Shader3dAsset::from_compiled(dynamic);
    assert_eq!(
        builtin.encode_cooked().unwrap(),
        dynamic.encode_cooked().unwrap()
    );
}
