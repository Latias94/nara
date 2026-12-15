use std::{cell::Cell, rc::Rc, sync::Arc};

use nara_asset::model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes};
use nara_core::{Color, Mat4, Quat, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, RenderInput, RenderPass, RenderPassContext, Renderer,
        WgpuRenderError, post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, Transform3d, propagate_spatial_3d, register_spatial_3d};

use crate::{
    EnvironmentMap, Gpu3dPass, Mesh3d, PointLight, Projection3d, ReflectionProbe3d,
    StandardMaterial,
};

use super::super::readback::{read_image, wait_for_submission};
use super::ReflectionExtractor;

#[test]
fn probe_capture_orders_by_priority_size_and_entity_and_skips_singular_boxes() {
    let mut world = World::new();
    register_spatial_3d(&mut world);
    let environment = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap();
    for (x, extent, priority, scale) in [
        (-2.0, 1.5, 0, Vec3::ONE),
        (-1.0, 1.0, 0, Vec3::ONE),
        (0.0, 1.0, 0, Vec3::ONE),
        (1.0, 2.0, 1, Vec3::ONE),
        (2.0, 0.5, -1, Vec3::ONE),
        (3.0, 1.0, 2, Vec3::new(0.0, 1.0, 1.0)),
    ] {
        let mut probe = ReflectionProbe3d::new(environment.clone(), Vec3::splat(extent));
        probe.priority = priority;
        let layers = if x == 2.0 {
            RenderLayers::layer(2)
        } else {
            RenderLayers::DEFAULT
        };
        world.spawn((
            probe,
            layers,
            Transform3d {
                translation: Vec3::X * x,
                scale,
                ..Default::default()
            },
        ));
    }
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut world);

    let mapping = Projection3d::default()
        .view_mapping(
            Mat4::from_translation(Vec3::Z * 6.0),
            ViewportRect::new(0, 0, 64, 64).unwrap(),
        )
        .unwrap();
    let frustum = Frustum::from_clip_matrix(mapping.world_to_clip_matrix()).unwrap();
    let mut probes = Vec::new();
    ReflectionExtractor::default().capture(
        &world,
        [
            (1, RenderLayers::DEFAULT, frustum),
            (2, RenderLayers::layer(2), frustum),
        ]
        .into_iter(),
        &mut probes,
    );
    assert_eq!(
        probes
            .iter()
            .map(|probe| (probe.bounds().0.x, probe.views()))
            .collect::<Vec<_>>(),
        [(1.0, 1), (-1.0, 1), (0.0, 1), (-2.0, 1), (2.0, 2)],
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn local_reflection_projects_the_box_and_blends_into_the_camera_environment() {
    let mut world = World::new();
    let blue =
        EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.0, 0.0, 1.0]])).unwrap();
    let camera = world.spawn((blue.clone(), HdrSettings::linear())).id();
    let mirror = Mesh3d::from_mesh(Arc::new(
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
        StandardMaterial::from_asset(Arc::new(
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
                max_sampled_textures_per_shader_stage: 15,
                max_storage_buffers_per_shader_stage: 7,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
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
    let environment = EnvironmentMap::try_cubemap(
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
    let outer_only = at(center + rotation * Vec3::X * 0.8);
    let green = probed[outer_only];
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

    let yellow = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0, 1.0, 0.0]; 2]).unwrap();
    let mut inner = ReflectionProbe3d::new(yellow, Vec3::splat(0.45));
    inner.priority = 1;
    let inner = world
        .spawn((
            inner,
            Transform3d {
                translation: center,
                rotation,
                ..Default::default()
            },
        ))
        .id();
    world.entity_mut(camera).insert(blue);
    spatial.run(&mut world);
    let capped = read_image(&gpu, &render(&mut renderer, &world, 4).0);
    let interior = capped[at(center)];
    assert!(
        interior[0] > 230 && interior[1] > 230 && interior[2] < 8,
        "{interior:?}"
    );
    assert_eq!(capped[outer_only], baseline[outer_only]);
    assert_eq!(capped[outside], baseline[outside]);

    world.entity_mut(camera).remove::<EnvironmentMap>();
    let light_hit = Vec3::new(2.53125, 0.03125, 0.0);
    world.spawn((
        PointLight {
            intensity: 0.1,
            range: 0.75,
            ..Default::default()
        },
        Transform3d::from_translation(light_hit + Vec3::Z * 0.5),
    ));
    spatial.run(&mut world);
    let nested = read_image(&gpu, &render(&mut renderer, &world, 5).0);
    assert_eq!(nested[at(center)], interior);
    assert_eq!(nested[outer_only], no_global[outer_only]);
    assert_eq!(nested[outside], no_global[outside]);
    let transition = at(center + rotation * Vec3::Y * 0.39);
    assert!(
        nested[transition][1] > no_global[transition][1] && nested[transition][1] < interior[1],
        "{:?} must blend {:?} and {interior:?}",
        nested[transition],
        no_global[transition],
    );
    let lit = nested[at(light_hit)];
    assert!(lit[0] > 160 && no_global[at(light_hit)][0] == 0, "{lit:?}");

    for frame in 6..=13 {
        let (image, report) = render(&mut renderer, &world, frame);
        drop(image);
        wait_for_submission(&gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0, "frame {frame}");
        assert_eq!(report.work.created_texture_calls, 0, "frame {frame}");
    }
    world.get_mut::<ReflectionProbe3d>(inner).unwrap().priority = -1;
    let reversed = read_image(&gpu, &render(&mut renderer, &world, 14).0);
    assert_eq!(reversed[at(center)], red);
    assert_eq!(reversed[outer_only], green);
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
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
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
    let [red, green, blue] = [Vec3::X, Vec3::Y, Vec3::Z].map(|color| {
        world
            .spawn((
                EnvironmentMap::try_equirectangular(2, 1, vec![color.to_array(); 2]).unwrap(),
                HdrSettings::linear(),
            ))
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
