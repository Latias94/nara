use std::{cell::Cell, rc::Rc, sync::Arc};

use nara_asset::model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes};
use nara_core::{Color, Mat4, Quat, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
    ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, RenderInput, RenderPass, RenderPassContext, Renderer,
        WgpuRenderError, post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{EnvironmentMap, Gpu3dPass, Mesh3d, Projection3d, ReflectionProbe3d, StandardMaterial};

use super::super::readback::{read_image, wait_for_submission};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn local_reflection_projects_the_box_and_blends_into_the_camera_environment() {
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    let blue = EnvironmentMap::cubemap(1, std::array::from_fn(|_| vec![[0.0, 0.0, 1.0]])).unwrap();
    let camera = world.spawn(blue.clone()).id();
    let mirror = Mesh3d(Arc::new(
        MeshAsset::new(
            [(-3.9, -1.55), (3.9, -1.55), (3.9, 1.55), (-3.9, 1.55)]
                .map(|(x, y)| Vec3::new(x, y, 0.0))
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                ..Default::default()
            },
        )
        .unwrap(),
    ));
    world.spawn((
        mirror,
        StandardMaterial(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::WHITE,
                metallic: 1.0,
                roughness: 0.045,
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    register_spatial_3d(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut world);
    let extent = Extent2d::new(128, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: Projection3d::Orthographic {
            viewport_height: 4.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 4.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    views.push(view);
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_texture_array_layers: 12,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };
    let at = |point| {
        let pixel = view.world_to_viewport_3d(point).unwrap();
        (pixel.y as u32 * extent.width + pixel.x as u32) as usize
    };
    let baseline = read_image(&gpu, &render(&mut renderer, &world, 1).0);

    let center = Vec3::new(-1.0, 0.0, 0.0);
    let rotation = Quat::from_rotation_z(0.35);
    let environment = EnvironmentMap::cubemap(
        1,
        std::array::from_fn(|face| {
            vec![match face {
                0 => [0.0, 1.0, 0.0],
                4 => [1.0, 0.0, 0.0],
                _ => [0.0; 3],
            }]
        }),
    )
    .unwrap();
    world.spawn((
        ReflectionProbe3d::new(environment, Vec3::new(1.45, 0.65, 0.32)),
        Transform3d {
            translation: center,
            rotation,
            ..Default::default()
        },
    ));
    spatial.run(&mut world);
    let probed = read_image(&gpu, &render(&mut renderer, &world, 2).0);
    let red = probed[at(center)];
    assert!(red[0] > 200 && red[1] < 90 && red[2] < 30, "{red:?}");
    let green = probed[at(center + rotation * Vec3::X * 0.8)];
    assert!(
        green[1] > 185 && green[0] < 130 && green[2] < 30,
        "{green:?}"
    );
    let border = probed[at(center + rotation * Vec3::X * 1.31)];
    assert!(border[1] > 60 && border[2] > 60, "{border:?}");
    let outside = at(center + rotation * Vec3::Y * 0.9);
    let sky = at(Vec3::new(0.0, 1.85, 0.0));
    assert_eq!(probed[outside], baseline[outside]);
    assert_eq!(probed[sky], baseline[sky]);
    assert!(probed[outside][2] > 200 && probed[sky][2] > 200);

    world.entity_mut(camera).remove::<EnvironmentMap>();
    let no_global = read_image(&gpu, &render(&mut renderer, &world, 3).0);
    assert_eq!(no_global[at(center)], red);
    assert_eq!(no_global[outside], [0, 0, 0, 255]);
    for frame in 4..=11 {
        let (image, report) = render(&mut renderer, &world, frame);
        drop(image);
        wait_for_submission(&gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0, "frame {frame}");
        assert_eq!(report.work.created_texture_calls, 0, "frame {frame}");
    }
    let other_center = Vec3::new(1.6, 0.0, 0.0);
    let yellow = EnvironmentMap::equirectangular(2, 1, vec![[1.0, 1.0, 0.0]; 2]).unwrap();
    world.spawn((
        ReflectionProbe3d::new(yellow, Vec3::splat(0.45)),
        Transform3d::from_translation(other_center),
    ));
    world.entity_mut(camera).insert(blue);
    spatial.run(&mut world);
    let capped = read_image(&gpu, &render(&mut renderer, &world, 12).0);
    assert_eq!(capped[at(other_center)], baseline[at(other_center)]);
    assert_eq!(capped[at(center)], red);
    world.entity_mut(camera).remove::<EnvironmentMap>();
    let probe_only = read_image(&gpu, &render(&mut renderer, &world, 13).0);
    let second = probe_only[at(other_center)];
    assert!(
        second[0] > 230 && second[1] > 230 && second[2] < 8,
        "{second:?}"
    );
    assert_eq!(probe_only[at(center)], red);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn full_cube_array_recovers_cache_hits_across_targets_and_rejected_frames() {
    const REJECT: &str = "test rejects the submitted environment replacement";
    struct RejectOnce(Rc<Cell<bool>>);

    impl RenderPass for RejectOnce {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            if self.0.replace(false) {
                return Err(WgpuRenderError::InvalidTarget(REJECT));
            }
            Ok(())
        }
    }

    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_texture_array_layers: 12,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let reject = Rc::new(Cell::new(false));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.reject_environment"),
            RejectOnce(reject.clone()),
        )
        .unwrap();

    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    let [red, green, blue] = [Vec3::X, Vec3::Y, Vec3::Z].map(|color| {
        world
            .spawn(EnvironmentMap::equirectangular(2, 1, vec![color.to_array(); 2]).unwrap())
            .id()
    });
    let extent = Extent2d::new(8, 8).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let images = [(); 2].map(|()| {
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()
    });
    let ids = images.map(|_| RenderViewId::try_acquire().unwrap());
    let mapping = Projection3d::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = |index, cameras: [_; 2]| {
        let mut views = ExtractedViews::default();
        for ((image, camera_entity), id) in images.into_iter().zip(cameras).zip(ids) {
            views.push(ExtractedView {
                id,
                camera_entity,
                target: RenderTarget::Image(image.image()),
                order: 0,
                viewport,
                mapping,
                load: ViewLoadOp::Clear(Color::BLACK),
            });
        }
        let mut builder = RenderFrameBuilder::new(generation, index, &views);
        for image in images {
            builder.add_image(image);
        }
        builder.build().unwrap()
    };
    let pixel = |output: nara_render_core::gpu::RenderFrameOutput| {
        let pixels: Vec<_> = output
            .images
            .iter()
            .map(|(_, image)| read_image(&gpu, image)[0])
            .collect();
        assert_eq!(
            output
                .images
                .iter()
                .map(|(image, _)| *image)
                .collect::<Vec<_>>(),
            images
        );
        pixels
    };
    let red_pixel = [255, 0, 0, 255];
    let green_pixel = [0, 255, 0, 255];
    let blue_pixel = [0, 0, 255, 255];
    let original = frame(1, [red, green]);
    let replacement = frame(2, [blue, red]);
    assert_eq!(
        pixel(renderer.render_frame(&world, &original, &[]).unwrap()),
        [red_pixel, green_pixel]
    );
    reject.set(true);
    assert!(matches!(
        renderer.render_frame(&world, &replacement, &[]),
        Err(WgpuRenderError::InvalidTarget(REJECT))
    ));
    assert_eq!(
        pixel(renderer.render_frame(&world, &original, &[]).unwrap()),
        [red_pixel, green_pixel]
    );
    assert_eq!(
        pixel(renderer.render_frame(&world, &replacement, &[]).unwrap()),
        [blue_pixel, red_pixel]
    );
    renderer.check_errors().unwrap();
}
