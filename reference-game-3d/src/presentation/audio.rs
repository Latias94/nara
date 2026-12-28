#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::{thread, time::Instant};

use nara::{
    audio::{AudioAcousticMaterial3d, AudioBusId, AudioError, AudioOcclusion3d},
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::*,
};

#[cfg(not(target_arch = "wasm32"))]
use nara::{
    audio::{AudioBusMeter, AudioStreamFormat, PlaybackState},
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

use super::music::RelayAudio;
#[cfg(not(target_arch = "wasm32"))]
use super::music::{IDLE_TRACK, crossfade, load_track};
#[cfg(not(target_arch = "wasm32"))]
const CHARGED_TRACK: &str = "0193f300-657f-7000-8000-000000000003";
const RELAY_CUE: &str = "0193f300-657f-7000-8000-000000000004";
#[cfg(not(target_arch = "wasm32"))]
const CROSSFADE: Duration = Duration::from_millis(650);

pub(super) fn install(app: &mut App, camera: Entity) -> GameResult<()> {
    let world = app.world_mut()?;
    let (relay, playing_charged, paused) = {
        let run = world.resource::<Run>();
        (run.actors.relay, is_charged(run.phase), run.paused)
    };
    let clip = load_asset_sync::<AudioClip>(world, RELAY_CUE.parse()?)?;
    let audio = RelayAudio::load(world, playing_charged)?;
    world
        .resource_mut::<AudioMixer>()
        .set_bus_paused(&AudioBusId::MASTER, paused)?;
    let actors = world.resource::<Run>().actors;
    world
        .entity_mut(actors.station)
        .insert(AudioAcousticMaterial3d::CONCRETE);
    world
        .entity_mut(actors.gate)
        .insert(AudioAcousticMaterial3d::GLASS);
    for (name, z) in [("entry", 3.0), ("chamber", -2.0)] {
        world.spawn((
            Transform::from_xyz(0.0, 1.0, z),
            AudioReverbZone3d {
                send_track: name.into(),
                inner_radius: 5.5,
                outer_radius: 12.0,
                wet_level: 0.65,
                ..Default::default()
            },
        ));
    }
    world.entity_mut(camera).insert(AudioListener3d);
    world.entity_mut(relay).insert((
        AudioPlayer {
            autoplay: false,
            volume: 0.9,
            bus: AudioBusId::new("gameplay"),
            ..AudioPlayer::new(clip)
        },
        AudioOcclusion3d::default(),
        SpatialAudio3d {
            min_distance: 2.0,
            max_distance: 24.0,
            ..SpatialAudio3d::default()
        },
    ));
    world.insert_resource(audio);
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
    clips: Res<Assets<AudioClip>>,
    mut audio: ResMut<RelayAudio>,
    mut mixer: ResMut<AudioMixer>,
    mut cues: Query<&mut AudioPlayback>,
) -> SystemResult {
    if mixer.bus_paused(&AudioBusId::MASTER) != Some(run.paused) {
        mixer.set_bus_paused(&AudioBusId::MASTER, run.paused)?;
    }
    match audio.director.start(&mut mixer, &clips) {
        Err(AudioError::PendingGesture) => return Ok(()),
        result => result?,
    }
    audio.director.update()?;
    let charged = is_charged(run.phase);
    if charged != audio.playing_charged {
        let mut cue = cues.get_mut(run.actors.relay)?;
        audio.transition(charged)?;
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

    let idle_track = load_track(&source, IDLE_TRACK, AudioStreamFormat::Vorbis)?;
    let charged_track = load_track(&source, CHARGED_TRACK, AudioStreamFormat::Opus)?;
    crossfade(
        &mut app.world_mut()?.resource_mut::<AudioMixer>(),
        &idle_track,
        Duration::ZERO,
    )?;

    let idle = until(&mut app, |mixer| {
        let playback = mixer.bgm_playback()?;
        (meter(mixer, &AudioBusId::BGM).peak_left > 0.01).then(|| playback.position())
    })?;
    app.world_mut()?
        .resource_mut::<AudioMixer>()
        .pause_bus(&AudioBusId::MASTER)?;
    app.update_with_delta(Duration::ZERO)?;
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
    let mixer = app.world().resource::<AudioMixer>();
    let stream = mixer.bgm_playback().ok_or("idle stream disappeared")?;
    if stream.state() != PlaybackState::Paused || stream.position() != idle {
        return Err("paused music changed its playback position".into());
    }
    app.world_mut()?
        .resource_mut::<AudioMixer>()
        .resume_bus(&AudioBusId::MASTER)?;
    app.update_with_delta(Duration::ZERO)?;
    let resumed = until(&mut app, |mixer| {
        let stream = mixer.bgm_playback()?;
        (stream.position() > idle + Duration::from_millis(150)).then(|| stream.position())
    })?;

    crossfade(
        &mut app.world_mut()?.resource_mut::<AudioMixer>(),
        &charged_track,
        CROSSFADE,
    )?;
    app.update_with_delta(Duration::ZERO)?;
    let charged = app
        .world()
        .resource::<AudioMixer>()
        .bgm_playback()
        .ok_or("charged stream never started")?
        .position();
    if charged >= resumed {
        return Err("charge did not crossfade to a new stream".into());
    }
    until(&mut app, |mixer| {
        let stream = mixer.bgm_playback()?;
        (stream.position() > CROSSFADE && meter(mixer, &AudioBusId::BGM).peak_left > 0.01)
            .then_some(())
    })?;
    app.world_mut()?
        .resource_mut::<AudioMixer>()
        .bgm_playback_mut()
        .ok_or("missing charged stream")?
        .stop(Duration::ZERO);
    app.finish()
        .map_err(|_| "could not retire the stream probe")?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?;
    app.set_asset_source(source)?;
    simulation::install(&mut app)?;
    pilot::install(&mut app)?;

    let relay = app.world().resource::<Run>().actors.relay;
    let origin = app
        .world()
        .get::<Transform>(relay)
        .ok_or("relay has no pose")?
        .translation;
    let listener = app
        .world_mut()?
        .spawn(Transform::from_translation(origin - 10.0 * Vec3::X))
        .id();
    install(&mut app, listener)?;
    pilot::install_footstep_audio(&mut app)?;
    app.update_with_delta(Duration::ZERO)?;
    let occlusion = stress::acoustics(&mut app, listener, relay, origin)?;
    let frame = |app: &App| {
        app.world()
            .resource::<RelayAudio>()
            .director
            .rendered_frame()
    };
    app.world_mut()?.resource_mut::<Run>().paused = true;
    app.update_with_delta(Duration::ZERO)?;
    let paused = frame(&app);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
    if frame(&app) != paused {
        return Err("paused director advanced".into());
    }
    app.world_mut()?.resource_mut::<Run>().paused = false;
    app.update_with_delta(Duration::ZERO)?;
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
    if frame(&app) <= paused {
        return Err("director did not resume".into());
    }
    app.world_mut()?.resource_mut::<Run>().phase = Phase::Escape;
    app.update_with_delta(Duration::ZERO)?;
    let boundary = app
        .world()
        .resource::<RelayAudio>()
        .director
        .scheduled_frame()
        .ok_or("missing charged boundary")?;
    let right = until(&mut app, |mixer| {
        let sound = meter(mixer, &AudioBusId::SFX);
        (sound.peak_right > 0.01 && sound.peak_right > 1.12 * sound.peak_left).then_some(sound)
    })?;
    app.world_mut()?
        .get_mut::<Transform>(listener)
        .ok_or("listener disappeared")?
        .rotation = Quat::from_rotation_y(std::f32::consts::PI);
    let left = until(&mut app, |mixer| {
        let sound = meter(mixer, &AudioBusId::SFX);
        (sound.peak_left > 0.01 && sound.peak_left > 1.12 * sound.peak_right).then_some(sound)
    })?;
    let error = stress::transition(&mut app, boundary, true)?;
    app.world_mut()?.resource_mut::<Run>().phase = Phase::FindCell;
    app.update_with_delta(Duration::ZERO)?;
    let boundary = app
        .world()
        .resource::<RelayAudio>()
        .director
        .scheduled_frame()
        .ok_or("missing idle boundary")?;
    let error = error.max(stress::transition(&mut app, boundary, false)?);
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
    stress::verify(&mut app, [&idle_track, &charged_track], error, occlusion)?;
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

#[cfg(not(target_arch = "wasm32"))]
mod stress;
