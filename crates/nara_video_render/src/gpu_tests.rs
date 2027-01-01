use super::*;

fn setup(
    count: usize,
) -> (
    nara_render_host::OffscreenRunner,
    VideoTexture,
    VideoStreamConfig,
) {
    use nara_render_core::{Extent2d, RenderImagePacket, RenderImageTargets, RenderPlugin};
    use nara_render_host::OffscreenRunner;
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let c = VideoStreamConfig {
        codec: VideoCodec::Intra,
        format: PixelFormat::Rgba8,
        coded_size: [32, 32],
        color: Default::default(),
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
    };
    let texture =
        VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), count, false).unwrap();
    let extent = Extent2d::new(32, 32).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, Default::default(), extent, Default::default()).unwrap();
    builder
        .app_mut()
        .add_plugins(RenderPlugin::default())
        .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(RenderImagePacket::new(texture.image(), extent).unwrap());
    let mut passes = RenderPassRegistry::default();
    passes
        .register_image_producer(texture.image(), texture.clone())
        .unwrap();
    world.insert_non_send(passes);
    (builder.start().unwrap(), texture, c)
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn pressure_retires_mapping_slots_and_rebuilds_lazily() {
    use MemoryPressureLevel::*;
    let (mut runner, t, c) = setup(3);
    let mut draw = || {
        let frame = runner.step(std::time::Duration::ZERO).unwrap();
        runner.readback_target(&frame, t.image()).unwrap()
    };
    t.submit(test_pattern(&c, 0).unwrap()).unwrap();
    assert_eq!(
        t.submit(test_pattern(&c, 1).unwrap()),
        Err(VideoError::InvalidFrame)
    );
    assert_eq!(t.stats().backpressure, 1);
    draw();
    t.set_memory_pressure(Elevated);
    assert_eq!(t.output_leases().len(), 2);
    let steady = t.stats();
    for i in 1..12 {
        t.set_memory_pressure(Elevated);
        t.submit(test_pattern(&c, i).unwrap()).unwrap();
        draw();
    }
    assert_eq!(t.stats().commits, 12);
    assert_eq!(t.stats().created_buffer_calls, steady.created_buffer_calls);
    assert_eq!(t.stats().video_pipeline_creations, 1);
    let held: Vec<_> = t
        .output_leases()
        .iter()
        .map(|w| w.upgrade().unwrap())
        .collect();
    t.submit(test_pattern(&c, 12).unwrap()).unwrap();
    let committed = draw();
    assert_eq!(t.stats().commits, 12);
    let complete = t.simulate_pending_remap(0);
    t.set_memory_pressure(Critical);
    assert!(complete(true));
    assert!(t.output_leases().is_empty());
    assert_eq!(draw(), committed);
    assert!(held.iter().all(|lease| lease.texture().is_some()));
    t.set_memory_pressure(Nominal);
    assert!(t.output_leases().is_empty());
    draw();
    assert_eq!(t.output_leases().len(), 3);
    assert_eq!(t.stats().commits, 13);
    t.set_memory_pressure(Critical);
    t.set_memory_pressure(Nominal);
    draw();
    assert!(t.output_leases().is_empty());
    assert_eq!(t.stats().video_pipeline_creations, 2);
    t.submit(test_pattern(&c, 13).unwrap()).unwrap();
    draw();
    assert_eq!(t.output_leases().len(), 3);
    drop(runner);
    assert!(t.output_leases().is_empty());
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn double_buffer_exhaustion_recovers_the_pending_frame_exactly_once() {
    let (mut runner, texture, c) = setup(2);
    let step = std::time::Duration::ZERO;
    // Alternate A and B. Fail A's original map and both repaired maps.
    for i in 0..6 {
        texture.submit(test_pattern(&c, i).unwrap()).unwrap();
        let frame = runner.step(step).unwrap();
        runner.readback_target(&frame, texture.image()).unwrap();
        assert_eq!(texture.stats().commits, u64::from(i) + 1);
        if i % 2 == 0 {
            texture.simulate_pending_remap(1)(false);
        }
    }
    assert_eq!(texture.stats().upload_rebuilds, 2);
    let pending = test_pattern(&c, 6).unwrap();
    let pts = pending.pts;
    texture.submit(pending).unwrap();
    for _ in 0..2 {
        assert_eq!(
            runner.step(step).err().unwrap().to_string(),
            VideoUploadExhausted.to_string()
        );
        assert_eq!(texture.stats().commits, 6);
    }
    texture.recover_upload_pool().unwrap();
    assert_eq!(texture.pending_frame(), Some((StreamGeneration(1), pts)));
    for _ in 0..2 {
        let out = runner.step(step).unwrap();
        runner.readback_target(&out, texture.image()).unwrap();
        assert_eq!(texture.stats().commits, 7);
    }
    assert_eq!(texture.stats().upload_rebuilds, 3);
    assert!(texture.pending_frame().is_none());
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn all_remap_retries_exhausted_can_start_a_new_repair_cycle() {
    let (mut runner, texture, c) = setup(2);
    let step = std::time::Duration::ZERO;
    for i in 0..6 {
        texture.submit(test_pattern(&c, i).unwrap()).unwrap();
        if i >= 2 {
            assert_eq!(
                runner.step(step).err().unwrap().to_string(),
                VideoUploadExhausted.to_string()
            );
        }
        let frame = runner.step(step).unwrap();
        runner.readback_target(&frame, texture.image()).unwrap();
        assert_eq!(texture.stats().commits, u64::from(i) + 1);
        texture.simulate_pending_remap(1)(false);
    }
    assert_eq!(texture.stats().upload_rebuilds, 4);
    texture.submit(test_pattern(&c, 6).unwrap()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            runner.step(step).err().unwrap().to_string(),
            VideoUploadExhausted.to_string()
        );
        assert_eq!(texture.stats().commits, 6);
    }
    texture.recover_upload_pool().unwrap();
    for _ in 0..2 {
        let frame = runner.step(step).unwrap();
        runner.readback_target(&frame, texture.image()).unwrap();
        assert_eq!(texture.stats().commits, 7);
    }
    assert_eq!(texture.stats().upload_rebuilds, 5);
    assert_eq!(texture.stats().video_pipeline_creations, 1);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn failed_remap_is_skipped_then_repaired_without_rebuilding_the_pool() {
    let (mut runner, texture, c) = setup(3);
    for i in 0..4 {
        if i == 1 {
            texture.simulate_pending_remap(0)(false);
        }
        texture.submit(test_pattern(&c, i).unwrap()).unwrap();
        let out = runner.step(std::time::Duration::ZERO).unwrap();
        runner.readback_target(&out, texture.image()).unwrap();
        let stats = texture.stats();
        assert_eq!(stats.commits, u64::from(i) + 1);
        assert_eq!(stats.remap_failures, u64::from(i >= 1));
        assert_eq!(stats.upload_rebuilds, u64::from(i >= 2));
        assert_eq!(stats.video_pipeline_creations, 1);
    }
    for offset in 0..3 {
        texture.simulate_pending_remap(offset)(false);
    }
    texture.submit(test_pattern(&c, 4).unwrap()).unwrap();
    let error = runner.step(std::time::Duration::ZERO).err().unwrap();
    assert_eq!(error.to_string(), VideoUploadExhausted.to_string());
    assert_eq!(texture.stats().commits, 4);
    let out = runner.step(std::time::Duration::ZERO).unwrap();
    runner.readback_target(&out, texture.image()).unwrap();
    assert_eq!(texture.stats().commits, 5);
    assert_eq!(texture.stats().upload_rebuilds, 2);
    assert_eq!(texture.stats().video_pipeline_creations, 1);
}
