use super::*;
use nara::{
    audio::{AudioOutput, MasteringProfile},
    render_wgpu::write_rgba8_png,
};
use std::{fs, path::Path};

fn drive(runner: &mut OffscreenRunner, action: impl FnOnce(&mut World) -> LabResult) -> LabResult {
    let outcome = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(action))?;
    if let Some(fault) = outcome.post_operation_fault {
        return Err(nara::app::RuntimeScopeError::Faulted { fault }.into());
    }
    outcome.output
}

fn pcm(world: &mut World) -> LabResult {
    // Overlap coherent transients to exercise the limiter even at a quiet point in the score.
    for _ in 0..4 {
        sound::press(world, KeyCode::Digit5)?;
    }
    let mut mixer = world.resource_mut::<AudioMixer>();
    let mut peak = 0f32;
    let mut energy = 0f64;
    let mut samples = [0.; 512];
    for _ in 0..100 {
        if !mixer.render_mock_pcm(&mut samples) {
            return Err("mock rendering unavailable".into());
        }
        for sample in samples {
            if !sample.is_finite() {
                return Err("nonfinite PCM".into());
            }
            peak = peak.max(sample.abs());
            energy += f64::from(sample).powi(2);
        }
        let meters = peaks(&mixer);
        if !meters.iter().all(|p| p.is_finite()) {
            return Err("nonfinite bus peak".into());
        }
    }
    // Isolate the director, silence the wet tail, then drain the limiter lookahead.
    mixer.set_bus_soloed(&AudioBusId::new("music"), true)?;
    mixer.set_bus_muted(&AudioBusId::new("reverb"), true)?;
    mixer.advance_mock(Duration::from_millis(100));
    let mut solo = [0.; 8192];
    if !mixer.render_mock_pcm(&mut solo) {
        return Err("music render unavailable".into());
    }
    let music = solo.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
    let [_, dry, sfx, wet] = peaks(&mixer);
    if !music.is_finite() || music <= 0. || dry <= 0. || sfx != 0. || wet != 0. {
        return Err(format!("music isolation failed: {music} / {dry} / {sfx} / {wet}").into());
    }
    let m = mixer.master_meter();
    let pre = m.pre_limiter_peak;
    println!(
        "PCM | Master energy {:.6} | Music solo energy {:.6} | pre {:.6} | peak {:.6} ({:.3} dBFS) | hard clips {}",
        energy,
        music,
        pre,
        peak,
        db(peak),
        m.hard_clip_samples
    );
    let ceiling = 10f32.powf(-1. / 20.);
    if mixer.mastering_profile() != MasteringProfile::ProductionSafe
        || pre <= ceiling
        || peak > ceiling
        || energy <= 0.
        || m.post_limiter_peak > ceiling
        || m.hard_clip_samples != 0
        || m.nonfinite_samples != 0
        || m.gain_reduction_db <= 0.
    {
        return Err("mastering or music energy check failed".into());
    }
    Ok(())
}

pub fn run(dir: Option<&Path>) -> LabResult {
    use KeyCode::*;
    let (gpu, config) = showcase_verify::request_offscreen()?;
    println!("GPU {} | 1280x720", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder =
        OffscreenRunner::builder(gpu, app, Extent2d::new(1280, 720).unwrap(), config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    setup(builder.app_mut(), target)?;
    let mut runner = builder.start()?;
    let mixer = runner.runtime().world().resource::<AudioMixer>();
    if mixer.output() != AudioOutput::Mock {
        return Err("expected mock output".into());
    }
    let mut generation = mixer.graph_generation();
    let mut detector = mixer
        .sidechain_target_id("sfx", "music")
        .ok_or("missing sidechain")?;
    let mut open = None;
    let mut cue = None;
    let mut shots: Vec<(&str, Vec<u8>)> = Vec::new();
    for frame in 1..=138 {
        let keys: &[KeyCode] = match frame {
            19 => &[KeyB, KeyM],
            40 => &[KeyM],
            68 => &[KeyS],
            96 => &[KeyB, Digit3],
            109 => &[Digit2],
            133 => &[Digit5, Digit6, Digit7, Digit8],
            _ => &[],
        };
        if !keys.is_empty() {
            drive(&mut runner, |world| {
                for &key in keys {
                    sound::press(world, key)?;
                }
                Ok(())
            })?;
        }
        let is_capture = matches!(frame, 18 | 94 | 138);
        let output = if is_capture || matches!(frame, 17 | 93 | 137) {
            Some(runner.step(STEP)?)
        } else {
            runner.runtime_mut().drive(STEP)?;
            None
        };
        let world = runner.runtime().world();
        let mixer = world.resource::<AudioMixer>();
        let music = world.resource::<MusicDirector>();
        if let Some(error) = music.deck().error() {
            return Err(error.to_string().into());
        }
        if let Some(error) = mixer.dsp_error() {
            return Err(error.into());
        }
        if frame == 68 {
            cue = music.scheduled_frame();
        }
        if frame == 39 && music.snapshot().state_id != Some(1) {
            return Err("missed Tension".into());
        }
        if matches!(frame, 96 | 109) {
            let next = mixer
                .sidechain_target_id("sfx", "music")
                .ok_or("lost detector")?;
            if next == detector || mixer.graph_generation() <= generation {
                return Err("stale graph".into());
            }
            generation = mixer.graph_generation();
            detector = next;
            println!(
                "NAMX v1 | generation {generation} | {}",
                PRESETS[world.resource::<Desk>().preset]
            );
        }
        let (name, state) = match frame {
            18 => ("audio_lab_open_stage.png", 0),
            94 => ("audio_lab_occluded_door.png", 2),
            138 => ("audio_lab_cathedral_dsp.png", 2),
            _ => continue,
        };
        let stage = world.resource::<stage::Stage>();
        let voice = world
            .get::<AudioPlayback>(stage.emitter)
            .ok_or("missing emitter")?;
        let gain = voice.effective_gain().ok_or("missing spatial gain")?;
        let hz = voice.occlusion_cutoff_hz().ok_or("missing LPF")?;
        let duck = mixer.sidechain_gain("music").ok_or("missing reduction")?;
        let levels = peaks(mixer);
        let hud = world.resource::<Console>();
        println!(
            "{name} | {} | {} | {:.2} dB / {:.1} Hz | peaks {levels:.4?} | duck {:.2} dB",
            hud.state,
            hud.door,
            db(gain),
            hz,
            db(duck)
        );
        if music.snapshot().state_id != Some(state)
            || hud.state != STATES[state as usize]
            || !gain.is_finite()
            || !hz.is_finite()
        {
            return Err("score or probe mismatch".into());
        }
        match frame {
            18 if gain > 0.99
                && hz > 19990.
                && !hud.sealed
                && hud.door == "OPEN"
                && duck > 0.99 =>
            {
                open = Some((gain, hz))
            }
            94 if hud.sealed
                && hud.door == "SEALED"
                && open.is_some_and(|(g, h)| gain < g * 0.5 && hz < h * 0.5) =>
            {
                if music.stinger_starts() != 1
                    || cue != music.last_transition_frame()
                    || !cue.is_some_and(|f| f > 0 && f % 24000 == 0)
                {
                    return Err("missed beat stinger".into());
                }
                println!(
                    "Explore -> Tension -> Combat | stinger at frame {}",
                    cue.unwrap()
                );
            }
            138 if hud.preset == PRESETS[1]
                && !hud.sealed
                && hud.door == "OPEN"
                && hz > 19000.
                && gain > 0.98
                && duck < 0.8
                && levels.iter().all(|p| *p > 0.) =>
            {
                if mixer.causal_why(detector).is_none() {
                    return Err("no active ducking decision".into());
                }
            }
            _ => return Err(format!("probe, DSP or ducking failed at frame {frame}").into()),
        }
        let frame_out = output.as_ref().ok_or("missing capture frame")?;
        let pixels = runner.readback_primary(frame_out)?;
        if pixels.len() != 1280 * 720 * 4
            || pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[1] > 150)
                .count()
                < 5000
            || shots.iter().any(|(_, prev)| {
                prev.iter()
                    .zip(&pixels)
                    .filter(|(a, b)| a.abs_diff(**b) > 24)
                    .count()
                    < 25000
            })
        {
            return Err(format!("blank or repeated capture: {name}").into());
        }
        shots.push((name, pixels));
    }
    drive(&mut runner, pcm)?;
    runner.finish()?;
    if let Some(dir) = dir {
        fs::create_dir_all(dir)?;
        for (name, pixels) in shots {
            write_rgba8_png(dir.join(name), 1280, 720, &pixels)?;
        }
    }
    println!("Resonance Stage verified");
    Ok(())
}
