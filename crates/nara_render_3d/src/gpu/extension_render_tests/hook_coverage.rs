use nara_core::Affine3A;
use nara_scene::spatial::Frustum;

use crate::{
    DirectionalLight, Material3d, Material3dOptions, MaterialLayoutTier, NotShadowCaster,
    ShadowConfig3d, gpu::readback::capture_pixels,
};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_hooks_align_depth_shadow_outline_and_msaa_coverage() {
    let gpu = request_gpu();
    let image = image_target(128, 128);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            intensity: 1.8,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform3d {
            rotation: Quat::from_rotation_x(-0.375_f32.atan()),
            ..Default::default()
        },
    ));
    let receiver = spawn_quad(
        &mut world,
        Vec2::splat(1.05),
        Vec3::NEG_Z * 5.0,
        StandardMaterial::default(),
    );
    world.entity_mut(receiver).insert(NotShadowCaster);

    let camera = world.spawn(Camera3d::default()).id();
    let view = full_view(image, camera, Mat4::IDENTITY);
    let probe_packet = single_target(image, [view]);
    let color_packet = single_target(
        image.with_post_process_mode(PostProcessMode::Disabled),
        [view],
    );
    // The unpadded quad lies below the camera. After lifting by two units it
    // covers x=16..80 and has a top edge halfway through row 23.
    let original_center = Vec3::new(-0.25, -1.625, -3.0);
    let mesh = quad(Vec2::new(0.5, 16.5 / 64.0));
    let original_bounds = mesh
        .0
        .bounds()
        .transformed(Affine3A::from_translation(original_center))
        .unwrap();
    let frustum =
        Frustum::from_clip_matrix(view.mapping_3d().unwrap().world_to_clip_matrix()).unwrap();
    assert!(!frustum.intersects_aabb(original_bounds));
    let [padded, unpadded] = [2.0, 0.0].map(|vertex_bounds_padding| {
        let mut material = Material3d::from_wgsl_with_options(
            COVERAGE_HOOKS,
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding,
                ..Default::default()
            },
        )
        .unwrap();
        material
            .set_storage_bytes(bytemuck::cast_slice(&[0.0f32, 2.0, 0.0, 0.5]).to_vec())
            .unwrap();
        material
    });
    let caster = world
        .spawn((
            mesh,
            Transform3d::from_translation(original_center),
            unlit(
                Color::rgb(0.0, 1.0, 0.0),
                MaterialAlphaMode::Mask { cutoff: 0.875 },
            ),
            Outline3d::VISIBLE,
        ))
        .id();
    propagate_scene(&mut world);

    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.custom_hook_coverage"),
            PostProcessStage::BeforeToneMapping,
            SharedProbe {
                outline_mask: true,
                ..Default::default()
            },
        )
        .unwrap();
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let mut render = |world: &World, packet: &RenderFramePacket, label: &str| {
            let input = RenderInput::capture(world, packet.clone());
            let (output, _) = renderer.render_to_image(world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            capture_pixels(label, samples, extent, &pixels);
            renderer.check_errors().unwrap();
            pixels
        };
        world.entity_mut(caster).insert(padded.clone());
        let color = render(&world, &color_packet, "custom-hooks-color");
        let probe = render(&world, &probe_packet, "custom-hooks-depth-outline");
        world.entity_mut(caster).insert(NotShadowCaster);
        let no_shadow = render(&world, &color_packet, "custom-hooks-no-shadow");
        world
            .entity_mut(caster)
            .remove::<NotShadowCaster>()
            .insert(unpadded.clone());
        // The submission admitting a replacement retains the previous generation's conservative
        // bounds. The next capture must cull using the newly admitted zero padding.
        let _ = render(&world, &color_packet, "custom-hooks-padding-transition");
        let no_padding = render(&world, &color_packet, "custom-hooks-no-padding");
        let color_at = |x, y| raster_pixel(&color, extent, x, y);
        let probe_at = |x, y| raster_pixel(&probe, extent, x, y);
        let unpadded_at = |x, y| raster_pixel(&no_padding, extent, x, y);

        // The hook supplies 0.25, 0.5 and 0.75 against a cutoff of exactly 0.5.
        // Probe interior pixels, the cutout boundary, and the end of the displaced quad.
        for (x, covered) in [
            (27, false),
            (39, false),
            (40, true),
            (48, true),
            (68, true),
            (79, true),
            (80, false),
        ] {
            let background = unpadded_at(x, 40);
            assert!(
                background[0] > 100,
                "{samples:?}: expected receiver at ({x}, 40), got {background:?}"
            );
            let expected = if covered {
                [0, 0, 255, 255]
            } else {
                background
            };
            assert_eq!(color_at(x, 40), expected, "main {samples:?} at ({x}, 40)");
            let (depth, outline) = if covered { (0.625, 1.0) } else { (0.375, 0.0) };
            assert_srgb(probe_at(x, 40), Vec3::new(depth, outline, 0.0), 2);
        }

        // The light projects the displaced caster 0.75 units down onto the receiver.
        // Both camera modes use the same single-sampled cascade coverage.
        for (x, shadowed) in [(27, false), (48, true), (68, true), (93, false)] {
            let reference = raster_pixel(&no_shadow, extent, x, 88);
            let actual = color_at(x, 88);
            assert!(
                reference[0] > 100,
                "unshadowed receiver {samples:?} ({x}, 88): {reference:?}"
            );
            if shadowed {
                assert!(
                    reference[0] > actual[0].saturating_add(64),
                    "shadow {samples:?} ({x}, 88): {reference:?} -> {actual:?}"
                );
            } else {
                assert!(
                    reference[0].abs_diff(actual[0]) <= 2,
                    "shadow leak {samples:?} ({x}, 88): {reference:?} -> {actual:?}"
                );
            }
        }

        let edge = probe_at(48, 23);
        match samples {
            MsaaSamples::Off => assert!(matches!(edge[1], 0 | 255), "1x outline edge: {edge:?}"),
            MsaaSamples::X4 => assert!((1..255).contains(&edge[1]), "4x outline edge: {edge:?}"),
        }
        // Outline resolves coverage and depth resolves the closest covered sample.
        let coverage = srgb_to_linear(edge[1]);
        let depth = if coverage > 0.0 { 0.625 } else { 0.375 };
        assert_srgb(edge, Vec3::new(depth, coverage, 0.0), 2);
        let [r, g, b, _] = unpadded_at(48, 23).map(srgb_to_linear);
        let expected = Vec3::new(r, g, b).lerp(Vec3::Z, coverage);
        assert_srgb(color_at(48, 23), expected, 3);
    }
}

fn srgb_to_linear(channel: u8) -> f32 {
    let srgb = f32::from(channel) / 255.0;
    if srgb <= 0.04045 {
        srgb / 12.92
    } else {
        ((srgb + 0.055) / 1.055).powf(2.4)
    }
}

const COVERAGE_HOOKS: &str = r"
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {
    return VertexDisplaceOutput(input.world_position + material_storage[0].xyz,
        input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    var alpha = 0.25;
    if input.uv0.x >= 0.625 {
        alpha = 0.75;
    } else if input.uv0.x >= 0.375 {
        alpha = 0.5;
    }
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, material_storage[0].w);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return vec3f(0.0, 0.0, 1.0);
}
";

pub(super) const DEPTH_AND_OUTLINE_PROBE: &str = r"
    @group(0) @binding(0) var depth: texture_depth_2d;
    @group(0) @binding(1) var outline: texture_2d<f32>;
    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
        let pixel = vec2i(position.xy);
        return vec4f(textureLoad(depth, pixel, 0), textureLoad(outline, pixel, 0).r, 0.0, 1.0);
    }
";
