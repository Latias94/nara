//! The director owns the rendered transport. All clips are resident, generated at startup.
use std::time::Duration;

use nara::{
    asset::allocate_anonymous_handle,
    audio::{FilterMode, synth::*, *},
    prelude::*,
};

use crate::LabResult;

pub const RATE: u32 = 48_000;
pub const STATES: [&str; 3] = ["Explore", "Tension", "Combat"];
pub const PRESETS: [&str; 3] = ["Studio Flat", "Cathedral Hall", "Lo-Fi Radio"];

#[derive(Resource)]
pub struct Desk {
    graphs: [AudioMixAsset; 3],
    pads: [AudioClip; 4],
    pub preset: usize,
    pub closed: bool,
    pub travel: f32,
}

fn graph(index: usize) -> LabResult<AudioMixAsset> {
    let hall = index == 1;
    let mut master = MasterDef {
        profile: Some(MasteringProfile::ProductionSafe),
        ..Default::default()
    };
    if index == 2 {
        let filter = |mode, cutoff_hz| BusEffectConfig::Filter {
            mode,
            cutoff_hz,
            resonance: 0.2,
            mix: 1.0,
        };
        master.effects = vec![
            filter(FilterMode::HighPass, 380.),
            BusEffectConfig::Distortion {
                kind: DistortionKind::SoftClip,
                drive_db: 12.,
                mix: 0.6,
            },
            filter(FilterMode::LowPass, 2850.),
        ];
    }
    let mut effects = Vec::new();
    if hall {
        effects.push(BusEffectConfig::Delay {
            delay_seconds: 0.083,
            feedback: 0.32,
            damping_hz: Some(5900.),
            mix: 0.42,
        });
    }
    effects.push(BusEffectConfig::Reverb {
        feedback: if hall { 0.88 } else { 0.36 },
        damping: 0.38,
        stereo_width: 0.94,
        mix: 1.,
    });
    let bus = |name: &str, parent: &str| AudioBusDef {
        name: name.into(),
        parent: parent.into(),
        ..Default::default()
    };
    let source = AudioMixSource {
        master,
        // MusicDeck always plays into the engine's BGM leaf.
        buses: vec![
            bus("bgm", "music"),
            bus("music", "master"),
            bus("sfx", "master"),
        ],
        auxes: vec![AudioAuxDef {
            name: "reverb".into(),
            output: "master".into(),
            volume: 1.,
            effects,
        }],
        sends: ["music", "sfx"]
            .map(|name| AudioSendDef {
                source: name.into(),
                target_aux: "reverb".into(),
                tap: SendTapPoint::PostFader,
                gain: [0.14, 0.78, 0.04][index],
            })
            .into(),
        sidechains: vec![SidechainDef {
            detector: "sfx".into(),
            target: "music".into(),
            threshold_db: -32.,
            reduction_db: 14.,
            attack_ms: 4.,
            release_ms: 320.,
        }],
        ..Default::default()
    };
    let bytes = AudioMixAsset::try_from(source)?.encode_cooked()?;
    if !bytes.starts_with(b"NAMX\x01\0") {
        return Err("unexpected mix format".into());
    }
    Ok(AudioMixAsset::from_cooked(&bytes)?)
}

// Four seconds at 120 bpm. Chord tones double as the arpeggiator's note pool.
fn stem(track: usize) -> LabResult<AudioClip> {
    let harmony = [
        [0, 7, 10, 14],
        [-5, 2, 5, 12],
        [-2, 5, 9, 14],
        [-7, 0, 5, 9],
    ];
    let period = [1., 0.5, 0.125][track];
    let env = Adsr {
        attack_secs: [0.14, 0.008, 0.003][track],
        decay_secs: period * 0.26,
        sustain: [0.78, 0.46, 0.2][track],
        release_secs: period * 0.32,
    };
    let mut voices = std::array::from_fn::<_, 4, _>(|i| {
        Oscillator::new(
            RATE,
            if i == 0 || track == 1 {
                Waveform::Triangle
            } else {
                Waveform::Sine
            },
        )
    });
    let mut filter = OnePoleFilter::low_pass(RATE, [1200., 240., 3200.][track]);
    Ok(AudioClip::from_fn(RATE, Duration::from_secs(4), |time| {
        let t = time as f32;
        let chord = harmony[time as usize];
        let step = (t / period) as usize;
        let hz = |note: i32| 146.832 * 2.0_f32.powf(note as f32 / 12.);
        let signal = match track {
            0 => {
                voices
                    .iter_mut()
                    .zip(chord)
                    .map(|(v, n)| v.sample_at(hz(n)))
                    .sum::<f32>()
                    * 0.087
            }
            1 => voices[0].sample_at(hz(chord[0] - 12 + 7 * (step % 2) as i32)) * 0.31,
            _ => voices[1].sample_at(hz(chord[[0, 2, 1, 3, 2, 0, 3, 1][step % 8]] + 12)) * 0.19,
        };
        let sample = filter.process(signal) * env.evaluate(t % period, period * 0.68);
        [sample; 2]
    })?)
}

#[derive(Clone, Copy)]
enum Patch {
    Bell,
    Brass,
    Laser,
    Snare,
    Stinger,
}

fn synth(patch: Patch) -> LabResult<AudioClip> {
    use Patch::*;
    let (wave, gate, release, cutoff) = match patch {
        Bell => (Waveform::Sine, 0.14, 1.16, 8300.),
        Brass => (Waveform::Saw, 0.23, 0.19, 1500.),
        Laser => (Waveform::Triangle, 0.19, 0.22, 4700.),
        Snare => (Waveform::Sine, 0.04, 0.19, 9600.),
        Stinger => (Waveform::Sine, 0.22, 0.51, 7600.),
    };
    let env = Adsr {
        attack_secs: 0.003,
        decay_secs: 0.09,
        sustain: 0.57,
        release_secs: release,
    };
    let [mut a, mut b, mut c] = std::array::from_fn(|_| Oscillator::new(RATE, wave));
    let mut noise = NoiseGen::new(118, NoiseKind::White);
    let mut tone = OnePoleFilter::low_pass(RATE, cutoff);
    Ok(AudioClip::from_fn(
        RATE,
        Duration::from_secs_f32(gate + release),
        |time| {
            let t = time as f32;
            let signal = match patch {
                Bell => {
                    0.59 * a.sample_at(880.) + 0.22 * b.sample_at(1763.) + 0.14 * c.sample_at(2649.)
                }
                Brass => 0.32 * (a.sample_at(220.) + b.sample_at(293.66) + c.sample_at(349.23)),
                Laser => 0.88 * a.sample_at(2100. * (-9. * t).exp() + 92.),
                Snare => 0.69 * noise.sample() + 0.31 * a.sample_at(161. + 160. * (-48. * t).exp()),
                Stinger => 0.25 * (a.sample_at(587.33) + b.sample_at(880.) + c.sample_at(1318.51)),
            };
            [tone.process(signal) * env.evaluate(t, gate); 2]
        },
    )?)
}

pub fn install(world: &mut World) -> LabResult<Handle<AudioClip>> {
    let mut clips = world.resource_mut::<Assets<AudioClip>>();
    let mut add = |clip| -> LabResult<_> {
        let id = allocate_anonymous_handle()?;
        clips.insert(id, clip);
        Ok(id)
    };
    let mut stems = Vec::new();
    for (i, name) in ["bed_pad", "pulse_bass", "lead_arp"]
        .into_iter()
        .enumerate()
    {
        stems.push(MusicStemSpec {
            name: name.into(),
            clip: add(stem(i)?)?,
            initial_weight: 0.,
        });
    }
    let emitter = stems[2].clip;
    let stinger = add(synth(Patch::Stinger)?)?;
    let weights = [[1., 0., 0.], [0.88, 0.82, 0.], [0.78, 1., 1.]];
    let deck = MusicDeck::new(
        MusicClock::new(120., 4)?,
        stems,
        STATES
            .into_iter()
            .zip(weights)
            .map(|(n, w)| MusicStateMix::new(n, w))
            .collect(),
    )?;
    let rule = MusicRule {
        from: None,
        to: 0,
        quantize: MusicQuantization::NextBeat,
        fade_frames: 3600,
        stinger: None,
    };
    let score = MusicScore {
        tempo: TempoDef::default(),
        initial_state: 0,
        segments: vec![],
        // Re-entering the current mix fires a cue without changing stem weights.
        transitions: (0..3)
            .map(|to| MusicRule {
                from: Some(to),
                to,
                stinger: Some(0),
                ..rule
            })
            .collect(),
        default_transition: Some(rule),
        stingers: vec![MusicStinger {
            clip: stinger,
            gain: 0.8,
        }],
    };
    world.insert_resource(MusicDirector::new(deck, score, RATE)?);
    let graphs = [graph(0)?, graph(1)?, graph(2)?];
    world.resource_mut::<AudioMixer>().apply_mix(&graphs[0])?;
    use Patch::*;
    world.insert_resource(Desk {
        graphs,
        pads: [synth(Bell)?, synth(Brass)?, synth(Laser)?, synth(Snare)?],
        preset: 0,
        closed: false,
        travel: 0.,
    });
    Ok(emitter)
}

pub fn press(world: &mut World, key: KeyCode) -> LabResult {
    use KeyCode::*;
    world.resource_scope(|world, mut desk: nara::ecs::Mut<Desk>| -> LabResult {
        match key {
            KeyB => desk.closed = !desk.closed,
            KeyM | KeyS => {
                let mut director = world.resource_mut::<MusicDirector>();
                let current = director.snapshot().state_id.unwrap_or(0);
                director.request(if key == KeyS {
                    current
                } else {
                    (current + 1) % 3
                })?;
            }
            Digit1 | Digit2 | Digit3 => {
                let i = if key == Digit1 {
                    0
                } else if key == Digit2 {
                    1
                } else {
                    2
                };
                if i != desk.preset {
                    world
                        .resource_mut::<AudioMixer>()
                        .apply_mix(&desk.graphs[i])?;
                    desk.preset = i;
                }
            }
            _ => {
                if let Some(i) = [Digit5, Digit6, Digit7, Digit8]
                    .iter()
                    .position(|&k| k == key)
                {
                    world
                        .resource_mut::<AudioMixer>()
                        .play_one_shot(&desk.pads[i], &AudioBusId::SFX)?;
                }
            }
        }
        Ok(())
    })
}
