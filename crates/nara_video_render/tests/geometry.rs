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
