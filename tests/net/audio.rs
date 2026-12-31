use std::time::Duration;

use nara::{
    app::{App, FixedTime},
    asset::{Assets, allocate_anonymous_handle},
    audio::prelude::*,
    input::InputPlugin,
    net::{
        input::QuantizedInputFrame,
        reelback_core::{BeforeFrame, RollbackBackend},
        rollback::{NaraSimulation, RollbackAdmissionPolicy, RollbackWorldRunner},
    },
};

#[test]
fn finished_virtual_one_shot_can_rewind_in_a_real_runner() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, AudioPlugin::mock())).unwrap();
    app.insert_resource(FixedTime::new(Duration::from_millis(10)).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    let handle = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(handle, AudioClip::from_bytes(tone_wav(5)).unwrap());
    let entity = world
        .spawn((
            super::rollback::actor_identity(),
            AudioPlayer::one_shot(handle).with_virtualization(VoiceVirtualization::Virtualize),
        ))
        .id();
    let runner =
        RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
    assert!(
        runner
            .audit_rollback_plan()
            .covered_checkpointable_plugins
            .contains(&AudioPlugin::id())
    );
    let mut simulation = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
    let inputs = [QuantizedInputFrame::default()];
    simulation.step_standalone(BeforeFrame(0), &inputs).unwrap();
    let mut checkpoint = None;
    simulation.capture(&mut checkpoint).unwrap();
    let before = simulation.state_digest().unwrap();
    simulation.step_standalone(BeforeFrame(1), &inputs).unwrap();
    assert!(
        simulation
            .runner()
            .app()
            .world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .is_finished()
    );
    let after = simulation.state_digest().unwrap();
    assert_ne!(before, after);
    simulation.restore(checkpoint.as_ref().unwrap()).unwrap();
    simulation.recycle_slot(&mut checkpoint);
    assert!(checkpoint.is_none());
    assert_eq!(simulation.tick().unwrap(), BeforeFrame(1));
    assert_eq!(simulation.state_digest().unwrap(), before);
    assert!(
        simulation
            .runner()
            .app()
            .world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .is_playing()
    );
    simulation.step_standalone(BeforeFrame(1), &inputs).unwrap();
    assert_eq!(simulation.state_digest().unwrap(), after);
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
