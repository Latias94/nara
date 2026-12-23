use std::fmt::Write as _;

use nara_asset::{
    TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
};
use nara_core::{UVec3, Vec3};
use nara_gi_3d::{DdgiCascade3d, DdgiVolume3d, SscsSettings, SsilSettings};
use nara_render_3d::{
    Camera, CameraLightingCut3d, CameraShading3d, GtaoSettings, MsaaSamples, ShaderMaterial3d,
};
use nara_scene::WorldWind3d;
use nara_world_3d::{
    FogGridDimensions, VolumetricClouds3d, VolumetricFog3d, install_world_3d_features,
};

use super::{
    screen_space::{contacts, cornell, neutral},
    support::{Frame, RenderTest, cuboid},
};

pub(super) fn volume() -> DdgiVolume3d {
    DdgiVolume3d {
        near: DdgiCascade3d {
            spacing: 1.5,
            counts: UVec3::new(8, 6, 12),
        },
        far: DdgiCascade3d {
            spacing: 3.0,
            counts: UVec3::new(8, 6, 10),
        },
        intensity: 1.8,
        ..Default::default()
    }
}

pub(super) fn sample_floor(frame: &Frame, offset: Vec3) -> f32 {
    floor_points()
        .map(|p| f32::from(frame.at(p + offset)[0]))
        .sum::<f32>()
        / 78.0
}

fn floor_points() -> impl Iterator<Item = Vec3> {
    (-6..=6).flat_map(|x| {
        (0..6).map(move |z| Vec3::new(x as f32 * 0.25, 0.002, -1.65 + z as f32 * 0.18))
    })
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_converges_after_lighting_cut_and_scrolls_across_a_rebase() {
    let mut scene = RenderTest::new(|_| {});
    cornell(&mut scene.world);
    let off = scene.draw();
    scene.world.entity_mut(scene.camera).insert(volume());
    for _ in 0..5 {
        scene.draw();
    }
    scene
        .world
        .entity_mut(scene.camera)
        .insert(CameraLightingCut3d::default());
    let first = scene.draw();
    let mut warm = None;
    for _ in 1..13 {
        warm = Some(scene.draw());
    }
    let warm = warm.unwrap();
    let baseline = sample_floor(&off, Vec3::ZERO);
    let initial = sample_floor(&first, Vec3::ZERO);
    let warmed = sample_floor(&warm, Vec3::ZERO);
    assert!(
        warmed > baseline + 12.0 && warmed > initial + 5.0,
        "off={baseline}, cut={initial}, frame 13={warmed}"
    );
    warm.save("ddgi_warmup_13_frames");
    for _ in 0..8 {
        let steady = scene.draw();
        assert_steady(&steady);
        assert!(
            (sample_floor(&steady, Vec3::ZERO) - warmed).abs() < 8.0,
            "frame 13={warmed}, later={}",
            sample_floor(&steady, Vec3::ZERO)
        );
    }
    let shift = Vec3::new(-24.0, 0.0, 0.0);
    scene.rebase(shift);
    let rebased = scene.draw();
    let rebased_light = sample_floor(&rebased, shift);
    assert!(
        (rebased_light - warmed).abs() < 9.0,
        "rebased={rebased_light}, frame 13={warmed}"
    );
    scene.pose.w_axis += Vec3::X.extend(0.0) * 1.5;
    let scrolled = scene.draw();
    assert!(sample_floor(&scrolled, shift) > baseline + 7.0);
    assert_steady(&scrolled);
    scrolled.save("ddgi_toroidal_scroll");
    eprintln!(
        "DDGI floor red means off={baseline:.2}, reset={initial:.2}, warm={warmed:.2}, rebase={rebased_light:.2}, scroll={:.2}",
        sample_floor(&scrolled, shift)
    );
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_full_wrap_keeps_bounce_coverage_in_both_directions() {
    let mut scene = RenderTest::new(|_| {});
    cornell(&mut scene.world);
    let off = scene.draw();
    let settings = DdgiVolume3d {
        intensity: 3.0,
        ..volume()
    };
    let stride = Vec3::X * settings.far.spacing * settings.far.counts.x as f32;
    scene.world.entity_mut(scene.camera).insert(settings);
    let first = scene.draw();
    let lit_points: Vec<_> = floor_points()
        .filter(|&p| first.at(p)[0] > off.at(p)[0].saturating_add(5))
        .collect();
    assert!(lit_points.len() >= 12, "{} lit samples", lit_points.len());

    // A 24-unit move wraps both cascades without crossing the 32-unit camera cut threshold.
    // Translate the room with the camera to keep the expected lighting at each sample.
    for (delta, shift, label) in [
        (stride, stride, "ddgi_full_wrap_forward"),
        (-stride, Vec3::ZERO, "ddgi_full_wrap_backward"),
    ] {
        scene.translate(delta);
        let frame = scene.draw();
        for &p in &lit_points {
            let expected = first.at(p)[0];
            let actual = frame.at(p + shift)[0];
            assert!(
                actual.abs_diff(expected) <= 3,
                "{label} at {p:?}: {actual} vs {expected}"
            );
        }
        frame.save(label);
    }
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn ddgi_starts_fresh_after_normals_debug_shading() {
    let mut scene = RenderTest::new(|_| {});
    cornell(&mut scene.world);
    scene
        .world
        .entity_mut(scene.camera)
        .insert((volume(), SsilSettings::default()));
    let cold = scene.draw();
    for _ in 0..12 {
        scene.draw();
    }
    let warm = scene.draw();
    assert!(sample_floor(&warm, Vec3::ZERO) > sample_floor(&cold, Vec3::ZERO) + 5.0);
    assert!(scene.gi_status().diffuse_probes_active);

    scene
        .world
        .get_mut::<Camera>(scene.camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::Normals;
    let debug = scene.draw();
    assert!(!debug.passes().contains(&"3d.shared_prepare"));
    assert!(!debug.passes().contains(&"3d.opaque_history"));
    assert!(!scene.gi_status().diffuse_probes_active);
    scene
        .world
        .get_mut::<Camera>(scene.camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::Lit;
    let lit = scene.draw();
    assert!(scene.gi_status().diffuse_probes_active);
    assert_eq!(lit.pixels, cold.pixels);
}

#[test]
#[ignore = "requires a Vulkan WGPU adapter"]
fn webgpu_core_stress_with_gi_froxels_cloud_shadow_wind_and_transmission() {
    let mut scene = RenderTest::new(install_world_3d_features);
    contacts(&mut scene.world);
    scene.world.entity_mut(scene.camera).insert((
        Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                },
            ),

            ..Camera::pbr_3d()
        },
        SsilSettings::default(),
        SscsSettings::default(),
        volume(),
        GtaoSettings {
            half_resolution: false,
            enabled: true,
            radius: 1.1,
            intensity: 0.6,
        },
        VolumetricClouds3d {
            base_altitude: 8.0,
            layer_thickness: 16.0,
            ray_steps: 8,
            light_steps: 2,
            ..Default::default()
        },
    ));
    scene.world.spawn(VolumetricFog3d {
        grid_dimensions: FogGridDimensions([32, 20, 24]),
        ..Default::default()
    });
    scene.world.spawn(WorldWind3d::default());
    let entity = cuboid(
        &mut scene.world,
        Vec3::new(0.2, 0.85, -1.7),
        Vec3::new(1.25, 1.7, 0.6),
        neutral(),
    );
    scene.world.entity_mut(entity).insert(max_material());
    let mut last = scene.draw();
    for _ in 1..13 {
        last = scene.draw();
    }
    let passes = last.passes();
    for name in [
        "3d.csm",
        "3d.shadow_atlas",
        "3d.gtao_blur",
        "3d.shared_prepare",
        "3d.opaque_history",
        "3d.opaque_composite",
        "3d.scene_color_mips",
    ] {
        assert!(passes.contains(&name), "{name} absent from {passes:?}");
    }
    for _ in 0..8 {
        last = scene.draw();
        assert_steady(&last);
    }
    last.save("webgpu_core_stress");
}

fn assert_steady(frame: &Frame) {
    let work = &frame.report.work;
    assert_eq!(work.created_buffer_calls, 0, "{work:?}");
    assert_eq!(work.created_texture_calls, 0, "{work:?}");
}

fn max_material() -> ShaderMaterial3d {
    let mut shader = "
        struct MaterialParameters { tint: vec4f }
        @group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;
        @group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
        @group(3) @binding(4) var color_a: texture_2d<f32>;
        @group(3) @binding(5) var color_b: texture_2d<f32>;
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let wind = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).r;
            return VertexDisplacement(vec3f(wind * 0.01, 0.0, 0.0), input.world_normal, input.world_tangent);
        }
    ".to_owned();
    for index in 0..7 {
        writeln!(
            shader,
            "@group(3) @binding({}) var tint_sampler_{index}: sampler;",
            index + 6
        )
        .unwrap();
    }
    shader.push_str("fn lighting_custom(input: LightingCustomInput) -> vec3f { var tint = material_parameters.tint.rgb + material_storage[0].rgb;\n");
    for index in 0..7 {
        let image = if index % 2 == 0 { "color_a" } else { "color_b" };
        writeln!(
            shader,
            "tint += textureSampleLevel({image}, tint_sampler_{index}, input.uv0, 0.0).rgb * 0.04;"
        )
        .unwrap();
    }
    shader.push_str("return input.shaded_color * tint; }");
    let mut material = ShaderMaterial3d::from_wgsl(&shader).unwrap();
    material
        .set_uniform_bytes(rgba_bytes([0.78, 0.62, 0.43, 1.0]))
        .unwrap();
    material
        .set_storage_bytes(rgba_bytes([0.1, 0.1, 0.1, 0.0]))
        .unwrap();
    for binding in 4..=5 {
        let pixel = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![168, 111, 74, 255],
        )
        .unwrap();
        material
            .set_custom_texture(binding, TextureRef::from(pixel))
            .unwrap();
    }
    for binding in 6..13 {
        material
            .set_custom_sampler(binding, SamplerDescriptor::LINEAR_CLAMP)
            .unwrap();
    }
    material.validate_resources().unwrap();
    material
}

fn rgba_bytes(rgba: [f32; 4]) -> Vec<u8> {
    bytemuck::cast_slice(&rgba).to_vec()
}
