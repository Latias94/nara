use super::*;

#[test]
fn descriptor_interleaved_grouped_and_shared_sampler_pinning() {
    use nara_asset::{
        AssetProductRef, Assets, allocate_anonymous_handle,
        model::{CustomShaderBinding3d, CustomShaderTexture3d},
    };
    for (texture, sampler, second) in [(6, 5, 7), (5, 6, 7), (5, 6, 6)] {
        let extra = if second == sampler {
            String::new()
        } else {
            format!("@group(3) @binding({second}) var other: sampler;")
        };
        let second_name = if second == sampler {
            "shared_sampler"
        } else {
            "other"
        };
        let source = format!(
            r#"
            @group(3) @binding(4) var tex_a: texture_2d<f32>;
            @group(3) @binding({texture}) var tex_b: texture_2d<f32>;
            @group(3) @binding({sampler}) var shared_sampler: sampler;
            {extra}
            fn lighting_custom(input: LightingCustomInput) -> vec3f {{
                return input.shaded_color * textureSampleLevel(tex_a, shared_sampler, vec2f(0.5), 0.).rgb
                    * textureSampleLevel(tex_b, {second_name}, vec2f(0.5), 0.).rgb;
            }}"#
        );
        let compiled = ShaderMaterial3d::from_wgsl(&source).unwrap();
        let mut assets = Assets::default();
        let handle = allocate_anonymous_handle().unwrap();
        assets.insert(
            handle,
            crate::Shader3dAsset::from_compiled(compiled.shader().clone()),
        );
        let product = AssetProductRef::from_bytes([1; 32]).unwrap();
        let mut binding = CustomShaderBinding3d {
            shader: product,
            interface_digest: None,
            parameters: Default::default(),
            textures: [texture - 4, 0]
                .into_iter()
                .map(|slot| CustomShaderTexture3d {
                    slot,
                    texture: AssetProductRef::from_bytes([slot as u8 + 2; 32])
                        .unwrap()
                        .into(),
                    sampler: nara_asset::image::SamplerDescriptor {
                        mipmap_filter: MipmapFilterMode::BaseOnly,
                        ..Default::default()
                    },
                })
                .collect(),
        };
        let bound = ShaderMaterial3d::from_descriptor_binding(handle, &assets, &binding).unwrap();
        assert!(custom_base_only(&bound, 4) && custom_base_only(&bound, texture));
        binding.textures[0].sampler = nara_asset::image::SamplerDescriptor::LINEAR_CLAMP;
        binding.textures[0].sampler.mipmap_filter = MipmapFilterMode::Linear;
        let changed = ShaderMaterial3d::from_descriptor_binding(handle, &assets, &binding);
        if second == sampler {
            assert!(changed.is_err());
        } else {
            let changed = changed.unwrap();
            assert!(custom_base_only(&changed, 4));
            assert!(!custom_base_only(&changed, texture));
        }
    }
}

#[test]
fn atlas_derivatives_use_one_frame_and_stop_at_the_last_baked_mip() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    let bytes = (0..=4).map(|mip| 4 * (128 >> mip) * (128 >> mip)).sum();
    let atlas = ImageAsset::with_mips(
        ImageExtent::new(128, 128),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        5,
        vec![0; bytes],
    )
    .unwrap();
    let cell = 1. / 8.;
    assert_eq!(image_demand(&atlas, false, cell, 8.).desired_mip(), 1);
    assert_eq!(image_demand(&atlas, false, 1., 8.).desired_mip(), 4);
    assert_eq!(image_demand(&atlas, false, cell, 0.25).desired_mip(), 4);
    assert_eq!(image_demand(&atlas, false, cell, 16.).desired_mip(), 0);
}
