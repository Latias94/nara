//! Only the receiving host owns a replay journal. A confirmed admission is the
//! sole path to spawning a voice, including when several fixed ticks run at once.
use super::*;
use nara::audio::synth::{NoiseGen, NoiseKind, Oscillator, Waveform};
use nara_app::{
    CueConfirmationPolicy, CuePresenter, CueReconcileAction, PresentationCue, PresentationCueKey,
    PresentationCueReconciler,
};
use std::collections::BTreeSet;

#[derive(Resource, Default)]
pub struct Batch(pub Vec<(u64, Vec<Cue>)>);
#[derive(Clone, Copy, PartialEq)]
pub struct Cue(pub u64, pub u8);
impl PresentationCue for Cue {
    fn key(&self) -> PresentationCueKey {
        PresentationCueKey {
            sim_tick: self.0,
            source: 1,
            cue: self.1.into(),
        }
    }
    fn policy(&self) -> CueConfirmationPolicy {
        CueConfirmationPolicy::ConfirmedOnly
    }
}
#[derive(Default)]
pub struct Voices {
    pub starts: BTreeSet<(u64, u8)>,
    pub duplicates: u64,
    pending: Vec<(u64, u8)>,
}
impl CuePresenter<Cue, ()> for Voices {
    type Error = std::convert::Infallible;
    fn admit(&mut self, action: CueReconcileAction, cue: &Cue) -> Result<(), Self::Error> {
        assert_eq!(action, CueReconcileAction::AdmitConfirmed);
        if !self.starts.insert((cue.0, cue.1)) {
            self.duplicates += 1;
        }
        self.pending.push((cue.0, cue.1));
        Ok(())
    }
    fn correct(&mut self, _: CueReconcileAction, _: &Cue, _: Option<&mut ()>) {}
}
#[derive(Default)]
pub struct Sound {
    ledger: PresentationCueReconciler<Cue>,
    pub voices: Voices,
    pub settled: u64,
    pub replayed_cues: usize,
    pub generation: u64,
    pub observed_playback_starts: BTreeSet<(u64, u8)>,
    pub observed_playback_duplicates: u64,
    pub playback_errors: u64,
}
impl Sound {
    pub fn reconcile(
        &mut self,
        rows: Vec<(u64, Vec<Cue>)>,
        first: u64,
        last: u64,
        generation: u64,
        through: u64,
    ) -> DemoResult {
        self.ledger.begin_replay_batch(first, last, generation)?;
        for (tick, cues) in rows {
            if tick < last {
                self.replayed_cues += cues.len();
            }
            self.ledger.record_tick_cues(tick, &cues)?;
        }
        self.ledger.finish_replay_batch(&mut self.voices)?;
        if through > self.ledger.confirmed_tick().unwrap_or(0) {
            self.ledger.settle_confirmed(through, &mut self.voices)?;
        }
        Ok(())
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
#[derive(Component)]
pub struct MatchAudio {
    pub generation: u64,
    pub cue: (u64, u8),
    pub counted: bool,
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
pub fn play(
    mut duel: NonSendMut<Match>,
    clips: Res<Clips>,
    stale: Query<(Entity, &MatchAudio)>,
    mut commands: Commands,
) {
    let generation = duel.sound.generation;
    for (entity, voice) in &stale {
        if voice.generation != generation {
            commands.entity(entity).despawn();
        }
    }
    for (tick, id) in duel.sound.voices.pending.drain(..) {
        commands.spawn((
            AudioPlayer::one_shot(clips.0[id as usize]),
            MatchAudio {
                generation,
                cue: (tick, id),
                counted: false,
            },
        ));
    }
}
pub fn observe(mut duel: NonSendMut<Match>, mut voices: Query<(&mut MatchAudio, &AudioPlayback)>) {
    let generation = duel.sound.generation;
    for (mut voice, playback) in &mut voices {
        if voice.generation != generation || voice.counted {
            continue;
        }
        if playback.error().is_some() {
            duel.sound.playback_errors += 1;
            voice.counted = true;
            continue;
        }
        if playback.is_playing() || playback.is_virtual() {
            if !duel.sound.observed_playback_starts.insert(voice.cue) {
                duel.sound.observed_playback_duplicates += 1;
            }
            voice.counted = true;
        }
    }
}
