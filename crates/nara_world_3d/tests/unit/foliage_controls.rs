use super::*;

#[test]
fn only_zero_lighting_bands_disables_quantization() {
    for (lighting_bands, expected) in [(0, 0), (1, 2), (2, 2), (5, 5)] {
        let settings = crate::FoliageSettings3d {
            lighting_bands,
            ..Default::default()
        };
        assert_eq!(BladeControls::from(&settings).lighting_bands, expected);
    }
}

#[test]
fn foliage_controls_match_draw_and_cull_uniforms() {
    let offset = std::mem::offset_of!(FoliageUniform, controls) as u32;
    for source in [FOLIAGE_3D(), FOLIAGE_CULL_3D()] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let uniform = module
            .global_variables
            .iter()
            .map(|(_, global)| global)
            .find(|global| {
                global
                    .binding
                    .is_some_and(|b| b.group == 0 && b.binding == 0)
            })
            .unwrap();
        let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
            panic!("expected foliage uniform");
        };
        assert_eq!(*span as usize, size_of::<FoliageUniform>());
        // The color pass patches this prefix without touching the cached blade grid.
        assert_eq!(members[0].offset, 0);
        assert_eq!(members[1].offset as usize, size_of::<ViewUniform>());
        assert_eq!(
            std::mem::offset_of!(FoliageUniform, grid_axes),
            size_of::<ViewUniform>()
        );
        let tail = &members[members.len() - 11..];
        assert!(
            tail.iter()
                .map(|field| field.offset - offset)
                .eq([0, 4, 8, 12, 16, 32, 96, 160, 176, 272, 288])
        );
    }
}

#[test]
fn pixel_card_preset_packs_motion_and_lighting_beside_interactor_count() {
    let mut uniform = FoliageUniform::zeroed();
    let mut settings = crate::FoliageSettings3d::pixel_card_preset();
    uniform.controls = BladeControls::from(&settings);
    uniform.set_interactor_count(7);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(uniform.controls),
        [7, 1, 3, 6.0_f32.to_bits()]
    );
    settings.sway_quantize_steps = f32::INFINITY;
    assert_eq!(BladeControls::from(&settings).sway_quantize_steps, 0.0);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(BladeControls::from(&crate::FoliageSettings3d::default())),
        [0; 4]
    );
}
