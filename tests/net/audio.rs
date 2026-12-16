use std::time::Duration;

use nara::{
    app::App,
    asset::{Assets, allocate_anonymous_handle},
    audio::prelude::*,
    input::InputPlugin,
    net::prelude::RollbackWorldRunner,
};

#[test]
fn finished_virtual_one_shot_can_rewind_in_a_real_runner() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, AudioPlugin::mock())).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    let handle = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(handle, AudioClip::from_bytes(tone_wav(5)).unwrap());
    let entity = world
        .spawn(AudioPlayer::one_shot(handle).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let delta = Duration::from_millis(10);
    runner.step(delta, Default::default()).unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let before = runner.canonical_digest().unwrap();
    runner.step(delta, Default::default()).unwrap();
    assert!(
        runner
            .app()
            .world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .is_finished()
    );
    let after = runner.canonical_digest().unwrap();
    assert_ne!(before, after);
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), before);
    assert!(
        runner
            .app()
            .world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .is_playing()
    );
    runner.step(delta, Default::default()).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), after);
}

fn tone_wav(millis: u32) -> Vec<u8> {
    let frames = millis * 48;
    let data_bytes = frames * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&48_000_u32.to_le_bytes());
    wav.extend_from_slice(&96_000_u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for _ in 0..frames {
        wav.extend_from_slice(&16_384_i16.to_le_bytes());
    }
    wav
}
