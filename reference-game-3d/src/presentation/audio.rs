use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::{thread, time::Instant};

use nara::{
    audio::{AudioBusId, AudioStreamFormat, StreamPlayback},
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::*,
};

#[cfg(not(target_arch = "wasm32"))]
use nara::{
    audio::{AudioBusMeter, PlaybackState},
    input::ButtonTransitionPhase,
};

use crate::{
    GameResult,
    simulation::{Phase, Run},
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{
    pilot::{self, PilotRig},
    simulation,
};

use super::music::{IDLE_TRACK, crossfade, load_track};

const CHARGED_TRACK: &str = "0193f300-657f-7000-8000-000000000003";
const RELAY_CUE: &str = "0193f300-657f-7000-8000-000000000004";
const CROSSFADE: Duration = Duration::from_millis(650);

#[derive(Resource)]
struct RelayAudio {
    idle: AudioStream,
    charged: AudioStream,
    playing_charged: bool,
}

pub(super) fn install(app: &mut App, camera: Entity) -> GameResult<()> {
    let world = app.world_mut()?;
    let source = world.resource::<RuntimeAssetSource>();
    let idle = load_track(source, IDLE_TRACK, AudioStreamFormat::Vorbis)?;
    let charged = load_track(source, CHARGED_TRACK, AudioStreamFormat::Opus)?;
    let (relay, playing_charged, paused) = {
        let run = world.resource::<Run>();
        (run.actors.relay, is_charged(run.phase), run.paused)
    };
    let clip = load_asset_sync::<AudioClip>(world, RELAY_CUE.parse()?)?;
    let mut mixer = world
        .get_resource_mut::<AudioMixer>()
        .ok_or("Relay Vault audio requires the audio plugin")?;
    mixer.set_bus_paused(&AudioBusId::MASTER, paused)?;
    crossfade(
        &mut mixer,
        if playing_charged { &charged } else { &idle },
        Duration::ZERO,
    )?;
    world.entity_mut(camera).insert(AudioListener3d);
    world.entity_mut(relay).insert((
        AudioPlayer {
            autoplay: false,
            volume: 0.9,
            ..AudioPlayer::new(clip)
        },
        SpatialAudio3d {
            min_distance: 2.0,
            max_distance: 24.0,
            ..SpatialAudio3d::default()
        },
    ));
    world.insert_resource(RelayAudio {
        idle,
        charged,
        playing_charged,
    });
    install_systems(app)
}

pub(super) fn install_systems(app: &mut App) -> GameResult<()> {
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
) -> SystemResult {
    if mixer.bus_paused(&AudioBusId::MASTER) != Some(run.paused) {
        mixer.set_bus_paused(&AudioBusId::MASTER, run.paused)?;
    }
    if let Some(error) = mixer
        .bgm_playback_mut()
        .and_then(StreamPlayback::take_error)
    {
        return Err(error.into());
    }

    let charged = is_charged(run.phase);
    if charged != audio.playing_charged {
        let mut cue = cues.get_mut(run.actors.relay)?;
        let stream = if charged { &audio.charged } else { &audio.idle };
        crossfade(&mut mixer, stream, CROSSFADE)?;
        audio.playing_charged = charged;

        if charged {
            cue.play();
        } else {
            cue.stop();
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn verify(source: RuntimeAssetSource) -> GameResult<()> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?;
    app.set_asset_source(source)?;
    simulation::install(&mut app)?;
    pilot::install(&mut app)?;
    pilot::install_footstep_audio(&mut app)?;
    let relay = app.world().resource::<Run>().actors.relay;
    let origin = app
        .world()
        .get::<Transform3d>(relay)
        .ok_or("relay has no pose")?
        .translation;
    let listener = app
        .world_mut()?
        .spawn(Transform3d::from_translation(origin - 10.0 * Vec3::X))
        .id();
    install(&mut app, listener)?;

    let idle = until(&mut app, |mixer| {
        let playback = mixer.bgm_playback()?;
        (meter(mixer, &AudioBusId::BGM).peak_left > 0.01).then(|| playback.position())
    })?;
    app.world_mut()?.resource_mut::<Run>().paused = true;
    app.update_with_delta(Duration::ZERO)?;
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
    let mixer = app.world().resource::<AudioMixer>();
    let stream = mixer.bgm_playback().ok_or("idle stream disappeared")?;
    if stream.state() != PlaybackState::Paused || stream.position() != idle {
        return Err("paused music changed its playback position".into());
    }
    app.world_mut()?.resource_mut::<Run>().paused = false;
    app.update_with_delta(Duration::ZERO)?;
    let resumed = until(&mut app, |mixer| {
        let stream = mixer.bgm_playback()?;
        (stream.position() > idle + Duration::from_millis(150)).then(|| stream.position())
    })?;

    app.world_mut()?.resource_mut::<Run>().phase = Phase::Escape;
    app.update_with_delta(Duration::ZERO)?;
    let charged = app
        .world()
        .resource::<AudioMixer>()
        .bgm_playback()
        .ok_or("charged stream never started")?
        .position();
    if charged >= resumed || !app.world().resource::<RelayAudio>().playing_charged {
        return Err("charge did not crossfade to a new stream".into());
    }
    let right = until(&mut app, |mixer| {
        let sound = meter(mixer, &AudioBusId::SFX);
        (sound.peak_right > 0.01 && sound.peak_right > 1.12 * sound.peak_left).then_some(sound)
    })?;
    app.world_mut()?
        .get_mut::<Transform3d>(listener)
        .ok_or("listener disappeared")?
        .rotation = Quat::from_rotation_y(std::f32::consts::PI);
    let left = until(&mut app, |mixer| {
        let sound = meter(mixer, &AudioBusId::SFX);
        (sound.peak_left > 0.01 && sound.peak_left > 1.12 * sound.peak_right).then_some(sound)
    })?;
    until(&mut app, |mixer| {
        let stream = mixer.bgm_playback()?;
        (stream.position() > CROSSFADE && meter(mixer, &AudioBusId::BGM).peak_left > 0.01)
            .then_some(())
    })?;
    let pilot = app.world().resource::<PilotRig>().player;
    app.world_mut()?
        .write_message(simulation::key_edge(
            KeyCode::KeyW,
            ButtonTransitionPhase::Pressed,
        ))
        .ok_or("the footstep probe could not move the pilot")?;
    let mut heard_step = false;
    for _ in 0..24 {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        let playback = app
            .world()
            .get::<AudioPlayback>(pilot)
            .ok_or("pilot audio is missing")?;
        if let Some(error) = playback.error() {
            return Err(format!("pilot footstep audio failed: {error}").into());
        }
        if playback.state() == PlaybackState::Playing
            && playback.position().is_some_and(|time| !time.is_zero())
        {
            heard_step = true;
            break;
        }
    }
    if !heard_step {
        return Err("the cooked pilot did not play a footstep marker".into());
    }
    app.finish()
        .map_err(|_| "could not retire the audio probe")?;
    println!(
        "Relay Vault audio verified Vorbis, Opus crossfade, pause/resume, spatial footsteps, and listener rotation ({right:?} → {left:?})"
    );
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn until<T>(app: &mut App, observe: impl Fn(&AudioMixer) -> Option<T>) -> GameResult<T> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        if let Some(value) = observe(app.world().resource::<AudioMixer>()) {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err("Relay Vault audio evidence timed out".into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn meter(mixer: &AudioMixer, id: &AudioBusId) -> AudioBusMeter {
    mixer.meter_snapshot().get(id).copied().unwrap_or_default()
}
