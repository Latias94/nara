fn view(camera: Entity, target: RenderTarget) -> ExtractedView {
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        target,
        ViewportRect::new(0, 0, 64, 64).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn temporal(target: RenderTarget, index: u32) -> ViewTemporalContext {
    ViewTemporalContext {
        prev_world_to_clip: Mat4::IDENTITY,
        prev_relative_world_to_clip: Mat4::IDENTITY,
        prev_origin: Vec3::ZERO,
        prev_forward: Vec3::NEG_Z,
        world_origin_offset: [0.0; 3],
        time_seconds: 0.0,
        delta_seconds: 0.0,
        frame_index: index,
        reset_geometry: index == 0,
        reset_lighting: index == 0,
        target,
        target_sequence: u64::from(index) + 1,
    }
}

fn window_packet(view: ExtractedView, source: RenderFrameSourceGeneration) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(view);
    let window = Window {
        id: view.target.window_id(None).unwrap(),
        resolution: WindowResolution::new(64, 64),
        ..Window::default()
    };
    let mut builder = RenderFrameBuilder::new(source, 0, &views);
    builder.add_window(&window, true);
    builder.build().unwrap().packets()[0].clone()
}
