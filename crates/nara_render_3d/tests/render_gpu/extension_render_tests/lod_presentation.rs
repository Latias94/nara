use nara_asset::{Assets, Handle, allocate_anonymous_handle};

use nara_render_3d::{LodGroup3d, LodLevel3d};

use super::*;

const VIEW_SIDE: u32 = 96;
const NEAR_COLOR: Color = Color::rgb(0.9, 0.06, 0.03);
const FAR_COLOR: Color = Color::rgb(0.04, 0.8, 0.08);
const LOD_PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 4.0,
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
    max_distance: Option<f32>,
) -> LodLevel3d {
    let mesh = quad(half);
    let mesh = MeshAsset::new(
        mesh.0
            .inline_asset()
            .unwrap()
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
    LodLevel3d {
        max_distance,
        mesh: asset(world, mesh).into(),
        material: Some(unlit(color, AlphaMode::Opaque).0),
    }
}

fn lod_view(world: &mut World, image: RenderImagePacket, x: u32, distance: f32) -> ExtractedView {
    let camera = world
        .spawn(
            Camera::pbr_3d()
                .try_with_projection(LOD_PROJECTION)
                .unwrap(),
        )
        .id();
    let viewport = ViewportRect::new(x, 0, VIEW_SIDE, VIEW_SIDE).unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        LOD_PROJECTION
            .view_mapping(Mat4::from_translation(Vec3::Z * distance), viewport)
            .unwrap(),
        x as i32,
        (x == 0).then_some(Color::BLACK),
    )
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn presented_meshes_keep_each_submission_transform_layers_and_depth_behavior() {
    use nara_core::Ray3d;
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_render_core::{PresentedRay3d, RenderImageTargets, gpu::RenderTargetView};
    use nara_render_data::RenderLayers;
    use nara_window::{Window, WindowResolution};

    use nara_picking::{Pickable3d, RayPick3d, RayPickQuery3d};
    use nara_render_3d::PresentedMeshes3d;

    // Retiring this device invalidates its outstanding presentation leases.
    let gpu = crate::isolated_gpu();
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
        .get_mut::<Camera>(image_view.camera_entity)
        .unwrap()
        .render_layers = RenderLayers::ALL;
    let image_view = ExtractedView {
        view_layers: RenderLayers::ALL.mask(),
        ..image_view
    };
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
            texture_binding_view_dimension: None,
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
            Transform::from_translation(Vec3::NEG_X),
            unlit(NEAR_COLOR, AlphaMode::Opaque),
            Pickable3d::Triangles,
        ))
        .id();
    let level = band(&mut world, Vec2::splat(0.4), 0.0, FAR_COLOR, None);
    let lod = world
        .spawn((
            LodGroup3d {
                levels: vec![level],
                ..Default::default()
            },
            Transform::from_translation(Vec3::X),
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
    world.get_mut::<Transform>(ordinary).unwrap().translation.z = -1.0;
    world.entity_mut(ordinary).insert(unlit(
        NEAR_COLOR,
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
    ));
    world.get_mut::<Transform>(lod).unwrap().translation.z = -2.0;
    propagate_scene(&mut world);
    let second = submit_window(&mut renderer, &world, 2);
    // Both submissions must retain their own eligibility until presentation.
    world.entity_mut(ordinary).remove::<Pickable3d>();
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
    world.entity_mut(ordinary).insert(Pickable3d::Triangles);
    let unmarked = ray_at(rtt, Vec3::NEG_X);
    assert!(
        state
            .get(&world)
            .unwrap()
            .cast_presented(unmarked, options, RenderLayers::DEFAULT)
            .is_none()
    );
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
