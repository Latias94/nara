use nara_asset::{source::asset_product_path, video::*, *};
use nara_core::vfs::MemoryAssetSource;
use nara_video::*;
use nara_video_render::{StreamStep, VideoStream};
use std::time::Duration;

fn element(id: u32, bytes: &[u8]) -> Vec<u8> {
    let mut v: Vec<_> = id
        .to_be_bytes()
        .into_iter()
        .skip_while(|&x| x == 0)
        .collect();
    v.push(128 + bytes.len() as u8);
    v.extend(bytes);
    v
}

#[test]
fn segmented_stream_seeks_across_split_block_with_no_default_duration() {
    run(true);
}
#[test]
fn cue_less_stream_starts_but_rejects_random_seek() {
    run(false);
}
fn fixture(indexed: bool) -> (VideoStream, VideoLimits, VideoStreamConfig) {
    let id = "0193a100-1111-7000-8000-000000000809".parse().unwrap();
    let primary = AssetProductRef::primary(id);
    let header = element(0x1a45dfa3, &element(0x4282, b"webm"));
    let track = element(
        0x1654ae6b,
        &element(
            0xae,
            &[
                element(0xd7, &[1]),
                element(0x83, &[1]),
                element(0x86, b"V_VP9"),
                element(0xe0, &[element(0xb0, &[8]), element(0xba, &[8])].concat()),
            ]
            .concat(),
        ),
    );
    let cluster = element(
        0x1f43b675,
        &[
            element(0xe7, &[0]),
            element(0xa3, &[129, 0, 0, 128, 1]),
            element(0xa3, &[129, 0, 30, 0, 2]),
        ]
        .concat(),
    );
    let cluster_offset = (header.len() + 5 + track.len()) as u64;
    let bytes = [header, element(0x18538067, &[track, cluster].concat())].concat();
    let mut layout = CookedVideoLayout {
        logical_webm_len: bytes.len() as u64,
        duration_us: 60000,
        tracks: vec![VideoTrack {
            number: 1,
            codec: 1,
            depth: 8,
            coded: [8, 8],
            display: [8, 8],
            rect: [0, 0, 8, 8],
            ..Default::default()
        }],
        cues: vec![VideoCue {
            pts_us: 0,
            track_number: 1,
            cluster_offset,
            relative_offset: 0,
        }],
        ..Default::default()
    };
    if indexed {
        let mut second = layout.tracks[0].clone();
        second.number = 2;
        layout.tracks.push(second);
        layout.cues.push(VideoCue {
            track_number: 2,
            pts_us: 10000,
            cluster_offset: cluster_offset + 1,
            relative_offset: 0,
        });
        assert_eq!(
            layout
                .seek_point_for_track(1, 15000)
                .unwrap()
                .cluster_offset,
            cluster_offset
        );
        assert_eq!(
            layout.seek_point_for_track(2, 15000).unwrap().track_number,
            2
        );
    } else {
        layout.cues.clear();
    }
    let mut files = MemoryAssetSource::new();
    let mut kinds = vec![(primary, NpakEntryKind::Video)];
    for (i, chunk) in bytes.chunks(7).enumerate() {
        let reference = AssetProductRef::named(id, &format!("video/chunk/{i:04}")).unwrap();
        layout.segments.push(VideoSegment {
            reference,
            length: chunk.len() as u64,
            logical_offset: (i * 7) as u64,
        });
        files.insert(&asset_product_path(reference), chunk).unwrap();
        kinds.push((reference, NpakEntryKind::Raw));
    }
    files
        .insert(&asset_product_path(primary), layout.encode(&[]).unwrap())
        .unwrap();
    let src = RuntimeAssetSource::from_memory_products(RuntimeAssetMode::Cooked, files, kinds);
    let prepared = prepare_asset_product(&src, primary, &VideoAssetLoader).unwrap();
    let stream = VideoStream::new(prepared.value().clone()).unwrap();
    let limits = VideoLimits {
        max_encoded_packets: 2,
        ..Default::default()
    };
    let config = VideoStreamConfig {
        codec: VideoCodec::Vp9,
        format: PixelFormat::Rgba8,
        coded_size: [8, 8],
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
        color: Default::default(),
    };
    (stream, limits, config)
}

fn backpressure(
    stream: &mut VideoStream,
    limits: VideoLimits,
    config: &VideoStreamConfig,
) -> VideoPlayer<MockVideoDecoder> {
    // Hold the only byte of credit so the first picture is pending while
    // the second picture supplies its duration and stays in lookahead.
    let mut small = VideoPlayer::new(
        MockVideoDecoder {
            backpressure: 1,
            ..Default::default()
        },
        VideoLimits {
            encoded_bytes: 1,
            ..limits
        },
    );
    let generation = small.open(config.clone()).unwrap();
    small
        .enqueue(EncodedVideoPacket {
            generation,
            track: 1,
            pts: MediaTime(0),
            dts: None,
            duration: Duration::from_millis(30),
            keyframe: true,
            data: std::sync::Arc::from([0]),
        })
        .unwrap();
    assert_eq!(stream.pump(&mut small).unwrap(), StreamStep::Backpressure);
    assert_eq!(stream.buffered_packet_bytes(), 2);
    small
}

#[test]
fn closed_player_does_not_discard_another_players_pending_and_lookahead() {
    let (mut stream, limits, config) = fixture(true);
    let mut small = backpressure(&mut stream, limits, &config);
    let mut other = VideoPlayer::new(MockVideoDecoder::default(), limits);
    other.open(config).unwrap();
    other.close().unwrap();
    assert!(matches!(
        stream.pump(&mut other),
        Err(nara_video_render::StreamError::Playback(
            VideoError::InvalidState
        ))
    ));
    assert_eq!(stream.buffered_packet_bytes(), 2);
    assert_eq!(stream.pump(&mut small).unwrap(), StreamStep::Backpressure);
    assert_eq!(stream.pump(&mut small).unwrap(), StreamStep::End);
    small.pump().unwrap();
    assert_eq!(small.buffered(), 3); // Initial packet and both demuxed pictures.
    assert_eq!(stream.buffered_packet_bytes(), 0);
}

fn run(indexed: bool) {
    let (mut stream, limits, config) = fixture(indexed);
    for close in [false, true] {
        let mut small = backpressure(&mut stream, limits, &config);
        if !close {
            small.memory_pressure(true).unwrap();
            assert_eq!(stream.pump(&mut small).unwrap(), StreamStep::Backpressure);
        } else {
            small.close().unwrap();
            assert!(matches!(
                stream.pump(&mut small),
                Err(nara_video_render::StreamError::Playback(
                    VideoError::InvalidState
                ))
            ));
        }
        assert_eq!(stream.buffered_packet_bytes(), 0);
    }
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), limits);
    player.open(config.clone()).unwrap();
    assert_eq!(stream.pump(&mut player).unwrap(), StreamStep::End);
    let first = player.generation();
    let mut player = VideoPlayer::new(
        MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        },
        limits,
    );
    player.open(config).unwrap();
    assert_eq!(player.generation().sequence(), first.sequence());
    assert_ne!(player.generation().instance(), first.instance());
    assert_eq!(stream.pump(&mut player).unwrap(), StreamStep::End);
    stream.pump(&mut player).unwrap();
    assert_eq!(player.buffered(), 2);
    player.play().unwrap();
    let g = player.generation();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(0));
    for t in [0, 30000] {
        clock.position = MediaTime(t);
        assert_eq!(
            player
                .present(&mut clock, Duration::ZERO)
                .unwrap()
                .unwrap()
                .pts,
            MediaTime(t)
        );
    }
    player.memory_pressure(false).unwrap();
    assert!(player.poster());
    player.relieve_memory_pressure().unwrap();
    let recovered = player.generation();
    assert_ne!(recovered, g);
    assert_eq!(player.preroll_target(), Some(MediaTime(30000)));
    for _ in 0..4 {
        stream.pump(&mut player).unwrap();
        if player.buffered() > 0 {
            break;
        }
    }
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, recovered, 0, MediaTime(30000));
    let frame = player.present(&mut clock, Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        (frame.stream_generation, frame.pts),
        (recovered, MediaTime(30000))
    );
    assert!(!player.recovering_from_pressure());
    for t in [0, 15000, 29999, 30000, 45000, 59999, 0] {
        let g = player.seek(MediaTime(t)).unwrap();
        player.play().unwrap();
        if !indexed && t > 0 {
            assert!(matches!(
                stream.pump(&mut player),
                Err(nara_video_render::StreamError::NonSeekable { track: 1 })
            ));
            return;
        }
        assert_eq!(stream.pump(&mut player).unwrap(), StreamStep::End);
        stream.pump(&mut player).unwrap();
        let mut clock = MediaClock::new(MediaClockMode::Monotonic, g, 0, MediaTime(t));
        let f = player.present(&mut clock, Duration::ZERO).unwrap().unwrap();
        assert_eq!(f.pts, MediaTime(t / 30000 * 30000));
        assert_eq!(f.duration, Duration::from_micros(30000));
        assert_eq!(f.stream_generation, g);
    }
}
