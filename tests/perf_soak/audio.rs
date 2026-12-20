use super::*;
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_audio::{
    AudioBusId, AudioClip, AudioListener3d, AudioMixer, AudioOcclusion3d, AudioOcclusion3dPlugin,
    AudioPlayback, AudioPlayer, AudioPlugin, AudioSendId, AudioVoiceDiagnostics, ReverbSendConfig,
    SpatialAudio3d,
};
use nara_physics3d::{Collider3d, Physics3dPlugin};
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};
use std::{f32::consts::TAU, time::Duration};

fn tone() -> AudioClip {
    let rate = 48_000_u32;
    let count = 4800;
    let bytes = count * 2;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36_u32 + bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for index in 0..count {
        let phase = TAU * (index % 12) as f32 / 12.0;
        wav.extend(((phase.sin() * 20_000.0) as i16).to_le_bytes());
    }
    AudioClip::from_bytes(wav).unwrap()
}

#[test]
fn audio() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let mut app = App::new();
    app.add_plugins((
        Spatial3dPlugin,
        Physics3dPlugin,
        AudioPlugin::mock(),
        AudioOcclusion3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, tone());
    let mut mixer = world.resource_mut::<AudioMixer>();
    let room = AudioSendId::new("room");
    mixer
        .add_reverb_send(room.clone(), ReverbSendConfig::default())
        .unwrap();
    mixer
        .set_bus_send_level(&AudioBusId::SFX, &room, 0.5, Duration::ZERO)
        .unwrap();
    world.spawn((AudioListener3d, Transform3d::default()));
    world.spawn((Collider3d::sphere(1.), Transform3d::from_xyz(2., 0., 0.)));
    let mut burst = |measure: Option<&mut Bench>| {
        let world = app.world_mut().unwrap();
        let ids = (0..64)
            .map(|i| {
                world
                    .spawn((
                        AudioPlayer::new(clip).with_looping(true),
                        SpatialAudio3d::default(),
                        AudioOcclusion3d::default(),
                        Transform3d::from_xyz(4., 0., i as f32 / 64.),
                    ))
                    .id()
            })
            .collect::<Vec<_>>();
        for _ in 0..5 {
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let world = app.world_mut().unwrap();
        assert_eq!(
            world.resource::<AudioVoiceDiagnostics>().physical_voices,
            64
        );
        for &id in &ids {
            assert!(world.get::<AudioOcclusion3d>(id).unwrap().occlusion_factor > 0.);
            assert!(world.get::<AudioPlayback>(id).unwrap().is_playing());
        }
        let mut mixer = world.resource_mut::<AudioMixer>();
        let mut mix = || mixer.advance_mock(Duration::from_millis(4));
        for _ in 0..5 {
            mix();
        }
        if let Some(bench) = measure {
            bench.steady("audio", 64, 0, 0, mix);
        }
        for &id in &ids {
            world.get_mut::<AudioPlayback>(id).unwrap().stop();
        }
        for _ in 0..4 {
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let world = app.world_mut().unwrap();
        for id in ids {
            assert!(!world.get::<AudioPlayback>(id).unwrap().is_playing());
            assert!(world.despawn(id));
        }
        let stats = world.resource::<AudioVoiceDiagnostics>();
        assert_eq!((stats.physical_voices, stats.virtual_voices), (0, 0));
    };
    burst(Some(bench));
    bench.soak("audio", 3, || burst(None));
}
