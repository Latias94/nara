use nara_render_3d::OutlineSettings3d;
use std::sync::Arc;

use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
        MeshMorphTarget, ModelAsset, MorphDelta3d, ShadingModel3d, SkeletonAsset, SkeletonJoint,
        TextureBinding3d, TextureUvSet, UvTransform2d, VertexSkin,
    },
};
use nara_core::{Affine3A, Color, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFramePacket, RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
    WorldCanvas, build_image_render_frame_packet,
    frame::build_render_frame_packet_for_source,
    gpu::{
        GpuContext, PostProcessStage, RenderInput, RenderReport, Renderer,
        post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_scene::spatial::{
    ChildOf, MorphWeights3d, SpatialPlugin, Transform, propagate_spatial, register_spatial,
};
use nara_window::{Window, WindowResolution};

use nara_animation::MeshSkin3d;
use nara_render_3d::{
    Camera, CameraProjection, Gpu3dPass, Mesh3d, ModelScene3d, MsaaSamples, Outline3d,
    Render3dCorePlugin, RenderLayers, SELECTION_OUTLINE_3D_PASS_ID, SkinnedMesh, Skybox,
    StandardMaterial,
};

use crate::common::{self, read_image, wait_for_submission};

const OUTLINE: PassId = PassId("test.outline_composite");
const SAMPLE_MODES: [MsaaSamples; 2] = [MsaaSamples::Off, MsaaSamples::X4];
const QUAD_UVS: [Vec2; 4] = [Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn outline_mask_tracks_deformed_coverage_and_stays_inside_its_views() {
    let gpu = request_gpu();
    let mut world = World::new();
    let (model, masked, joint_skin) = populate_scene(&mut world);
    let extent = Extent2d::new(76, 40).unwrap();
    let [selected, out_of_view] = [(); 2].map(|()| image_target(extent));
    let mut views = ExtractedViews::default();
    let camera = world.spawn(test_camera()).id();
    for (image, order, x, offset) in [
        (selected, 0, 4, 0.0),
        (selected, 1, 40, 0.0),
        (out_of_view, 0, 4, 50.0),
    ] {
        let viewport = ViewportRect::new(x, 4, 32, 32).unwrap();
        views.push(orthographic_view(
            camera,
            RenderTarget::Image(image.image()),
            viewport,
            order,
            offset,
        ));
    }
    let mut frame = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    frame.add_image(selected);
    frame.add_image(out_of_view);
    let frame = frame.build().unwrap();

    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world.entity_mut(model).insert(Outline3d::VISIBLE);
        world.entity_mut(masked).insert(Outline3d::VISIBLE);
        if samples == MsaaSamples::X4 {
            world
                .entity_mut(masked)
                .remove::<SkinnedMesh>()
                .insert(joint_skin.clone());
        }
        let mut renderer = selection_renderer(&gpu, true);
        let rendered = renderer.render_frame(&world, &frame, &[]).unwrap();
        let pixels = read_image(&gpu, &rendered.images[0].1);
        let pixel = |x: usize, y: usize| pixels[y * extent.width as usize + x];
        for x in [4, 40] {
            // The left mesh is clipped by the viewport, and the blue foreground hides its mask.
            assert_eq!(pixel(x - 1, 20), [0, 0, 0, 255]);
            assert_eq!(pixel(x, 20), [0, 255, 0, 255]);
            assert_eq!(pixel(x + 4, 20), [0, 0, 255, 255]);
            assert!(pixel(x + 9, 20)[0] > 200, "{samples:?}, rigid");
            // A common rigid instance has the same material and mesh as the selected one.
            assert_eq!(pixel(x + 9, 30)[0], 0);
            // The cutout moves by both the morph weight and the joint pose. The UV mirror
            // puts visible blue coverage on the right of the cutout edge.
            assert_eq!(pixel(x + 20, 18), [0, 0, 0, 255]);
            assert!(pixel(x + 24, 18)[0] > 160, "{samples:?}, skinned mask");
            assert_eq!(pixel(x + 28, 17), [0, 0, 255, 255]);
            assert_eq!(pixel(x + 28, 26), [0, 0, 0, 255]);
            assert_eq!(pixel(x + 32, 19), [0, 0, 0, 255]);
        }
        assert!(
            read_image(&gpu, &rendered.images[1].1)
                .iter()
                .all(|pixel| *pixel == [0, 0, 0, 255])
        );
        let selected_target = RenderFrameTarget::Image(selected);
        let skipped_target = RenderFrameTarget::Image(out_of_view);
        let mut selected_draws = 0;
        let mut skipped_draws = 0;
        drop(rendered);
        for _ in 0..8 {
            let rendered = renderer.render_frame(&world, &frame, &[]).unwrap();
            assert_eq!(rendered.report.work.created_buffer_calls, 0, "{samples:?}");
            assert_eq!(rendered.report.work.created_texture_calls, 0, "{samples:?}");
            selected_draws = rendered.report.draw_calls(selected_target);
            skipped_draws = rendered.report.draw_calls(skipped_target);
            let submission = rendered.report.submission.clone();
            drop(rendered);
            wait_for_submission(&gpu, submission);
        }

        world.entity_mut(model).remove::<Outline3d>();
        world.entity_mut(masked).remove::<Outline3d>();
        let unselected = renderer.render_frame(&world, &frame, &[]).unwrap();
        let unselected_draws = unselected.report.draw_calls(selected_target);
        // Each view draws two masks, and the target draws the outline effect once.
        assert!(selected_draws >= unselected_draws + 5, "{samples:?}");
        assert_eq!(unselected.report.draw_calls(skipped_target), skipped_draws);
        assert_eq!(unselected.report.work.created_buffer_calls, 0);
        assert_eq!(unselected.report.work.created_texture_calls, 0);
        let pixels = read_image(&gpu, &unselected.images[0].1);
        assert!(pixels.iter().all(|pixel| pixel[0] == 0));
        drop(unselected);

        renderer.passes_mut().remove_post_process(OUTLINE).unwrap();
        let without_effect = renderer.render_frame(&world, &frame, &[]).unwrap();
        assert_eq!(
            without_effect.report.draw_calls(selected_target),
            unselected_draws
        );
        assert_eq!(
            without_effect.report.draw_calls(skipped_target),
            skipped_draws
        );
        assert_eq!(read_image(&gpu, &without_effect.images[0].1), pixels);
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn outline_color_and_width_follow_live_ecs_settings() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    let image = image_target(Extent2d::new(32, 32).unwrap());
    let (mesh, material) = solid_quad(
        Vec3::new(-0.5, -1.0, 0.0),
        Vec3::new(0.5, 1.0, 0.0),
        Color::BLACK,
    );
    let selected = world.spawn((mesh, material, Outline3d::VISIBLE)).id();
    let camera = world.spawn(test_camera()).id();
    propagate_scene(&mut world);
    let packet = single_view_frame(image, camera);
    let (red, _) = render_image(&mut renderer, &world, &packet);
    let red_count = red.iter().filter(|pixel| pixel[0] > 200).count();
    assert!(red_count > 0);

    let blue = Color::rgb(0.0, 0.0, 1.0);
    world.entity_mut(camera).insert(OutlineSettings3d {
        enabled: true,
        color: blue,
        width_px: 3.0,
    });
    let (wide, _) = render_image(&mut renderer, &world, &packet);
    assert!(wide.iter().filter(|pixel| pixel[2] > 200).count() > red_count);
    assert!(wide.iter().all(|pixel| pixel[0] == 0));

    let green = Color::rgb(0.0, 1.0, 0.0);
    world
        .entity_mut(selected)
        .insert(Outline3d::VISIBLE.with_color(green));
    let (overridden, _) = render_image(&mut renderer, &world, &packet);
    assert!(overridden.iter().any(|pixel| pixel[1] > 200));
    assert!(overridden.iter().all(|pixel| pixel[2] == 0));

    world.get_mut::<OutlineSettings3d>(camera).unwrap().width_px = 0.0;
    let (disabled, report) = render_image(&mut renderer, &world, &packet);
    assert!(disabled.iter().all(|pixel| *pixel == [0, 0, 0, 255]));
    assert!(!report.pass_ids(packet.target()).contains(&OUTLINE));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn occluded_outlines_bypass_depth_without_changing_visible_only_instances() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    let image = image_target(Extent2d::new(32, 32).unwrap());
    let (mesh, material) = solid_quad(
        Vec3::new(-0.5, -1.0, 0.0),
        Vec3::new(0.5, 1.0, 0.0),
        Color::rgb(0.0, 1.0, 0.0),
    );
    for (x, marker) in [(-1.0, Outline3d::VISIBLE), (1.0, Outline3d::OCCLUDED)] {
        world.spawn((
            mesh.clone(),
            material.clone(),
            Transform::from_translation(Vec3::X * x),
            marker,
        ));
    }
    world.spawn(solid_quad(
        Vec3::new(-2.0, -1.75, 0.5),
        Vec3::new(2.0, 1.75, 0.5),
        Color::rgb(0.0, 0.0, 1.0),
    ));
    let camera = world.spawn(test_camera()).id();
    propagate_scene(&mut world);
    let packet = single_view_frame(image, camera);

    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (pixels, _) = render_image(&mut renderer, &world, &packet);
        let pixel = |x: usize| pixels[16 * 32 + x];
        // The two selected instances share a mesh and material behind the same wall.
        assert_eq!(pixel(4), [0, 0, 255, 255], "{samples:?}");
        assert!(pixel(20)[0] > 230, "{samples:?}: {:?}", pixel(20));
        assert_eq!(pixel(24), [0, 0, 255, 255], "{samples:?}");
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn blended_outline_uses_fractional_and_zero_material_alpha() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    let texture = half_coverage_texture(&mut world);
    world.spawn((
        quad(
            Vec3::new(-1.5, -1.0, 0.0),
            Vec3::new(1.5, 1.0, 0.0),
            MeshAttributes {
                tex_coords_0: Some(QUAD_UVS.to_vec()),
                ..Default::default()
            },
        ),
        unlit(
            Color::rgba(0.0, 1.0, 0.0, 0.5),
            Some(texture),
            AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        ),
        Outline3d::VISIBLE,
    ));
    let camera = world.spawn(test_camera()).id();
    let packet = single_view_frame(image_target(Extent2d::new(32, 32).unwrap()), camera);

    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (pixels, _) = render_image(&mut renderer, &world, &packet);
        let [red, green, blue, alpha] = pixels[16 * 32 + 10];
        assert_eq!([red, blue, alpha], [0, 0, 255], "{samples:?}");
        assert!((170..=210).contains(&green), "{samples:?}: {green}");
        let edge = pixels[16 * 32 + 16];
        assert!((170..=210).contains(&edge[0]), "{samples:?}: {edge:?}");
        assert_eq!(pixels[16 * 32 + 27], [0, 0, 0, 255], "{samples:?}");
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn outline_is_composited_inside_the_letterboxed_world_canvas() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    world.spawn((
        solid_quad(
            Vec3::new(-3.0, -1.0, 0.0),
            Vec3::new(-0.75, 1.0, 0.0),
            Color::rgb(0.0, 1.0, 0.0),
        ),
        Outline3d::VISIBLE,
    ));
    let camera = world.spawn(test_camera()).id();
    let canvas = WorldCanvas::new(32, 32)
        .unwrap()
        .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
        .unwrap();
    let extent = Extent2d::new(80, 64).unwrap();
    let window = Window::new("3D outline canvas", WindowResolution::new(80, 64));
    let mut views = ExtractedViews::default();
    views.push(orthographic_view(
        camera,
        RenderTarget::Window(window.id),
        ViewportRect::from_extent(canvas.extent()).unwrap(),
        0,
        0.0,
    ));
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Some(window.id),
        [&window],
        &views,
        None,
        Some(canvas),
    )
    .unwrap()
    .unwrap()
    .with_image_target(image_target(extent))
    .unwrap();
    let (pixels, _) = render_image(&mut renderer, &world, &packet);

    for row in pixels.as_chunks::<80>().0.iter() {
        assert_eq!(&row[..8], &[[0, 0, 255, 255]; 8]);
        assert_eq!(&row[72..], &[[0, 0, 255, 255]; 8]);
    }
    let pixel = |x: usize, y: usize| pixels[y * 80 + x];
    assert_eq!(pixel(8, 32), [0, 255, 0, 255]);
    let edge = pixel(26, 32);
    assert!(edge[0] > 230, "{edge:?}");
    // The fixed raster expands each outline texel to a 2x2 block.
    assert_eq!(pixel(27, 32), edge);
    assert_eq!(pixel(26, 33), edge);
    assert_eq!(pixel(27, 33), edge);
    assert_eq!(pixel(30, 32), [0, 0, 0, 255]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mixed_sample_views_keep_both_masks_in_one_target() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    world.spawn((
        solid_quad(
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Color::rgb(0.0, 1.0, 0.0),
        ),
        Outline3d::VISIBLE,
    ));
    let image = image_target(Extent2d::new(76, 40).unwrap());
    let target = RenderTarget::Image(image.image());
    let left = world.spawn(test_camera()).id();
    let right = world.spawn(test_camera()).id();
    let packet = image_frame(
        image,
        [
            orthographic_view(
                left,
                target,
                ViewportRect::new(4, 4, 32, 32).unwrap(),
                0,
                0.0,
            ),
            orthographic_view(
                right,
                target,
                ViewportRect::new(40, 4, 32, 32).unwrap(),
                1,
                0.0,
            ),
        ],
    );

    for (left_samples, right_samples) in [
        (MsaaSamples::Off, MsaaSamples::X4),
        (MsaaSamples::X4, MsaaSamples::Off),
    ] {
        world
            .get_mut::<Camera>(left)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = left_samples;
        world
            .get_mut::<Camera>(right)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = right_samples;
        let (pixels, _) = render_image(&mut renderer, &world, &packet);
        let row = &pixels[20 * 76..21 * 76];
        for (x, samples) in [(4_usize, left_samples), (40, right_samples)] {
            assert!(row[x + 8][0] > 230, "view {x}, {samples:?}");
            assert_eq!(row[x + 16], [0, 255, 0, 255], "view {x}, {samples:?}");
        }
        assert!(row[36..40].iter().all(|pixel| *pixel == [0, 0, 0, 255]));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn outline_without_a_consumer_costs_no_draws_or_gpu_allocations() {
    let gpu = request_gpu();
    let mut world = World::new();
    let selected = world
        .spawn(solid_quad(
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Color::rgb(0.0, 1.0, 0.0),
        ))
        .id();
    let camera = world.spawn(test_camera()).id();
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        for (mode, register_outline) in [
            (PostProcessMode::Disabled, true),
            (PostProcessMode::Inherit, false),
        ] {
            let image = image_target(Extent2d::new(32, 32).unwrap()).with_post_process_mode(mode);
            let packet = single_view_frame(image, camera);
            let target = packet.target();

            // Compare cold renderers so that pooling cannot hide additional mask allocations.
            world.entity_mut(selected).insert(Outline3d::VISIBLE);
            let (marked, marked_report) = render_image(
                &mut selection_renderer(&gpu, register_outline),
                &world,
                &packet,
            );
            world.entity_mut(selected).remove::<Outline3d>();
            let (plain, plain_report) = render_image(
                &mut selection_renderer(&gpu, register_outline),
                &world,
                &packet,
            );
            assert_eq!(
                marked_report.draw_calls(target),
                plain_report.draw_calls(target),
                "{mode:?}, {samples:?}"
            );
            assert_eq!(
                marked_report.work, plain_report.work,
                "{mode:?}, {samples:?}"
            );
            assert!(marked == plain, "{mode:?}, {samples:?}: pixels changed");
            assert_eq!(plain[16 * 32 + 16], [0, 255, 0, 255]);
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_outline_only_allocates_and_draws_for_visible_selections() {
    let gpu = request_gpu();
    for samples in SAMPLE_MODES {
        let [baseline, stock] = [false, true].map(|stock| {
            let mut app = stock_app();
            let world = app.world_mut().unwrap();
            let selected = world
                .spawn(solid_quad(
                    Vec3::new(-1.0, -1.0, 0.0),
                    Vec3::new(1.0, 1.0, 0.0),
                    Color::WHITE,
                ))
                .id();
            world.spawn((
                solid_quad(
                    Vec3::new(-0.5, -0.5, 0.5),
                    Vec3::new(0.5, 0.5, 0.5),
                    Color::WHITE,
                ),
                RenderLayers::layer(3),
                Outline3d::VISIBLE,
            ));
            let camera = world
                .spawn(Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: samples,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                })
                .id();
            world.entity_mut(camera).insert(HdrSettings::linear());
            propagate_scene(world);
            let mut renderer = Renderer::new(gpu.clone());
            renderer.adopt_passes(world).unwrap();
            if !stock {
                assert!(
                    renderer
                        .passes_mut()
                        .remove_post_process(SELECTION_OUTLINE_3D_PASS_ID)
                        .is_some()
                );
            }
            let packet = single_view_frame(image_target(Extent2d::new(32, 32).unwrap()), camera);
            let (pixels, report) = render_image(&mut renderer, world, &packet);
            let passes = report.pass_ids(packet.target()).to_vec();
            assert!(!passes.contains(&PassId("3d.outline_mask")));
            assert!(!passes.contains(&SELECTION_OUTLINE_3D_PASS_ID));

            if stock {
                world.entity_mut(selected).insert(Outline3d::VISIBLE);
                let (outlined, report) = render_image(&mut renderer, world, &packet);
                let passes = report.pass_ids(packet.target());
                assert!(passes.contains(&PassId("3d.outline_mask")));
                assert!(passes.contains(&SELECTION_OUTLINE_3D_PASS_ID));
                assert_eq!(outlined[16 * 32 + 16], pixels[16 * 32 + 16]);
                assert!(
                    outlined
                        .iter()
                        .zip(&pixels)
                        .any(|(outlined, plain)| outlined != plain)
                );
            }
            (pixels, report.work, passes)
        });
        assert!(
            baseline.0 == stock.0,
            "the idle selection pass changed the output"
        );
        assert_eq!(baseline.1, stock.1);
        assert_eq!(baseline.2, stock.2);
        assert_eq!(stock.0[16 * 32 + 16], [255; 4]);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_and_direct_renderers_default_to_agx_only_on_3d_targets() {
    let gpu = request_gpu();
    let mut app = stock_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        quad(
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            MeshAttributes::default(),
        ),
        StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(4.0, 2.0, 1.0)),
    ));
    let camera = world.spawn(Camera::pbr_3d()).id();
    propagate_scene(world);
    let extent = Extent2d::new(32, 32).unwrap();
    let three_d = single_view_frame(image_target(extent), camera);
    let image = image_target(extent);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let camera_2d = world.spawn_empty().id();
    let two_d = image_frame(
        image,
        [ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera_2d,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::WHITE),
        }],
    );
    let mut stock = Renderer::new(gpu.clone());
    stock.adopt_passes(world).unwrap();
    let mut direct = selection_renderer(&gpu, false);
    let pixel = |renderer: &mut Renderer, world: &World, packet| {
        render_image(renderer, world, packet).0[16 * 32 + 16]
    };
    let agx = pixel(&mut stock, world, &three_d);
    assert_eq!(agx[3], 255);
    assert!(agx[0] > agx[1] && agx[1] > agx[2], "AgX: {agx:?}");
    assert_eq!(pixel(&mut direct, world, &three_d), agx);
    assert_eq!(pixel(&mut stock, world, &two_d), [255; 4]);

    world.entity_mut(camera_2d).insert(HdrSettings::agx());
    assert_ne!(pixel(&mut stock, world, &two_d), [255; 4]);
    world.entity_mut(camera).insert(HdrSettings::linear());
    assert_eq!(pixel(&mut stock, world, &three_d), [255; 4]);
}

fn stock_app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    app
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn opaque_picture_in_picture_erases_covered_masks_without_a_border_halo() {
    let gpu = request_gpu();
    let mut renderer = selection_renderer(&gpu, true);
    let mut world = World::new();
    world.spawn((
        solid_quad(
            Vec3::new(-2.0, -2.0, 0.0),
            Vec3::new(2.0, 2.0, 0.0),
            Color::rgb(0.0, 1.0, 0.0),
        ),
        Outline3d::VISIBLE,
    ));
    let image = image_target(Extent2d::new(64, 48).unwrap());
    let target = RenderTarget::Image(image.image());
    let main = world.spawn(test_camera()).id();
    let inset = world.spawn(test_camera()).id();
    let packet = |inset_load| {
        image_frame(
            image,
            [
                orthographic_view(
                    main,
                    target,
                    ViewportRect::from_extent(image.extent()).unwrap(),
                    0,
                    0.0,
                ),
                ExtractedView {
                    load: inset_load,
                    ..orthographic_view(
                        inset,
                        target,
                        ViewportRect::new(32, 12, 24, 24).unwrap(),
                        1,
                        8.0,
                    )
                },
            ],
        )
    };
    let cleared = packet(ViewLoadOp::ClearViewport(Color::rgb(0.0, 0.0, 1.0)));
    let packet = packet(ViewLoadOp::Load);

    for samples in SAMPLE_MODES {
        for camera in [main, inset] {
            world
                .get_mut::<Camera>(camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
        }
        let (uncovered, _) = render_image(&mut renderer, &world, &packet);
        // This edge of the main view will fall inside the inset after adding its skybox.
        assert!(uncovered[32 * 64 + 48][0] > 230, "{samples:?}");

        let (clear_pixels, _) = render_image(&mut renderer, &world, &cleared);
        assert_eq!(clear_pixels[32 * 64 + 48], [0, 0, 255, 255], "{samples:?}");
        assert!(clear_pixels[24 * 64 + 16][0] > 230, "{samples:?}");
        common::capture_pixels(
            "outline-cleared-pip",
            samples,
            image.extent(),
            &clear_pixels,
        );

        world.entity_mut(inset).insert(Skybox {
            color: Color::rgb(0.0, 0.0, 1.0),
            ..Default::default()
        });
        let (covered, _) = render_image(&mut renderer, &world, &packet);
        for y in 12_usize..36 {
            let row = &covered[y * 64..(y + 1) * 64];
            assert_eq!(
                &row[32..56],
                &[[0, 0, 255, 255]; 24],
                "{samples:?}, row {y}"
            );
        }
        assert!(covered[24 * 64 + 16][0] > 230, "{samples:?}");
        // The main view has uniform selected coverage to the left of this boundary.
        assert_eq!(covered[24 * 64 + 31], [0, 255, 0, 255], "{samples:?}");

        let inset_selection = world
            .spawn((
                solid_quad(
                    Vec3::new(8.0, -0.5, 0.0),
                    Vec3::new(9.0, 0.5, 0.0),
                    Color::rgb(0.0, 1.0, 0.0),
                ),
                Outline3d::VISIBLE,
            ))
            .id();
        let (with_inset_selection, _) = render_image(&mut renderer, &world, &packet);
        assert!(with_inset_selection[24 * 64 + 44][0] > 230, "{samples:?}");
        assert_eq!(
            with_inset_selection[32 * 64 + 48],
            [0, 0, 255, 255],
            "{samples:?}"
        );
        assert_eq!(
            with_inset_selection[24 * 64 + 31],
            [0, 255, 0, 255],
            "{samples:?}"
        );
        world.despawn(inset_selection);
        world.entity_mut(inset).remove::<Skybox>();
    }
}

fn request_gpu() -> GpuContext {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    println!(
        "3D selection readback on {:?}",
        gpu.adapter().get_info().backend
    );
    gpu
}

fn selection_renderer(gpu: &GpuContext, register_outline: bool) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    let passes = renderer.passes_mut();
    passes
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    if register_outline {
        passes
            .register_post_process(
                OUTLINE,
                PostProcessStage::AfterToneMapping,
                nara_render_3d::selection_outline_3d(),
            )
            .unwrap();
    }
    renderer
}

fn test_camera() -> (Camera, HdrSettings, OutlineSettings3d) {
    (
        Camera::pbr_3d(),
        HdrSettings::linear(),
        OutlineSettings3d {
            enabled: true,
            color: Color::rgb(1.0, 0.0, 0.0),
            width_px: 1.0,
        },
    )
}

fn image_target(extent: Extent2d) -> RenderImagePacket {
    RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()
}

fn orthographic_view(
    camera: Entity,
    target: RenderTarget,
    viewport: ViewportRect,
    order: i32,
    camera_x: f32,
) -> ExtractedView {
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: viewport.physical_height as f32 / 8.0,
        near: 0.1,
        far: 20.0,
    };
    let transform = Mat4::from_translation(Vec3::new(camera_x, 0.0, 3.0));
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target,
        order,
        viewport,
        mapping: projection.view_mapping(transform, viewport).unwrap().into(),
        load: if order == 0 {
            ViewLoadOp::Clear(Color::BLACK)
        } else {
            ViewLoadOp::Load
        },
    }
}

fn image_frame(
    image: RenderImagePacket,
    views: impl IntoIterator<Item = ExtractedView>,
) -> RenderFramePacket {
    let mut extracted = ExtractedViews::default();
    for view in views {
        extracted.push(view);
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap()
}

fn single_view_frame(image: RenderImagePacket, camera: Entity) -> RenderFramePacket {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    image_frame(
        image,
        [orthographic_view(
            camera,
            RenderTarget::Image(image.image()),
            viewport,
            0,
            0.0,
        )],
    )
}

fn render_image(
    renderer: &mut Renderer,
    world: &World,
    packet: &RenderFramePacket,
) -> (Vec<[u8; 4]>, RenderReport) {
    let input = RenderInput::capture(world, packet.clone());
    let (output, report) = renderer.render_to_image(world, &input).unwrap();
    let pixels = read_image(renderer.context(), &output);
    renderer.check_errors().unwrap();
    (pixels, report)
}

fn populate_scene(world: &mut World) -> (Entity, Entity, MeshSkin3d) {
    let model = world
        .get_resource_or_init::<AssetServer>()
        .reserve_anonymous::<ModelAsset>()
        .unwrap();
    let model = world.spawn(ModelScene3d::new(model)).id();
    let texture = TextureBinding3d {
        uv_transform: UvTransform2d {
            offset: Vec2::X,
            scale: Vec2::new(-1.0, 1.0),
            rotation: 0.0,
        },
        ..half_coverage_texture(world)
    };

    let (rigid, green) = solid_quad(
        Vec3::new(-2.3, -0.9, 0.0),
        Vec3::new(-0.75, 0.9, 0.0),
        Color::rgb(0.0, 1.0, 0.0),
    );
    world.spawn((rigid.clone(), green.clone(), ChildOf(model)));
    world.spawn((rigid, green, Transform::from_translation(-1.7 * Vec3::Y)));
    world.spawn(solid_quad(
        Vec3::new(-1.75, -0.3, 0.4),
        Vec3::new(-1.12, 0.3, 0.4),
        Color::rgb(0.0, 0.0, 1.0),
    ));
    let masked = quad(
        Vec3::new(-1.0, -0.75, 0.0),
        Vec3::new(1.0, 0.75, 0.0),
        MeshAttributes {
            tex_coords_0: Some(QUAD_UVS.to_vec()),
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0],
                };
                4
            ]),
            ..Default::default()
        },
    );
    let mesh = (**masked.0.inline_asset().unwrap())
        .clone()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(MorphDelta3d::Dense(vec![Vec3::new(0.35, 0.55, 0.0); 4])),
                ..Default::default()
            }],
            vec![0.0],
        )
        .unwrap();
    let joint_position = Vec3::new(0.75, -0.20, 0.0);
    let masked = world
        .spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            unlit(
                Color::rgb(0.0, 0.0, 1.0),
                Some(texture),
                AlphaMode::Mask { cutoff: 0.5 },
            ),
            SkinnedMesh::new(vec![Mat4::from_translation(joint_position)]).unwrap(),
            MorphWeights3d { weights: vec![1.0] },
        ))
        .id();
    let joint = world
        .spawn(Transform::from_translation(joint_position))
        .id();
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "joint".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    propagate_scene(world);
    (
        model,
        masked,
        MeshSkin3d::new(Arc::new(skeleton), vec![joint]).unwrap(),
    )
}

fn propagate_scene(world: &mut World) {
    register_spatial(world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(world);
}

fn half_coverage_texture(world: &mut World) -> TextureBinding3d {
    let image = AssetProductRef::from_bytes([1; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(image)
        .unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 255, 255, 255, 255, 255, 255, 0],
        )
        .unwrap(),
    );
    TextureBinding3d {
        texture: image.into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: UvTransform2d::IDENTITY,
    }
}

fn solid_quad(min: Vec3, max: Vec3, color: Color) -> (Mesh3d, StandardMaterial) {
    (
        quad(min, max, MeshAttributes::default()),
        unlit(color, None, AlphaMode::Opaque),
    )
}

fn quad(min: Vec3, max: Vec3, attributes: MeshAttributes) -> Mesh3d {
    let mesh = MeshAsset::new(
        vec![
            min,
            Vec3::new(max.x, min.y, min.z),
            max,
            Vec3::new(min.x, max.y, max.z),
        ],
        vec![0, 1, 2, 0, 2, 3],
        attributes,
    )
    .unwrap();
    Mesh3d::from_mesh(Arc::new(mesh))
}

fn unlit(
    base_color: Color,
    base_color_texture: Option<TextureBinding3d>,
    alpha_mode: AlphaMode,
) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            base_color,
            base_color_texture,
            alpha_mode,
            ..Default::default()
        })
        .unwrap(),
    ))
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn selection_mask_3d_pass_tracks_skin_and_charges_native_work() {
    let gpu = request_gpu();
    let mut world = World::new();
    let (_, selected, _) = populate_scene(&mut world);
    world.entity_mut(selected).insert(Outline3d::VISIBLE);
    let camera = world
        .spawn((
            Camera {
                projection: CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 4.0,
                    near: 0.1,
                    far: 20.0,
                },
                ..Camera::pbr_3d()
            },
            Transform::from_xyz(0.0, 0.0, 3.0),
        ))
        .id();
    propagate_scene(&mut world);
    let image = image_target(Extent2d::new(64, 64).unwrap())
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_overlay(
            OUTLINE,
            nara_render_3d::SelectionMask3dPass::new(image.image(), camera, |world, e| {
                Some(world.get::<Outline3d>(e).is_some())
            }),
        )
        .unwrap();
    let views = ExtractedViews::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut draw = |world: &World, index| {
        let mut frame = RenderFrameBuilder::new(source, index, &views);
        frame.add_image(image);
        let rendered = renderer
            .render_frame(world, &frame.build().unwrap(), &[])
            .unwrap();
        let pixels = read_image(&gpu, &rendered.images[0].1);
        renderer.check_errors().unwrap();
        (pixels, rendered.report.work)
    };
    let (posed, work) = draw(&world, 1);
    assert!(work.created_pipeline_calls >= 1 && work.total_bind_group_calls() >= 1);
    assert!(posed[32 * 64 + 54][0] > 240);
    world.entity_mut(selected).remove::<SkinnedMesh>();
    let (rest, _) = draw(&world, 2);
    assert_eq!(rest[32 * 64 + 54][0], 0);
    assert!(rest[32 * 64 + 32][0] > 240);
    world
        .entity_mut(camera)
        .insert(nara_render_3d::CameraEntityExclusions3d([selected].into()));
    assert!(draw(&world, 3).0.iter().all(|p| p[0] == 0));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn selection_triplanar_cutouts_match_stock_pbr_pixel_for_pixel() {
    check_selection_cutouts(false, true);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn selection_sharp_bilinear_matches_pbr_for_uv_and_triplanar_cutouts() {
    for projected in [false, true] {
        check_selection_cutouts(true, projected);
    }
}

fn check_selection_cutouts(sharp_bilinear: bool, projected: bool) {
    let gpu = request_gpu();
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d()
                .try_with_projection(CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 4.0,
                    near: 0.1,
                    far: 20.0,
                })
                .unwrap(),
            Transform::from_xyz(0.0, 0.0, 3.0),
            HdrSettings::linear(),
        ))
        .id();
    let rear = world
        .spawn(solid_quad(
            Vec3::new(-2.0, -2.0, -1.0),
            Vec3::new(2.0, 2.0, -1.0),
            Color::BLACK,
        ))
        .id();
    let mesh = quad(
        Vec3::new(-1.0, -2.0, 0.0),
        Vec3::new(1.0, 2.0, 0.0),
        MeshAttributes {
            normals: Some(vec![Vec3::new(1.6, 0.0, 1.0).normalize(); 4]),
            tex_coords_0: Some(vec![Vec2::ONE; 4]),
            tex_coords_1: Some(QUAD_UVS.to_vec()),
            ..Default::default()
        },
    );
    let mut texture = half_coverage_texture(&mut world);
    if projected {
        texture.uv_transform.offset = Vec2::new(0.25, 0.0);
    } else {
        texture.uv_set = TextureUvSet::Uv1;
    }
    if sharp_bilinear {
        // At cutoff 0.34, plain linear filtering moves the edge by several pixels.
        texture.sampler = SamplerDescriptor::LINEAR_CLAMP;
    }
    let masked = |color| {
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::Unlit,
                base_color: color,
                base_color_texture: Some(texture.clone()),
                alpha_mode: AlphaMode::Mask { cutoff: 0.34 },
                sharp_bilinear,
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    let front = world
        .spawn((
            mesh,
            masked(Color::WHITE),
            Transform::default().with_scale(Vec3::new(2.0, 1.0, 1.0)),
            nara_render_3d::DetailLayer3d {
                triplanar_scale: if projected { 0.25 } else { 0.0 },
                triplanar_sharpness: 2.0,
                ..Default::default()
            },
        ))
        .id();
    propagate_scene(&mut world);
    let extent = Extent2d::new(32, 32).unwrap();
    let scene = single_view_frame(image_target(extent), camera);
    let mask = image_target(extent).with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = selection_renderer(&gpu, false);
    renderer
        .passes_mut()
        .register_overlay(
            OUTLINE,
            nara_render_3d::SelectionMask3dPass::from_materials(mask.image(), camera, |mesh| {
                mesh.material
                    .as_ref()
                    .is_some_and(|base| base.descriptor().base_color.r > 0.5)
            }),
        )
        .unwrap();
    let views = ExtractedViews::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 1..=2 {
        if index == 2 {
            world.entity_mut(front).insert(masked(Color::BLACK));
            world
                .entity_mut(rear)
                .insert(unlit(Color::WHITE, None, AlphaMode::Opaque));
        }
        let (visible, _) = render_image(&mut renderer, &world, &scene);
        let mut frame = RenderFrameBuilder::new(source, index, &views);
        frame.add_image(mask);
        let rendered = renderer
            .render_frame(&world, &frame.build().unwrap(), &[])
            .unwrap();
        let selected = read_image(&gpu, &rendered.images[0].1);
        // UV0 is always transparent. Inverse scale gives YZ/XY weights
        // 0.39/0.61, so either y < 1 or x < 1 suffices to pass the cutoff.
        let count = visible.iter().filter(|p| p[0] > 127).count();
        let coverage = if projected { 960 } else { 512 };
        assert_eq!(
            count,
            if index == 1 {
                coverage
            } else {
                1024 - coverage
            }
        );
        assert_eq!(selected.len(), visible.len());
        for (i, (mask, color)) in selected.iter().zip(&visible).enumerate() {
            assert_eq!(mask[0] > 127, color[0] > 127, "frame {index}, pixel {i}");
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn selection_cutouts_discard_both_occluder_depth_and_selected_coverage() {
    let gpu = request_gpu();
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d()
                .try_with_projection(CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 2.0,
                    near: 0.1,
                    far: 10.0,
                })
                .unwrap(),
            Transform::from_xyz(0.0, 0.0, 3.0),
        ))
        .id();
    let rear = world
        .spawn(solid_quad(
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            Color::WHITE,
        ))
        .id();
    let fence = quad(
        Vec3::new(-1.0, -1.0, 1.0),
        Vec3::new(1.0, 1.0, 1.0),
        MeshAttributes {
            tex_coords_1: Some(QUAD_UVS.to_vec()),
            ..Default::default()
        },
    );
    let texture = TextureBinding3d {
        uv_set: TextureUvSet::Uv1,
        uv_transform: UvTransform2d {
            offset: Vec2::X,
            scale: Vec2::new(-1.0, 1.0),
            rotation: 0.0,
        },
        ..half_coverage_texture(&mut world)
    };
    let mode = AlphaMode::Mask { cutoff: 0.5 };
    let masked = |color| unlit(color, Some(texture.clone()), mode);
    let front = world.spawn((fence, masked(Color::BLACK))).id();
    propagate_scene(&mut world);
    let image = image_target(Extent2d::new(32, 32).unwrap())
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_overlay(
            OUTLINE,
            nara_render_3d::SelectionMask3dPass::from_materials(image.image(), camera, |mesh| {
                mesh.material
                    .as_ref()
                    .is_some_and(|base| base.descriptor().base_color.r > 0.5)
            }),
        )
        .unwrap();
    let views = ExtractedViews::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut draw = |world: &World, index| {
        let mut frame = RenderFrameBuilder::new(source, index, &views);
        frame.add_image(image);
        let rendered = renderer
            .render_frame(world, &frame.build().unwrap(), &[])
            .unwrap();
        let pixels = read_image(&gpu, &rendered.images[0].1);
        renderer.check_errors().unwrap();
        [pixels[16 * 32 + 8][0], pixels[16 * 32 + 24][0]]
    };
    // Mirrored UV1 puts the hole on the left. Swap selection without moving either mesh.
    assert_eq!(draw(&world, 1), [255, 0]);
    world
        .entity_mut(rear)
        .insert(unlit(Color::BLACK, None, AlphaMode::Opaque));
    world.entity_mut(front).insert(masked(Color::WHITE));
    assert_eq!(draw(&world, 2), [0, 255]);
    world
        .entity_mut(front)
        .insert(masked(Color::rgba(1.0, 1.0, 1.0, 0.25)));
    assert_eq!(draw(&world, 3), [0, 0]);
}
