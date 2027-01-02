fn batch_frame(world: &mut World) -> RenderFramePacket {
    batch_frame_for(world, RenderLayers::DEFAULT)
}
fn batch_frame_for(world: &mut World, layers: RenderLayers) -> RenderFramePacket {
    let camera = world
        .spawn(Camera::pbr_3d().with_render_layers(layers))
        .id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mapping = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 20.0,
    }
    .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
    .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: layers.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: mapping.into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}
