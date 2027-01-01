//! Interactive scores for phase-aligned looping clips on the background music bus.

use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, Ordering},
};

use crate::mixer::VoiceError;
use kira::command::{CommandWriter, command_writer_and_reader};
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_ecs::{Res, ResMut, Resource};

use crate::{AudioBusId, AudioClip, AudioError, AudioMixer, mixer::RoutedVoice};

mod definition;
mod director;
mod prefetch;
mod stinger;
mod transition;
mod transport;
pub use definition::*;
pub(crate) use director::LiveMusic;
pub use director::MusicDirector;
pub use prefetch::*;
pub use stinger::MusicStinger;
pub use transition::*;
pub use transport::*;
mod sound;
use sound::{MusicSound, Readers};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MusicError {
    #[error("tempo must be finite and positive, with at least one beat per bar")]
    InvalidTempo,
    #[error("the deck needs at least one stem and unique, nonempty stem names")]
    InvalidStems,
    #[error("each state needs a unique, nonempty name and one weight per stem")]
    InvalidMix,
    #[error("stem weight must be finite")]
    InvalidWeight,
    #[error("fade duration must be finite and nonnegative")]
    InvalidFade,
    #[error("stem index {0} is out of range")]
    UnknownStem(usize),
    #[error("unknown music state")]
    UnknownState,
    #[error("no matching music transition")]
    NoTransition,
    #[error("unknown music marker")]
    UnknownMarker,
    #[error("music frame overflow")]
    FrameOverflow,
    #[error("music prefetch belongs to a different audio output epoch")]
    StalePrefetch,
}

/// A zero-based musical timeline. Next boundaries are strictly in the future.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MusicClock {
    bpm: f32,
    beats_per_bar: u32,
    elapsed_seconds: f64,
    compensation: f64,
}

impl MusicClock {
    pub fn new(bpm: f32, beats_per_bar: u32) -> Result<Self, MusicError> {
        if !bpm.is_finite() || bpm <= 0.0 || beats_per_bar == 0 {
            return Err(MusicError::InvalidTempo);
        }
        Ok(Self {
            bpm,
            beats_per_bar,
            elapsed_seconds: 0.0,
            compensation: 0.0,
        })
    }

    pub fn advance(&mut self, delta: std::time::Duration) {
        self.advance_seconds(delta.as_secs_f64());
    }

    // Compensated summation keeps beat boundaries stable across callback sizes
    // and device rate changes, including after long runs of small time steps.
    fn advance_seconds(&mut self, delta: f64) {
        let step = delta - self.compensation;
        let next = self.elapsed_seconds + step;
        self.compensation = (next - self.elapsed_seconds) - step;
        self.elapsed_seconds = next;
    }

    #[must_use]
    pub fn bpm(&self) -> f32 {
        self.bpm
    }

    #[must_use]
    pub fn beats_per_bar(&self) -> u32 {
        self.beats_per_bar
    }

    #[must_use]
    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed_seconds
    }

    #[must_use]
    pub fn beat_position(&self) -> f64 {
        self.elapsed_seconds * f64::from(self.bpm) / 60.0
    }

    #[must_use]
    pub fn bar_index(&self) -> u64 {
        (self.beat_position() / f64::from(self.beats_per_bar)) as u64
    }

    #[must_use]
    pub fn beat_in_bar(&self) -> u32 {
        (self.beat_position() % f64::from(self.beats_per_bar)) as u32
    }

    #[must_use]
    pub fn seconds_until_next_beat(&self) -> f64 {
        self.boundary(BeatQuantize::NextBeat) - self.elapsed_seconds
    }

    #[must_use]
    pub fn seconds_until_next_bar(&self) -> f64 {
        self.boundary(BeatQuantize::NextBar) - self.elapsed_seconds
    }

    fn boundary(&self, quantize: BeatQuantize) -> f64 {
        let beats = match quantize {
            BeatQuantize::Immediate => return self.elapsed_seconds,
            BeatQuantize::NextBeat => 1.0,
            BeatQuantize::NextBar => f64::from(self.beats_per_bar),
            BeatQuantize::NextHalfBar => f64::from(self.beats_per_bar) * 0.5,
        };
        let next = (self.beat_position() / beats).floor() + 1.0;
        next * beats * 60.0 / f64::from(self.bpm)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeatQuantize {
    Immediate,
    NextBeat,
    NextBar,
    NextHalfBar,
}

#[derive(Clone, Debug)]
pub struct MusicStemSpec {
    pub name: String,
    pub clip: Handle<AudioClip>,
    /// Relative power in 0..=1. The mixer applies the square root as linear gain.
    pub initial_weight: f32,
}

/// Power weights in deck stem order. Finite weights are clamped independently.
#[derive(Clone, Debug)]
pub struct MusicStateMix {
    pub name: String,
    pub weights: Vec<f32>,
}

impl MusicStateMix {
    #[must_use]
    pub fn new(name: impl Into<String>, weights: impl Into<Vec<f32>>) -> Self {
        Self {
            name: name.into(),
            weights: weights.into(),
        }
    }
}

fn weight(value: f32) -> Result<f32, MusicError> {
    if !value.is_finite() {
        return Err(MusicError::InvalidWeight);
    }
    Ok(value.clamp(0.0, 1.0))
}

fn fade(seconds: f32) -> Result<f64, MusicError> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(MusicError::InvalidFade);
    }
    Ok(f64::from(seconds))
}

#[derive(Clone, Copy)]
struct Change {
    order: u64,
    target: f32,
    duration: f64,
}

#[derive(Clone, Copy)]
struct Exact {
    frame: u64,
    rate: u32,
    requested: u64,
    quantize: MusicQuantization,
    stinger: Option<usize>,
    stream: bool,
}
#[derive(Clone, Copy)]
struct Transition {
    exact: Option<Exact>,
    order: u64,
    state: usize,
    start: f64,
    duration: f64,
}

// Keep an immediate mix and a future cue distinct even when both are issued
// before the audio thread next polls its latest-value channel.
#[derive(Clone, Copy, Default)]
struct Cues {
    immediate: Option<Transition>,
    pending: Option<Transition>,
}

struct Snapshot {
    elapsed: AtomicU64,
    weights: Vec<AtomicU32>,
}

/// Insert this resource into an app with [`crate::AudioPlugin`] to start the score when all
/// clips are resident. Removing or replacing the resource stops its mixer voice.
/// The real-time clock follows rendered audio, including pauses on the BGM bus.
/// Author stems with matching loop lengths or integer multiples of a common phrase.
#[derive(Resource)]
pub struct MusicDeck {
    director: Option<Arc<LiveMusic>>,
    instance_id: u64,
    clock: MusicClock,
    stems: Vec<MusicStemSpec>,
    states: Arc<[MusicStateMix]>,
    snapshot: Arc<Snapshot>,
    order: u64,
    cues: Cues,
    transitions: CommandWriter<Cues>,
    changes: Vec<CommandWriter<Change>>,
    readers: Option<crate::sync_cell::SyncCell<Readers>>,
    voice: Option<RoutedVoice<()>>,
    error: Option<AudioError>,
}

impl MusicDeck {
    /// Starts from the supplied clock position, including the corresponding clip phase.
    pub fn new(
        clock: MusicClock,
        mut stems: Vec<MusicStemSpec>,
        mut states: Vec<MusicStateMix>,
    ) -> Result<Self, MusicError> {
        if stems.is_empty()
            || stems.iter().enumerate().any(|(i, stem)| {
                stem.name.trim().is_empty()
                    || stems[..i].iter().any(|other| other.name == stem.name)
            })
        {
            return Err(MusicError::InvalidStems);
        }
        for stem in &mut stems {
            stem.initial_weight = weight(stem.initial_weight)?;
        }
        if states.iter().enumerate().any(|(i, state)| {
            state.name.trim().is_empty()
                || state.weights.len() != stems.len()
                || states[..i].iter().any(|other| other.name == state.name)
        }) {
            return Err(MusicError::InvalidMix);
        }
        for state in &mut states {
            for value in &mut state.weights {
                *value = weight(*value)?;
            }
        }
        let (transitions, cues) = command_writer_and_reader();
        let (changes, controls) = stems.iter().map(|_| command_writer_and_reader()).unzip();
        let snapshot = Arc::new(Snapshot {
            elapsed: AtomicU64::new(clock.elapsed_seconds.to_bits()),
            weights: stems
                .iter()
                .map(|s| AtomicU32::new(s.initial_weight.to_bits()))
                .collect(),
        });
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            director: None,
            instance_id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            clock,
            stems,
            states: states.into(),
            snapshot,
            order: 0,
            cues: Cues::default(),
            transitions,
            changes,
            readers: Some(crate::sync_cell::SyncCell::new(Readers {
                cues,
                controls,
                streams: None,
            })),
            voice: None,
            error: None,
        })
    }

    /// Process-local identity, stable across moves and playback changes.
    #[must_use]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    #[must_use]
    pub fn clock(&self) -> MusicClock {
        MusicClock {
            elapsed_seconds: f64::from_bits(self.snapshot.elapsed.load(Ordering::Acquire)),
            compensation: 0.0,
            ..self.clock
        }
    }

    #[must_use]
    pub fn stems(&self) -> &[MusicStemSpec] {
        &self.stems
    }

    /// Returns the power weight at the end of the last rendered block.
    #[must_use]
    pub fn stem_weight(&self, index: usize) -> Option<f32> {
        self.snapshot
            .weights
            .get(index)
            .map(|v| f32::from_bits(v.load(Ordering::Relaxed)))
    }

    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    /// Overrides one running envelope. A future state cue still applies at its boundary.
    pub fn set_stem_weight(
        &mut self,
        index: usize,
        target_weight: f32,
        fade_seconds: f32,
    ) -> Result<(), MusicError> {
        let channel = self
            .changes
            .get_mut(index)
            .ok_or(MusicError::UnknownStem(index))?;
        let target = weight(target_weight)?;
        let duration = fade(fade_seconds)?;
        self.order += 1;
        channel.write(Change {
            order: self.order,
            target,
            duration,
        });
        Ok(())
    }

    /// Replaces any pending cue. An interrupted fade continues from its current weights.
    pub fn transition_to_state(
        &mut self,
        state_name: &str,
        quantize: BeatQuantize,
        fade_seconds: f32,
    ) -> Result<(), MusicError> {
        let state = self
            .states
            .iter()
            .position(|mix| mix.name == state_name)
            .ok_or(MusicError::UnknownState)?;
        let duration = fade(fade_seconds)?;
        self.order += 1;
        let cue = Transition {
            exact: None,
            order: self.order,
            state,
            start: self.clock().boundary(quantize),
            duration,
        };
        if quantize == BeatQuantize::Immediate {
            self.cues.immediate = Some(cue);
            self.cues.pending = None;
        } else {
            self.cues.pending = Some(cue);
        }
        self.transitions.write(self.cues);
        Ok(())
    }
}

impl Drop for MusicDeck {
    fn drop(&mut self) {
        if let Some(voice) = &self.voice {
            voice.stop();
        }
    }
}

pub(crate) fn start_music_deck(
    deck: Option<ResMut<MusicDeck>>,
    mut director: Option<ResMut<MusicDirector>>,
    clips: Res<Assets<AudioClip>>,
    states: Option<Res<AssetStates>>,
    mut mixer: ResMut<AudioMixer>,
) {
    if mixer.backend.waiting() {
        return;
    }
    if let Some(d) = director.as_mut() {
        if let Err(e) = d.start(&mut mixer, &clips).and_then(|_| d.update()) {
            d.deck.error = Some(e);
        } else {
            d.deck.error = None;
        }
        return;
    }
    let Some(mut deck) = deck else {
        return;
    };
    if deck.readers.is_none() {
        return;
    }
    for stem in &deck.stems {
        if clips.get(stem.clip).is_none() {
            if deck.error.is_none()
                && let Some(LoadState::Failed { message }) = states
                    .as_ref()
                    .and_then(|s| s.state(stem.clip.id()))
                    .map(|s| s.load_state())
            {
                deck.error = Some(AudioError::ClipLoadFailed(message.clone()));
            }
            return;
        }
    }
    if let Err(error) = deck.start(&mut mixer, &clips) {
        deck.error = Some(error);
    }
}
impl MusicDeck {
    fn start(
        &mut self,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), AudioError> {
        let mut stems = self.stems.len();
        if self.stems.iter().any(|s| clips.get(s.clip).is_none()) {
            return Err(AudioError::ClipLoadFailed(
                "music stems not resident".into(),
            ));
        }
        if let Some(live) = &self.director {
            if live
                .def
                .stingers
                .iter()
                .any(|s| clips.get(s.clip).is_none())
            {
                return Err(AudioError::ClipLoadFailed("stinger not resident".into()));
            }
            stems += live.def.stingers.len().min(4) + 1;
        }
        let bus = mixer.sound_bus(&AudioBusId::BGM)?;
        // The prepared sound owns the endpoints until publication. Rejection
        // drops it on control and returns the original queues, including pending cues.
        let returned = Arc::new(std::sync::OnceLock::new());
        let result = bus.play_music(
            || {
                let readers = self.readers.take().unwrap().into_inner();
                MusicSound::new(self, readers, clips, Arc::downgrade(&returned))
            },
            stems,
        );
        let voice = match result {
            Ok(voice) => voice,
            Err(error) => {
                if self.readers.is_none() {
                    self.readers = Some(
                        Arc::into_inner(returned)
                            .and_then(std::sync::OnceLock::into_inner)
                            .expect(
                                "rejected sound returned its readers before leaving play_music",
                            ),
                    );
                }
                return Err(match error {
                    VoiceError::Output(error) => error,
                    VoiceError::SoundLimitReached => AudioError::SoundCapacity(AudioBusId::BGM),
                    VoiceError::IntoSoundError(never) => match never {},
                });
            }
        };
        let stems = self.stems.iter().map(|stem| stem.clip);
        let stingers = self
            .director
            .iter()
            .flat_map(|d| d.def.stingers.iter().map(|s| s.clip));
        mixer.track_static_pcm(
            voice.activity(),
            stems.chain(stingers).filter_map(|id| clips.get(id)),
        );
        mixer.music = self
            .director
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        self.voice = Some(voice);
        self.error = None;
        Ok(())
    }
}
#[cfg(test)]
mod tests;
