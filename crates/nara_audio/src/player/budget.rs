use super::*;
use crate::{VoiceAdmissionOutcome as Outcome, VoiceDecisionReason as Reason};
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

/// ECS clip quota within the global mixer admission limits.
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
/// count as transitions. Simulation-only replay leaves these counters untouched.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioVoiceDiagnostics {
    pub physical_voices: usize,
    pub virtual_voices: usize,
    pub promotions: u64,
    pub demotions: u64,
}

pub(super) struct Tick {
    pub delta: Duration,
    pub direct: bool,
    pub virtualizes: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Residency {
    #[default]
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
    pub fraction: u128,
    pub stop_remaining: Option<Duration>,
    pub virtualizes: bool,
}

impl Transport {
    pub fn new(clip: &AudioClip, player: &AudioPlayer) -> Self {
        Self {
            clip: clip.clone(),
            duration: clip.duration(),
            bus: player.bus.clone(),
            settings: VoiceSettings::default(),
            position: Duration::ZERO,
            fraction: 0,
            stop_remaining: None,
            virtualizes: false,
        }
    }

    // The preceding interval used the previously submitted pitch. The engine's
    // static clip loop region is the entire clip, including for multi-wrap ticks.
    pub fn advance(&mut self, delta: Duration) -> bool {
        if !self.virtualizes {
            return false;
        }
        // Every f32 pitch in [0.25, 4] is an exact multiple of 2^-25. Even
        // Duration::MAX in nanoseconds times 4 * 2^25 fits in 122 bits.
        const SCALE: u128 = 1 << 25;
        let rate = (self.settings.pitch * SCALE as f32) as u128;
        let elapsed = delta.as_nanos() * rate + self.fraction;
        self.fraction = elapsed % SCALE;
        let mut phase = self.position.as_nanos() + elapsed / SCALE;
        if phase >= self.duration.as_nanos() {
            if !self.settings.looping || self.duration.is_zero() {
                return true;
            }
            phase %= self.duration.as_nanos();
        }
        self.position = Duration::new(
            (phase / 1_000_000_000) as u64,
            (phase % 1_000_000_000) as u32,
        );
        false
    }
}

pub(super) struct Candidate {
    entity: Entity,
    score: (u8, u32, Reverse<EntityOrderKey>),
    bus: usize,
    eligible: bool,
    admitted: bool,
    attempted: bool,
}

impl Candidate {
    pub fn new(
        entity: Entity,
        order: EntityOrderKey,
        playback: &AudioPlayback,
        mixer: &AudioMixer,
        budget: &AudioVoiceBudget,
    ) -> Result<Self, AudioError> {
        let track = playback.transport.as_ref().unwrap();
        let (bus, path_gain) = mixer.voice_route(&track.bus)?;
        let gain = (track.settings.gain * path_gain).max(0.0);
        // Favor incumbents only within a priority tier. A virtual clip must also
        // clear a small margin when crossing the audibility floor again.
        let incumbent = playback.residency == Residency::Physical
            && track.virtualizes
            && !playback.is_virtual();
        const HYSTERESIS: f32 = 1.05;
        let rank = if incumbent { gain * HYSTERESIS } else { gain };
        let floor = budget.audibility_threshold.max(0.0)
            * if playback.residency == Residency::Virtual {
                HYSTERESIS
            } else {
                1.0
            };
        Ok(Self {
            entity,
            bus,
            score: (track.settings.priority, rank.to_bits(), Reverse(order)),
            eligible: !track.virtualizes
                || (gain >= floor && !mixer.bus_paused(&track.bus).unwrap_or(false)),
            admitted: false,
            attempted: false,
        })
    }
}

impl AudioPlayback {
    pub(super) fn enqueue(
        &mut self,
        entity: Entity,
        identity: Option<&EntityIdentity>,
        mixer: &AudioMixer,
        budget: &AudioVoiceBudget,
        candidates: &mut Vec<Candidate>,
    ) {
        if let Some(track) = &self.transport {
            match Candidate::new(
                entity,
                EntityOrderKey::new(entity, identity),
                self,
                mixer,
                budget,
            ) {
                Ok(mut candidate) => {
                    if track.virtualizes && self.state == PlaybackState::Paused {
                        candidate.eligible = false;
                    }
                    candidates.push(candidate);
                }
                Err(_) if track.virtualizes => candidates.push(Candidate {
                    entity,
                    bus: 0,
                    score: (0, 0, Reverse(EntityOrderKey::new(entity, identity))),
                    eligible: false,
                    admitted: false,
                    attempted: false,
                }),
                Err(error) => self.fail(error),
            }
        }
    }

    pub(super) fn materialize(
        &mut self,
        mixer: &mut AudioMixer,
    ) -> Result<Arc<Mutex<PlayerVoice>>, AudioError> {
        let track = self.transport.as_ref().unwrap();
        let mut settings = track.settings;
        settings.spatial_sends = self.sends;
        settings.start = track.position;
        settings.fade_in = if self.residency == Residency::Pending {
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
        let voice = Arc::new(Mutex::new(PlayerVoice {
            routed,
            settings,
            duration: track.duration,
            paused,
            stopping: false,
            paused_seek: paused.then_some(settings.start),
        }));
        self.voice = Some(Arc::downgrade(&voice));
        self.resync = false;
        Ok(voice)
    }

    fn reconcile(
        &mut self,
        live: &mut PhysicalVoices,
        entity: Entity,
        mixer: &mut AudioMixer,
        fallback: Option<Outcome>,
    ) -> Result<(), AudioError> {
        if !live.0.contains_key(&entity) {
            let t = self.transport.as_mut().unwrap();
            t.settings.source = Some(crate::AudioSourceKey(entity.to_bits()));
            t.settings.fallback = fallback;
            t.settings.promotion = self.residency == Residency::Virtual;
            live.0.insert(entity, self.materialize(mixer)?);
        }
        let mut voice = live.0[&entity]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let track = self.transport.as_ref().unwrap();
        let mut settings = track.settings;
        settings.spatial_sends = self.sends;
        if !voice.stopping {
            // Keep the actual start and fade for diagnostics. PlayerVoice sends only
            // parameters that changed since the last callback submission.
            settings.start = voice.settings.start;
            settings.fade_in = voice.settings.fade_in;
            voice.update(
                settings,
                settings.clock_mode.unwrap_or_default(),
                self.state == PlaybackState::Paused,
            );
            if std::mem::take(&mut self.resync) {
                voice.seek(track.position);
            }
            if let Some(fade) = track.stop_remaining {
                voice.routed.handle.stop(tween(fade));
                voice.stopping = true;
            }
        }
        Ok(())
    }
}

impl AudioPlayerUpdate<'_, '_> {
    pub(super) fn allocate(&mut self) {
        if self.mixer.backend.waiting() {
            return;
        }
        // The enabled query is the authoritative set, including custom disabling filters.
        // This also retires handles orphaned by component removal during simulation.
        let players = &self.players;
        self.live.0.retain(|&entity, voice| {
            let Ok((_, _, p, ..)) = players.get(entity) else {
                return false;
            };
            if !p.live().is_some_and(|v| Arc::ptr_eq(&v, voice)) {
                return false;
            }
            let voice = voice.lock().unwrap_or_else(PoisonError::into_inner);
            !voice.routed.was_stolen()
                && voice.routed.handle.state() != KiraPlaybackState::Stopped
                && !(voice.stopping && p.resync)
        });
        self.mixer.begin_admissions();
        let virtual_limit = self.mixer.voice_limits().virtual_voices;
        let diagnostics = &mut *self.diagnostics;
        diagnostics.virtual_voices = 0;
        self.candidates.sort_unstable_by_key(|c| Reverse(c.score));
        let mut remaining = self.budget.max_physical_voices;
        // Retire inaudible and excess incumbents up front, including when a host
        // shrinks its budget by more than one slot between frames.
        for candidate in self.candidates.iter().rev() {
            if !candidate.eligible || self.live.0.len() > remaining {
                self.live.0.remove(&candidate.entity);
            }
        }
        // Prefer releasing the worst remaining ECS competitor on this bus to
        // stealing an arbitrary incumbent. A failed play consumes no global slot.
        // Only the current candidate `i` can acquire a voice during this loop, so in
        // the unvisited suffix any absent voice stays absent until we pass its index.
        // Monotonic reverse cursors cap the eviction scans at O(B * N).
        let mut bus_tails = [self.candidates.len(); crate::mixer::MAX_AUDIO_BUSES];
        let mut global_tail = self.candidates.len();
        let mut virtual_free = virtual_limit;
        for i in 0..self.candidates.len() {
            let c = &self.candidates[i];
            let (_, _, mut playback, ..) = self.players.get_mut(c.entity).unwrap();
            let track = playback.transport.as_ref().unwrap();
            // Reserve fallback residency in the same priority order used by the
            // final placement pass. Physical admission returns this reservation.
            let fallback = track.virtualizes.then(|| {
                if virtual_free == 0 {
                    return Outcome::Rejected;
                }
                virtual_free -= 1;
                if playback.residency == Residency::Physical {
                    Outcome::Demoted
                } else {
                    Outcome::Virtualized
                }
            });
            if !c.eligible || remaining == 0 {
                continue;
            }
            if !self.live.0.contains_key(&c.entity) {
                let (free, stealable) = self
                    .mixer
                    .voice_capacity(&track.bus, track.settings.priority);
                if free == 0 {
                    let evicted = if let Some(end) = bus_tails.get_mut(c.bus) {
                        while *end > i + 1 {
                            let other = &self.candidates[*end - 1];
                            if other.bus == c.bus && self.live.0.contains_key(&other.entity) {
                                break;
                            }
                            *end -= 1;
                        }
                        if *end > i + 1 {
                            *end -= 1;
                            self.live.0.remove(&self.candidates[*end].entity).is_some()
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !evicted && stealable == 0 {
                        continue;
                    }
                }
                if self.live.0.len() >= self.budget.max_physical_voices {
                    while global_tail > i + 1 {
                        global_tail -= 1;
                        let other = &self.candidates[global_tail];
                        if self.live.0.remove(&other.entity).is_some() {
                            break;
                        }
                    }
                }
            }
            let entity = c.entity;
            self.candidates[i].attempted = !self.live.0.contains_key(&entity);
            match playback.reconcile(&mut self.live, entity, &mut self.mixer, fallback) {
                Ok(()) => {
                    if matches!(fallback, Some(Outcome::Demoted | Outcome::Virtualized)) {
                        virtual_free += 1;
                    }
                    remaining -= 1;
                    self.candidates[i].admitted = true;
                }
                Err(AudioError::SoundCapacity(_)) => (),
                Err(_) if playback.transport.as_ref().unwrap().virtualizes => (),
                Err(error) => playback.fail(error),
            }
        }
        for c in &*self.candidates {
            let (_, player, mut p, ..) = self.players.get_mut(c.entity).unwrap();
            let Some(t) = &p.transport else { continue };
            if c.admitted
                && p.live().is_some_and(|v| {
                    !v.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .routed
                        .was_stolen()
                })
            {
                if p.residency == Residency::Virtual {
                    diagnostics.promotions = diagnostics.promotions.saturating_add(1);
                }
                p.residency = Residency::Physical;
                continue;
            }
            self.live.0.remove(&c.entity);
            let virtualize = t.virtualizes && diagnostics.virtual_voices < virtual_limit;
            if !c.attempted && p.residency != Residency::Virtual {
                let gain = self
                    .mixer
                    .voice_route(&t.bus)
                    .map_or(0., |(_, v)| t.settings.gain * v);
                let reason = if self.mixer.bus(&t.bus).is_none() {
                    Reason::InvalidRoute
                } else if !virtualize && t.virtualizes {
                    Reason::VirtualLimit
                } else if !c.eligible {
                    if self.mixer.bus_paused(&t.bus) == Some(true) {
                        Reason::PausedRoute
                    } else if gain == 0. {
                        Reason::MutedRoute
                    } else {
                        Reason::BelowAudibilityThreshold
                    }
                } else {
                    Reason::GlobalPhysicalLimit
                };
                self.mixer.record_decision(
                    &t.bus,
                    reason,
                    Some(crate::AudioSourceKey(c.entity.to_bits())),
                    if !virtualize {
                        Outcome::Rejected
                    } else if p.residency == Residency::Physical {
                        Outcome::Demoted
                    } else {
                        Outcome::Virtualized
                    },
                    t.settings.priority,
                    gain,
                );
            }
            if virtualize {
                if p.residency == Residency::Physical {
                    diagnostics.demotions = diagnostics.demotions.saturating_add(1);
                }
                p.residency = Residency::Virtual;
                p.voice = None;
                diagnostics.virtual_voices += 1;
            } else if p.residency == Residency::Pending {
                let bus = t.bus.clone();
                p.fail(AudioError::SoundCapacity(bus));
            } else {
                p.reset(PlaybackState::Stopped);
                if player.despawn_on_finish {
                    self.commands.entity(c.entity).try_despawn();
                }
            }
        }
        diagnostics.physical_voices = self.live.0.len();
        self.mixer.ecs_totals(diagnostics);
    }
}
