use nara::{
    asset::{NpakEntryKind, add_asset},
    audio::AudioBusId,
    prelude::*,
};

use crate::{
    GameResult,
    simulation::{Phase, Run},
};

const IDLE_TRACK: &str = "0193f300-657f-7000-8000-000000000002";
const RELAY_CUE: &str = "0193f300-657f-7000-8000-000000000004";

#[derive(Resource)]
struct RelayAudio {
    cue: Entity,
    charged: bool,
}

pub(super) fn install(
    app: &mut App,
    source: &RuntimeAssetSource,
    camera: Entity,
) -> GameResult<()> {
    let bytes = source
        .backend()
        .read_asset(IDLE_TRACK.parse()?, Some(NpakEntryKind::Raw))?;
    let world = app.world_mut()?;
    let music = add_asset(world, AudioClip::from_bytes(bytes)?)?;
    world.spawn(AudioPlayer {
        bus: AudioBusId::BGM,
        looping: true,
        volume: 0.42,
        ..AudioPlayer::new(music)
    });
    let run = world.resource::<Run>();
    let (cue, charged) = (run.actors.relay, is_charged(run.phase));
    let clip = load_asset_sync::<AudioClip>(world, RELAY_CUE.parse()?)?;
    world.entity_mut(camera).insert(AudioListener3d);
    world.entity_mut(cue).insert((
        AudioPlayer {
            autoplay: false,
            volume: 0.9,
            ..AudioPlayer::new(clip)
        },
        SpatialAudio3d {
            min_distance: 2.0,
            max_distance: 24.0,
        },
    ));
    world.insert_resource(RelayAudio { cue, charged });
    app.add_systems(Update, update)?;
    Ok(())
}

fn is_charged(phase: Phase) -> bool {
    matches!(phase, Phase::Escape | Phase::Won)
}

fn update(
    run: Res<Run>,
    mut audio: ResMut<RelayAudio>,
    mut mixer: ResMut<AudioMixer>,
    mut cues: Query<&mut AudioPlayback>,
) -> nara::ecs::bevy_ecs::error::Result {
    if mixer.bus_paused(&AudioBusId::MASTER) != Some(run.paused) {
        mixer.set_bus_paused(&AudioBusId::MASTER, run.paused)?;
    }
    let charged = is_charged(run.phase);
    if charged != audio.charged {
        audio.charged = charged;
        let mut cue = cues.get_mut(audio.cue)?;
        if charged {
            cue.play();
        } else {
            cue.stop();
        }
    }
    Ok(())
}
