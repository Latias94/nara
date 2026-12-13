use std::fmt::Write as _;

use nara_asset::{
    TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
};
use nara_core::{UVec3, Vec3};
use nara_gi_3d::{DdgiCascade3d, DdgiVolume3d, SscsSettings, SsilSettings};
use nara_render_3d::{Camera3d, CameraLightingCut3d, GtaoSettings, Material3d, MsaaSamples};
use nara_scene::{
    WorldOriginOffset3d, WorldWind3d,
    spatial::{GlobalTransform3d, Transform3d},
};
use nara_world_3d::{
    FogGridDimensions, VolumetricClouds3d, VolumetricFog3d, install_world_3d_features,
};

use super::{
    screen_space::{contacts, cornell, neutral},
    support::{Frame, RenderTest, cuboid},
};

fn volume() -> DdgiVolume3d {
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

fn sample_floor(frame: &Frame, offset: Vec3) -> f32 {
    (-6..=6)
        .flat_map(|x| {
            (0..6).map(move |z| {
                let p = Vec3::new(x as f32 * 0.25, 0.002, -1.65 + z as f32 * 0.18) + offset;
                f32::from(frame.at(p)[0])
            })
        })
        .sum::<f32>()
        / 78.0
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
    let mut transforms = scene
        .world
        .query::<(&mut Transform3d, &mut GlobalTransform3d)>();
    for (mut transform, mut global) in transforms.iter_mut(&mut scene.world) {
        transform.translation += shift;
        *global = GlobalTransform3d::from_transform(*transform);
    }
    scene.world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: (-shift).as_dvec3().to_array(),
        generation: 1,
        last_delta: -shift,
    });
    scene.pose.w_axis += shift.extend(0.0);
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
fn webgpu_core_stress_with_gi_froxels_cloud_shadow_wind_and_transmission() {
    let mut scene = RenderTest::new(install_world_3d_features);
    contacts(&mut scene.world);
    scene.world.entity_mut(scene.camera).insert((
        Camera3d {
            msaa: MsaaSamples::X4,
            ..Default::default()
        },
        SsilSettings::default(),
        SscsSettings::default(),
        volume(),
        GtaoSettings {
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

fn max_material() -> Material3d {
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
    let mut material = Material3d::from_wgsl(&shader).unwrap();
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
