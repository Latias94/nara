use std::fmt::Write as _;

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{
        AddressMode, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor,
    },
    model::{TextureBinding3d, TextureUvSet, UvTransform2d},
};
use nara_render_core::gpu::GpuDeviceRequirements;

use nara_render_3d::{
    DirectionalLight, EnvironmentMap, GtaoSettings, Material3dOptions, MaterialLayoutTier,
    NotShadowCaster, ShaderMaterial3d, ShadowConfig3d, SpotLight,
};

use super::*;
use crate::common::capture_pixels;

// Shader binding stem, probed channel, and the linear RGBA8 texel in the stock map.
const STOCK_MAPS: [(&str, usize, [u8; 4]); 10] = [
    ("base", 0, [160, 115, 164, 255]),
    ("metal_rough", 1, [0, 149, 83, 255]),
    ("normal", 0, [143, 122, 249, 255]),
    ("occlusion", 0, [178, 0, 0, 255]),
    ("emissive", 2, [68, 85, 110, 255]),
    ("coat", 0, [204, 0, 0, 255]),
    ("coat_rough", 1, [0, 126, 0, 255]),
    ("coat_normal", 0, [104, 142, 245, 255]),
    ("sheen", 0, [154, 102, 58, 255]),
    ("sheen_rough", 3, [0, 0, 0, 200]),
];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn webgpu_default_limits_fullest_binding_combinations() {
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            contract: nara_render_settings::GpuShaderContract::PortableWebGpu,
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        },
    )
    .unwrap();
    let limits = gpu.device().limits();
    assert_eq!(limits.max_sampled_textures_per_shader_stage, 16);
    assert_eq!(limits.max_samplers_per_shader_stage, 16);
    assert_eq!(limits.max_storage_buffers_per_shader_stage, 8);
    assert_eq!(limits.max_bind_groups, 4);
    assert_eq!(limits.max_uniform_buffers_per_shader_stage, 12);

    let mut world = scene_world();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        local_shadow_budget: 1,
        local_shadow_resolution: 512,
        ..Default::default()
    });
    for (x, green) in [(-1.0, 0.25), (1.0, 0.5)] {
        let background = spawn_quad(
            &mut world,
            Vec2::splat(1.0),
            Vec3::new(x, 0.0, -4.6),
            unlit(Color::rgb(0.0, green, 0.0), AlphaMode::Opaque),
        );
        world.entity_mut(background).insert(NotShadowCaster);
    }
    // This opaque strip occludes the two lights on the custom quad and supplies a
    // depth step for GTAO on the opaque background beneath it.
    spawn_quad(
        &mut world,
        Vec2::new(0.52, 0.10),
        Vec3::new(0.0, -0.82, -3.55),
        unlit(Color::BLACK, AlphaMode::Opaque),
    );
    let surface = world
        .spawn((
            quad(Vec2::new(1.5, 0.75)),
            Transform::from_translation(Vec3::new(-0.5, 0.0, -4.0)),
            NotShadowCaster,
        ))
        .id();
    let rotation = Quat::from_rotation_x(0.65_f32.atan());
    let sun = world
        .spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 2.0,
                shadows_enabled: true,
            },
            Transform {
                rotation,
                ..Default::default()
            },
        ))
        .id();
    let spot = world
        .spawn((
            SpotLight {
                color: Color::rgb(0.0, 0.0, 1.0),
                intensity: 22.0,
                range: 12.0,
                inner_angle: 35_f32.to_radians(),
                outer_angle: 50_f32.to_radians(),
                shadows_enabled: true,
            },
            Transform {
                rotation,
                ..Transform::from_translation(Vec3::new(0.0, -3.1, 0.0))
            },
        ))
        .id();
    let environment = EnvironmentMap::try_equirectangular(2, 1, vec![[0.22, 0.0, 0.3]; 2]).unwrap();
    let ao = GtaoSettings {
        half_resolution: false,
        enabled: true,
        radius: 1.6,
        intensity: 1.0,
    };
    let camera = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d(),
            environment.clone(),
            ao,
        ))
        .id();
    propagate_scene(&mut world);

    let maps = std::array::from_fn(|index| stock_texture(&mut world, index));
    let image = image_target(192, 96);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    for (tier, stock_maps, extra_maps, has_test_layers, spare_samplers) in [
        (MaterialLayoutTier::FullPbr, 10, 0, false, true),
        (MaterialLayoutTier::LeanPbr, 5, 4, true, true),
        (MaterialLayoutTier::UnlitCustom, 1, 13, true, false),
    ] {
        let custom = custom_material(
            tier,
            stock_maps,
            extra_maps,
            has_test_layers,
            spare_samplers,
        );
        world
            .entity_mut(surface)
            .insert((stock_material(tier, maps.clone()), custom));
        for samples in SAMPLE_MODES {
            world
                .get_mut::<Camera>(camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
            let mut render = |world: &World, name: &str| {
                let input = RenderInput::capture(world, packet.clone());
                let (output, _) = renderer.render_to_image(world, &input).unwrap();
                let pixels = readback.read(&gpu, &output);
                capture_pixels(name, samples, extent, &pixels);
                renderer.check_errors().unwrap();
                pixels
            };
            let pixels = render(&world, &format!("material-bindings-{tier:?}"));
            let pixel = |x, y| raster_pixel(&pixels, extent, x, y);

            // The undisplaced quad starts at x=0 and ends at x=144. Storage shifts it
            // right by 24 pixels and supplies a separate term in the blue channel.
            assert_srgb(pixel(16, 21), Vec3::Y * 0.25, 2);
            let blue = (160.0 / 255.0) * 0.5 + 0.125;
            assert_srgb(pixel(48, 21), Vec3::new(48.0 / 255.0, 0.25, blue), 2);
            assert_srgb(pixel(160, 21), Vec3::new(192.0 / 255.0, 0.5, blue), 2);

            let spare_expected = if has_test_layers {
                [96, 48]
            } else {
                [160, 160]
            };
            let custom_values = (0..extra_maps).map(extra_texel).chain(
                spare_samplers
                    .then_some(spare_expected)
                    .into_iter()
                    .flatten(),
            );
            assert_binding_row(pixel, 39, custom_values, "custom images and samplers");
            let stock_values = STOCK_MAPS[..stock_maps]
                .iter()
                .map(|&(_, channel, rgba)| rgba[channel]);
            assert_binding_row(pixel, 57, stock_values, "stock maps");

            if tier == MaterialLayoutTier::FullPbr {
                let in_shadow = pixel(96, 75);
                let at_shadow = |frame: &[[u8; 4]]| raster_pixel(frame, extent, 96, 75);
                world
                    .get_mut::<DirectionalLight>(sun)
                    .unwrap()
                    .shadows_enabled = false;
                let no_csm = at_shadow(&render(&world, "material-bindings-no-csm"));
                world
                    .get_mut::<DirectionalLight>(sun)
                    .unwrap()
                    .shadows_enabled = true;
                world.get_mut::<SpotLight>(spot).unwrap().shadows_enabled = false;
                let no_atlas = at_shadow(&render(&world, "material-bindings-no-local-shadow"));
                world.get_mut::<SpotLight>(spot).unwrap().shadows_enabled = true;
                world.entity_mut(camera).remove::<EnvironmentMap>();
                let no_ibl = at_shadow(&render(&world, "material-bindings-no-ibl"));
                world.entity_mut(camera).insert(environment.clone());
                world.entity_mut(camera).remove::<GtaoSettings>();
                let no_ao = render(&world, "material-bindings-no-gtao");
                world.entity_mut(camera).insert(ao);

                assert!(
                    no_csm[0] > in_shadow[0].saturating_add(12),
                    "CSM {samples:?}: {in_shadow:?} -> {no_csm:?}"
                );
                assert!(
                    no_atlas[2] > in_shadow[2].saturating_add(12),
                    "local shadow {samples:?}: {in_shadow:?} -> {no_atlas:?}"
                );
                assert!(
                    in_shadow[2] > no_ibl[2].saturating_add(12),
                    "IBL {samples:?}: {no_ibl:?} -> {in_shadow:?}"
                );
                let darker = (76..81)
                    .flat_map(|y| (84..108).map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        let control = raster_pixel(&no_ao, extent, x, y);
                        assert_eq!(control[1], 255, "GTAO disabled at ({x}, {y})");
                        pixel(x, y)[1] <= 247
                    })
                    .count();
                assert!(
                    darker >= 16,
                    "GTAO {samples:?}: {darker} contact pixels darkened"
                );
            }
        }
    }
}

fn assert_binding_row(
    pixel: impl Fn(u32, u32) -> [u8; 4],
    y: u32,
    values: impl Iterator<Item = u8>,
    label: &str,
) {
    let values: Vec<_> = values.collect();
    for (index, red) in values.iter().copied().enumerate() {
        // The displaced fixture spans 144 pixels, starting at x=24.
        let x = 24 + (144 * (2 * index + 1) / (2 * values.len())) as u32;
        let actual = pixel(x, y);
        assert!(actual[0] > 0, "{label}, slot {index}: {actual:?}");
        assert_srgb(actual, Vec3::X * (f32::from(red) / 255.0), 3);
    }
}

fn stock_texture(world: &mut World, index: usize) -> TextureBinding3d {
    let image = AssetProductRef::from_bytes([index as u8 + 1; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(image)
        .unwrap();
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(handle, linear_image(STOCK_MAPS[index].2.to_vec()));
    TextureBinding3d {
        texture: image.into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: UvTransform2d::IDENTITY,
    }
}

fn stock_material(tier: MaterialLayoutTier, maps: [TextureBinding3d; 10]) -> StandardMaterial {
    let [
        base,
        metal_rough,
        normal,
        ao,
        emissive,
        coat,
        coat_rough,
        coat_normal,
        sheen,
        sheen_rough,
    ] = maps;
    let lit = tier != MaterialLayoutTier::UnlitCustom;
    let full = tier == MaterialLayoutTier::FullPbr;
    StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            metallic: 0.8,
            roughness: 0.9,
            emissive: nara_core::LinearRgb::new(0.04, 0.08, 0.04),
            clearcoat_factor: 0.65,
            clearcoat_roughness: 0.7,
            sheen_color: nara_core::LinearRgb::splat(0.4),
            sheen_roughness: 0.6,
            base_color_texture: Some(base),
            metallic_roughness_texture: lit.then_some(metal_rough),
            normal_texture: lit.then_some(normal),
            occlusion_texture: lit.then_some(ao),
            emissive_texture: lit.then_some(emissive),
            clearcoat_texture: full.then_some(coat),
            clearcoat_roughness_texture: full.then_some(coat_rough),
            clearcoat_normal_texture: full.then_some(coat_normal),
            sheen_color_texture: full.then_some(sheen),
            sheen_roughness_texture: full.then_some(sheen_rough),
            ..Default::default()
        })
        .unwrap(),
    ))
}

fn linear_image(bytes: Vec<u8>) -> ImageAsset {
    ImageAsset::new(
        ImageExtent::new(bytes.len() as u32 / 4, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        bytes,
    )
    .unwrap()
}

fn two_texels(left: u8, right: u8) -> ImageAsset {
    linear_image(vec![left, 0, 0, 255, right, 0, 0, 255])
}

fn extra_texel(index: usize) -> u8 {
    24 + 12 * index as u8
}

fn custom_material(
    tier: MaterialLayoutTier,
    stock_maps: usize,
    extra_maps: usize,
    has_test_layers: bool,
    spare_samplers: bool,
) -> ShaderMaterial3d {
    let mut shader = String::from(if has_test_layers {
        BINDING_HOOKS
    } else {
        BINDING_HOOKS_NO_LAYERS
    });
    for index in 0..extra_maps {
        let binding = 6 + 2 * index;
        writeln!(
            shader,
            "@group(3) @binding({binding}) var test_image_{index}: texture_2d<f32>;"
        )
        .unwrap();
        writeln!(
            shader,
            "@group(3) @binding({}) var test_sampler_{index}: sampler;",
            binding + 1
        )
        .unwrap();
    }
    let linear = 6 + 2 * extra_maps as u32;
    let repeat = linear + 1;
    if spare_samplers {
        writeln!(
            shader,
            "@group(3) @binding({linear}) var test_linear: sampler;"
        )
        .unwrap();
        writeln!(
            shader,
            "@group(3) @binding({repeat}) var test_repeat: sampler;"
        )
        .unwrap();
    }

    shader.push_str(if has_test_layers {
        BINDING_LIGHTING
    } else {
        BINDING_LIGHTING_NO_LAYERS
    });
    let entries = extra_maps + 2 * usize::from(spare_samplers);
    writeln!(
        shader,
        "    if input.uv0.y < 0.5 {{ let samples = array<f32, {entries}>("
    )
    .unwrap();
    for index in 0..extra_maps {
        writeln!(shader, "textureSampleLevel(test_image_{index}, test_sampler_{index}, vec2f(0.375, 0.5), 0.0).r,").unwrap();
    }
    if spare_samplers {
        if has_test_layers {
            shader.push_str(
                "textureSampleLevel(test_layers, test_linear, vec2f(0.375, 0.5), 0, 0.0).r,\n",
            );
            shader.push_str(
                "textureSampleLevel(test_layers, test_repeat, vec2f(1.375, 0.5), 0, 0.0).r,\n",
            );
        } else {
            shader.push_str(
                "textureSampleLevel(base_image, test_linear, vec2f(0.375, 0.5), 0.0).r,\n",
            );
            shader.push_str(
                "textureSampleLevel(base_image, test_repeat, vec2f(1.375, 0.5), 0.0).r,\n",
            );
        }
    }
    writeln!(
        shader,
        "    ); return vec3f(samples[min(u32(input.uv0.x * {entries}.0), {}u)], 0.0, 0.0); }}",
        entries - 1
    )
    .unwrap();
    if tier == MaterialLayoutTier::FullPbr {
        // The custom quad is the only surface in this fixture with a coat texture.
        shader.push_str(
            "var stock_index = 0u;
             for (var i = 0u; i < arrayLength(&surfaces); i++) {
                 if surfaces[i].layer_sources[0].mip_count != 0u { stock_index = i; break; }
             }",
        );
    }
    writeln!(
        shader,
        "    if input.uv0.y < 0.75 {{ let samples = array<f32, {stock_maps}>("
    )
    .unwrap();
    for &(name, channel, _) in &STOCK_MAPS[..stock_maps] {
        let component = ["r", "g", "b", "a"][channel];
        match name {
            "coat" | "coat_rough" | "sheen_rough" => {
                let layer = ["coat", "coat_rough", "sheen_rough"]
                    .iter()
                    .position(|&slot| slot == name)
                    .unwrap();
                writeln!(
                    shader,
                    "scalar_lod(surfaces[stock_index].layer_sources[{layer}], input.uv0, 0.0),"
                )
                .unwrap();
            }
            _ => writeln!(
                shader,
                "textureSampleLevel({name}_image, {name}_sampler, input.uv0, 0.0).{component},"
            )
            .unwrap(),
        }
    }
    writeln!(
        shader,
        "    ); return vec3f(samples[min(u32(input.uv0.x * {stock_maps}.0), {}u)], 0.0, 0.0); }}",
        stock_maps - 1
    )
    .unwrap();
    if tier == MaterialLayoutTier::UnlitCustom {
        shader.push_str("return input.shaded_color;\n}");
    } else {
        // Scene-color draws sit after opaque and see GTAO at the opaque surface below them.
        shader.push_str("let ao = nara_ambient_occlusion(input);\n");
        shader.push_str("return vec3f(input.shaded_color.r, ao, input.shaded_color.b);\n}");
    }

    let mut material = ShaderMaterial3d::from_wgsl_with_options(
        &shader,
        Material3dOptions {
            tier,
            uses_scene_color: true,
            vertex_bounds_padding: 0.5,
        },
    )
    .unwrap();
    material
        .set_uniform_bytes(bytemuck::cast_slice(&[0.5f32, 0.0, 0.0, 0.0]).to_vec())
        .unwrap();
    material
        .set_storage_bytes(bytemuck::cast_slice(&[0.5f32, 0.0, 0.0, 0.125]).to_vec())
        .unwrap();
    if has_test_layers {
        material
            .set_custom_image_array(4, vec![two_texels(48, 240), two_texels(192, 240)])
            .unwrap();
        material
            .set_custom_sampler(5, SamplerDescriptor::NEAREST_CLAMP)
            .unwrap();
    } else {
        material
            .set_custom_sampler(5, SamplerDescriptor::NEAREST_CLAMP)
            .unwrap();
    }
    for index in 0..extra_maps {
        let binding = 6 + 2 * index as u32;
        material
            .set_custom_texture(binding, two_texels(extra_texel(index), 255))
            .unwrap();
        material
            .set_custom_sampler(binding + 1, SamplerDescriptor::NEAREST_CLAMP)
            .unwrap();
    }
    if spare_samplers {
        material
            .set_custom_sampler(linear, SamplerDescriptor::LINEAR_CLAMP)
            .unwrap();
        material
            .set_custom_sampler(
                repeat,
                SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    ..SamplerDescriptor::NEAREST_CLAMP
                },
            )
            .unwrap();
    }
    material.validate_resources().unwrap();
    material
}

const BINDING_HOOKS: &str = r"
struct MaterialParameters { base_scale: vec4f }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
@group(3) @binding(4) var test_layers: texture_2d_array<f32>;
@group(3) @binding(5) var test_layer_sampler: sampler;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(material_storage[0].xyz,
        input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let base = vec4f(input.base_color.r * material_parameters.base_scale.x, input.base_color.gba);
    return SurfaceOverrideOutput(base, input.world_normal, input.metallic, input.roughness,
        input.ao, input.emissive, input.alpha_cutoff);
}
";

const BINDING_HOOKS_NO_LAYERS: &str = r"
struct MaterialParameters { base_scale: vec4f }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
@group(3) @binding(5) var test_layer_sampler: sampler;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(material_storage[0].xyz,
        input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let base = vec4f(input.base_color.r * material_parameters.base_scale.x, input.base_color.gba);
    return SurfaceOverrideOutput(base, input.world_normal, input.metallic, input.roughness,
        input.ao, input.emissive, input.alpha_cutoff);
}
";

const BINDING_LIGHTING_NO_LAYERS: &str = r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    if input.uv0.y < 0.25 {
        let tint_r = select(48.0 / 255.0, 192.0 / 255.0, input.uv0.x >= 0.5);
        let scene = textureSampleLevel(scene_color_image, test_layer_sampler, input.screen_uv, 0.0);
        return vec3f(tint_r, scene.g, input.base_color.r + material_storage[0].w);
    }
";

const BINDING_LIGHTING: &str = r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    if input.uv0.y < 0.25 {
        let layer = select(0, 1, input.uv0.x >= 0.5);
        let tint = textureSampleLevel(test_layers, test_layer_sampler, vec2f(0.375, 0.5), layer, 0.0);
        let scene = textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0);
        return vec3f(tint.r, scene.g, input.base_color.r + material_storage[0].w);
    }
";
