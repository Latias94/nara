use nara_core::{Color, UVec3, Vec3};
use nara_gi_3d::prelude::*;
use nara_render_3d::AmbientLight;
use nara_render_core::gpu::{
    GpuContext, GpuDeviceRequirements,
    ray_tracing::{
        ActiveRtScene, BlasGeometryDesc, BlasPool, RtGeometryMeta, RtSceneInstance, TlasBuilder,
    },
};
use wgpu::util::DeviceExt;

use super::{
    screen_space::neutral,
    support::{Frame, RenderTest, cuboid, looking_at, vulkan},
};

// An offset room catches accidentally tracing in raster-relative coordinates.
const EYE: Vec3 = Vec3::new(24., 1.5, 3.);
const WALL: [[f32; 3]; 4] = [
    [20., 0., 4.5],
    [20., 7., 4.5],
    [28., 7., 4.5],
    [28., 0., 4.5],
];

fn wall(gpu: &GpuContext) -> ActiveRtScene {
    let buffer = |label, contents: &[u8]| {
        gpu.device()
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents,
                usage: wgpu::BufferUsages::BLAS_INPUT,
            })
    };
    let indices = [0u32, 1, 2, 0, 2, 3];
    let mut pool = BlasPool::default();
    let blas_id = pool
        .insert_standalone(
            gpu,
            1,
            BlasGeometryDesc::new(4, &indices, BlasGeometryDesc::OPAQUE).unwrap(),
            &buffer("nara_ddgi_wall_vertices", bytemuck::cast_slice(&WALL)),
            &buffer("nara_ddgi_wall_indices", bytemuck::cast_slice(&indices)),
        )
        .unwrap();
    let mut encoder = gpu
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nara_ddgi_wall_build"),
        });
    let snapshot = TlasBuilder::default()
        .build(
            gpu,
            &mut encoder,
            &mut pool,
            &[RtSceneInstance {
                blas_id,
                transform: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
                mask: 255,
                flags: 0,
                meta: RtGeometryMeta {
                    normal_flags: [0., 0., -1., 0.],
                    emissive_metallic: [24., 0., 0., 0.],
                    geometry_refs: [0, 0, 0, 2],
                    ..Default::default()
                },
            }],
        )
        .unwrap();
    gpu.queue().submit([encoder.finish()]);
    ActiveRtScene(snapshot)
}

fn floor(gpu: GpuContext) -> RenderTest {
    let mut scene = RenderTest::with_gpu(gpu, install_gi_3d);
    scene.pose = looking_at(EYE, Vec3::new(24., 0., 0.));
    for corner in WALL {
        assert!((Vec3::from_array(corner) - EYE).dot(scene.pose.z_axis.truncate()) > 0.);
    }
    scene.world.init_resource::<DdgiRuntimeStatus>();
    scene.world.entity_mut(scene.camera).insert(DdgiVolume3d {
        near: DdgiCascade3d {
            spacing: 2.,
            counts: UVec3::new(7, 5, 7),
        },
        far: DdgiCascade3d {
            spacing: 3.,
            counts: UVec3::new(7, 5, 7),
        },
        intensity: 1.5,
        ..Default::default()
    });
    scene.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.005,
    });
    cuboid(
        &mut scene.world,
        Vec3::new(24., -0.1, 0.),
        Vec3::new(8., 0.2, 6.),
        neutral(),
    );
    scene
}

fn floor_rgb(frame: &Frame) -> Vec3 {
    let mut total = Vec3::ZERO;
    for x in -3..=3 {
        for z in 0..4 {
            let [r, g, b, _] = frame.at(Vec3::new(
                24. + x as f32 * 0.12,
                0.002,
                0.45 + z as f32 * 0.12,
            ));
            total += Vec3::new(r.into(), g.into(), b.into());
        }
    }
    total / 28.
}

fn fallback(scene: &mut RenderTest) -> Frame {
    let frame = scene.draw();
    assert!(matches!(
        scene.world.resource::<DdgiRuntimeStatus>().backend(),
        Some(DdgiTracingBackend::ScreenAndProxyFallback { .. })
    ));
    frame
}

#[test]
#[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
fn ddgi_hardware_rt_captures_offscreen_emissive_wall_behind_camera() {
    let default_gpu = vulkan();
    assert!(!default_gpu.supports_inline_ray_query());
    let mut portable = floor(default_gpu);
    fallback(&mut portable);
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements::default().with_experimental_ray_query(true),
    )
    .unwrap();
    if !gpu.supports_inline_ray_query() {
        eprintln!(
            "Skipping RT wall on {:?}",
            gpu.ray_tracing_device_capabilities()
        );
        return;
    }
    let mut scene = floor(gpu.clone());
    let dark = fallback(&mut scene);
    // No raster mesh or proxy for this wall. Only the TLAS knows it exists.
    let active = wall(&gpu);
    portable.world.insert_resource(active.clone());
    fallback(&mut portable);
    scene.world.insert_resource(active);
    let lit = scene.draw();
    assert!(scene.gi_status().diffuse_probes_active);
    assert_eq!(
        scene.world.resource::<DdgiRuntimeStatus>().backend(),
        Some(DdgiTracingBackend::HardwareRayQuery {
            instance_count: 1,
            blas_count: 1
        })
    );
    dark.save_side_by_side(&lit, "ddgi_rt_offscreen_wall");
    let control = floor_rgb(&dark);
    let red = floor_rgb(&lit);
    eprintln!("Offscreen DDGI floor RGB {control:?} -> {red:?}");
    assert!(
        red.x > control.x + 50. && red.x > 2. * red.y.max(red.z),
        "control={control:?}, lit={red:?}"
    );
    scene.world.remove_resource::<ActiveRtScene>();
    let removed = floor_rgb(&fallback(&mut scene));
    assert!(removed.x < red.x - 40., "stale RT history {removed:?}");
}
