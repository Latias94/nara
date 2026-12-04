use std::sync::{Arc, Mutex};

use nara::{
    asset::{AssetProductRef, NpakEntryKind, SegmentCancellation, add_asset},
    audio::AudioBusId,
    prelude::*,
};

use crate::{
    GameResult,
    simulation::{Phase, Run},
};

const IDLE_TRACK: &str = "0193f300-657f-7000-8000-000000000002";
pub(crate) const RELAY_CUE: &str = "0193f300-657f-7000-8000-000000000004";

#[derive(Resource)]
struct RelayAudio {
    cue: Entity,
    charged: bool,
}

#[derive(Resource)]
struct IdleMusic {
    ready: Arc<Mutex<Option<Result<AudioClip, String>>>>,
    cancel: SegmentCancellation,
}

impl Drop for IdleMusic {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) fn install(
    app: &mut App,
    source: &RuntimeAssetSource,
    camera: Entity,
) -> GameResult<()> {
    let world = app.world_mut()?;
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
    let id = IDLE_TRACK.parse()?;
    let ready = Arc::new(Mutex::new(None));
    let source = source.clone();
    let received = ready.clone();
    let cancel = SegmentCancellation::default();
    let task_cancel = cancel.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            source
                .request_product(AssetProductRef::primary(id), &task_cancel)
                .await?;
            let bytes = source.backend().read_asset(id, Some(NpakEntryKind::Raw))?;
            Ok::<_, nara::asset::AssetLoadError>(bytes)
        }
        .await
        .map_err(|error| error.to_string())
        .and_then(|bytes| AudioClip::from_bytes(bytes).map_err(|error| error.to_string()));
        *received.lock().unwrap() = Some(result);
    });
    world.insert_resource(IdleMusic { ready, cancel });
    app.add_systems(Update, update)?;
    app.add_systems(Update, publish_idle_music)?;
    Ok(())
}

fn publish_idle_music(world: &mut World) {
    let result = world
        .get_resource::<IdleMusic>()
        .and_then(|music| music.ready.lock().unwrap().take());
    let Some(result) = result else { return };
    world.remove_resource::<IdleMusic>();
    match result.and_then(|clip| add_asset(world, clip).map_err(|error| error.to_string())) {
        Ok(music) => {
            world.spawn(AudioPlayer {
                bus: AudioBusId::BGM,
                looping: true,
                volume: 0.42,
                ..AudioPlayer::new(music)
            });
        }
        Err(error) => nara::window::report_web_error(&error),
    }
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
