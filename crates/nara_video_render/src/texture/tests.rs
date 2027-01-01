use super::*;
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

#[cfg(all(test, feature = "reference-codec", not(target_family = "wasm")))]
impl VideoTexture {
    pub(crate) fn simulate_pending_remap(
        &self,
        offset: usize,
    ) -> impl FnOnce(bool) -> bool + use<> {
        let state = self.state.borrow();
        let pool = state.pool.as_ref().unwrap();
        let index = (pool.cursor + offset) % pool.slots.len();
        let status = pool.slots[index].upload.as_ref().unwrap().status.clone();
        status.set(UploadState::Mapping);
        move |ok| {
            status.complete(ok);
            status.state() == UploadState::Retiring
        }
    }
    pub(crate) fn pending_frame(&self) -> Option<(StreamGeneration, MediaTime)> {
        let state = self.state.borrow();
        match &state.input {
            Some(Input::Cpu(f)) => Some((state.generation, f.pts)),
            _ => None,
        }
    }
}
