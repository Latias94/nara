use super::*;
use nara_ecs::Resource;
use std::cmp::Reverse;

/// What happens when an ECS clip loses its physical slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceVirtualization {
    #[default]
    Kill,
    /// Keep the decoded clip and advance its phase on the player's selected clock.
    Virtualize,
}

/// Shared by gameplay and realtime ECS clip players. Direct mixer calls and streams
/// retain their independent per-track capacity and priority stealing rules.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct AudioVoiceBudget {
    pub max_physical_voices: usize,
    /// Minimum linear path gain for virtualizable clips, including bus and master gain.
    pub audibility_threshold: f32,
}

impl Default for AudioVoiceBudget {
    fn default() -> Self {
        Self {
            max_physical_voices: 128,
            audibility_threshold: 0.0001,
        }
    }
}

/// ECS clip residency after the latest allocation pass. Initial placements do not
/// count as transitions. During simulation-only replay allocations are logical.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioVoiceDiagnostics {
    pub physical_voices: usize,
    pub virtual_voices: usize,
    pub promotions: u64,
    pub demotions: u64,
}

pub(super) struct Tick {
    pub delta: Duration,
    pub virtualizes: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Residency {
    Pending,
    Physical,
    Virtual,
}

// Retain the original immutable PCM revision across eviction and asset hot reload.
#[derive(Clone)]
pub(super) struct Transport {
    pub clip: AudioClip,
    pub duration: Duration,
    pub bus: AudioBusId,
    pub settings: VoiceSettings,
    pub position: Duration,
    pub residency: Residency,
    pub virtualizes: bool,
    pub bus_paused: bool,
}

impl Transport {
    pub fn new(clip: &AudioClip, player: &AudioPlayer, mixer: &AudioMixer) -> Self {
        Self {
            clip: clip.clone(),
            duration: clip.duration(),
            bus: player.bus.clone(),
            settings: VoiceSettings::default(),
            position: Duration::ZERO,
            residency: Residency::Pending,
            virtualizes: false,
            bus_paused: mixer.bus_paused(&player.bus).unwrap_or(false),
        }
    }

    // The preceding interval used the previously submitted pitch. The engine's
    // static clip loop region is the entire clip, including for multi-wrap ticks.
    pub fn advance(&mut self, delta: Duration) -> bool {
        if !self.virtualizes {
            return false;
        }
        let elapsed = if self.settings.pitch == 1.0 {
            delta
        } else {
            delta.mul_f64(self.settings.pitch.into())
        };
        self.position = self.position.saturating_add(elapsed);
        if self.position < self.duration {
            return false;
        }
        if !self.settings.looping || self.duration.is_zero() {
            return true;
        }
        let phase = self.position.as_nanos() % self.duration.as_nanos();
        self.position = Duration::new(
            (phase / 1_000_000_000) as u64,
            (phase % 1_000_000_000) as u32,
        );
        false
    }
}

pub(super) struct Candidate {
    entity: Entity,
    score: (u8, u32, Reverse<u64>),
    bus: usize,
    capacity: usize,
    eligible: bool,
    admitted: bool,
}

impl Candidate {
    pub fn new(
        entity: Entity,
        track: &Transport,
        mixer: &AudioMixer,
        budget: &AudioVoiceBudget,
    ) -> Result<Self, AudioError> {
        let (bus, capacity, path_gain) = mixer.voice_route(&track.bus)?;
        let gain = (track.settings.gain * path_gain).max(0.0);
        // Favor incumbents only within a priority tier. A virtual clip must also
        // clear a small margin when crossing the audibility floor again.
        let incumbent = track.residency == Residency::Physical && track.virtualizes;
        const HYSTERESIS: f32 = 1.05;
        let rank = if incumbent { gain * HYSTERESIS } else { gain };
        let floor = budget.audibility_threshold.max(0.0)
            * if track.residency == Residency::Virtual {
                HYSTERESIS
            } else {
                1.0
            };
        Ok(Self {
            entity,
            bus,
            capacity,
            score: (
                track.settings.priority,
                rank.to_bits(),
                Reverse(entity.to_bits()),
            ),
            eligible: !track.virtualizes || (gain >= floor && !track.bus_paused),
            admitted: false,
        })
    }
}

impl AudioPlayback {
    pub(super) fn enqueue(
        &mut self,
        entity: Entity,
        mixer: &AudioMixer,
        budget: &AudioVoiceBudget,
        candidates: &mut Vec<Candidate>,
    ) {
        if let Some(track) = &self.transport {
            match Candidate::new(entity, track, mixer, budget) {
                Ok(mut candidate) => {
                    if track.virtualizes && self.state == PlaybackState::Paused {
                        candidate.eligible = false;
                    }
                    candidates.push(candidate);
                }
                Err(error) => self.fail(error),
            }
        }
    }

    fn demote(&mut self, diagnostics: &mut AudioVoiceDiagnostics) {
        let track = self.transport.as_mut().unwrap();
        self.voice = None;
        if track.residency == Residency::Physical {
            diagnostics.demotions = diagnostics.demotions.saturating_add(1);
        }
        track.residency = Residency::Virtual;
        diagnostics.virtual_voices += 1;
    }

    pub(super) fn materialize(&mut self, mixer: &mut AudioMixer) -> Result<(), AudioError> {
        if self.voice.is_some() {
            return Ok(());
        }
        let track = self.transport.as_ref().unwrap();
        let mut settings = track.settings;
        settings.start = track.position;
        settings.fade_in = if track.residency == Residency::Pending {
            self.fade_in
        } else {
            Duration::from_millis(5)
        };
        let mut routed = mixer.start_sound(&track.clip, &track.bus, settings)?;
        if !routed.has_spatial_send_tap() {
            settings.spatial_sends = SpatialSendLevels::default();
        }
        let paused = self.state == PlaybackState::Paused;
        if paused {
            routed.handle.pause(tween(Duration::ZERO));
        }
        self.voice = Some(PlayerVoice {
            routed,
            settings,
            duration: track.duration,
            paused,
            stopping: false,
            paused_seek: paused.then_some(settings.start),
        });
        Ok(())
    }
}

impl AudioPlayerUpdate<'_, '_> {
    pub(super) fn allocate(&mut self) {
        let diagnostics = &mut *self.diagnostics;
        diagnostics.virtual_voices = 0;
        diagnostics.physical_voices = 0;
        let mut used = [0usize; crate::MAX_AUDIO_BUSES];
        self.candidates.sort_unstable_by_key(|c| Reverse(c.score));
        let mut remaining = self.budget.max_physical_voices;
        // Release every loser before starting any winner. VoiceSlots can reuse
        // released slots synchronously, even before the next Kira callback.
        for c in &mut *self.candidates {
            if c.eligible && remaining > 0 && used[c.bus] < c.capacity {
                remaining -= 1;
                used[c.bus] += 1;
                c.admitted = true;
                continue;
            }
            let (_, player, mut playback, ..) = self.players.get_mut(c.entity).unwrap();
            let track = playback.transport.as_ref().unwrap();
            if track.virtualizes && !playback.voice.as_ref().is_some_and(|v| v.stopping) {
                playback.demote(diagnostics);
            } else if track.residency == Residency::Pending {
                let bus = track.bus.clone();
                playback.fail(AudioError::SoundCapacity(bus));
            } else {
                playback.reset(PlaybackState::Stopped);
                if player.despawn_on_finish {
                    self.commands.entity(c.entity).try_despawn();
                }
            }
        }
        for c in self.candidates.iter().filter(|c| c.admitted) {
            let (_, _, mut playback, ..) = self.players.get_mut(c.entity).unwrap();
            if self.simulation.is_none()
                && let Err(error) = playback.materialize(&mut self.mixer)
            {
                if matches!(error, AudioError::SoundCapacity(_))
                    && playback.transport.as_ref().unwrap().virtualizes
                {
                    playback.demote(diagnostics);
                } else {
                    playback.fail(error);
                }
                continue;
            }
            let track = playback.transport.as_mut().unwrap();
            if track.residency == Residency::Virtual {
                diagnostics.promotions = diagnostics.promotions.saturating_add(1);
            }
            track.residency = Residency::Physical;
            diagnostics.physical_voices += 1;
        }
    }
}
