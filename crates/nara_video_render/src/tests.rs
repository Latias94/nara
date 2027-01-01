use super::*;
use crate::video_limits_for_budget;

#[test]
fn video_player_and_texture_share_budget_limits() {
    use RenderBudgetPreset::*;
    let config = VideoStreamConfig {
        codec: VideoCodec::Vp9,
        coded_size: [2048, 2048], // 16 MiB per RGBA frame.
        format: PixelFormat::Rgba8,
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
        color: Default::default(),
    };
    let platform = VideoLimits::default();
    for (preset, mib, slots, divisor) in [
        (CompactTbdr, 24, 2, 4),
        (BalancedUma, 48, 3, 2),
        (Desktop, 96, 3, 1),
    ] {
        let budget = RenderMemoryBudget::for_preset(preset);
        let limits = video_limits_for_budget(&budget);
        assert_eq!(limits.decoded_bytes, mib << 20);
        assert_eq!(limits.max_decoded_frames, slots);
        assert_eq!(
            limits.max_encoded_packets,
            platform.max_encoded_packets / divisor
        );
        assert_eq!(limits.encoded_bytes, platform.encoded_bytes / divisor);
        let texture = VideoTexture::for_budget(
            config.clone(),
            config.coded_size,
            StreamGeneration(1),
            &budget,
            false,
        )
        .unwrap();
        assert_eq!(texture.state.borrow().configured_slots, slots);
        let decoder = MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        };
        let mut player = VideoPlayer::new(decoder, limits);
        if preset == CompactTbdr {
            assert_eq!(
                player.open(config.clone()),
                Err(VideoError::InsufficientOutputWindow { required: 2 })
            );
        } else {
            player.open(config.clone()).unwrap();
        }
    }
    for (slots, expected) in [
        (None, 3),
        (Some(0), 2),
        (Some(1), 2),
        (Some(2), 2),
        (Some(3), 3),
        (Some(usize::MAX), 3),
    ] {
        let budget = RenderMemoryBudget {
            video_upload_slots: slots,
            video_decoded_budget_bytes: Some(0),
            ..RenderMemoryBudget::desktop()
        };
        let limits = video_limits_for_budget(&budget);
        assert_eq!(limits.max_decoded_frames, expected);
        let mut player = VideoPlayer::new(MockVideoDecoder::default(), limits);
        assert_eq!(player.open(config.clone()), Err(VideoError::Budget));
    }
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), platform);
    let g = player.open(config.clone()).unwrap();
    let t = VideoTexture::new(config.clone(), config.coded_size, g, 3, false).unwrap();
    use MemoryPressureLevel::*;
    for (level, slots) in [(Elevated, 2), (Critical, 0), (Nominal, 3)] {
        t.apply_memory_pressure(&mut player, level).unwrap();
        let state = t.state.borrow();
        assert_eq!(state.generation, player.generation());
        assert_eq!(player.poster(), level == Critical);
        assert_eq!(state.target_slots(), slots);
    }
    let budget = RenderMemoryBudget {
        video_decoded_budget_bytes: Some(12 << 20),
        video_upload_slots: Some(2),
        ..RenderMemoryBudget::desktop()
    };
    let limits = video_limits_for_budget(&budget);
    assert_eq!(limits.decoded_bytes, 12 << 20);
    assert_eq!(limits.max_decoded_frames, 2);
    assert_eq!(limits.max_encoded_packets, platform.max_encoded_packets);
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), limits);
    assert_eq!(player.open(config), Err(VideoError::Budget));
}

#[test]
fn external_drop_can_inspect_reset_and_clear() {
    struct Reentrant(VideoTexture, Rc<std::cell::Cell<usize>>);
    impl ExternalFrameCopy for Reentrant {
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<()> {
            unreachable!()
        }
    }
    impl Drop for Reentrant {
        fn drop(&mut self) {
            let _ = self.0.stats();
            self.1.set(self.1.get() + 1);
        }
    }
    let c = VideoStreamConfig {
        codec: VideoCodec::Vp9,
        coded_size: [8, 8],
        format: PixelFormat::Rgba8,
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
        color: Default::default(),
    };
    let mut texture = VideoTexture::new(c, [8, 8], StreamGeneration(1), 2, true).unwrap();
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    for g in 1..=2 {
        texture
            .submit_external(
                StreamGeneration(g),
                Reentrant(texture.clone(), count.clone()),
            )
            .unwrap();
        if g == 1 {
            texture.reset(StreamGeneration(2)).unwrap();
        } else {
            texture.clear_caches();
        }
        assert_eq!(count.get(), g as usize);
    }
    let observer = texture.observe();
    texture
        .submit_external(
            StreamGeneration(2),
            Reentrant(texture.clone(), count.clone()),
        )
        .unwrap();
    drop(texture);
    assert_eq!(count.get(), 3);
    assert!(observer.stats().is_none());
}

#[test]
fn single_remap_failure_does_not_hide_healthy_slots() {
    let states = [
        UploadStatus::new(),
        UploadStatus::new(),
        UploadStatus::new(),
    ];
    states[0].set(UploadState::Mapping);
    states[0].complete(false);
    states[1].set(UploadState::Mapping);
    let select =
        || ready_slots(0, states.len(), |i| states[i].state() == UploadState::Ready).next();
    assert_eq!(select(), Some(2));
    states[0].set(UploadState::Retiring);
    states[0].complete(true);
    states[1].complete(true);
    assert_eq!(select(), Some(1));
    assert_eq!(states[0].state(), UploadState::Retiring);
}

#[cfg(all(feature = "reference-codec", not(target_family = "wasm")))]
pub(crate) mod gpu_tests {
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
    pub(crate) fn pressure_retires_mapping_slots_and_rebuilds_lazily() {
        use MemoryPressureLevel::*;
        let (mut runner, t, c) = setup(3);
        let mut draw = || {
            let frame = runner.step(std::time::Duration::ZERO).unwrap();
            runner.readback_target(&frame, t.image()).unwrap()
        };
        t.submit(test_pattern(&c, 0).unwrap()).unwrap();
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
        let status = t.state.borrow().pool.as_ref().unwrap().slots[0]
            .upload
            .as_ref()
            .unwrap()
            .status
            .clone();
        status.set(UploadState::Mapping);
        t.set_memory_pressure(Critical);
        status.complete(true);
        assert_eq!(status.state(), UploadState::Retiring);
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
    }
    pub(crate) fn double_buffer_exhaustion_recovers_the_pending_frame_exactly_once() {
        let (mut runner, texture, c) = setup(2);
        let step = std::time::Duration::ZERO;
        // Alternate A and B. Fail A's original map and both repaired maps.
        for i in 0..6 {
            texture.submit(test_pattern(&c, i).unwrap()).unwrap();
            let frame = runner.step(step).unwrap();
            runner.readback_target(&frame, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, u64::from(i) + 1);
            if i % 2 == 0 {
                let state = texture.state.borrow();
                let a = state.pool.as_ref().unwrap().slots[0]
                    .upload
                    .as_ref()
                    .unwrap();
                a.status.set(UploadState::Mapping);
                a.status.complete(false);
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
        assert_eq!(texture.state.borrow().generation, StreamGeneration(1));
        assert!(matches!(&texture.state.borrow().input,Some(Input::Cpu(f)) if f.pts == pts));
        for _ in 0..2 {
            let out = runner.step(step).unwrap();
            runner.readback_target(&out, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, 7);
        }
        assert_eq!(texture.stats().upload_rebuilds, 3);
        assert!(texture.state.borrow().input.is_none());
    }
    pub(crate) fn all_remap_retries_exhausted_can_start_a_new_repair_cycle() {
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
            let state = texture.state.borrow();
            let pool = state.pool.as_ref().unwrap();
            let committed = &pool.slots[1 - pool.cursor];
            let status = &committed.upload.as_ref().unwrap().status;
            status.set(UploadState::Mapping);
            status.complete(false);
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
    pub(crate) fn failed_remap_is_skipped_then_repaired_without_rebuilding_the_pool() {
        let (mut runner, texture, c) = setup(3);
        for i in 0..4 {
            if i == 1 {
                let state = texture.state.borrow();
                let pool = state.pool.as_ref().unwrap();
                let status = &pool.slots[pool.cursor].upload.as_ref().unwrap().status;
                status.set(UploadState::Mapping);
                status.complete(false);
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
        {
            let state = texture.state.borrow();
            for slot in &state.pool.as_ref().unwrap().slots {
                let status = &slot.upload.as_ref().unwrap().status;
                status.set(UploadState::Mapping);
                status.complete(false);
            }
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
}
