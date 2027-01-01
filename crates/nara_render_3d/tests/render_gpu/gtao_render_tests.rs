use nara_core::{Color, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, Gpu3dPass, GtaoSettings, Mesh3d, MsaaSamples, geometry,
};

use crate::common::{read_image, wait_for_submission};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn e05_gtao_darkens_concave_corners_with_reverse_z_and_msaa() {
    let mut world = World::new();
    world.spawn(AmbientLight {
        intensity: 0.65,
        ..Default::default()
    });
    world.spawn(Mesh3d::from_mesh(
        geometry::plane(Vec2::new(8.0, 6.0)).unwrap(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(6.0, 2.0, 0.25)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, 1.0, -1.125)),
    ));
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let extent = Extent2d::new(232, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let eye = Vec3::new(0.0, 3.1, 6.0);
    let pose = look_to_mat4(eye, (Vec3::Y * 0.35 - eye).normalize(), Vec3::Y).inverse();
    let mut views = ExtractedViews::default();
    let viewports = [
        ViewportRect::new(7, 9, 103, 109).unwrap(),
        ViewportRect::new(122, 9, 103, 109).unwrap(),
    ];
    let mut extracted = Vec::new();
    for (order, viewport) in viewports.into_iter().enumerate() {
        let projection = CameraProjection::default();
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id(),
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            viewport,
            mapping: projection.view_mapping(pose, viewport).unwrap().into(),
            load: if order == 0 {
                ViewLoadOp::Clear(Color::rgb(0.03, 0.07, 0.20))
            } else {
                ViewLoadOp::Load
            },
        };
        extracted.push(view);
        views.push(view);
    }
    spatial.run(&mut world);
    let gpu = crate::request_gpu();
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
    let active = extracted[0];
    let pixel = |x: u32, y: u32| (y * extent.width + x) as usize;
    let ground_sample = |x: f32, z: f32| {
        let position = active.world_to_viewport_3d(Vec3::new(x, 0.0, z)).unwrap();
        pixel(position.x as u32, position.y as u32)
    };
    let poison_id = RenderViewId::try_acquire().unwrap();
    let mut frame = 0u64;
    let mut next_frame = || {
        let current = frame;
        frame += 1;
        current
    };
    let (warmup, report) = render(&mut renderer, &world, next_frame());
    assert_eq!(report.work.dirty_draw_slots, 2);
    drop(warmup);
    wait_for_submission(&gpu, report.submission);
    let neighbors = -3..=3;
    for (msaa, half_resolution) in [
        (MsaaSamples::Off, false),
        (MsaaSamples::X4, false),
        (MsaaSamples::Off, true),
        (MsaaSamples::X4, true),
    ] {
        world.entity_mut(active.camera_entity).insert(GtaoSettings {
            half_resolution,
            enabled: false,
            radius: 1.25,
            intensity: 1.0,
        });
        world
            .get_mut::<Camera>(active.camera_entity)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = msaa;
        // Settle temporal Hi-Z history and cached cull parameters for this MSAA mode before
        // measuring the steady-state buffer-write delta added by GTAO.
        for _ in 0..2 {
            let (settle, settle_report) = render(&mut renderer, &world, next_frame());
            drop(settle);
            wait_for_submission(&gpu, settle_report.submission);
        }
        let (base, base_report) = render(&mut renderer, &world, next_frame());
        let base = read_image(&gpu, &base);
        world.entity_mut(active.camera_entity).insert(GtaoSettings {
            half_resolution,
            enabled: true,
            radius: 1.25,
            intensity: 1.0,
        });
        let (lit, lit_report) = render(&mut renderer, &world, next_frame());
        assert_eq!(base_report.work.draw_data_uploaded_bytes, 0);
        assert_eq!(lit_report.work.draw_data_uploaded_bytes, 0);
        assert_eq!(
            lit_report.work.issued_buffer_write_calls,
            base_report.work.issued_buffer_write_calls + 1,
            "{msaa:?}: evaluate and blur should share one camera upload"
        );
        let lit = read_image(&gpu, &lit);
        // Load a distinct clear outside the offset odd-sized viewport. Its own
        // clear and camera stay identical, including the ceil-half filter tail.
        let mut poisoned = ExtractedViews::default();
        poisoned.push(ExtractedView {
            id: poison_id,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            order: -1,
            view_layers: nara_render_core::RenderLayerMask::NONE,
            load: ViewLoadOp::Clear(Color::rgb(0.95, 0.1, 0.95)),
            ..extracted[1]
        });
        poisoned.push(ExtractedView {
            load: ViewLoadOp::ClearViewport(Color::rgb(0.03, 0.07, 0.20)),
            ..active
        });
        poisoned.push(extracted[1]);
        let packet = build_image_render_frame_packet(generation, next_frame(), &poisoned, image)
            .unwrap()
            .unwrap();
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let alternate = read_image(&gpu, &output);
        assert_ne!(alternate[0], lit[0]);
        for y in 9..118 {
            for x in 7..110 {
                assert_eq!(
                    alternate[pixel(x, y)],
                    lit[pixel(x, y)],
                    "{x},{y} {msaa:?} half={half_resolution}"
                );
            }
        }
        let delta = neighbors.clone().map(|x| {
            let near = ground_sample(x as f32 * 0.28, -0.7);
            base[near][0].saturating_sub(lit[near][0])
        });
        let strong_samples = delta.filter(|&value| value >= 8).count();
        assert!(
            strong_samples >= 5,
            "{msaa:?}: {strong_samples} contact samples darkened"
        );
        let open = ground_sample(0.0, 1.55);
        assert!(base[open][0] > 100);
        assert!(
            base[open][0].abs_diff(lit[open][0]) <= 2,
            "{msaa:?}: open floor"
        );
        for index in [pixel(0, 0), pixel(10, 11), pixel(173, 90)] {
            assert_eq!(base[index], lit[index], "{msaa:?}: pixel {index}");
        }
        if msaa == MsaaSamples::Off {
            world
                .entity_mut(active.camera_entity)
                .remove::<GtaoSettings>();
        }
    }
    for _ in 0..8 {
        let (output, report) = render(&mut renderer, &world, next_frame());
        drop(output);
        wait_for_submission(&gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }
    renderer.check_errors().unwrap();
}
