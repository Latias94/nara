use nara_app::App;
use nara_audio::prelude::*;
use std::time::Duration;
#[test]
fn seek_epoch_is_acknowledged_after_mixer_boundary() {
    let hex: String = include_str!("fixtures/stereo.opus.hex")
        .split_whitespace()
        .collect();
    let bytes: Vec<_> = (0..hex.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(&hex[n..n + 2], 16).unwrap())
        .collect();
    let stream = AudioStream::from_bytes(bytes).unwrap();
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let e = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::from_stream(stream).with_paused(true))
        .id();
    let ms = Duration::from_millis;
    app.step_fixed(ms(1)).unwrap();
    let epoch = {
        let mut p = app
            .world_mut()
            .unwrap()
            .get_mut::<AudioStreamPlayback>(e)
            .unwrap();
        let initial = p.clock_sample().unwrap();
        assert!(p.seek(ms(600)).is_err());
        assert_eq!(p.clock_sample(), Some(initial));
        let a = p.seek(ms(45)).unwrap();
        let b = p.seek(ms(90)).unwrap();
        assert!(b > a && a > initial.0);
        assert_eq!(p.clock_sample(), None);
        b
    };
    app.step_fixed(ms(1)).unwrap();
    assert_eq!(
        app.world()
            .get::<AudioStreamPlayback>(e)
            .unwrap()
            .clock_sample(),
        Some((epoch, ms(90)))
    )
}
