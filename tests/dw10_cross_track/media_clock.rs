use super::fixture::*;
use nara_app::{MediaPolicy, SessionPauseMode};
use nara_asset::{source::asset_product_path, video::CHUNK, *};
use nara_core::vfs::MemoryAssetSource;
use nara_test_support::{nara_cook, nara_video, nara_video_render};
use nara_video::*;
use nara_video_render::{StreamStep, VideoStream};
use std::{
    io::{Read, Seek, SeekFrom},
    time::Duration,
};

pub fn start(game: &mut Game) {
    let generation = game
        .player
        .open(config(PixelFormat::I420, [32, 32]))
        .unwrap();
    game.cue.sequence += 1;
    let position = game.cue.at(game.tick(), 60.try_into().unwrap());
    game.clock = MediaClock::new(MediaClockMode::Monotonic, generation, 0, position);
    game.player.play().unwrap();
    for _ in 0..3 {
        advance(game, MediaPolicy::Keep);
    }
}

pub fn advance(game: &mut Game, policy: MediaPolicy) {
    if policy == MediaPolicy::Pause {
        if game.player.state() != VideoState::Paused {
            game.player.pause().unwrap();
        }
        assert!(
            game.player
                .present(&mut game.clock, Duration::ZERO)
                .unwrap()
                .is_none()
        );
        return;
    }
    if game.player.state() == VideoState::Paused {
        game.player.play().unwrap();
    }
    let pts = game.clock.advance(STEP, STEP, None).unwrap();
    let generation = game.player.generation();
    for index in game.player.buffered()..2 {
        let time = MediaTime(pts.0 + index as i64 * STEP.as_micros() as i64);
        assert!(matches!(
            game.player.enqueue(packet(generation, time)).unwrap(),
            EnqueueResult::Accepted
        ));
    }
    game.player.pump().unwrap();
    assert!(game.player.buffered() <= 3);
    let frame = game
        .player
        .present(&mut game.clock, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!((frame.stream_generation, frame.pts), (generation, pts));
}

pub fn recover(game: &mut Game) {
    let old = game.player.generation();
    let new = game.player.device_lost().unwrap();
    assert!(new > old);
    assert_eq!(game.player.buffered(), 0);
    assert_eq!(
        game.player
            .enqueue(packet(old, game.clock.position))
            .unwrap_err(),
        VideoError::StaleGeneration
    );
    game.clock = MediaClock::new(MediaClockMode::Monotonic, new, 0, game.clock.position);
    advance(game, MediaPolicy::Keep);
    game.player.close().unwrap();
    assert_eq!(game.player.buffered(), 0);
}

#[test]
fn seek_rejects_old_decoder_and_audio_generations_in_all_drift_bands() {
    use MediaClockMode::*;
    use SyncAction::*;
    let decoder = MockVideoDecoder {
        stale_once: true,
        ..Default::default()
    };
    let live = decoder.live.clone();
    let mut player = VideoPlayer::new(decoder, Default::default());
    let old = player.open(config(PixelFormat::I420, [32, 32])).unwrap();
    let g = player.seek(MediaTime(0)).unwrap();
    player.play().unwrap();
    for i in 0..3 {
        player.enqueue(packet(g, MediaTime(i * 10_000))).unwrap();
    }
    player.pump().unwrap();
    assert_eq!((live.get(), player.buffered()), (2, 2));
    let z = Duration::ZERO;
    let ms = Duration::from_millis;
    let audio = AudioClockSample {
        generation: g,
        audio_epoch: 3,
        source_position: ms(25),
        output_latency: Some(ms(5)),
        running: true,
    };
    for (mode, target) in [
        (AudioMaster, 20_000),
        (Monotonic, 10_000),
        (GameScaled, 5_000),
    ] {
        let mut clock = MediaClock::new(mode, g, 3, MediaTime(0));
        if mode == AudioMaster {
            for bad in [
                AudioClockSample {
                    generation: old,
                    ..audio
                },
                AudioClockSample {
                    audio_epoch: 2,
                    ..audio
                },
            ] {
                assert_eq!(clock.advance(z, z, Some(bad)), None);
                assert_eq!(clock.decide(MediaTime(0), z, z), Hold);
            }
        }
        assert_eq!(
            clock.advance(ms(10), ms(5), Some(audio)),
            Some(MediaTime(target))
        );
        for (drift, expected) in [
            (20_000, Present),
            (20_001, NudgeBack),
            (-50_000, NudgeForward),
            (50_001, Hold),
            (-100_000, Drop),
        ] {
            assert_eq!(clock.decide(MediaTime(target + drift), z, z), expected);
        }
        for (now, expected) in [(0, Hold), (249, Hold), (250, Resync)] {
            assert_eq!(
                clock.decide(MediaTime(target + 100_001), z, ms(now)),
                expected
            );
        }
    }
    let mut clock = MediaClock::new(Monotonic, g, 0, MediaTime(10_000));
    let frame = player.present(&mut clock, z).unwrap().unwrap();
    assert_eq!((frame.stream_generation, frame.pts), (g, MediaTime(10_000)));
    drop(frame);
    player.close().unwrap();
    assert_eq!(live.get(), 0);
}

#[test]
fn presentation_cue_survives_simulation_restore() {
    let mut game = Game::new(SessionPauseMode::SinglePlayer);
    let snapshot = game.runtime.capture_fixed_timeline().unwrap();
    game.runtime.drive(STEP * 4).unwrap();
    start(&mut game);
    let position = game.clock.position;
    game.runtime.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(game.tick(), 738);
    assert_eq!(game.cue.sequence, 1);
    assert_eq!(game.clock.position, position);
    recover(&mut game);
}

fn element(id: u32, data: &[u8]) -> Vec<u8> {
    let mut bytes: Vec<_> = id
        .to_be_bytes()
        .into_iter()
        .skip_while(|n| *n == 0)
        .collect();
    bytes.extend((0x1000_0000 | data.len() as u32).to_be_bytes());
    bytes.extend(data);
    bytes
}

#[test]
fn stock_webm_cook_streams_nvid_v1_without_whole_file_fallback() {
    let head = element(0x1a45dfa3, &element(0x4282, b"webm"));
    let tracks = element(
        0x1654ae6b,
        &element(
            0xae,
            &[
                element(0xd7, &[1]),
                element(0x83, &[1]),
                element(0x86, b"V_VP9"),
                element(0xe0, &[element(0xb0, &[32]), element(0xba, &[32])].concat()),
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
    let padding = element(0xec, &vec![7; CHUNK * 2]);
    let webm = [
        head,
        element(0x18538067, &[tracks, cluster, padding].concat()),
    ]
    .concat();
    let meta = AssetMeta::from_ron(
        r#"(id: "0193a100-1111-7000-8000-000000000742", importer: "nara.video", settings: ())"#,
    )
    .unwrap();
    let bundle = nara_cook::delivery::default_importers()
        .unwrap()
        .import(&webm, &ImportContext::new(&meta, "desktop"))
        .unwrap();
    let primary = bundle.primary();
    assert_eq!(&primary.bytes[..6], b"NVID\x01\0");
    assert!(primary.bytes.len() < 1024);
    assert_eq!(bundle.subproducts().len(), 3);
    assert!(VideoAssetLoader.streaming_required());
    let load = |include_chunks| {
        let mut files = MemoryAssetSource::new();
        let mut kinds = Vec::new();
        for p in bundle.products() {
            if include_chunks || p.reference.is_primary() {
                files
                    .insert(&asset_product_path(p.reference), p.bytes.clone())
                    .unwrap();
                kinds.push((p.reference, p.kind));
            }
        }
        let source =
            RuntimeAssetSource::from_memory_products(RuntimeAssetMode::Cooked, files, kinds);
        prepare_asset_product(&source, primary.reference, &VideoAssetLoader)
            .unwrap()
            .value()
            .clone()
    };
    // Metadata must load independently. Missing chunks fail only at the requested range.
    assert!(load(false).reader().read_exact(&mut [0; 4]).is_err());
    let asset = load(true);
    let mut reader = asset.reader();
    reader.seek(SeekFrom::Start(CHUNK as u64 - 2)).unwrap();
    let mut sample = [0; 5];
    assert_eq!(reader.read(&mut sample).unwrap(), 2);
    reader.read_exact(&mut sample[2..]).unwrap();
    assert_eq!(sample, webm[CHUNK - 2..CHUNK + 3]);
    let mut stream = VideoStream::new(asset).unwrap();
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), Default::default());
    let generation = player
        .open(VideoStreamConfig {
            codec: VideoCodec::Vp9,
            ..config(PixelFormat::Rgba8, [32, 32])
        })
        .unwrap();
    player.play().unwrap();
    assert_eq!(stream.pump(&mut player).unwrap(), StreamStep::End);
    player.pump().unwrap();
    let mut clock = MediaClock::new(MediaClockMode::Monotonic, generation, 0, MediaTime(0));
    assert_eq!(
        player
            .present(&mut clock, Duration::ZERO)
            .unwrap()
            .unwrap()
            .pts,
        MediaTime(0)
    );
}
