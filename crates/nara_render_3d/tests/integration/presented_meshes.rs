use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nara_core::{Ray3d, Vec2, Vec3};
use nara_ecs::Entity;
use nara_render_3d::{PresentedMeshes3d, TargetMeshes};
use nara_render_core::{
    PresentedRay3d, RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget,
    RenderViewId,
};
use nara_window::WindowId;

#[test]
fn mesh_snapshots_reject_stale_stamps_and_retired_producer_leases() {
    let snapshots = PresentedMeshes3d::default();
    let view = RenderViewId::try_acquire().unwrap();
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: Some(1.try_into().unwrap()),
    };
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let lease = Arc::new(AtomicBool::new(true));
    let weak = Arc::downgrade(&lease);
    snapshots.publish(
        target,
        TargetMeshes::new(
            stamp,
            [120.0, -5.0, 38.0],
            HashMap::from([(view, Vec::new())]),
            move || {
                weak.upgrade()
                    .is_some_and(|lease| lease.load(Ordering::Acquire))
            },
        ),
    );
    let ray = PresentedRay3d {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        window: WindowId::PRIMARY,
        frame_index: stamp.frame_index,
        presentation: stamp,
        target,
        camera: Entity::PLACEHOLDER,
        view,
        ray: Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap(),
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    assert_eq!(
        snapshots.with_view(ray, |draws, origin| (draws.len(), origin)),
        Some((0, [120.0, -5.0, 38.0]))
    );
    let stale = PresentedRay3d {
        presentation: RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        },
        ..ray
    };
    assert_eq!(snapshots.with_view(stale, |draws, _| draws.len()), None);
    lease.store(false, Ordering::Release);
    assert_eq!(snapshots.with_view(ray, |draws, _| draws.len()), None);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn dual_pipelines_publish_one_snapshot_in_view_order_and_discard_only_pending_draws() {
    use nara_core::{Color, Mat4};
    use nara_ecs::World;
    use nara_render_3d::{Camera, CameraProjection, Gpu3dPass, Mesh3d, RenderLayers, geometry};
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, ViewLoadOp, ViewPipelineId,
        ViewportRect,
        gpu::{RenderInput, RenderTargetView, Renderer},
    };
    use nara_render_host::OffscreenRunner;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};
    use nara_window::{Window, WindowResolution};

    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let extent = Extent2d::new(48, 24).unwrap();
    let window = Window::new(
        "Dual pipeline picking",
        WindowResolution::new(extent.width, extent.height),
    );
    let target = RenderTarget::Window(window.id);
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let attachment = RenderTargetView {
        view: &texture.create_view(&Default::default()),
        extent,
        format,
    };
    let pipelines = [
        ViewPipelineId::RENDER_3D,
        ViewPipelineId::new("test.second_3d"),
    ];
    let mut world = World::new();
    world.init_resource::<PresentedMeshes3d>();
    let mut expected = Vec::new();
    let views = [0, 1].map(|i| {
        let layers = RenderLayers::layer(i);
        let camera = world
            .spawn((
                Camera::pbr_3d().with_render_layers(layers),
                pipelines[usize::from(i)],
            ))
            .id();
        expected.push(
            world
                .spawn((
                    layers,
                    Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
                    InheritedVisibility::VISIBLE,
                    GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, -3.0)),
                ))
                .id(),
        );
        let viewport = ViewportRect::new(u32::from(i) * 24, 0, 24, 24).unwrap();
        ExtractedView {
            load: ViewLoadOp::ClearViewport(Color::BLACK),
            ..ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                layers.mask(),
                target,
                viewport,
                CameraProjection::default()
                    .view_mapping(Mat4::IDENTITY, viewport)
                    .unwrap(),
                i32::from(i),
                None,
            )
        }
    });
    for order in [pipelines, [pipelines[1], pipelines[0]]] {
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut renderer = Renderer::new(gpu.clone());
        for pipeline in order {
            renderer
                .passes_mut()
                .register_view_pass(pipeline, Gpu3dPass::default())
                .unwrap();
        }
        let mut presented = None;
        for (frame_index, clear_target, discard) in
            [(1, false, false), (2, true, true), (3, true, false)]
        {
            let mut packet_views = ExtractedViews::default();
            for (index, mut view) in views.into_iter().enumerate() {
                if index == 1 && clear_target {
                    view.load = ViewLoadOp::Clear(Color::BLACK);
                }
                packet_views.push(view);
            }
            let mut frame = RenderFrameBuilder::new(source, frame_index, &packet_views);
            frame.add_window(&window, true);
            let frame = frame.build().unwrap();
            let input = RenderInput::capture(&world, frame.packets()[0].clone());
            let report = renderer.render_to_view(&world, &input, attachment).unwrap();
            let packet = report.presented_packet(input.packet().target()).unwrap();
            let stamp = packet.presentation_stamp();
            if frame_index == 3 {
                renderer
                    .passes_mut()
                    .remove_view_pass(pipelines[1])
                    .unwrap();
            }
            if discard {
                renderer
                    .passes_mut()
                    .discard_window_submission(window.id, stamp);
            }
            renderer
                .passes_mut()
                .on_presented(&mut world, packet)
                .unwrap();
            if frame_index == 1 {
                for (owner, pipeline) in pipelines.into_iter().enumerate() {
                    let pass = renderer
                        .passes_mut()
                        .view_pass_mut::<Gpu3dPass>(pipeline)
                        .unwrap();
                    assert!(
                        pass.view_submission_stats(target, views[owner].id)
                            .is_some()
                    );
                    assert!(
                        pass.view_submission_stats(target, views[1 - owner].id)
                            .is_none()
                    );
                }
            }
            let snapshots = world.resource::<PresentedMeshes3d>();
            let seen = |view: ExtractedView, stamp: RenderPresentationStamp| {
                snapshots.with_view(
                    PresentedRay3d {
                        view_layers: view.view_layers,
                        window: window.id,
                        frame_index: stamp.frame_index,
                        presentation: stamp,
                        target,
                        camera: view.camera_entity,
                        view: view.id,
                        ray: Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap(),
                        raster_position: Vec2::ZERO,
                        far_distance: None,
                    },
                    |draws, _| draws.iter().map(|draw| draw.entity()).collect::<Vec<_>>(),
                )
            };
            if discard {
                assert_eq!(seen(views[0], stamp), None);
                assert_eq!(seen(views[1], stamp), None);
                assert_eq!(seen(views[0], presented.unwrap()), Some(vec![expected[0]]));
                assert_eq!(seen(views[1], presented.unwrap()), Some(vec![expected[1]]));
            } else {
                assert_eq!(
                    seen(views[0], stamp),
                    (!clear_target).then(|| vec![expected[0]])
                );
                assert_eq!(seen(views[1], stamp), Some(vec![expected[1]]));
                presented = Some(stamp);
            }
            renderer.poll_gpu().unwrap();
        }
        renderer.check_errors().unwrap();
    }
}
