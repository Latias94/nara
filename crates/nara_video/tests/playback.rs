use nara_video::{demux::*, *};
use std::{
    io::{Cursor, Read, Seek, SeekFrom},
    time::Duration,
};
fn el(id: u32, b: &[u8]) -> Vec<u8> {
    let mut v = id
        .to_be_bytes()
        .into_iter()
        .skip_while(|n| *n == 0)
        .collect::<Vec<_>>();
    v.extend((0x10000000 | b.len() as u32).to_be_bytes());
    v.extend(b);
    v
}
fn webm(extra: &[u8]) -> Vec<u8> {
    webm_cues(extra, false)
}
fn webm_cues(extra: &[u8], two: bool) -> Vec<u8> {
    let head = el(0x1a45dfa3, &el(0x4282, b"webm"));
    let track = el(
        0xae,
        &[
            el(0xd7, &[1]),
            el(0x83, &[1]),
            el(0x86, b"V_VP9"),
            el(0xe0, &[el(0xb0, &[32]), el(0xba, &[32])].concat()),
        ]
        .concat(),
    );
    let tracks = el(0x1654ae6b, &track);
    let cluster = el(
        0x1f43b675,
        &[
            el(0xe7, &[0]),
            el(0xa3, &[129, 0, 0, 128, 1, 2]),
            el(
                0xa0,
                &[el(0xa1, &[129, 0, 30, 0, 3]), el(0xfb, &[255])].concat(),
            ),
            el(0xa0, &el(0xa1, &[129, 0, 60, 0, 4])),
        ]
        .concat(),
    );
    let point = |time: &[u8], offset: usize| {
        el(
            0xbb,
            &[
                el(0xb3, time),
                el(0xb7, &[el(0xf7, &[1]), el(0xf1, &[offset as u8])].concat()),
            ]
            .concat(),
        )
    };
    let mut points = point(&[0], tracks.len());
    let mut cluster = cluster;
    if two {
        let time = 1000u16.to_be_bytes();
        points.extend(point(&time, tracks.len() + cluster.len()));
        cluster.extend(el(
            0x1f43b675,
            &[el(0xe7, &time), el(0xa3, &[129, 0, 0, 128, 4])].concat(),
        ));
    }
    let cues = el(0x1c53bb6b, &points);
    [
        head,
        el(
            0x18538067,
            &[tracks, cluster, cues, extra.to_vec()].concat(),
        ),
    ]
    .concat()
}
fn parse(b: &[u8]) -> Result<Vec<Packet>, DemuxError> {
    let mut d = WebmDemuxer::new(Cursor::new(b), Default::default())?;
    let mut p = vec![];
    loop {
        match d.poll()? {
            DemuxStep::End => return Ok(p),
            DemuxStep::Yield => {}
            DemuxStep::Packet(packet) => p.push(packet),
        }
    }
}
#[test]
fn malformed() {
    let b = webm(&[]);
    for n in 0..b.len() {
        assert!(parse(&b[..n]).is_err(), "{n}")
    }
    for n in [0, 1, 2, 3, 4, 7, 8, 15] {
        let mut bad = b.clone();
        bad[0] = n;
        assert!(parse(&bad).is_err())
    }
    let mut deep = vec![];
    for _ in 0..13 {
        deep = el(0xe0, &deep)
    }
    assert!(parse(&webm(&deep)).is_err());
    for extra in [
        vec![0xa3, 1, 127, 255, 255, 255, 255, 255, 255],
        vec![0x86, 255],
        el(0x63a2, &vec![0; 65537]),
        el(0x6d80, &[]),
        el(0xa3, &vec![1; (8 << 20) + 1]),
    ] {
        assert!(parse(&webm(&extra)).is_err())
    }
    assert!(rescale(u64::MAX, 1, u64::MAX).is_err());
    assert_eq!(rescale(1, -2, 1000000), Ok(-1000))
}
struct Missing {
    c: Cursor<Vec<u8>>,
    end: u64,
}
impl Seek for Missing {
    fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
        self.c.seek(p)
    }
}
impl Read for Missing {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = b
            .len()
            .min(self.end.saturating_sub(self.c.position()) as usize);
        if n == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        self.c.read(&mut b[..n])
    }
}
#[test]
fn incremental_and_seek() {
    let b = webm(&[]);
    let mut d = WebmDemuxer::new(
        Missing {
            c: Cursor::new(b),
            end: 0,
        },
        Default::default(),
    )
    .unwrap();
    let mut pts = vec![];
    loop {
        match d.poll() {
            Err(DemuxError::NeedSegment(off)) => d.reader_mut().end = off + 1,
            Ok(DemuxStep::Packet(p)) => pts.push((p.pts_us, p.keyframe)),
            Ok(DemuxStep::End) => break,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(pts, [(0, true), (30000, false), (60000, true)]);
    let mut hidden = webm(&[]);
    let flags = hidden
        .windows(6)
        .position(|w| w == [129, 0, 0, 128, 1, 2])
        .unwrap()
        + 3;
    hidden[flags] |= 8;
    let packets = parse(&hidden).unwrap();
    assert!(packets[0].invisible);
    assert!(!packets[1].invisible);
    assert_eq!(d.seek(45000).unwrap().pts_us, 0);
    assert!(matches!(
        d.poll(),
        Ok(DemuxStep::Packet(Packet { pts_us: 0, .. }))
    ))
}
fn config() -> VideoStreamConfig {
    VideoStreamConfig {
        codec: VideoCodec::Intra,
        format: PixelFormat::Rgba8,
        coded_size: [31, 15],
        profile: 0,
        bit_depth: 8,
        color: Default::default(),
        codec_private: vec![],
    }
}
fn packet(generation: StreamGeneration, pts: i64) -> EncodedVideoPacket {
    EncodedVideoPacket {
        generation,
        pts: MediaTime(pts),
        track: 1,
        dts: None,
        keyframe: true,
        data: vec![1].into(),
        duration: Duration::from_micros(10),
    }
}
#[test]
fn generations_and_budgets() {
    use VideoState::*;
    let mock = MockVideoDecoder {
        delay: 3,
        reorder: true,
        backpressure: 1,
        stale_once: true,
        ..Default::default()
    };
    let live = mock.live.clone();
    let mut player = VideoPlayer::new(mock, Default::default());
    assert!(player.play().is_err());
    let g = player.open(config()).unwrap();
    assert!(player.open(config()).is_err());
    player.play().unwrap();
    for i in 0..16 {
        assert!(matches!(
            player.enqueue(packet(g, i)),
            Ok(EnqueueResult::Accepted)
        ))
    }
    assert!(matches!(
        player.enqueue(packet(g, 16)),
        Ok(EnqueueResult::Backpressure(_))
    ));
    for _ in 0..8 {
        player.pump().unwrap();
        assert!(live.get() <= 3)
    }
    assert_eq!(player.buffered(), 3);
    assert_eq!(player.state(), Playing);
    player.pause().unwrap();
    player.memory_pressure(false).unwrap();
    assert_eq!(live.get(), 0);
    assert_eq!(
        player.enqueue(packet(g, 0)).unwrap_err(),
        VideoError::StaleGeneration
    );
    let g = player.seek(MediaTime(11)).unwrap();
    player.play().unwrap();
    for i in [0, 10, 20] {
        player.enqueue(packet(g, i)).unwrap();
    }
    player.end_of_stream(g).unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(11));
    let mut got = vec![];
    for _ in 0..10 {
        player.pump().unwrap();
        assert!(live.get() <= 1);
        if let Some(f) = player.present(&mut clock, Duration::ZERO).unwrap() {
            got.push(f.pts.0)
        }
    }
    assert_eq!(got, [10, 20]);
    assert_eq!(player.state(), Ended);
    player.seek(MediaTime(5)).unwrap();
    player.memory_pressure(true).unwrap();
    assert!(player.poster());
    let stopped = player.generation();
    player.background(true).unwrap();
    player.background(false).unwrap();
    assert!(player.poster());
    assert_eq!(player.generation(), stopped);
    player.relieve_memory_pressure().unwrap();
    assert!(!player.poster());
    assert_eq!(player.state(), Seeking);
    assert_eq!(player.preroll_target(), Some(MediaTime(5)));
    player.close().unwrap();
    let g_open = player.open(config()).unwrap();
    assert!(g_open > g);
    assert_eq!(player.state(), Buffering);
    player.background(true).unwrap();
    assert_eq!(player.state(), Paused);
    player.background(false).unwrap();
    assert_eq!(player.state(), Seeking);
    let g_recover = player.generation();
    player.enqueue(packet(g_recover, 0)).unwrap();
    player.enqueue(packet(g_recover, 1)).unwrap();
    player.pump().unwrap();
    assert_eq!(player.state(), Ready);
    player.close().unwrap();
    assert!(player.open(config()).unwrap() > g_recover);
    assert!(StreamGeneration(u64::MAX).next().is_err());
    let mut limited = VideoPlayer::new(
        MockVideoDecoder::default(),
        VideoLimits {
            decoded_bytes: 8,
            ..Default::default()
        },
    );
    assert!(limited.open(config()).is_err());
    assert_eq!(limited.state(), Failed)
}
#[test]
fn clock_bands() {
    use SyncAction::*;
    let g = StreamGeneration(3);
    let mut clock = MediaClock::new(MediaClockMode::AudioMaster, g, 5, MediaTime(0));
    let ms = Duration::from_millis;
    let z = ms(0);
    let sample = AudioClockSample {
        generation: g,
        audio_epoch: 4,
        running: true,
        source_position: ms(8),
        output_latency: Some(ms(8)),
    };
    assert_eq!(clock.advance(z, z, Some(sample)), None);
    assert_eq!(clock.decide(MediaTime(0), z, z), Hold);
    assert_eq!(
        clock.advance(
            z,
            z,
            Some(AudioClockSample {
                audio_epoch: 5,
                ..sample
            })
        ),
        Some(MediaTime(0))
    );
    for (t, a) in [
        (20000, Present),
        (20001, NudgeBack),
        (-50000, NudgeForward),
        (50001, Hold),
        (-100000, Drop),
    ] {
        assert_eq!(clock.decide(MediaTime(t), z, z), a)
    }
    for (t, a) in [(0, Hold), (249, Hold), (250, Resync)] {
        assert_eq!(clock.decide(MediaTime(100001), z, ms(t)), a)
    }
    for (t, a) in [(300, Drop), (300, Drop), (550, Drop), (551, Resync)] {
        assert_eq!(clock.decide(MediaTime(-100001), z, ms(t)), a);
    }
    assert_eq!(clock.advance(z, z, None), None);
    assert_eq!(clock.decide(MediaTime(0), z, z), Hold);
    clock.mode = MediaClockMode::GameScaled;
    assert_eq!(clock.advance(ms(1), ms(4), None), Some(MediaTime(4000)));
}
#[cfg(feature = "reference-codec")]
#[test]
fn lossless_and_truncated() {
    for format in [PixelFormat::Rgba8, PixelFormat::I420, PixelFormat::Nv12] {
        let c = VideoStreamConfig { format, ..config() };
        let f = test_pattern(&c, 2).unwrap();
        let b = IntraVideoDecoder::encode(&f).unwrap();
        let decode = |b: &[u8]| IntraVideoDecoder::decode(&c, StreamGeneration(1), b);
        assert_eq!(&b[..6], b"NVI0\x01\x00");
        for version in [0u16, 2, 257, u16::MAX] {
            let mut invalid = b.clone();
            invalid[4..6].copy_from_slice(&version.to_le_bytes());
            assert_eq!(decode(&invalid).unwrap_err(), VideoError::InvalidPacket);
        }
        let d = decode(&b).unwrap();
        let (FrameStorage::Cpu(a), FrameStorage::Cpu(z)) = (f.storage, d.storage) else {
            panic!()
        };
        for (x, y) in a.0.iter().zip(z.0) {
            assert_eq!(x.bytes, y.bytes)
        }
        assert!(decode(&b[..b.len() - 1]).is_err());
        for field in [56..58, 28..32, 52..56] {
            let mut damaged = b.clone();
            damaged[field.clone()].fill(255);
            assert!(decode(&damaged).is_err(), "field {field:?}");
        }
    }
}

#[test]
fn seek_abandons_partial_block_group_and_explicit_duration() {
    let group = el(
        0xa0,
        &[
            el(0x9b, &[77]),
            el(0xfb, &[255]),
            el(0x75a2, &[5]),
            el(0xa1, &[129, 0, 0, 0, 1, 2]),
        ]
        .concat(),
    );
    let bytes = webm(&el(0x1f43b675, &[el(0xe7, &[90]), group].concat()));
    let end = bytes.len() as u64 - 1;
    let mut d = WebmDemuxer::new(
        Missing {
            c: Cursor::new(bytes),
            end,
        },
        Default::default(),
    )
    .unwrap();
    for _ in 0..3 {
        assert!(matches!(d.poll(), Ok(DemuxStep::Packet(_))))
    }
    assert_eq!(d.poll().unwrap_err(), DemuxError::NeedSegment(end));
    d.seek(0).unwrap();
    let DemuxStep::Packet(p) = d.poll().unwrap() else {
        panic!()
    };
    assert_eq!(
        (p.pts_us, p.duration_us, p.discard_padding_ns, p.keyframe),
        (0, None, 0, true)
    );
    let zero = el(
        0xa0,
        &[el(0x9b, &[0]), el(0xa1, &[129, 0, 0, 0, 1])].concat(),
    );
    let packets = parse(&webm(&el(0x1f43b675, &[el(0xe7, &[90]), zero].concat()))).unwrap();
    assert_eq!(packets.last().unwrap().duration_us, Some(0));
}
#[test]
fn low_rate_and_variable_duration_frames_hold_without_resync() {
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), Default::default());
    let g = player.open(config()).unwrap();
    player.play().unwrap();
    for (pts, len) in [(0, 1000), (1000000, 2500), (3500000, 20)] {
        let mut p = packet(g, pts);
        p.duration = Duration::from_millis(len);
        player.enqueue(p).unwrap();
    }
    player.pump().unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
    for ms in (0..=3500).step_by(100) {
        clock.position = MediaTime(ms * 1000);
        let f = player
            .present(&mut clock, Duration::from_millis(ms as u64))
            .unwrap();
        assert_eq!(f.is_some(), matches!(ms, 0 | 1000 | 3500));
        assert_eq!(player.generation(), g);
    }
}

#[test]
fn one_resident_byte_advances_across_headers_and_seek_validation() {
    struct Single(Missing);
    impl Seek for Single {
        fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(p)
        }
    }
    impl Read for Single {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.0.c.position() + 1 != self.0.end {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.0.read(b)
        }
    }
    let bytes = webm(&[]);
    let limit = bytes.len() + 10;
    let mut d = WebmDemuxer::new(
        Single(Missing {
            c: Cursor::new(bytes),
            end: 0,
        }),
        Default::default(),
    )
    .unwrap();
    let mut count = 0;
    for _ in 0..limit {
        match d.poll() {
            Err(DemuxError::NeedSegment(at)) => {
                assert!(at >= d.reader_mut().0.end);
                d.reader_mut().0.end = at + 1;
            }
            Ok(DemuxStep::Packet(_)) => count += 1,
            Ok(DemuxStep::End) => break,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(count, 3);
    let cue = d.cues[0];
    let mut validated = false;
    for _ in 0..limit {
        match if validated {
            d.poll()
        } else {
            d.seek_to(cue).map(|()| {
                validated = true;
                DemuxStep::Yield
            })
        } {
            Err(DemuxError::NeedSegment(at)) => d.reader_mut().0.end = at + 1,
            Ok(DemuxStep::Packet(p)) => {
                assert_eq!(p.pts_us, 0);
                return;
            }
            Ok(DemuxStep::Yield) => {}
            other => panic!("{other:?}"),
        }
    }
    panic!("seek stalled");
}

#[test]
fn delayed_decoder_separates_input_window_from_single_frame_credit() {
    let decoder = || MockVideoDecoder {
        input_window: 2,
        ..Default::default()
    };
    let limits = |max_encoded_packets| VideoLimits {
        max_decoded_frames: 1,
        max_encoded_packets,
        ..Default::default()
    };
    let mut impossible = VideoPlayer::new(decoder(), limits(1));
    assert_eq!(
        impossible.open(config()),
        Err(VideoError::InsufficientInputWindow { required: 2 })
    );
    let mut player = VideoPlayer::new(decoder(), limits(2));
    let g = player.open(config()).unwrap();
    player.play().unwrap();
    for pts in [0, 1] {
        assert!(matches!(
            player.enqueue(packet(g, pts)),
            Ok(EnqueueResult::Accepted)
        ));
        player.pump().unwrap();
    }
    assert_eq!(player.buffered(), 1);
    player.end_of_stream(g).unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
    let mut displayed = Vec::new();
    for _ in 0..8 {
        player.pump().unwrap();
        if let Some(f) = player.present(&mut clock, Duration::ZERO).unwrap() {
            displayed.push(f.pts.0);
        }
    }
    assert_eq!(displayed, [0, 1]);
    assert_eq!(player.state(), VideoState::Ended);
}
#[test]
fn nonresponsive_backend_cannot_wait_forever_at_eos() {
    let mut player = VideoPlayer::new(
        MockVideoDecoder {
            backpressure: usize::MAX,
            ..Default::default()
        },
        Default::default(),
    );
    let g = player.open(config()).unwrap();
    player.play().unwrap();
    player.enqueue(packet(g, 0)).unwrap();
    player.end_of_stream(g).unwrap();
    assert_eq!(
        (0..300).find_map(|_| player.pump().err()),
        Some(VideoError::DecoderStalled)
    );
    assert_eq!(player.state(), VideoState::Failed);
}

#[test]
fn trailing_cues_survive_repeated_full_scans() {
    let mut d = WebmDemuxer::new(Cursor::new(webm_cues(&[], true)), Default::default()).unwrap();
    for pass in 0..4 {
        if pass > 0 {
            d.seek(0).unwrap();
        }
        let mut packets = 0;
        while !matches!(d.poll().unwrap(), DemuxStep::End) {
            packets += 1;
        }
        assert_eq!(packets, 4);
        assert_eq!(
            d.cues.iter().map(|c| c.pts_us).collect::<Vec<_>>(),
            [0, 1_000_000]
        );
    }
}

#[test]
fn callback_and_external_lease_waits_are_not_decode_stalls() {
    let mut p = VideoPlayer::new(
        MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        },
        VideoLimits {
            max_decoded_frames: 1,
            ..Default::default()
        },
    );
    assert_eq!(
        p.open(config()),
        Err(VideoError::InsufficientOutputWindow { required: 2 })
    );
    for wait in [DecoderWait::ExternalLease, DecoderWait::Callback] {
        let mut p = VideoPlayer::new(
            MockVideoDecoder {
                wait,
                backpressure: 300,
                input_window: 2,
                ..Default::default()
            },
            Default::default(),
        );
        let g = p.open(config()).unwrap();
        p.play().unwrap();
        for t in 0..3 {
            assert!(matches!(
                p.enqueue(packet(g, t)),
                Ok(EnqueueResult::Accepted)
            ));
        }
        p.end_of_stream(g).unwrap();
        for _ in 0..305 {
            p.pump().unwrap();
        }
        assert_eq!(p.buffered(), 3);
    }
}

#[test]
fn presented_lease_pauses_stall_watchdog_until_release() {
    let decoder = MockVideoDecoder {
        lease_limit: Some(1),
        ..Default::default()
    };
    let live = decoder.live.clone();
    let mut p = VideoPlayer::new(
        decoder,
        VideoLimits {
            max_decoded_frames: 1,
            ..Default::default()
        },
    );
    let g = p.open(config()).unwrap();
    p.play().unwrap();
    for t in 0..2 {
        assert!(matches!(
            p.enqueue(packet(g, t)),
            Ok(EnqueueResult::Accepted)
        ));
    }
    p.end_of_stream(g).unwrap();
    p.pump().unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
    let first = p.present(&mut clock, Duration::ZERO).unwrap().unwrap();
    for _ in 0..512 {
        p.pump().unwrap();
    }
    assert_eq!(p.buffered(), 0);
    assert_eq!(live.get(), 1);
    drop(first);
    p.pump().unwrap();
    assert_eq!(
        p.present(&mut clock, Duration::ZERO)
            .unwrap()
            .unwrap()
            .pts
            .0,
        1
    );
    p.pump().unwrap();
    assert_eq!(p.state(), VideoState::Ended);
    assert_eq!(live.get(), 0);
}

#[test]
fn pressure_respects_decoder_window_and_restores_user_limits() {
    let mut p = VideoPlayer::new(
        MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        },
        Default::default(),
    );
    p.open(config()).unwrap();
    p.play().unwrap();
    for severe in [false, true] {
        p.memory_pressure(severe).unwrap();
        assert_eq!(p.state(), VideoState::Paused);
        assert!(p.poster());
        p.pump().unwrap();
        p.relieve_memory_pressure().unwrap();
        assert!(!p.poster());
        for i in 0..3 {
            p.enqueue(packet(p.generation(), i)).unwrap();
        }
        p.pump().unwrap();
        assert_eq!(p.buffered(), 3);
        p.memory_pressure(severe).unwrap();
        p.close().unwrap();
        p.open(config()).unwrap();
        p.play().unwrap();
    }
}
#[test]
fn invisible_prefix_and_last_presentation_deadline() {
    let mut p = VideoPlayer::new(
        MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        },
        Default::default(),
    );
    let g = p.open(config()).unwrap();
    p.play().unwrap();
    p.loop_start = Some(MediaTime(0));
    for i in 0..5 {
        assert!(matches!(
            p.enqueue_picture(packet(g, i), true),
            Ok(EnqueueResult::Accepted)
        ));
    }
    let mut f = packet(g, 0);
    f.duration = Duration::from_secs(1);
    p.enqueue(f).unwrap();
    p.end_of_stream(g).unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
    p.pump().unwrap();
    assert_eq!(
        p.present(&mut clock, Duration::ZERO)
            .unwrap()
            .unwrap()
            .duration,
        Duration::from_secs(1)
    );
    for t in [1, 999999, 1000000] {
        clock.position = MediaTime(t);
        p.pump().unwrap();
        p.present(&mut clock, Duration::ZERO).unwrap();
        assert_eq!(p.generation() == g, t < 1000000);
    }
}
#[test]
fn clock_is_independent_of_frame_partition() {
    for mode in [MediaClockMode::Monotonic, MediaClockMode::GameScaled] {
        for hz in [1, 60, 120, 144] {
            let mut clock = MediaClock::new(mode, StreamGeneration(1), 0, MediaTime(0));
            for i in 0..hz {
                let ns = |n| n * 1_000_000_000u64 / hz;
                let d = Duration::from_nanos(ns(i + 1) - ns(i));
                clock.advance(d, d, None);
            }
            assert_eq!(clock.position, MediaTime(1_000_000));
        }
    }
}
#[test]
fn shared_planes_are_charged_once() {
    let bytes: std::sync::Arc<[u8]> = vec![0; 24].into();
    let plane = |offset, stride| Plane {
        bytes: bytes.clone(),
        offset,
        stride,
        row_bytes: stride,
        rows: stride,
    };
    let f: DecodedVideoFrame = DecodedVideoFrame {
        coded_size: [4, 4],
        display_size: [4, 4],
        visible_rect: VisibleRect::full([4, 4]),
        rotation: Rotation::R0,
        stream_generation: StreamGeneration(1),
        pts: MediaTime(0),
        duration: Duration::ZERO,
        pixel_format: PixelFormat::I420,
        color: Default::default(),
        storage: FrameStorage::Cpu(CpuPlanes(vec![plane(0, 4), plane(16, 2), plane(20, 2)])),
    };
    assert_eq!(f.validate(), Ok(24));
}
#[cfg(feature = "reference-codec")]
#[test]
fn intra_preserves_presentation_geometry() {
    let c = config();
    let mut f = test_pattern(&c, 0).unwrap();
    f.visible_rect = VisibleRect {
        x: 2,
        y: 1,
        width: 13,
        height: 10,
    };
    f.rotation = Rotation::R270;
    f.display_size = [40, 52];
    let d = IntraVideoDecoder::decode(
        &c,
        StreamGeneration(1),
        &IntraVideoDecoder::encode(&f).unwrap(),
    )
    .unwrap();
    assert_eq!(
        (d.visible_rect, d.rotation, d.display_size),
        (f.visible_rect, f.rotation, f.display_size)
    );
}

#[test]
fn fractional_frame_spans_keep_the_exact_adjacent_boundary() {
    let step = Duration::from_nanos(16_666_667);
    for truncated in [false, true] {
        let mut p = VideoPlayer::new(MockVideoDecoder::default(), Default::default());
        let g = p.open(config()).unwrap();
        p.play().unwrap();
        let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
        for i in 1..=120 {
            let time = clock.advance(step, step, None).unwrap();
            for j in p.buffered()..2 {
                let pts = if truncated {
                    time.0 + j as i64 * step.as_micros() as i64
                } else {
                    (step * (i + j as u32)).as_micros() as i64
                };
                let mut f = packet(g, pts);
                f.duration = step;
                p.enqueue(f).unwrap();
            }
            p.pump().unwrap();
            let f = p.present(&mut clock, Duration::ZERO).unwrap().unwrap();
            if truncated {
                assert_eq!(f.pts, MediaTime((step.as_micros() * u128::from(i)) as i64));
            } else {
                assert_eq!(f.pts, MediaTime((step * i).as_micros() as i64));
            }
            assert_eq!(f.pts, time);
            assert_eq!(clock.position, MediaTime((step * i).as_micros() as i64));
        }
    }
}

#[test]
fn fractional_loop_deadlines_are_exact_to_one_nanosecond() {
    for step in [
        Duration::from_nanos(16_666_667),
        Duration::from_nanos(8_333_333),
    ] {
        for count in [1, 3] {
            let mut p = VideoPlayer::new(MockVideoDecoder::default(), Default::default());
            let g = p.open(config()).unwrap();
            p.play().unwrap();
            p.loop_start = Some(MediaTime(0));
            let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
            for i in 0..count {
                let mut f = packet(g, (step * i).as_micros() as i64);
                f.duration = step;
                assert!(matches!(p.enqueue(f), Ok(EnqueueResult::Accepted)));
            }
            p.end_of_stream(g).unwrap();
            for i in 0..count {
                p.pump().unwrap();
                let frame = p.present(&mut clock, Duration::ZERO).unwrap().unwrap();
                assert_eq!(frame.pts, MediaTime((step * i).as_micros() as i64));
                if i + 1 < count {
                    clock.advance(step, step, None);
                }
            }
            p.pump().unwrap();
            let ns = Duration::from_nanos(1);
            for delta in [step - ns, ns] {
                clock.advance(delta, delta, None);
                assert!(p.present(&mut clock, Duration::ZERO).unwrap().is_none());
                assert_eq!(p.generation() == g, delta != ns);
            }
        }
    }
}
#[cfg(feature = "reference-codec")]
#[test]
fn intra_checks_expanded_planes_even_when_chroma_is_shared() {
    let plane = |stride, rows| Plane {
        bytes: vec![0; stride * rows].into(),
        offset: 0,
        stride,
        row_bytes: stride,
        rows,
    };
    let uv = plane(4096, 4608);
    let mut f = test_pattern(&config(), 0).unwrap();
    f.coded_size = [8192, 9216];
    f.pixel_format = PixelFormat::I420;
    f.storage = FrameStorage::Cpu(CpuPlanes(vec![plane(8192, 9216), uv.clone(), uv]));
    assert_eq!(f.validate(), Ok(90 << 20));
    assert_eq!(IntraVideoDecoder::encode(&f), Err(VideoError::Budget));
}

#[test]
fn pressure_is_idempotent_and_independent_of_suspension() {
    let decoder = MockVideoDecoder::default();
    let live = decoder.live.clone();
    let mut p = VideoPlayer::new(decoder, Default::default());
    let g = p.open(config()).unwrap();
    p.play().unwrap();
    for i in 0..8 {
        p.enqueue(packet(g, i)).unwrap();
    }
    p.pump().unwrap();
    assert!(live.get() > 0);
    p.memory_pressure(true).unwrap();
    assert_eq!(
        (live.get(), p.buffered(), p.packet_room().0),
        (0, 0, VideoLimits::default().max_encoded_packets)
    );
    for pressure in [Some(true), Some(false), None] {
        for n in 0..=1000 {
            let before = p.generation();
            if let Some(severe) = pressure {
                p.memory_pressure(severe).unwrap();
            } else {
                p.relieve_memory_pressure().unwrap();
            }
            if n > 0 {
                assert_eq!(p.generation(), before);
            }
        }
    }
    p.background(true).unwrap();
    let g = p.generation();
    p.memory_pressure(true).unwrap();
    p.relieve_memory_pressure().unwrap();
    assert_eq!(p.state(), VideoState::Paused);
    assert_eq!(p.generation(), g);
    p.background(false).unwrap();
    for i in 0..4 {
        p.enqueue(packet(p.generation(), i)).unwrap();
    }
    p.pump().unwrap();
    assert_eq!(p.state(), VideoState::Playing);
    assert_eq!(p.buffered(), 3);
}

#[cfg(feature = "reference-codec")]
#[test]
fn intra_reset_revokes_credit_and_rejects_retired_packets() {
    let mut decoder = IntraVideoDecoder::default();
    let c = config();
    let mut encoded = packet(StreamGeneration(1), 0);
    encoded.data = IntraVideoDecoder::encode(&test_pattern(&c, 0).unwrap())
        .unwrap()
        .into();
    decoder.configure(&c).unwrap();
    decoder.enqueue(encoded.clone()).unwrap();
    decoder.set_output_credit(0);
    assert!(decoder.poll_frame().unwrap().is_none());
    decoder.reset(StreamGeneration(2)).unwrap();
    assert_eq!(
        decoder.enqueue(encoded.clone()).unwrap_err(),
        VideoError::InvalidState
    );
    decoder.configure(&c).unwrap();
    assert!(decoder.poll_frame().unwrap().is_none());
    assert_eq!(
        decoder.enqueue(encoded).unwrap_err(),
        VideoError::StaleGeneration
    );
}

#[test]
fn failed_generation_and_preroll_are_retired_before_reopen() {
    let mut player = VideoPlayer::new(
        MockVideoDecoder {
            fail_decode: true,
            ..Default::default()
        },
        Default::default(),
    );
    player.open(config()).unwrap();
    let stale = player.seek(MediaTime(7)).unwrap();
    assert_eq!(player.pump(), Err(VideoError::Decoder));
    assert_ne!(player.generation(), stale);
    assert_eq!(player.preroll_target(), None);
    assert!(player.poster());
    player.close().unwrap();
    assert!(!player.poster());
    player.open(config()).unwrap();
    assert_eq!(
        player.enqueue(packet(stale, 7)).unwrap_err(),
        VideoError::StaleGeneration
    );
}

#[test]
fn reserved_ids_and_misplaced_blocks_fail_before_reading_the_payload() {
    for extra in [
        el(0xff, &[1]),
        el(0x7fff, &[1]),
        el(0xa3, &[129, 0, 0, 128, 1]),
    ] {
        let bytes = webm(&extra);
        let end = bytes.len() as u64 - 1;
        let mut d = WebmDemuxer::new(
            Missing {
                c: Cursor::new(bytes),
                end,
            },
            Default::default(),
        )
        .unwrap();
        for _ in 0..3 {
            assert!(matches!(d.poll(), Ok(DemuxStep::Packet(_))));
        }
        assert!(matches!(d.poll(), Err(DemuxError::Malformed(_))));
    }
}

fn check_credit_shrink(mut decoder: impl VideoDecoder, packets: [EncodedVideoPacket; 2]) {
    decoder.configure(&config()).unwrap();
    decoder.set_output_credit(2);
    let [first_pts, second_pts] = packets.each_ref().map(|packet| packet.pts);
    for packet in packets {
        assert!(matches!(
            decoder.enqueue(packet),
            Ok(EnqueueResult::Accepted)
        ));
    }
    decoder.set_output_credit(1);
    let first = decoder.poll_frame().unwrap().unwrap();
    assert_eq!(first.pts, first_pts);
    assert!(decoder.poll_frame().unwrap().is_none());
    drop(first);
    assert!(decoder.poll_frame().unwrap().is_none());
    decoder.set_output_credit(1);
    assert_eq!(decoder.poll_frame().unwrap().unwrap().pts, second_pts);
    assert!(decoder.drain_eos().unwrap());
}

#[test]
fn mock_retains_buffered_output_after_credit_shrinks() {
    check_credit_shrink(
        MockVideoDecoder::default(),
        [0, 1].map(|i| packet(StreamGeneration(1), i)),
    );
}

#[cfg(feature = "reference-codec")]
#[test]
fn intra_retains_buffered_output_after_credit_shrinks() {
    let packets = [0, 1].map(|i| {
        let frame = test_pattern(&config(), i).unwrap();
        let mut encoded = packet(frame.stream_generation, frame.pts.0);
        encoded.data = IntraVideoDecoder::encode(&frame).unwrap().into();
        encoded
    });
    check_credit_shrink(IntraVideoDecoder::default(), packets);
}

#[test]
fn delayed_output_obeys_current_credit_and_live_lease_limit() {
    let mut decoder = MockVideoDecoder {
        lease_limit: Some(1),
        ..Default::default()
    };
    let g = StreamGeneration(1);
    decoder.configure(&config()).unwrap();
    decoder.set_output_credit(2);
    for i in 0..2 {
        assert!(matches!(
            decoder.enqueue(packet(g, i)),
            Ok(EnqueueResult::Accepted)
        ));
    }
    let first = decoder.poll_frame().unwrap().unwrap();
    assert!(decoder.poll_frame().unwrap().is_none());
    decoder.set_output_credit(0);
    drop(first);
    assert!(decoder.poll_frame().unwrap().is_none());
    decoder.set_output_credit(1);
    assert_eq!(decoder.poll_frame().unwrap().unwrap().pts, MediaTime(1));
    assert_eq!(decoder.live.get(), 0);
}

#[test]
fn empty_scalars_unordered_info_and_trailing_void_are_valid() {
    let duration = el(0x4489, &12.5f64.to_be_bytes());
    let scale = el(0x2ad7b1, &2_000_000u32.to_be_bytes());
    let group = el(
        0xa0,
        &[
            el(0xa1, &[129, 0, 0, 0, 42]),
            el(0x75a2, &[]),
            el(0x9b, &[]),
        ]
        .concat(),
    );
    let cluster = el(0x1f43b675, &[el(0xe7, &[]), group].concat());
    for (fields, expected) in [
        ([duration.clone(), scale.clone()], 25_000),
        ([scale.clone(), duration], 25_000),
        ([el(0x4489, &[]), scale], 0),
    ] {
        let mut bytes = webm(&[el(0x1549a966, &fields.concat()), cluster.clone()].concat());
        bytes.extend(el(0xec, &[1, 2, 3]));
        let mut d = WebmDemuxer::new(Cursor::new(&bytes), Default::default()).unwrap();
        let mut last = None;
        loop {
            match d.poll().unwrap() {
                DemuxStep::End => break,
                DemuxStep::Packet(p) => last = Some(p),
                DemuxStep::Yield => {}
            }
        }
        let p = last.unwrap();
        assert_eq!(p.data, [42]);
        assert_eq!(p.pts_us, 0);
        assert_eq!(p.duration_us, Some(0));
        assert_eq!(p.discard_padding_ns, 0);
        assert_eq!(d.duration_us, expected);
        bytes.extend(el(0xe7, &[]));
        assert!(parse(&bytes).is_err());
    }
}

#[test]
fn pressure_keeps_ended_terminal_and_explicit_pause_idle() {
    let mut p = VideoPlayer::new(MockVideoDecoder::default(), Default::default());
    let g = p.open(config()).unwrap();
    p.play().unwrap();
    p.end_of_stream(g).unwrap();
    p.pump().unwrap();
    for suspended in [true, false] {
        p.background(suspended).unwrap();
        assert_eq!(p.state(), VideoState::Ended);
        assert_eq!(p.generation(), g);
    }
    p.seek(MediaTime(10)).unwrap();
    p.pause().unwrap();
    p.memory_pressure(false).unwrap();
    assert_eq!(p.state(), VideoState::Paused);
    p.pump().unwrap();
    assert_eq!(p.state(), VideoState::Paused);
    p.relieve_memory_pressure().unwrap();
    assert_eq!(p.state(), VideoState::Paused);
    p.play().unwrap();
    assert_eq!(p.state(), VideoState::Buffering);
}

#[test]
fn device_lost_preserves_state_across_all_playback_states() {
    use VideoState::*;

    // Closed rejects device_lost.
    let mock = MockVideoDecoder::default();
    let live = mock.live.clone();
    let mut player = VideoPlayer::new(mock, Default::default());
    assert_eq!(player.device_lost(), Err(VideoError::InvalidState));

    // 1. Playing: flushes queues, advances generation, enters Seeking at current position
    //    with sequential recovery enabled.
    let g0 = player.open(config()).unwrap();
    player.play().unwrap();
    for pts in [0, 10_000, 20_000] {
        player.enqueue(packet(g0, pts)).unwrap();
    }
    player.pump().unwrap();
    assert_eq!(player.state(), Playing);
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g0, 0, MediaTime(0));
    assert_eq!(
        player
            .present(&mut clock, Duration::ZERO)
            .unwrap()
            .unwrap()
            .pts,
        MediaTime(0)
    );
    clock.position = MediaTime(10_000);
    let presented = player.present(&mut clock, Duration::ZERO).unwrap().unwrap();
    assert_eq!(presented.pts, MediaTime(10_000));
    drop(presented);
    assert!(player.buffered() > 0);
    let g_play = player.device_lost().unwrap();
    assert!(g_play > g0);
    assert_eq!(player.buffered(), 0);
    assert_eq!(live.get(), 0);
    assert_eq!(player.state(), Seeking);
    assert_eq!(player.preroll_target(), Some(MediaTime(10_000)));
    assert!(player.recovering_from_pressure());
    assert_eq!(
        player.enqueue(packet(g0, 10_000)).unwrap_err(),
        VideoError::StaleGeneration
    );
    for pts in [10_000, 20_000] {
        assert!(matches!(
            player.enqueue(packet(g_play, pts)),
            Ok(EnqueueResult::Accepted)
        ));
    }
    player.pump().unwrap();
    assert_eq!(player.state(), Playing);

    // 2. Paused: flushes queues, advances generation, preserves explicit pause.
    player.pause().unwrap();
    assert_eq!(player.state(), Paused);
    let g_paused = player.device_lost().unwrap();
    assert!(g_paused > g_play);
    assert_eq!(player.buffered(), 0);
    assert_eq!(live.get(), 0);
    assert_eq!(player.state(), Paused);
    assert!(player.recovering_from_pressure());
    player.pump().unwrap();
    assert_eq!(player.state(), Paused);
    assert!(matches!(
        player.enqueue(packet(g_paused, 10_000)),
        Ok(EnqueueResult::Backpressure(_))
    ));
    player.play().unwrap();
    assert_eq!(player.state(), Buffering);
    assert!(matches!(
        player.enqueue(packet(g_paused, 10_000)),
        Ok(EnqueueResult::Accepted)
    ));
    assert!(matches!(
        player.enqueue(packet(g_paused, 20_000)),
        Ok(EnqueueResult::Accepted)
    ));
    player.pump().unwrap();
    assert_eq!(player.state(), Playing);

    // 3. Suspended: flushes queues, advances generation, stays Paused & suspended.
    player.background(true).unwrap();
    let g_bg = player.generation();
    assert_eq!(player.state(), Paused);
    let g_suspended = player.device_lost().unwrap();
    assert!(g_suspended > g_bg);
    assert_eq!(player.buffered(), 0);
    assert_eq!(live.get(), 0);
    assert_eq!(player.state(), Paused);
    assert_eq!(player.play(), Err(VideoError::InvalidState));
    player.background(false).unwrap();
    assert_eq!(player.state(), Seeking);
    let g_resumed = player.generation();
    assert!(g_resumed > g_suspended);

    // 4. Poster (severe memory pressure): flushes queues, advances generation, preserves poster.
    player.memory_pressure(true).unwrap();
    assert!(player.poster());
    assert_eq!(player.state(), Paused);
    let g_pressure = player.generation();
    let g_poster = player.device_lost().unwrap();
    assert!(g_poster > g_pressure);
    assert_eq!(player.buffered(), 0);
    assert_eq!(live.get(), 0);
    assert!(player.poster());
    assert_eq!(player.state(), Paused);
    assert_eq!(player.play(), Err(VideoError::InvalidState));
    player.relieve_memory_pressure().unwrap();
    assert!(!player.poster());
    assert_eq!(player.state(), Seeking);
    let g_relieved = player.generation();
    assert!(g_relieved > g_poster);

    // 5. Ended: flushes queues, advances generation, stays Ended with eos preserved.
    player.end_of_stream(g_relieved).unwrap();
    player.pump().unwrap();
    assert_eq!(player.state(), Ended);
    let g_ended = player.device_lost().unwrap();
    assert!(g_ended > g_relieved);
    assert_eq!(player.buffered(), 0);
    assert_eq!(live.get(), 0);
    assert_eq!(player.state(), Ended);
    assert_eq!(player.play(), Err(VideoError::InvalidState));
    assert_eq!(player.pause(), Err(VideoError::InvalidState));
    assert_eq!(
        player.enqueue(packet(g_ended, 0)).unwrap_err(),
        VideoError::InvalidPacket
    );
    assert_eq!(
        player.enqueue(packet(g_relieved, 0)).unwrap_err(),
        VideoError::StaleGeneration
    );
    assert!(player.seek(MediaTime(0)).unwrap() > g_ended);
}
