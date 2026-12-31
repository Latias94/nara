//! Only the receiving host publishes the replay journal to the presentation mixer.
use super::*;
use nara::audio::{
    rollback::*,
    synth::{NoiseGen, NoiseKind, Oscillator, Waveform},
};

#[derive(Resource, Default)]
pub struct Batch(pub Vec<(u64, Vec<Cue>)>);
#[derive(Clone, Copy)]
pub enum Cue {
    Impact,
    Horn,
}
impl Cue {
    pub fn key(self, sim_tick: u64) -> AudioCueKey {
        AudioCueKey {
            sim_tick,
            source: AudioSourceId(1),
            cue: CueId(self as u64),
        }
    }
    fn intent(self, tick: u64, clips: &Clips) -> AudioCueIntent {
        let policy = match self {
            Self::Impact => AudioConfirmationPolicy::Speculative {
                grace_frames: 256,
                fade_frames: 512,
            },
            Self::Horn => AudioConfirmationPolicy::ConfirmedOnly,
        };
        AudioCueIntent::new(self.key(tick), clips.0[self as usize], policy)
    }
}

pub struct Output<'a> {
    pub mixer: &'a mut AudioMixer,
    pub assets: &'a Assets<AudioClip>,
    pub clips: &'a Clips,
}

#[derive(Default)]
pub struct Sound {
    pub ledger: AudioRollbackReconciler,
    pub settled: u64,
    pub replayed_cues: usize,
}
impl Sound {
    pub fn reconcile(
        &mut self,
        rows: Vec<(u64, Vec<Cue>)>,
        interval: std::ops::RangeInclusive<u64>,
        generation: u64,
        through: u64,
        output: Output<'_>,
    ) -> Result<(), AudioRollbackError> {
        self.ledger
            .begin_replay_batch(*interval.start(), *interval.end(), generation)?;
        let mut intents = Vec::new();
        for (tick, cues) in rows {
            if tick < *interval.end() {
                self.replayed_cues += cues.len();
            }
            intents.clear();
            intents.extend(cues.into_iter().map(|cue| cue.intent(tick, output.clips)));
            self.ledger.record_tick_cues(tick, &intents)?;
        }
        self.ledger
            .finish_replay_batch(output.mixer, output.assets)?;
        self.ledger
            .settle_confirmed(through, output.mixer, output.assets)
    }
}
fn clip(horn: bool) -> DemoResult<AudioClip> {
    let mut low = Oscillator::new(48000, Waveform::Sine);
    let mut brass = Oscillator::new(48000, Waveform::Saw);
    let mut noise = NoiseGen::new(118, NoiseKind::Pink);
    let frames: Vec<_> = (0..48000)
        .map(|i| {
            let t = i as f32 / 48000.;
            let f = 137. + (t * 28.).sin() * 1.4;
            let v = if horn {
                (low.sample_at(f) * 0.42 + brass.sample_at(f * 2.) * 0.22)
                    * (t * 18.).min(1.)
                    * (1. - t)
            } else {
                low.sample_at(42. + 130. * (-t * 22.).exp()) * 0.65 * (-t * 6.).exp()
                    + noise.sample() * 0.75 * (-t * 9.).exp()
            };
            [v, v]
        })
        .collect();
    Ok(AudioClip::from_stereo_f32(48000, &frames)?)
}
#[derive(Resource)]
pub struct Clips([Handle<AudioClip>; 2]);
pub fn install(world: &mut World) -> DemoResult {
    let clips = Clips([
        add_asset(world, clip(false)?)?,
        add_asset(world, clip(true)?)?,
    ]);
    world.insert_resource(clips);
    Ok(())
}
