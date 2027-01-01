//! Control-side reservations. No renderer code acquires the pool lock.
use super::{
    voice::{VoiceConfig, VoiceStatus},
    *,
};
use crate::{
    AudioBusKey, AudioSourceKey, AudioVoiceSummary, ConcurrencyGroupId,
    VoiceAdmissionDecision as Decision, VoiceAdmissionOutcome as Outcome,
    VoiceDecisionReason as Reason, VoiceId,
};
use nara_core::diagnostics::BoundedHistory;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceAdmissionLimits {
    pub physical: usize,
    pub virtual_voices: usize,
    pub streams: usize,
    pub retiring: usize,
    pub protected_music: usize,
    pub protected_dialogue: usize,
    pub automated_starts: usize,
}
impl Default for VoiceAdmissionLimits {
    fn default() -> Self {
        crate::AudioRuntimeProfile::default().voices
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VoicePoolTotals {
    pub voices: AudioVoiceSummary,
    pub streaming: usize,
    pub protected_music: usize,
    pub protected_dialogue: usize,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BusRole {
    Music,
    Dialogue,
    Other,
}

impl BusRole {
    pub(super) fn of(id: &AudioBusId) -> Self {
        if *id == AudioBusId::BGM {
            Self::Music
        } else if *id == AudioBusId::VOICE {
            Self::Dialogue
        } else {
            Self::Other
        }
    }
}

type BusRule = (usize, Option<(ConcurrencyGroupId, usize)>);
struct Slot {
    id: VoiceId,
    status: Arc<VoiceStatus>,
    bus: usize,
    cost: usize,
    stream: bool,
    ecs: Option<AudioSourceKey>,
    protected: bool,
    gain: f32,
}
struct RetiringVoice {
    status: Arc<VoiceStatus>,
    cost: usize,
    bus: usize,
}
pub(super) type SharedPool = Arc<Mutex<VoiceAdmissionPool>>;
pub struct VoiceAdmissionPool {
    limits: VoiceAdmissionLimits,
    slots: Vec<Slot>,
    retiring: Vec<RetiringVoice>,
    roles: [BusRole; MAX_AUDIO_BUSES],
    rules: BTreeMap<usize, BusRule>,
    sequence: u64,
    history: BoundedHistory<Decision>,
    latest: Option<Decision>,
    preparing: std::sync::Weak<()>,
    summary: AudioVoiceSummary,
    starts: usize,
    ecs_limit: usize,
    ranks: BTreeMap<AudioSourceKey, usize>,
    prefetch: Vec<std::sync::Weak<()>>,
}
impl Default for VoiceAdmissionPool {
    fn default() -> Self {
        Self {
            limits: Default::default(),
            slots: Vec::new(),
            retiring: Vec::new(),
            roles: [BusRole::Other; MAX_AUDIO_BUSES],
            rules: BTreeMap::new(),
            sequence: 0,
            // 512 decisions including the last one awaiting cue attribution.
            history: BoundedHistory::new(512 - 1),
            latest: None,
            preparing: Default::default(),
            summary: Default::default(),
            starts: 0,
            ecs_limit: 0,
            ranks: BTreeMap::new(),
            prefetch: Vec::new(),
        }
    }
}
impl VoiceAdmissionPool {
    pub(super) fn set_roles(&mut self, roles: [BusRole; MAX_AUDIO_BUSES]) {
        if self.roles == roles {
            return;
        }
        self.roles = roles;
        // A graph swap can reparent a live bus. Reassign protection in
        // admission order so it never leaks into an ordinary effects bus.
        let mut music = self.limits.protected_music;
        let mut dialogue = self.limits.protected_dialogue;
        for slot in &mut self.slots {
            let remaining = match self.roles[slot.bus] {
                BusRole::Music => &mut music,
                BusRole::Dialogue => &mut dialogue,
                BusRole::Other => {
                    slot.protected = false;
                    continue;
                }
            };
            slot.protected = slot.status.active() && slot.cost <= *remaining;
            if slot.protected {
                *remaining -= slot.cost;
            }
        }
    }

    pub(super) fn decoders_pending(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.stream && slot.status.decoder_resident())
    }
    // There is one mutable mixer producer. Keep its reservation alive across
    // unlocked preparation without holding a mutex or stealing victims early.
    pub(super) fn reserve(&mut self) -> Option<Arc<()>> {
        if self.preparing.strong_count() != 0 {
            return None;
        }
        let token = Arc::new(());
        self.preparing = Arc::downgrade(&token);
        Some(token)
    }
    pub(super) fn reserved(&self, token: &Arc<()>) -> bool {
        self.preparing.ptr_eq(&Arc::downgrade(token))
    }

    pub(super) fn has_voice(&self, bus: usize) -> bool {
        self.active().any(|s| s.bus == bus)
            || self
                .retiring
                .iter()
                .any(|s| s.bus == bus && !s.status.retired.load(Ordering::Acquire))
    }
    fn active(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter().filter(|s| s.status.active())
    }
    fn rule(&self, bus: usize) -> (usize, Option<(ConcurrencyGroupId, usize)>) {
        self.rules.get(&bus).copied().unwrap_or((128, None))
    }
    fn group(&self, bus: usize) -> Option<ConcurrencyGroupId> {
        self.rule(bus).1.map(|v| v.0)
    }
    pub fn totals(&self) -> VoicePoolTotals {
        let mut total = VoicePoolTotals {
            voices: self.summary,
            streaming: self
                .prefetch
                .iter()
                .filter(|p| p.strong_count() > 0)
                .count(),
            ..Default::default()
        };
        // Stopping releases the logical voice. Decoder storage lives until reclamation.
        total.streaming += self
            .slots
            .iter()
            .filter(|s| s.stream && s.status.decoder_resident())
            .count();
        for s in self.active() {
            total.voices.physical += s.cost as u32;

            if s.protected {
                match self.roles[s.bus] {
                    BusRole::Music => total.protected_music += s.cost,
                    BusRole::Dialogue => total.protected_dialogue += s.cost,
                    BusRole::Other => (),
                }
            }
        }
        total.voices.retiring = self
            .retiring
            .iter()
            .filter(|s| !s.status.retired.load(Ordering::Acquire))
            .map(|s| s.cost as u32)
            .sum();
        total
    }
    pub(super) fn request(
        &self,
        bus: usize,
        c: VoiceConfig,
        render: &AudioRenderControl,
    ) -> Decision {
        let request_id = self.sequence + 1;
        Decision {
            request_id,
            source: c.source.unwrap_or(AudioSourceKey(request_id)),
            voice: None,
            outcome: Outcome::Rejected,
            reason: Reason::Accepted,
            victim: None,
            candidate_priority: c.priority.unwrap_or(u8::MAX),
            incumbent_priority: None,
            effective_gain: c.gain.unwrap_or(1.),
            bus: AudioBusKey(bus as u16),
            group: self.group(bus),
            sim_tick: None,
            render_frame: render.meter().rendered_frame,
            epoch: render.epoch(),
        }
    }
    fn record(&mut self, d: Decision) {
        self.sequence = d.request_id;
        if d.outcome == Outcome::Rejected {
            self.summary.rejected += 1;
        }
        // Keep the latest decision mutable until cue attribution is complete.
        if let Some(previous) = self.latest.replace(d) {
            self.history.push(previous);
        }
    }
    pub(super) fn reject(&mut self, mut d: Decision, reason: Reason, c: VoiceConfig) {
        d.reason = reason;
        if let Some(outcome) = c.fallback {
            d.outcome = outcome;
            if outcome == Outcome::Rejected {
                d.reason = Reason::VirtualLimit;
            }
        }
        self.record(d);
    }
    pub(super) fn prepare(
        &mut self,
        bus: usize,
        c: VoiceConfig,
        d: &mut Decision,
        lease: Option<&Arc<()>>,
    ) -> Result<(Vec<usize>, bool), Reason> {
        self.slots
            .retain(|s| s.status.active() || (s.stream && s.status.decoder_resident()));
        self.retiring
            .retain(|s| !s.status.retired.load(Ordering::Acquire));
        let total = self.totals();
        let cost = c.stems.max(1);
        let l = self.limits;
        if c.clock_mode.is_some() && self.starts + cost > l.automated_starts {
            return Err(Reason::GlobalPhysicalLimit);
        }
        let reserved = lease.is_some_and(|lease| {
            self.prefetch
                .iter()
                .any(|p| p.ptr_eq(&Arc::downgrade(lease)))
        });
        if c.stream && !reserved && total.streaming >= l.streams {
            return Err(Reason::DecoderLimit);
        }
        let protected = match self.roles[bus] {
            BusRole::Music => total.protected_music + cost <= l.protected_music,
            BusRole::Dialogue => total.protected_dialogue + cost <= l.protected_dialogue,
            _ => false,
        };
        let (limit, group) = self.rule(bus);
        let mut physical = (total.voices.physical as usize + cost).saturating_sub(l.physical);
        let mut local = (self
            .active()
            .filter(|s| s.bus == bus)
            .map(|s| s.cost)
            .sum::<usize>()
            + cost)
            .saturating_sub(limit);
        let mut grouped = group.map_or(0, |(id, cap)| {
            (self
                .active()
                .filter(|s| self.group(s.bus) == Some(id))
                .map(|s| s.cost)
                .sum::<usize>()
                + cost)
                .saturating_sub(cap)
        });
        let rank = c.source.and_then(|id| self.ranks.get(&id)).copied();
        let mut ecs = if rank.is_some() {
            (self.active().filter(|s| s.ecs.is_some()).count() + 1).saturating_sub(self.ecs_limit)
        } else {
            0
        };
        let mut victims = Vec::new();
        let mut retiring = total.voices.retiring as usize;
        while physical + local + grouped + ecs != 0 {
            let candidate = self
                .slots
                .iter()
                .enumerate()
                .filter(|(i, s)| {
                    !victims.contains(i)
                        && (ecs == 0 || s.ecs.is_some())
                        && rank
                            .zip(s.ecs.and_then(|id| self.ranks.get(&id)))
                            .is_none_or(|(new, &old)| new < old)
                        && !s.protected
                        && !s.stream
                        && (local == 0 || s.bus == bus)
                        && (grouped == 0 || self.group(s.bus) == d.group)
                })
                .min_by_key(|(i, s)| {
                    let order = s.ecs.and_then(|e| self.ranks.get(&e)).copied();
                    (
                        s.status.priority(),
                        std::cmp::Reverse(order),
                        (s.gain + 0.0).max(0.0).to_bits(),
                        *i,
                    )
                });
            let reason = if grouped > 0 {
                Reason::GroupLimit
            } else if local > 0 && limit < 128 {
                Reason::BusLimit
            } else {
                Reason::GlobalPhysicalLimit
            };
            let Some((index, slot)) = candidate else {
                return Err(if reason == Reason::GlobalPhysicalLimit {
                    Reason::ProtectedReservation
                } else {
                    reason
                });
            };
            let incumbent = slot.status.priority();
            d.incumbent_priority = Some(incumbent);
            let outranks = rank
                .zip(slot.ecs.and_then(|id| self.ranks.get(&id)))
                .is_some_and(|(new, &old)| new < old);
            if !protected && !outranks && incumbent >= d.candidate_priority {
                return Err(if reason != Reason::GlobalPhysicalLimit {
                    reason
                } else if incumbent == d.candidate_priority {
                    Reason::EqualPriority
                } else {
                    Reason::LowerPriority
                });
            }
            retiring += slot.cost;
            if retiring > l.retiring {
                return Err(Reason::RetirementLimit);
            }
            victims.push(index);
            physical = physical.saturating_sub(slot.cost);
            if slot.bus == bus {
                local = local.saturating_sub(slot.cost);
            }
            if self.group(slot.bus) == d.group {
                grouped = grouped.saturating_sub(slot.cost);
            }
            if slot.ecs.is_some() {
                ecs = ecs.saturating_sub(1);
            }
        }
        Ok((victims, protected))
    }
    pub(super) fn transfer_decoder(&mut self, lease: &Arc<()>) {
        self.prefetch.retain(|p| !p.ptr_eq(&Arc::downgrade(lease)));
    }
    pub(super) fn commit(
        &mut self,
        mut d: Decision,
        c: VoiceConfig,
        id: VoiceId,
        status: Arc<VoiceStatus>,
        reservation: (Vec<usize>, bool),
    ) {
        let (victims, protected) = reservation;
        let cost = c.stems.max(1);
        for index in victims {
            let slot = &self.slots[index];
            d.victim.get_or_insert(slot.id);
            slot.status.steal();
            self.retiring.push(RetiringVoice {
                status: slot.status.clone(),
                cost: slot.cost,
                bus: slot.bus,
            });
            self.summary.stolen += 1;
        }
        if c.clock_mode.is_some() {
            self.starts += cost;
        }
        self.slots.push(Slot {
            id,
            status,
            bus: d.bus.0 as usize,
            cost,
            stream: c.stream,
            ecs: c.source.filter(|id| self.ranks.contains_key(id)),
            protected,
            gain: d.effective_gain,
        });
        d.voice = Some(id);
        d.outcome = if c.promotion {
            Outcome::Promoted
        } else if d.victim.is_some() {
            Outcome::Stolen
        } else {
            Outcome::Admitted
        };
        self.record(d);
    }
}
impl AudioMixer {
    pub(super) fn admission(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, VoiceAdmissionPool>, AudioError> {
        self.render.0.lock(&self.pool)
    }
    pub fn voice_totals(&self) -> VoicePoolTotals {
        self.admission()
            .map(|pool| pool.totals())
            .unwrap_or_default()
    }
    pub(crate) fn reserve_music_decoder(&self) -> Result<Arc<()>, AudioError> {
        self.reserve_stream_decoder(&AudioBusId::BGM)
    }
    pub(crate) fn reserve_stream_decoder(&self, bus: &AudioBusId) -> Result<Arc<()>, AudioError> {
        self.pump.reap();
        let mut pool = self.admission()?;
        pool.prefetch.retain(|p| p.strong_count() > 0);
        if pool.totals().streaming >= pool.limits.streams {
            return Err(AudioError::SoundCapacity(bus.clone()));
        }
        let lease = Arc::new(());
        pool.prefetch.push(Arc::downgrade(&lease));
        Ok(lease)
    }
    pub fn voice_limits(&self) -> VoiceAdmissionLimits {
        self.admission().map(|pool| pool.limits).unwrap_or_default()
    }
    pub fn set_voice_limits(&mut self, limits: VoiceAdmissionLimits) -> Result<(), AudioError> {
        let mut pool = self.admission()?;
        let t = pool.totals();
        if limits.physical.saturating_add(limits.retiring) > crate::realtime::RETIREMENT_CAPACITY
            || limits.physical < t.voices.physical as usize
            || limits.retiring < t.voices.retiring as usize
            || limits.protected_music < t.protected_music
            || limits.protected_dialogue < t.protected_dialogue
            || limits.streams < t.streaming
            || limits.virtual_voices < t.voices.virtual_voices as usize
        {
            return Err(AudioError::SoundCapacity(AudioBusId::MASTER));
        }
        pool.limits = limits;
        Ok(())
    }
    pub(crate) fn decision_group(
        &self,
        group: Option<ConcurrencyGroupId>,
    ) -> (Option<u32>, Option<u32>) {
        let Some(group) = group else {
            return (None, None);
        };
        let Ok(pool) = self.admission() else {
            return (None, None);
        };
        let limit = pool
            .rules
            .values()
            .filter_map(|r| r.1)
            .find(|(id, _)| *id == group)
            .map(|(_, limit)| limit as u32);
        let active = pool
            .active()
            .filter(|s| pool.group(s.bus) == Some(group))
            .map(|s| s.cost as u32)
            .sum();
        (limit, Some(active))
    }
    pub(crate) fn annotate_cue(&self, key: crate::AudioCueKey) {
        let Ok(mut pool) = self.admission() else {
            return;
        };
        if let Some(last) = pool.latest.as_mut() {
            last.sim_tick = Some(key.sim_tick);
            last.source = AudioSourceKey(key.source.0 as u64);
        }
    }
    pub fn voice_decisions(&self) -> Vec<Decision> {
        self.admission()
            .map(|pool| pool.history.iter().chain(&pool.latest).copied().collect())
            .unwrap_or_default()
    }
    pub(super) fn configure_admission(
        &self,
        source: &crate::AudioMixSource,
        pool: &mut VoiceAdmissionPool,
    ) {
        pool.rules.clear();
        for b in &source.buses {
            let group = source
                .groups
                .iter()
                .enumerate()
                .find(|(_, g)| g.buses.contains(&b.name))
                .map(|(i, g)| (ConcurrencyGroupId(i as u16), g.voice_limit as usize));
            pool.rules.insert(
                self.buses[b.name.as_str()].index,
                (usize::from(b.voice_limit.unwrap_or(128)).min(128), group),
            );
        }
    }
    pub(crate) fn begin_admissions(&self, limit: usize, ranked: impl Iterator<Item = u64>) {
        let Ok(mut pool) = self.admission() else {
            return;
        };
        pool.starts = 0;
        pool.ecs_limit = limit;
        pool.ranks.clear();
        pool.ranks.extend(
            ranked
                .enumerate()
                .map(|(rank, id)| (AudioSourceKey(id), rank)),
        );
    }
    pub(crate) fn ecs_totals(&self, diag: &crate::AudioVoiceDiagnostics) {
        let Ok(mut p) = self.admission() else {
            return;
        };
        p.summary.virtual_voices = diag.virtual_voices as u32;
        p.summary.promotions = diag.promotions;
        p.summary.demotions = diag.demotions;
    }
    pub(crate) fn record_decision(
        &self,
        id: &AudioBusId,
        reason: Reason,
        source: Option<AudioSourceKey>,
        outcome: Outcome,
        priority: u8,
        gain: f32,
    ) {
        let bus = self.bus(id).map_or(u16::MAX as usize, |b| b.index);
        let Ok(render) = self.render_control() else {
            return;
        };
        let Ok(mut p) = self.admission() else {
            return;
        };
        let mut d = p.request(
            bus,
            VoiceConfig {
                source,
                priority: Some(priority),
                gain: Some(gain),
                ..Default::default()
            },
            &render,
        );
        d.reason = reason;
        d.outcome = outcome;
        p.record(d);
    }
    pub(crate) fn rejected(&self, id: &AudioBusId, reason: Reason) {
        self.record_decision(id, reason, None, Outcome::Rejected, 0, 0.);
    }
}
