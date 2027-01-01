pub(super) fn feature_frame(world: &mut World) -> RenderFramePacket {
    use nara_core::{Color, Mat4};
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, build_image_render_frame_packet,
    };

    use nara_render_data::{Camera, CameraProjection};

    let camera = world.spawn(Camera::pbr_3d()).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::new(0, 0, extent.width, extent.height).unwrap();
    let mut extracted = ExtractedViews::default();
    extracted.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: None,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap()
}
