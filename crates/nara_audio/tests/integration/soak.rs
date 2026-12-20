use std::time::Duration;

use super::mock_audio::add_tone;
use nara_app::App;
use nara_audio::{
    AudioBusId, AudioMixer, AudioPlayback, AudioPlayer, AudioPlugin, AudioVoiceBudget,
    AudioVoiceDiagnostics, PlaybackState, VoiceVirtualization,
};
use nara_ecs::Entity;

const LIMIT: usize = 4;
const STEP: Duration = Duration::from_millis(10);

// Emitters are in ascending priority order, independent of recycled entity indices.
fn tick(app: &mut App, emitters: &[Entity], physical: usize, elapsed: u32) {
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let diagnostics = world.resource::<AudioVoiceDiagnostics>();
    assert!(diagnostics.physical_voices <= LIMIT);
    assert_eq!(diagnostics.physical_voices, physical);
    let virtual_count = emitters.len() - physical;
    assert_eq!(diagnostics.virtual_voices, virtual_count);
    for (i, &id) in emitters.iter().enumerate() {
        let playback = world.get::<AudioPlayback>(id).unwrap();
        let expected = if i < virtual_count {
            PlaybackState::Virtual
        } else {
            PlaybackState::Playing
        };
        assert_eq!(playback.state(), expected);
        assert_eq!(playback.position(), Some(STEP * elapsed));
    }
}

#[test]
fn virtual_loops_resume_in_priority_order_and_release_every_slot() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(AudioVoiceBudget {
        max_physical_voices: LIMIT,
        audibility_threshold: 0.01,
    });
    let player = AudioPlayer::new(add_tone(world, 100))
        .with_looping(true)
        .with_virtualization(VoiceVirtualization::Virtualize);

    for _ in 0..12 {
        let world = app.world_mut().unwrap();
        let emitters: Vec<_> = (0..16)
            .map(|priority| world.spawn(player.clone().with_priority(priority)).id())
            .collect();
        tick(&mut app, &emitters, LIMIT, 0);
        tick(&mut app, &emitters, LIMIT, 1);

        // Retire both ends of the ranking, forcing four virtual loops into the mixer.
        for &id in emitters[..2].iter().chain(&emitters[12..]) {
            assert!(app.world_mut().unwrap().despawn(id));
        }
        let survivors = &emitters[2..12];
        tick(&mut app, survivors, LIMIT, 2);
        for (volume, physical, elapsed) in [(0.0, 0, 3), (1.0, LIMIT, 4)] {
            app.world_mut()
                .unwrap()
                .resource_mut::<AudioMixer>()
                .set_bus_volume(&AudioBusId::MASTER, volume)
                .unwrap();
            tick(&mut app, survivors, physical, elapsed);
        }
        for &id in survivors {
            assert!(app.world_mut().unwrap().despawn(id));
        }
        tick(&mut app, &[], 0, 5);
        assert!(
            emitters
                .iter()
                .all(|&id| app.world().get_entity(id).is_err())
        );
    }
}
