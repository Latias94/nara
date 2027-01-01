const CASCADE_RESOLUTION: u32 = 128;
const CASCADE_PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 3.2,
    near: 0.25,
    far: 16.0,
};

fn oblique_cascade_scene() -> (World, RenderImagePacket, ExtractedView) {
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: CASCADE_RESOLUTION,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.51) * Quat::from_rotation_x(-0.63),
            ..Default::default()
        },
    ));
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        world.spawn(HdrSettings::linear()).id(),
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        CASCADE_PROJECTION
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap(),
        0,
        Some(Color::BLACK),
    );
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    (world, image, view)
}

fn cascade_frame(
    image: RenderImagePacket,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    eye: Vec3,
) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        mapping: CASCADE_PROJECTION
            .view_mapping(Mat4::from_translation(eye), view.viewport)
            .unwrap()
            .into(),
        ..view
    });
    build_image_render_frame_packet(generation, frame, &views, image)
        .unwrap()
        .unwrap()
}

fn proxy_outlier() -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(
            Vec3::new(1.0e38, 0.1, 0.1),
            Quat::IDENTITY,
            Vec3::X * 3.25e38,
        ),
        ..Default::default()
    }
}
