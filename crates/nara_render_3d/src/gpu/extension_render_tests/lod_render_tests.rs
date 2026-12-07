use nara_asset::{Assets, Handle, allocate_anonymous_handle};

use crate::{
    DirectionalLight, LodGroup3dHandles, LodLevel3dHandles, LodSettings3d, NotShadowCaster,
    ShadowConfig3d, ShadowLodPolicy, SpotLight,
};

use super::super::readback::capture_pixels;
use super::*;

const VIEW_SIDE: u32 = 96;
const NEAR_COLOR: Color = Color::rgb(0.9, 0.06, 0.03);
const FAR_COLOR: Color = Color::rgb(0.04, 0.8, 0.08);
const LOD_PROJECTION: Projection3d = Projection3d::Orthographic {
    viewport_height: 4.0,
    near: 0.1,
    far: 24.0,
};

fn asset<T: nara_asset::Asset>(world: &mut World, product: T) -> Handle<T> {
    world.init_resource::<Assets<T>>();
    let handle = allocate_anonymous_handle().unwrap();
    world.resource_mut::<Assets<T>>().insert(handle, product);
    handle
}

fn band(
    world: &mut World,
    half: Vec2,
    z: f32,
    color: Color,
    max_distance: f32,
) -> LodLevel3dHandles {
    let mesh = quad(half);
    let mesh = MeshAsset::new(
        mesh.0
            .positions()
            .iter()
            .map(|position| *position + Vec3::Z * z)
            .collect(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            ..Default::default()
        },
    )
    .unwrap();
    LodLevel3dHandles {
        max_distance,
        mesh: asset(world, mesh),
        material: Some(asset(world, unlit(color, MaterialAlphaMode::Opaque))),
    }
}

fn lod_view(world: &mut World, image: RenderImagePacket, x: u32, distance: f32) -> ExtractedView {
    let camera = world
        .spawn(Camera3d::default().with_projection(LOD_PROJECTION))
        .id();
    let viewport = ViewportRect::new(x, 0, VIEW_SIDE, VIEW_SIDE).unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::Image(image.image()),
        viewport,
        LOD_PROJECTION
            .view_mapping(Mat4::from_translation(Vec3::Z * distance), viewport)
            .unwrap(),
        x as i32,
        (x == 0).then_some(Color::BLACK),
    )
}

#[cfg(feature = "interaction")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn presented_meshes_keep_each_submission_transform_layers_and_depth_behavior() {
    use nara_core::Ray3d;
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_render_core::{PresentedRay3d, RenderImageTargets, gpu::RenderTargetView};
    use nara_render_data::RenderLayers;
    use nara_window::{Window, WindowResolution};

    use crate::{
        Pickable3d, RayPick3d, gpu::presentation::PresentedMeshes3d, picking::RayPickQuery3d,
    };

    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let mut world = scene_world();
    world.init_resource::<PresentedMeshes3d>();
    let image =
        image_target(VIEW_SIDE, VIEW_SIDE).with_post_process_mode(PostProcessMode::Disabled);
    world.init_resource::<RenderImageTargets>();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let window = Window::new(
        "mesh presentation",
        WindowResolution::new(VIEW_SIDE, VIEW_SIDE),
    );
    let image_view = lod_view(&mut world, image, 0, 4.0);
    world
        .entity_mut(image_view.camera_entity)
        .insert(RenderLayers::ALL);
    let window_view = ExtractedView {
        target: RenderTarget::Window(window.id),
        ..image_view
    };
    let output_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let attachment = gpu
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("mesh presentation window"),
            size: wgpu::Extent3d {
                width: VIEW_SIDE,
                height: VIEW_SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: output_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default());
    let target = RenderTargetView {
        view: &attachment,
        format: output_format,
        extent: image.extent(),
    };
    let layers = RenderLayers::layer(3);
    let ordinary = world
        .spawn((
            quad(Vec2::splat(0.4)),
            Transform3d::from_translation(Vec3::NEG_X),
            unlit(NEAR_COLOR, MaterialAlphaMode::Opaque),
            Pickable3d::Triangles,
        ))
        .id();
    let level = band(&mut world, Vec2::splat(0.4), 0.0, FAR_COLOR, f32::INFINITY);
    let lod = world
        .spawn((
            LodGroup3dHandles(vec![level]),
            Transform3d::from_translation(Vec3::X),
            layers,
            Pickable3d::Triangles,
        ))
        .id();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let submit_window = |renderer: &mut Renderer, world: &World, index| {
        let mut views = ExtractedViews::default();
        views.push(window_view);
        let mut builder = RenderFrameBuilder::new(generation, index, &views);
        builder.add_window(&window, true);
        let frame = builder.build().unwrap();
        let packet = &frame.packets()[0];
        renderer
            .render_to_view(world, &RenderInput::capture(world, packet.clone()), target)
            .unwrap()
            .presented_packet(packet.target())
            .unwrap()
            .clone()
    };
    let ray_at = |packet: &RenderFramePacket, point: Vec3| {
        let view = &packet.views()[0];
        let pixel = view.world_to_viewport_3d(point).unwrap().truncate();
        PresentedRay3d::from_target_pixel(packet, view.id, pixel).unwrap()
    };

    propagate_scene(&mut world);
    let first = submit_window(&mut renderer, &world, 1);
    world
        .get_mut::<Transform3d>(ordinary)
        .unwrap()
        .translation
        .z = -1.0;
    world
        .entity_mut(ordinary)
        .insert(unlit(NEAR_COLOR, MaterialAlphaMode::Blend));
    world.get_mut::<Transform3d>(lod).unwrap().translation.z = -2.0;
    propagate_scene(&mut world);
    let second = submit_window(&mut renderer, &world, 2);
    renderer
        .passes_mut()
        .on_presented(&mut world, &first)
        .unwrap();
    let left = ray_at(&first, Vec3::NEG_X);
    let right = ray_at(&first, Vec3::X);
    let left_next = ray_at(&second, Vec3::NEG_X);
    let right_next = ray_at(&second, Vec3::X);
    let options = RayPick3d::default();
    let mut state = SystemState::<RayPickQuery3d>::new(&mut world);
    {
        let query = state.get(&world).unwrap();
        let left_hit = query
            .cast_presented(left, options, RenderLayers::DEFAULT)
            .unwrap();
        assert_eq!(left_hit.entity, ordinary);
        assert!(left_hit.point.abs_diff_eq(Vec3::NEG_X, 1e-5));
        assert_eq!(
            query.occluder_distance(left, RenderLayers::DEFAULT),
            Some(left_hit.distance)
        );
        assert!(
            query
                .cast_presented(right, options, RenderLayers::DEFAULT)
                .is_none()
        );
        assert_eq!(query.occluder_distance(right, RenderLayers::DEFAULT), None);
        let right_hit = query.cast_presented(right, options, layers).unwrap();
        assert_eq!(right_hit.entity, lod);
        assert!(right_hit.point.abs_diff_eq(Vec3::X, 1e-5));
        assert_eq!(
            query.occluder_distance(right, layers),
            Some(right_hit.distance)
        );
        let back = PresentedRay3d {
            ray: Ray3d::new(Vec3::X - Vec3::Z, Vec3::Z).unwrap(),
            ..right
        };
        let back_hit = query.cast_presented(back, options, layers).unwrap();
        assert_eq!(back_hit.entity, lod);
        assert_eq!(back_hit.normal, Vec3::NEG_Z);
        assert_eq!(query.occluder_distance(back, layers), None);
        assert!(
            query
                .cast_presented(left_next, options, RenderLayers::ALL)
                .is_none()
        );
    }
    renderer
        .passes_mut()
        .on_presented(&mut world, &second)
        .unwrap();
    {
        let query = state.get(&world).unwrap();
        assert!(
            query
                .cast_presented(left, options, RenderLayers::ALL)
                .is_none()
        );
        let left_hit = query
            .cast_presented(left_next, options, RenderLayers::DEFAULT)
            .unwrap();
        assert!(left_hit.point.abs_diff_eq(Vec3::NEG_X - Vec3::Z, 1e-5));
        assert_eq!(
            query.occluder_distance(left_next, RenderLayers::DEFAULT),
            None
        );
        let right_hit = query.cast_presented(right_next, options, layers).unwrap();
        assert!(right_hit.point.abs_diff_eq(Vec3::X - 2.0 * Vec3::Z, 1e-5));
    }

    let input = RenderInput::capture(&world, single_target(image, [image_view]));
    let (_lease, report) = renderer.render_to_image(&world, &input).unwrap();
    let rtt = report.presented_packet(input.packet().target()).unwrap();
    let rtt_ray = ray_at(rtt, Vec3::X);
    assert_eq!(
        state
            .get(&world)
            .unwrap()
            .cast_presented(rtt_ray, options, layers)
            .unwrap()
            .entity,
        lod
    );
    let mut targets = world.resource_mut::<RenderImageTargets>();
    targets.remove(image.image());
    targets.insert(image);
    let query = state.get(&world).unwrap();
    assert!(query.cast_presented(rtt_ray, options, layers).is_none());
    assert_eq!(query.occluder_distance(rtt_ray, layers), None);

    let unregistered = image_target(image.extent().width, image.extent().height);
    let view = ExtractedView {
        target: RenderTarget::Image(unregistered.image()),
        ..image_view
    };
    let input = RenderInput::capture(&world, single_target(unregistered, [view]));
    let (lease, report) = renderer.render_to_image(&world, &input).unwrap();
    let packet = report.presented_packet(input.packet().target()).unwrap();
    assert!(packet.image_registration().is_none());
    let ray = ray_at(packet, Vec3::X);
    assert!(
        state
            .get(&world)
            .unwrap()
            .cast_presented(ray, options, layers)
            .is_some()
    );
    wait_for_submission(&gpu, report.submission);
    gpu.retire().unwrap();
    let query = state.get(&world).unwrap();
    assert!(query.cast_presented(ray, options, layers).is_none());
    assert_eq!(query.occluder_distance(ray, layers), None);
    drop(lease);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn lod_multiview_renders_distinct_bounds_and_shares_the_shadow_policy() {
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let image =
        image_target(2 * VIEW_SIDE, VIEW_SIDE).with_post_process_mode(PostProcessMode::Disabled);
    let rtt = image_target(VIEW_SIDE, VIEW_SIDE).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = scene_world();
    let near = band(&mut world, Vec2::new(0.55, 0.19), 0.0, NEAR_COLOR, 5.0);
    let far = band(
        &mut world,
        Vec2::new(0.22, 0.65),
        0.0,
        FAR_COLOR,
        f32::INFINITY,
    );
    let blue = Color::rgb(0.05, 0.11, 0.95);
    let middle = band(&mut world, Vec2::splat(0.34), 0.0, blue, 8.0);
    let original = Arc::new(
        MeshAsset::new(
            vec![Vec3::X * 10.0, Vec3::X * 11.0, Vec3::X * 10.0 + Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    );
    let authored = StandardMaterial::default();
    let entity = world
        .spawn((
            Mesh3d(Arc::clone(&original)),
            authored.clone(),
            Transform3d::IDENTITY,
            LodGroup3dHandles(vec![near, far, middle]),
            LodSettings3d::default(),
        ))
        .id();
    world.spawn((
        quad(Vec2::splat(2.0)),
        Transform3d::from_translation(Vec3::NEG_Z * 1.5),
        StandardMaterial::default(),
        NotShadowCaster,
    ));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        local_shadow_resolution: 256,
        softness: 0.0,
        ..Default::default()
    });
    let sun = world
        .spawn((
            DirectionalLight {
                intensity: 2.0,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform3d::from_rotation(Quat::from_rotation_y(-0.588)),
        ))
        .id();
    let spot = world
        .spawn((
            SpotLight {
                intensity: 80.0,
                range: 15.0,
                inner_angle: 0.6,
                outer_angle: 0.8,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform3d {
                rotation: Quat::from_rotation_y(-0.588),
                translation: Vec3::new(-4.0, 0.0, 6.0),
                ..Default::default()
            },
        ))
        .id();
    let left = lod_view(&mut world, image, 0, 3.0);
    let right = lod_view(&mut world, image, VIEW_SIDE, 10.0);
    let offscreen = lod_view(&mut world, rtt, 0, 7.0);
    let mut views = ExtractedViews::default();
    for view in [left, right, offscreen] {
        views.push(view);
    }
    propagate_scene(&mut world);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let readback = ImageReadback::new(&gpu, image.extent());
    let rtt_readback = ImageReadback::new(&gpu, rtt.extent());
    let main = nara_render_core::RenderFrameTarget::Image(image);
    let secondary = nara_render_core::RenderFrameTarget::Image(rtt);
    let render = |renderer: &mut Renderer, world: &World, index| {
        let mut builder = RenderFrameBuilder::new(generation, index, &views);
        builder.add_image(image);
        builder.add_image(rtt);
        renderer
            .render_frame(world, &builder.build().unwrap(), &[])
            .unwrap()
    };
    let verify_activity = |report: &RenderReport| {
        assert_eq!(report.view_count(main), 2);
        assert_eq!(report.view_count(secondary), 1);
        for target in [main, secondary] {
            assert!(report.world_instances(target) > 0);
            assert!(report.draw_calls(target) > 0);
            assert!(report.pass_count(target) > 0);
        }
    };
    let mut rendered_frames = 0;
    for index in 1..=12 {
        let output = render(&mut renderer, &world, index);
        verify_activity(&output.report);
        rendered_frames += 1;
        if index > 4 {
            assert!(rendered_frames > 0);
            assert_allocation_free(&output.report);
        }
        if index == 12 {
            let pixels = readback.read(&gpu, &output.images[0].1);
            let pixel = |x, y| raster_pixel(&pixels, image.extent(), x, y);
            assert_srgb(pixel(56, 48), Vec3::new(0.9, 0.06, 0.03), 3);
            assert_srgb(pixel(VIEW_SIDE + 48, 36), Vec3::new(0.04, 0.8, 0.08), 3);
            assert!(pixel(48, 36)[0].abs_diff(pixel(48, 36)[1]) < 4);
            assert!(pixel(VIEW_SIDE + 56, 48)[0].abs_diff(pixel(VIEW_SIDE + 56, 48)[1]) < 4);
            let pixels_rtt = rtt_readback.read(&gpu, &output.images[1].1);
            assert_srgb(
                raster_pixel(&pixels_rtt, rtt.extent(), 48, 48),
                Vec3::new(0.05, 0.11, 0.95),
                3,
            );
            capture_pixels("multiview-lod", MsaaSamples::Off, image.extent(), &pixels);
            capture_pixels(
                "multiview-lod-rtt",
                MsaaSamples::Off,
                rtt.extent(),
                &pixels_rtt,
            );
        }
        drop(output.images);
        wait_for_submission(&gpu, output.report.submission);
        renderer.check_errors().unwrap();
    }

    // Measure the same receiver strip for both cameras and each shadow projection in isolation.
    for (offset, only_sun) in [true, false].into_iter().enumerate() {
        world.get_mut::<DirectionalLight>(sun).unwrap().intensity =
            if only_sun { 2.0 } else { 0.0 };
        world.get_mut::<SpotLight>(spot).unwrap().intensity = if only_sun { 0.0 } else { 80.0 };
        let mut pixels = Vec::new();
        for (policy_index, shadow_lod) in
            [ShadowLodPolicy::HighestDetail, ShadowLodPolicy::Coarsest]
                .into_iter()
                .enumerate()
        {
            world.get_mut::<LodSettings3d>(entity).unwrap().shadow_lod = shadow_lod;
            let output = render(
                &mut renderer,
                &world,
                (13 + offset * 2 + policy_index) as u64,
            );
            verify_activity(&output.report);
            pixels.push(readback.read(&gpu, &output.images[0].1));
        }
        for start in [0, VIEW_SIDE] {
            let changed = (34..40)
                .flat_map(|y| (67..77).map(move |x| (x + start, y)))
                .filter(|&(x, y)| {
                    let high = raster_pixel(&pixels[0], image.extent(), x, y);
                    let coarse = raster_pixel(&pixels[1], image.extent(), x, y);
                    high[0] > coarse[0].saturating_add(20)
                })
                .count();
            assert!(
                changed >= 8,
                "shadow caster policy affected {changed} receiver pixels, directional={only_sun}, viewport={start}"
            );
        }
    }
    assert!(Arc::ptr_eq(
        &world.get::<Mesh3d>(entity).unwrap().0,
        &original
    ));
    assert!(Arc::ptr_eq(
        &world.get::<StandardMaterial>(entity).unwrap().0,
        &authored.0
    ));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn lod_multiview_dither_keeps_complementary_color_and_depth_coverage() {
    verify_lod_dither(-0.2, "multiview-lod-dither");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn lod_multiview_coplanar_dither_clips_color_independently_of_depth() {
    verify_lod_dither(0.0, "multiview-lod-coplanar-dither");
}

fn verify_lod_dither(far_depth: f32, capture: &str) {
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let image =
        image_target(2 * VIEW_SIDE, VIEW_SIDE).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = scene_world();
    let near = band(&mut world, Vec2::ONE, 0.0, NEAR_COLOR, 5.0);
    let far = band(&mut world, Vec2::ONE, far_depth, FAR_COLOR, f32::INFINITY);
    world.spawn((
        LodGroup3dHandles(vec![near, far]),
        LodSettings3d {
            transition_width: 2.0,
            ..Default::default()
        },
    ));
    let transition_view = lod_view(&mut world, image, 0, 5.0);
    let near_view = lod_view(&mut world, image, VIEW_SIDE, 3.0);
    propagate_scene(&mut world);
    let packet = single_target(image, [transition_view, near_view]);
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pixels = ImageReadback::new(&gpu, image.extent()).read(&gpu, &output);
    assert_eq!(
        report.world_instances(nara_render_core::RenderFrameTarget::Image(image)),
        3
    );
    let mut outgoing = 0;
    let mut incoming = 0;
    for (x, y) in (30..66).flat_map(|y| (30..66).map(move |x| (x, y))) {
        let [red, green, _, alpha] = raster_pixel(&pixels, image.extent(), x, y);
        assert_eq!(alpha, 255);
        if red > 180 && green < 100 {
            outgoing += 1;
        } else if green > 180 && red < 100 {
            incoming += 1;
        } else {
            panic!("coverage hole or overlap at ({x}, {y}): {red}, {green}");
        }
        assert_srgb(
            raster_pixel(&pixels, image.extent(), x + VIEW_SIDE, y),
            Vec3::new(0.9, 0.06, 0.03),
            3,
        );
    }
    assert!((570..720).contains(&outgoing) && (570..720).contains(&incoming));
    capture_pixels(capture, MsaaSamples::Off, image.extent(), &pixels);
    renderer.check_errors().unwrap();
}
