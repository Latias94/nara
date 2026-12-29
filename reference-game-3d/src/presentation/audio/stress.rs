//! Offline evidence from the same cooked mix, mixer admission pool and fixed physics world.
use super::super::music::{MIX, RATE};
use super::*;
use nara::audio::{
    AudioConfirmationPolicy, AudioCueIntent, AudioCueKey, AudioRollbackReconciler, AudioSourceId,
    CueId, MasteringProfile, OneShotOptions, ZoneBlend,
};
use nara::physics3d::Collider3d;

pub(super) fn acoustics(
    app: &mut App,
    listener: Entity,
    relay: Entity,
    origin: Vec3,
) -> GameResult<bool> {
    let world = app.world_mut()?;
    world.get_mut::<Transform>(listener).unwrap().translation = origin - 2.0 * Vec3::X;
    world
        .get_mut::<AudioOcclusion3d>(relay)
        .unwrap()
        .smoothing_speed = 0.0;
    let wall = world
        .spawn((
            Transform::from_translation(origin - Vec3::X),
            Collider3d::Sphere { radius: 0.32 },
            AudioAcousticMaterial3d::OPEN,
        ))
        .id();
    let mut factors = vec![];
    for material in [
        AudioAcousticMaterial3d::OPEN,
        AudioAcousticMaterial3d::GLASS,
        AudioAcousticMaterial3d::CONCRETE,
    ] {
        app.world_mut()?.entity_mut(wall).insert(material);
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
        factors.push(
            app.world()
                .get::<AudioOcclusion3d>(relay)
                .unwrap()
                .occlusion_factor,
        );
    }
    let world = app.world_mut()?;
    world.despawn(wall);
    world
        .get_mut::<AudioOcclusion3d>(relay)
        .unwrap()
        .smoothing_speed = AudioOcclusion3d::default().smoothing_speed;
    let mut blend = ZoneBlend::<2>::default();
    let levels: Vec<_> = world
        .query::<(&AudioReverbZone3d, &Transform)>()
        .iter(world)
        .filter(|(z, t)| t.translation.distance(origin) <= z.inner_radius)
        .map(|(z, _)| (1, z.wet_level))
        .collect();
    let levels = levels
        .try_into()
        .map_err(|_| "relay must be inside both rooms")?;
    for _ in 0..30 {
        let wet = blend.advance(levels, 1.0 / 60.0, 2);
        if !wet.iter().all(|v| *v > 0.0) || wet.iter().sum::<f32>() > 1.0 + f32::EPSILON {
            return Err("unbounded room return".into());
        }
    }
    if !(factors[0] < 0.01 && factors[1] > factors[0] + 0.1 && factors[2] > factors[1] + 0.1) {
        return Err(format!("occlusion factors {factors:?}").into());
    }
    Ok(true)
}

fn render(mixer: &mut AudioMixer, frames: usize) -> GameResult<()> {
    let mut pcm = vec![0.0; frames * 2];
    if !mixer.render_mock_pcm(&mut pcm) || pcm.iter().any(|v| !v.is_finite() || v.abs() >= 1.0) {
        return Err("invalid master PCM".into());
    }
    Ok(())
}

pub(super) fn transition(app: &mut App, boundary: u64, charged: bool) -> GameResult<u64> {
    let now = app
        .world()
        .resource::<RelayAudio>()
        .director
        .rendered_frame();
    let bar = 2 * u64::from(RATE);
    if boundary != (now / bar + 1) * bar {
        return Err(format!("expected next bar after {now}, scheduled {boundary}").into());
    }
    let weight = |app: &App| {
        let deck = app.world().resource::<RelayAudio>().director.deck();
        deck.stem_weight(
            deck.stems()
                .iter()
                .position(|s| s.name == "charged")
                .unwrap(),
        )
        .unwrap()
    };
    render(
        &mut app.world_mut()?.resource_mut::<AudioMixer>(),
        (boundary - now) as usize + 15600,
    )?;
    let director = &app.world().resource::<RelayAudio>().director;
    let actual = director.last_transition_frame().ok_or("missed bar")?;
    if director.stinger_starts() != 1 || (weight(app) - 0.5).abs() > 0.01 {
        return Err(format!(
            "bad stinger or midpoint: {} {}",
            director.stinger_starts(),
            weight(app)
        )
        .into());
    }
    render(&mut app.world_mut()?.resource_mut::<AudioMixer>(), 15601)?;
    if (weight(app) - f32::from(charged)).abs() > 0.01
        || meter(app.world().resource(), &AudioBusId::BGM).peak_left <= 0.0
    {
        return Err("650 ms crossfade did not complete".into());
    }
    Ok(actual.abs_diff(boundary))
}

fn rollback(clips: &Assets<AudioClip>, clip: Handle<AudioClip>) -> GameResult<u64> {
    let mut mixer = AudioMixer::mock()?;
    let mut ledger = AudioRollbackReconciler::default();
    let key = |sim_tick| AudioCueKey {
        sim_tick,
        source: AudioSourceId(4),
        cue: CueId(1),
    };
    for generation in 0..2 {
        ledger.begin_replay_batch(1, 5, generation)?;
        for tick in 1..=5 {
            ledger.record_tick_cues(
                tick,
                &[AudioCueIntent {
                    volume: 1.0,
                    pitch: 1.0,
                    key: key(tick),
                    clip,
                    bus: AudioBusId::SFX,
                    priority: 10,
                    policy: AudioConfirmationPolicy::Speculative {
                        grace_frames: 240,
                        fade_frames: 240,
                    },
                    payload_fingerprint: 4,
                }],
            )?;
        }
        ledger.finish_replay_batch(&mut mixer, clips)?;
        let mut pcm = [0.; 2048];
        if !mixer.render_mock_pcm(&mut pcm)
            || pcm.iter().any(|s| !s.is_finite())
            || (generation == 0 && !pcm.iter().any(|s| s.abs() > 1e-6))
        {
            return Err("rollback PCM verification failed".into());
        }
    }
    let stats = ledger.snapshot();
    if stats.deduplicated != 5 || (1..=5).any(|t| ledger.physical_starts(key(t)) != 1) {
        return Err(format!("rollback failed: {stats:?}").into());
    }
    Ok(stats.duplicate_starts)
}

fn ducking(mix: &AudioMixAsset) -> GameResult<bool> {
    let mut mixer = AudioMixer::mock()?;
    mixer.apply_mix(mix)?;
    let reference = AudioClip::from_mono_f32(RATE, &vec![0.2; 24000])?;
    let _music = mixer.play_one_shot(&reference, &AudioBusId::BGM)?;
    render(&mut mixer, 4096)?;
    let dry = meter(&mixer, &AudioBusId::BGM).peak_left;
    let _voice = mixer.play_one_shot(&reference, &AudioBusId::VOICE)?;
    render(&mut mixer, 4096)?;
    render(&mut mixer, 1024)?;
    let ducked = meter(&mixer, &AudioBusId::BGM).peak_left;
    Ok(ducked > 0.0 && ducked < dry * 0.6)
}

pub(super) fn verify(
    app: &mut App,
    tracks: [&AudioStream; 2],
    music_boundary_error_frames: u64,
    occlusion_verified: bool,
) -> GameResult<()> {
    let world = app.world_mut()?;
    let handle = load_asset_sync::<AudioClip>(world, RELAY_CUE.parse()?)?;
    let mix = load_asset_sync::<AudioMixAsset>(world, MIX.parse()?)?;
    let ducks = ducking(
        world
            .resource::<Assets<AudioMixAsset>>()
            .get(mix)
            .ok_or("missing mix")?,
    )?;
    let clips = world.resource::<Assets<AudioClip>>();
    let rollback_duplicate_starts = rollback(clips, handle)?;
    let clip = clips.get(handle).ok_or("missing combat sample")?.clone();
    // Arm a real bar transition and render the burst across its stinger onset.
    world.resource_mut::<Run>().phase = Phase::Escape;
    let mut loops = Vec::new();
    let gameplay = AudioBusId::new("gameplay");
    for i in 0..12 {
        loops.push(
            world
                .spawn((
                    Transform::from_xyz(i as f32 * 0.1, 1.0, -1.5),
                    SpatialAudio3d::default(),
                    AudioPlayer {
                        bus: gameplay.clone(),
                        looping: true,
                        priority: 160,
                        ..AudioPlayer::new(handle)
                    },
                ))
                .id(),
        );
    }
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP)?;
    let director = &app.world().resource::<RelayAudio>().director;
    let boundary = director
        .scheduled_frame()
        .ok_or("missing burst transition")?;
    let lead = boundary
        .checked_sub(director.rendered_frame() + 512)
        .ok_or("missed burst lead")?;
    if !loops.iter().all(|&id| {
        app.world()
            .get::<AudioPlayback>(id)
            .is_some_and(|p| p.state() == PlaybackState::Playing)
    }) {
        return Err("spatial loops did not start".into());
    }
    let mut requests = loops.len() + 1; // Includes the armed music/stinger transition.
    let mut mixer = app.world_mut()?.resource_mut::<AudioMixer>();
    let acoustic = mixer.causal_snapshot().acoustics;
    if acoustic.active_zones != 2 || acoustic.wet_sends < 2 {
        return Err(format!("missing zone sends: {acoustic:?}").into());
    }
    render(&mut mixer, lead as usize)?;
    let mut streams = Vec::new();
    for stream in tracks {
        streams.push(mixer.play_stream(
            stream,
            &AudioBusId::BGM,
            AudioStreamSettings::default(),
        )?);
        requests += 1;
    }
    // Intentionally below every combat priority so only the reservation protects it.
    let voice = mixer.play_one_shot_with(
        &clip,
        OneShotOptions::default()
            .with_bus(AudioBusId::VOICE)
            .with_priority(0),
    )?;
    requests += 1;
    let limits = mixer.voice_limits();
    let (physical_limit, retiring_limit) = (limits.physical, limits.retiring);
    let (mut physical_peak, mut retiring_peak) = (0, 0);
    let mut shots = Vec::new();
    let history = mixer.voice_decisions().len();
    let burst_start = requests;
    while requests < 256 {
        let bus = if requests.is_multiple_of(12) {
            AudioBusId::new("ui")
        } else {
            gameplay.clone()
        };
        let options = OneShotOptions::default()
            .with_bus(bus)
            .with_priority((requests / 2) as u8);
        match mixer.play_one_shot_with(&clip, options) {
            Ok(shot) => shots.push(shot),
            Err(AudioError::SoundCapacity(_)) => {}
            Err(e) => return Err(e.into()),
        }
        requests += 1;
        let totals = mixer.voice_totals().voices;
        physical_peak = physical_peak.max(totals.physical as usize);
        retiring_peak = retiring_peak.max(totals.retiring as usize);
    }
    if mixer.voice_decisions().len() - history != requests - burst_start {
        return Err("lost admission decisions".into());
    }
    render(&mut mixer, 4096)?;
    let totals = mixer.voice_totals();
    let master = mixer.master_meter();
    let profile = mixer.mastering_profile();
    let hard_clip_samples = master.hard_clip_samples;
    let nonfinite_samples = master.nonfinite_samples;
    let director = &app.world().resource::<RelayAudio>().director;
    let music_boundary_error_frames = music_boundary_error_frames.max(
        boundary.abs_diff(
            director
                .last_transition_frame()
                .ok_or("missing transition under pressure")?,
        ),
    );
    let priority_protection_verified = ducks
        && director.stinger_starts() == 2
        && totals.protected_music > 0
        && totals.protected_dialogue > 0
        && voice.is_playing()
        && streams.iter().all(|s| s.state() == PlaybackState::Playing);
    println!(
        r#"{{"requests":{requests},"physical_peak":{physical_peak},"physical_limit":{physical_limit},"retiring_peak":{retiring_peak},"retiring_limit":{retiring_limit},"hard_clip_samples":{hard_clip_samples},"nonfinite_samples":{nonfinite_samples},"music_boundary_error_frames":{music_boundary_error_frames},"occlusion_verified":{occlusion_verified},"priority_protection_verified":{priority_protection_verified},"rollback_duplicate_starts":{rollback_duplicate_starts}}}"#
    );
    if requests != 256
        || physical_peak != physical_limit
        || retiring_peak == 0
        || retiring_peak > retiring_limit
        || totals.voices.rejected == 0
        || !priority_protection_verified
        || !occlusion_verified
        || hard_clip_samples
            + nonfinite_samples
            + music_boundary_error_frames
            + rollback_duplicate_starts
            != 0
        || profile != MasteringProfile::ProductionSafe
        || master.limiter_delay_frames != 240
    {
        return Err(format!("stress failure: {totals:?} {master:?} ducking={ducks}").into());
    }
    Ok(())
}
