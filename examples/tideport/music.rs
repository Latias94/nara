#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TideportScoreState {
    Calm,
    Warning,
    Storm,
    Typhoon,
}

pub fn score_state_for(sim_seconds: f32) -> TideportScoreState {
    if sim_seconds >= 630.0 {
        TideportScoreState::Typhoon
    } else if sim_seconds >= 500.0 {
        TideportScoreState::Storm
    } else if sim_seconds >= 300.0 {
        TideportScoreState::Warning
    } else {
        TideportScoreState::Calm
    }
}

impl TideportScoreState {
    /// Cue name and power weights in pad, pulse, swell, ostinato order.
    pub fn mix(self) -> (&'static str, [f32; 4]) {
        match self {
            Self::Calm => ("Calm", [0.80, 0.12, 0.04, 0.00]),
            Self::Warning => ("Warning", [0.65, 0.38, 0.20, 0.08]),
            Self::Storm => ("Storm", [0.45, 0.58, 0.55, 0.40]),
            Self::Typhoon => ("Typhoon", [0.32, 0.72, 0.85, 0.90]),
        }
    }
}

#[cfg(feature = "audio")]
pub(crate) use playback::{Playback, install};

#[cfg(feature = "audio")]
mod playback {
    use std::f64::consts::{PI, TAU};

    use nara::{asset::allocate_anonymous_handle, prelude::*};

    use super::{TideportScoreState, score_state_for};
    use crate::{DemoResult, simulation::TideportSimulation};

    const BPM: u32 = 96;
    const BEATS_PER_BAR: u32 = 4;
    const RATE: u32 = 24_000;
    const BEAT: u32 = RATE * 60 / BPM;
    const FRAMES: u32 = BEAT * BEATS_PER_BAR * 4;
    const SILENCE: &str = "Muted";

    #[derive(Resource)]
    pub(crate) struct Playback {
        pub music_muted: bool,
        queued: Option<TideportScoreState>,
    }

    pub(crate) fn install(app: &mut App) -> DemoResult {
        use TideportScoreState::*;

        let world = app.world_mut()?;
        world.init_resource::<Assets<AudioClip>>();
        let mut stems = Vec::new();
        for (index, name) in ["pad", "pulse", "swell", "ostinato"]
            .into_iter()
            .enumerate()
        {
            let clip = allocate_anonymous_handle()?;
            world
                .resource_mut::<Assets<AudioClip>>()
                .insert(clip, synthesize(index)?);
            stems.push(MusicStemSpec {
                name: name.into(),
                clip,
                initial_weight: 0.0,
            });
        }
        let mut mixes = vec![MusicStateMix::new(SILENCE, [0.0; 4])];
        for state in [Calm, Warning, Storm, Typhoon] {
            let (name, weights) = state.mix();
            mixes.push(MusicStateMix::new(name, weights));
        }
        let clock = MusicClock::new(BPM as f32, BEATS_PER_BAR)?;
        app.insert_resource(MusicDeck::new(clock, stems, mixes)?)?
            .insert_resource(Playback {
                music_muted: true,
                queued: None,
            })?
            .add_systems(PostUpdate, update)?;
        Ok(())
    }

    fn update(
        simulation: Res<TideportSimulation>,
        mut playback: ResMut<Playback>,
        mut deck: ResMut<MusicDeck>,
    ) {
        let target = (!playback.music_muted).then(|| score_state_for(simulation.sim_seconds));
        if target == playback.queued {
            return;
        }
        // An immediate mute also cancels any pending bar cue, including after a load.
        let (name, boundary, fade) = match (playback.queued, target) {
            (_, None) => (SILENCE, BeatQuantize::Immediate, 0.06),
            (None, Some(state)) => (state.mix().0, BeatQuantize::Immediate, 0.35),
            (Some(_), Some(state)) => (state.mix().0, BeatQuantize::NextBar, 1.25),
        };
        deck.transition_to_state(name, boundary, fade)
            .expect("installed Tideport cue with a finite fade");
        playback.queued = target;
    }

    // Four bars of mono PCM. Sustained partials complete whole cycles in the
    // phrase. Struck notes reach zero with zero slope at both ends of a beat.
    fn sample(stem: usize, frame: u32) -> f64 {
        let phrase = TAU * f64::from(frame) / f64::from(FRAMES);
        let beat = (frame / BEAT) as usize;
        let phase = f64::from(frame % BEAT) / f64::from(BEAT);
        let strike = (PI * phase).sin().powi(2);
        let note = |hz: f64| TAU * hz * phase * f64::from(BEAT) / f64::from(RATE);
        match stem {
            0 => {
                let chord = (1308.0 * phrase).sin()
                    + 0.7 * (1556.0 * phrase).sin()
                    + 0.8 * (1960.0 * phrase).sin()
                    + 0.4 * (2937.0 * phrase).sin();
                0.035 * chord * (0.8 - 0.2 * phrase.cos())
            }
            1 => {
                let pitch = [392.0, 466.16, 523.25, 587.33, 622.25, 523.25, 466.16, 392.0];
                let angle = note(pitch[beat % pitch.len()]);
                let bell = angle.sin() + 0.22 * (2.0 * angle).sin() + 0.08 * (4.0 * angle).sin();
                0.34 * strike * (-5.0 * phase).exp() * bell
            }
            2 => {
                let waves =
                    (979.0 * phrase).sin() + (981.0 * phrase).sin() + 0.6 * (1468.0 * phrase).sin();
                0.035 * waves * (0.5 - 0.5 * (2.0 * phrase).cos())
            }
            _ => {
                let bass = [65.41, 65.41, 98.0, 58.27, 65.41, 77.78, 98.0, 73.42];
                let angle = note(bass[beat % bass.len()]);
                let accent = if beat.is_multiple_of(2) { 1.0 } else { 0.55 };
                0.16 * accent
                    * strike
                    * (-2.0 * phase).exp()
                    * (angle.sin() + 0.3 * (2.0 * angle).sin())
            }
        }
    }

    fn synthesize(stem: usize) -> Result<AudioClip, AudioClipError> {
        let bytes = FRAMES * 2;
        let mut wav = Vec::with_capacity(44 + bytes as usize);
        wav.extend(b"RIFF");
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(RATE.to_le_bytes());
        wav.extend((RATE * 2).to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for frame in 0..FRAMES {
            let pcm = (sample(stem, frame) * f64::from(i16::MAX)).round() as i16;
            wav.extend(pcm.to_le_bytes());
        }
        AudioClip::from_bytes(wav)
    }
}
