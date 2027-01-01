use nara_core::{Affine3A, Vec4};
use nara_scene::spatial::Frustum;

use nara_render_3d::{
    DirectionalLight, Material3dOptions, MaterialInstanceData3d, MaterialLayoutTier,
    NotShadowCaster, ShaderMaterial3d, ShadowConfig3d,
};

use super::*;
use crate::common::capture_pixels;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_hooks_align_depth_shadow_outline_and_msaa_coverage() {
    check_mask_coverage(MaterialLayoutTier::UnlitCustom);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shadow_coverage_matches_surface_override_in_lean_pbr() {
    check_mask_coverage(MaterialLayoutTier::LeanPbr);
}

fn check_mask_coverage(tier: MaterialLayoutTier) {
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
        Transform {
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

    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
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
        .inline_asset()
        .unwrap()
        .bounds()
        .transformed(Affine3A::from_translation(original_center))
        .unwrap();
    let frustum =
        Frustum::from_clip_matrix(view.mapping_3d().unwrap().world_to_clip_matrix()).unwrap();
    assert!(!frustum.intersects_aabb(original_bounds));
    let material = |source: &str, vertex_bounds_padding| {
        let mut material = ShaderMaterial3d::from_wgsl_with_options(
            source,
            Material3dOptions {
                tier,
                vertex_bounds_padding,
                ..Default::default()
            },
        )
        .unwrap();
        material
            .set_storage_bytes(bytemuck::cast_slice(&[0.0f32, 0.0, 0.0, 0.5]).to_vec())
            .unwrap();
        material
    };
    let padded = material(COVERAGE_HOOKS, 2.0);
    let unpadded = material(COVERAGE_HOOKS, 0.0);
    let fast = material(&format!("{COVERAGE_HOOKS}{SHADOW_COVERAGE}"), 2.0);
    let casters = [(0.0, 0.0), (1.0, -0.125)].map(|(offset, displacement)| {
        world
            .spawn((
                mesh.clone(),
                Transform::from_translation(original_center + Vec3::X * offset),
                unlit(Color::rgb(0.0, 1.0, 0.0), AlphaMode::Mask { cutoff: 0.875 }),
                MaterialInstanceData3d(Vec4::new(displacement, 2.0, 0.0, 0.0)),
                Outline3d::VISIBLE,
            ))
            .id()
    });
    propagate_scene(&mut world);

    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    assert!(
        renderer
            .passes_mut()
            .remove_post_process(nara_render_3d::SELECTION_OUTLINE_3D_PASS_ID)
            .is_some()
    );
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
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let mut render = |world: &World, packet: &RenderFramePacket, label: &str| {
            let input = RenderInput::capture(world, packet.clone());
            let (output, _) = renderer.render_to_image(world, &input).unwrap();
            let pixels = readback.read(&gpu, &output);
            capture_pixels(label, samples, extent, &pixels);
            renderer.check_errors().unwrap();
            pixels
        };
        for caster in casters {
            world.entity_mut(caster).insert(padded.clone());
        }
        let color = render(&world, &color_packet, "custom-hooks-color");
        let probe = render(&world, &probe_packet, "custom-hooks-depth-outline");
        for caster in casters {
            world.entity_mut(caster).insert(fast.clone());
        }
        let fast_color = render(&world, &color_packet, "custom-hooks-fast-color");
        let fast_probe = render(&world, &probe_packet, "custom-hooks-fast-depth-outline");
        for (i, (expected, actual)) in color.iter().zip(&fast_color).enumerate() {
            assert_eq!(actual, expected, "{samples:?} lit shadow pixel {i}");
            assert_eq!(
                fast_probe[i], probe[i],
                "{samples:?} depth/outline pixel {i}"
            );
        }
        for caster in casters {
            world.entity_mut(caster).insert(NotShadowCaster);
        }
        let no_shadow = render(&world, &color_packet, "custom-hooks-no-shadow");
        for caster in casters {
            world
                .entity_mut(caster)
                .remove::<NotShadowCaster>()
                .insert(unpadded.clone());
        }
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
            (95, false),
            (99, true),
            (112, true),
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
        for (x, shadowed) in [
            (27, false),
            (48, true),
            (68, true),
            (88, false),
            (112, true),
        ] {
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

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(input.instance_custom.xyz * input.wind_direction_speed.z * 0.25,
        input.world_normal, input.world_tangent);
}

fn mask_alpha(uv: vec2f) -> f32 {
    var alpha = 0.25;
    if uv.x >= 0.625 {
        alpha = 0.75;
    } else if uv.x >= 0.375 {
        alpha = 0.5;
    }
    return alpha;
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let alpha = mask_alpha(input.uv0);
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, material_storage[0].w);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return vec3f(0.0, 0.0, 1.0);
}
";

const SHADOW_COVERAGE: &str = r"
fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    // The full hook overrides the cutoff. Encode that same decision against the stock cutoff.
    return select(0.0, input.alpha_cutoff, mask_alpha(input.uv0) >= material_storage[0].w);
}
";

#[test]
#[ignore = "requires a native WGPU adapter"]
fn local_shadow_displacement_uses_the_same_wind_and_instance_inputs() {
    check_local_shadow(false);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hook_v2_local_shadow_uses_light_relative_to_the_undisplaced_instance() {
    check_local_shadow(true);
}

fn check_local_shadow(masked: bool) {
    use nara_render_3d::PointLight;
    use nara_scene::WorldWind3d;

    let gpu = request_gpu();
    let image = image_target(128, 128).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    world.spawn(WorldWind3d {
        direction: Vec2::X,
        speed: 4.0,
        ..Default::default()
    });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        ..Default::default()
    });
    world.spawn((
        PointLight {
            intensity: 40.0,
            range: 10.0,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(0.0, 0.7, -1.0)),
    ));
    let receiver = spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 5.0,
        StandardMaterial::default(),
    );
    world.entity_mut(receiver).insert(NotShadowCaster);
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let displacement = r"
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let offset = input.instance_custom.xyz * input.wind_direction_speed.z * 0.25;
    return VertexDisplacement(offset, input.world_normal, input.world_tangent);
}";
    let coverage = r"
fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    // Orthographic camera, point light at (0, 0.7, -1), and a 2x local X scale.
    let expected_light = select(vec3f(0.0, 0.35, 2.0), vec3f(0.25, 0.6, 2.0), input.instance_custom.x > 0.0);
    let expected = select(vec3f(0.0, 0.0, 1.0), normalize(expected_light), input.is_shadow_pass);
    return select(0.0, 1.0, distance(input.local_view_direction, expected) < 0.0001);
}";
    let source = if masked {
        format!("{displacement}{coverage}")
    } else {
        displacement.to_owned()
    };
    let shader = ShaderMaterial3d::from_wgsl_with_options(
        &source,
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            vertex_bounds_padding: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    let center = Vec3::new(-0.5, 0.1, -3.0);
    let offset = Vec3::new(0.5, 0.25, 0.0);
    let transform = |translation| Transform {
        translation,
        scale: Vec3::new(if masked { 2.0 } else { 1.0 }, 1.0, 1.0),
        ..Default::default()
    };
    let alpha = if masked {
        AlphaMode::Mask { cutoff: 0.5 }
    } else {
        AlphaMode::Opaque
    };
    let caster = world
        .spawn((
            quad(Vec2::splat(0.20)),
            transform(center),
            unlit(Color::rgb(0.0, 1.0, 0.0), alpha),
            MaterialInstanceData3d(offset.extend(0.0)),
            shader,
        ))
        .id();
    propagate_scene(&mut world);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut render = |world: &World| {
        let input = RenderInput::capture(world, packet.clone());
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        renderer.check_errors().unwrap();
        readback.read(&gpu, &output)
    };
    let displaced = render(&world);
    world
        .entity_mut(caster)
        .remove::<MaterialInstanceData3d>()
        .insert(transform(center + offset));
    propagate_scene(&mut world);
    let translated = render(&world);
    world.entity_mut(caster).insert(NotShadowCaster);
    let no_shadow = render(&world);
    let mut covered = 0;
    for y in 0..128 {
        for x in 0..128 {
            let at = |pixels: &[[u8; 4]]| raster_pixel(pixels, image.extent(), x, y);
            let actual = at(&displaced);
            let expected = at(&translated);
            let reference = at(&no_shadow);
            if reference[0] > actual[0].saturating_add(24) {
                covered += 1;
                assert!(
                    actual[0].abs_diff(expected[0]) <= 2,
                    "local shadow mismatch at ({x}, {y}): {actual:?} vs {expected:?}"
                );
            }
            assert!(
                actual[0].abs_diff(expected[0]) <= 3,
                "displaced coverage mismatch at ({x}, {y}): {actual:?} vs {expected:?}"
            );
        }
    }
    assert!(
        covered > 20,
        "expected visible local-light shadow, found {covered} pixels"
    );
}
