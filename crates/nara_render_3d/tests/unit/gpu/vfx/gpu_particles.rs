use std::{sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::Color;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{Spatial3dPlugin, SpatialPlugin, Transform3d};

use super::*;
use crate::{
    Camera3d, Gpu3dPass, Mesh3d, MsaaSamples, Projection3d, StandardMaterial,
    gpu::readback::read_image, vfx,
};

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_draw_and_bounce_with_off_and_x4_msaa() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(adapter.backend, wgpu::Backend::Vulkan);
    println!(
        "GPU particle readback on {} ({:?})",
        adapter.name, adapter.backend
    );
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
        vfx::install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(HdrSettings::default());
        let camera = world
            .spawn(Camera3d {
                msaa: samples,
                ..Default::default()
            })
            .id();
        let wall = Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-1.0, -1.0, -2.0),
                    Vec3::new(1.0, -1.0, -2.0),
                    Vec3::new(1.0, 1.0, -2.0),
                    Vec3::new(-1.0, 1.0, -2.0),
                ],
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes::default(),
            )
            .unwrap(),
        );
        let wall_material = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::BLACK,
                shading_model: ShadingModel3d::Unlit,
                ..Default::default()
            })
            .unwrap(),
        );
        world.spawn((Mesh3d(wall), StandardMaterial(wall_material)));
        let settings = GpuParticleEmitter3d {
            max_particles: 16_384,
            spawn_rate: 0.0,
            burst_queue: 1,
            lifetime_range: nara_core::Vec2::splat(3.0),
            initial_velocity: -Vec3::Z * 3.0,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            drag: 0.0,
            start_size: 0.45,
            end_size: 0.45,
            start_color: Color::rgb(1.0, 0.0, 0.0),
            end_color: Color::rgb(1.0, 0.0, 0.0),
            depth_collision: true,
            restitution: 1.0,
            soft_depth: 0.0,
            ..Default::default()
        };
        let bounce = world
            .spawn((settings, Transform3d::from_xyz(-0.5, 0.0, -1.0)))
            .id();
        let through = world
            .spawn((
                GpuParticleEmitter3d {
                    depth_collision: false,
                    start_color: Color::rgb(0.0, 1.0, 0.0),
                    end_color: Color::rgb(0.0, 1.0, 0.0),
                    ..settings
                },
                Transform3d::from_xyz(0.5, 0.0, -1.0),
            ))
            .id();
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .unwrap();
        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: Projection3d::Orthographic {
                viewport_height: 2.0,
                near: 0.1,
                far: 10.0,
            }
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        for frame in 0..9 {
            if frame == 8 {
                let world = app.world_mut().unwrap();
                world.despawn(bounce);
                world.despawn(through);
            }
            app.update_with_delta(Duration::from_millis(80)).unwrap();
            let packet = build_image_render_frame_packet(generation, frame, &views, image)
                .unwrap()
                .unwrap();
            let input = RenderInput::capture(app.world(), packet);
            let (output, report) = renderer.render_to_image(app.world(), &input).unwrap();
            if (3..8).contains(&frame) {
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?} frame {frame}"
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?} frame {frame}"
                );
            }
            if matches!(frame, 0 | 7 | 8) {
                let pixels = read_image(&gpu, &output);
                let bounce_px = pixels[32 * 64 + 16];
                let through_px = pixels[32 * 64 + 48];
                assert_eq!(
                    bounce_px[0] > 200,
                    frame != 8,
                    "bounce {samples:?} frame {frame} px={bounce_px:?} through={through_px:?}"
                );
                assert_eq!(
                    through_px[1] > 200,
                    frame == 0,
                    "through {samples:?} frame {frame} px={through_px:?} bounce={bounce_px:?}"
                );
            }
        }
    }
}
