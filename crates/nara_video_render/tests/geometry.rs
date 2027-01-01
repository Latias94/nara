use nara_video_render::VideoFit;
#[test]
fn cutscene_scaling() {
    let s = [640., 360.];
    let t = [320., 240.];
    for fit in [VideoFit::Fit, VideoFit::Letterbox] {
        assert_eq!(fit.rect(s, t), [0., 30., 320., 180.]);
    }
    assert_eq!(VideoFit::Stretch.rect(s, t), [0., 0., 320., 240.]);
    let [x, y, w, h] = VideoFit::Fill.rect(s, t);
    assert!(x < 0. && w > 320.);
    assert_eq!([y, h], [0., 240.]);
}

#[test]
fn distinct_players_cannot_share_a_first_generation() {
    use nara_video::*;
    let c = VideoStreamConfig {
        codec: VideoCodec::Intra,
        format: PixelFormat::Rgba8,
        coded_size: [8, 8],
        color: Default::default(),
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
    };
    let open = || {
        VideoPlayer::new(MockVideoDecoder::default(), Default::default())
            .open(c.clone())
            .unwrap()
    };
    let (a, b) = (open(), open());
    assert_eq!(a.sequence(), b.sequence());
    assert_ne!(a.instance(), b.instance());
    let texture = nara_video_render::VideoTexture::new(c, [8, 8], a, 2, false).unwrap();
    let frame = DecodedVideoFrame {
        stream_generation: b,
        pts: MediaTime(0),
        duration: std::time::Duration::ZERO,
        coded_size: [8, 8],
        display_size: [8, 8],
        visible_rect: VisibleRect::full([8, 8]),
        rotation: Rotation::R0,
        pixel_format: PixelFormat::Rgba8,
        color: Default::default(),
        storage: FrameStorage::Cpu(CpuPlanes(vec![Plane {
            bytes: vec![0; 256].into(),
            offset: 0,
            stride: 32,
            row_bytes: 32,
            rows: 8,
        }])),
    };
    assert_eq!(texture.submit(frame), Err(VideoError::StaleGeneration));
    texture.rebind(b).unwrap();
    texture.rebind(a).unwrap();
    assert_eq!(texture.rebind(a), Err(VideoError::StaleGeneration));
}

#[test]
fn decoder_errors_still_retire_the_previous_texture_generation() {
    use nara_core::MemoryPressureLevel::{Critical, Nominal};
    use nara_video::*;
    use nara_video_render::{ExternalFrameCopy, VideoTexture, WgpuRenderError};
    use std::{cell::Cell, rc::Rc};

    struct FailingDecoder {
        reset: bool,
        opened: bool,
    }
    impl VideoDecoder for FailingDecoder {
        type Lease = ();
        fn capabilities(&self) -> DecoderCapabilities {
            MockVideoDecoder::default().capabilities()
        }
        fn configure(&mut self, _: &VideoStreamConfig) -> Result<(), VideoError> {
            if std::mem::replace(&mut self.opened, true) {
                return Err(VideoError::UnsupportedCodec);
            }
            Ok(())
        }
        fn reset(&mut self, _: StreamGeneration) -> Result<(), VideoError> {
            if self.opened && self.reset {
                return Err(VideoError::Decoder);
            }
            Ok(())
        }
        fn set_output_credit(&mut self, _: usize) {}
        fn enqueue(&mut self, _: EncodedVideoPacket) -> Result<EnqueueResult, VideoError> {
            unreachable!()
        }
        fn poll_frame(&mut self) -> Result<Option<DecodedVideoFrame>, VideoError> {
            unreachable!()
        }
        fn drain_eos(&mut self) -> Result<bool, VideoError> {
            unreachable!()
        }
    }
    struct Frame(VideoTexture, Rc<Cell<usize>>);
    impl ExternalFrameCopy for Frame {
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
    }
    impl Drop for Frame {
        fn drop(&mut self) {
            let _ = self.0.stats();
            self.1.set(self.1.get() + 1);
        }
    }
    for (level, expected) in [
        (Critical, VideoError::Decoder),
        (Nominal, VideoError::UnsupportedCodec),
    ] {
        let config = VideoStreamConfig {
            codec: VideoCodec::Vp9,
            format: PixelFormat::Rgba8,
            coded_size: [8, 8],
            color: Default::default(),
            profile: 0,
            bit_depth: 8,
            codec_private: vec![],
        };
        let mut player = VideoPlayer::new(
            FailingDecoder {
                reset: level == Critical,
                opened: false,
            },
            Default::default(),
        );
        let generation = player.open(config.clone()).unwrap();
        let t = VideoTexture::new(config, [8, 8], generation, 3, true).unwrap();
        if level == Nominal {
            t.apply_memory_pressure(&mut player, Critical).unwrap();
        }
        let old = player.generation();
        let drops = Rc::new(Cell::new(0));
        let frame = || Frame(t.clone(), drops.clone());
        t.submit_external(old, frame()).unwrap();
        assert_eq!(t.apply_memory_pressure(&mut player, level), Err(expected));
        assert_ne!(old, player.generation());
        assert_eq!(drops.get(), 1);
        assert_eq!(
            t.submit_external(old, frame()),
            Err(VideoError::StaleGeneration)
        );
        t.submit_external(player.generation(), frame()).unwrap();
    }
}

#[test]
fn invalid_cutscene_dimensions_produce_empty_coverage() {
    for fit in [
        VideoFit::Fit,
        VideoFit::Fill,
        VideoFit::Letterbox,
        VideoFit::Stretch,
    ] {
        for x in [0., -1., f32::NAN, f32::INFINITY] {
            assert_eq!(fit.rect([x, 1.], [1., 1.]), [0.; 4]);
            assert_eq!(fit.rect([1., 1.], [1., x]), [0.; 4]);
        }
    }
    assert_eq!(
        VideoFit::Fill.rect([f32::MIN_POSITIVE, 1.], [f32::MAX, 1.]),
        [0.; 4]
    );
}
