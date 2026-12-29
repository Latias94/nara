//! Semantic requests survive output replacement without allocating a mixer slot.
use crate::one_shot::DeferredShot;
use crate::{
    AudioBusId, AudioClip, AudioEpoch, AudioMixer, AudioSourceId, AudioSourceKey, MusicDirector,
    VoiceAdmissionOutcome as Outcome, VoiceDecisionReason as Reason,
    mixer::{RoutedVoice, VoiceSettings},
};
use kira::sound::static_sound::StaticSoundHandle;
use nara_asset::{Assets, Handle};
use std::collections::{BTreeMap, VecDeque};
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IntentKey {
    pub emitter: AudioSourceId,
    pub channel: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IntentClass {
    Music,
    Loop,
    Announcement,
    Ui,
    Combat,
}
impl IntentClass {
    fn capacity(self) -> usize {
        match self {
            Self::Music => 1,
            Self::Loop => 128,
            Self::Announcement => 4,
            Self::Ui => 32,
            Self::Combat => 64,
        }
    }
    fn ttl(self) -> Option<u64> {
        match self {
            Self::Ui => Some(100),
            Self::Combat => Some(200),
            _ => None,
        }
    }
}
#[derive(Clone, Debug)]
pub enum IntentTarget {
    State(u32),
    Bgm {
        stream: crate::AudioStream,
        settings: crate::AudioStreamSettings,
        fade: std::time::Duration,
    },
    Clip {
        handle: Handle<AudioClip>,
        bus: AudioBusId,
        priority: u8,
    },
}
#[derive(Clone, Debug)]
pub struct PendingAudioIntent {
    pub key: IntentKey,
    pub class: IntentClass,
    pub at_ms: u64,
    pub target: IntentTarget,
}
impl PendingAudioIntent {
    fn expired(&self, now: u64) -> bool {
        self.class
            .ttl()
            .is_some_and(|ttl| now.saturating_sub(self.at_ms) >= ttl)
    }
    fn bus(&self) -> &AudioBusId {
        match &self.target {
            IntentTarget::State(_) | IntentTarget::Bgm { .. } => &AudioBusId::BGM,
            IntentTarget::Clip { bus, .. } => bus,
        }
    }
}
#[derive(Default, Debug, Clone, Copy)]
pub struct PendingIntentStats {
    pub realized: u64,
    pub expired: u64,
    pub coalesced: u64,
    pub rejected: u64,
}
struct Direct {
    clip: AudioClip,
    bus: AudioBusId,
    settings: VoiceSettings,
    pending: DeferredShot,
    class: IntentClass,
    at: u64,
}
enum Request {
    Intent(PendingAudioIntent),
    Direct(Box<Direct>),
}
impl Request {
    fn class(&self) -> IntentClass {
        match self {
            Self::Intent(i) => i.class,
            Self::Direct(d) => d.class,
        }
    }
}
#[derive(Default)]
pub struct PendingAudioIntents {
    queue: VecDeque<Request>,
    stats: PendingIntentStats,
    voices: BTreeMap<IntentKey, RoutedVoice<StaticSoundHandle>>,
    transition: Option<IntentKey>,
}
impl PendingAudioIntents {
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    fn count(&self, class: IntentClass) -> usize {
        self.queue
            .iter()
            .filter(|p| {
                p.class() == class && !matches!(p, Request::Direct(d) if !d.pending.waiting())
            })
            .count()
    }
    fn enqueue(&mut self, request: Request) {
        let i = self.queue.partition_point(|p| p.class() <= request.class());
        self.queue.insert(i, request);
    }
    pub(crate) fn defer(
        &mut self,
        clip: &AudioClip,
        bus: &AudioBusId,
        settings: VoiceSettings,
        pending: DeferredShot,
        at: u64,
    ) -> bool {
        self.queue
            .retain(|p| !matches!(p, Request::Direct(d) if !d.pending.waiting()));
        let class = match bus.as_str() {
            "ui" => IntentClass::Ui,
            "voice" => IntentClass::Announcement,
            _ => IntentClass::Combat,
        };
        if self.count(class) >= class.capacity() {
            self.stats.rejected += 1;
            return false;
        }
        self.enqueue(Request::Direct(Box::new(Direct {
            clip: clip.clone(),
            bus: bus.clone(),
            settings,
            pending,
            class,
            at,
        })));
        true
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn stats(&self) -> PendingIntentStats {
        self.stats
    }
    pub fn push(&mut self, intent: PendingAudioIntent) -> bool {
        let class = intent.class;
        if (class == IntentClass::Music)
            != matches!(
                intent.target,
                IntentTarget::State(_) | IntentTarget::Bgm { .. }
            )
        {
            self.stats.rejected += 1;
            return false;
        }
        if let Some(slot) = self
            .queue
            .iter_mut()
            .filter_map(|p| match p {
                Request::Intent(i) => Some(i),
                _ => None,
            })
            .find(|p| p.class == class && (class == IntentClass::Music || p.key == intent.key))
        {
            *slot = intent;
            self.stats.coalesced += 1;
            return true;
        }
        if self.count(class) >= class.capacity() {
            self.stats.rejected += 1;
            return false;
        }
        self.enqueue(Request::Intent(intent));
        true
    }
    pub fn stop(&mut self, key: IntentKey, director: Option<&mut MusicDirector>) {
        self.queue
            .retain(|p| !matches!(p, Request::Intent(i) if i.key == key));
        if let Some(v) = self.voices.remove(&key) {
            v.stop();
        }
        if self.transition == Some(key)
            && let Some(d) = director
        {
            d.cancel();
            self.transition = None;
        }
    }
    pub fn despawn(&mut self, id: AudioSourceId, director: Option<&mut MusicDirector>) {
        self.queue
            .retain(|p| !matches!(p, Request::Intent(i) if i.key.emitter == id));
        self.voices.retain(|k, v| {
            if k.emitter == id {
                v.stop();
                false
            } else {
                true
            }
        });
        if let Some(key) = self.transition
            && key.emitter == id
        {
            self.stop(key, director);
        }
    }
    pub fn update(
        &mut self,
        now_ms: u64,
        ready: bool,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
        mut director: Option<&mut MusicDirector>,
    ) {
        let device = mixer.backend_diagnostics();
        // Missing hardware timing does not erase the known worklet backlog.
        let delay = device
            .estimated_output_latency_ms
            .unwrap_or_else(|| {
                device.buffered_frames as f64 * 1000. / f64::from(device.sample_rate.max(1))
            })
            .ceil() as u64;
        self.voices.retain(|_, v| v.current());
        self.queue.retain(|request| match request {
            Request::Intent(intent) => {
                if intent.expired(now_ms.saturating_add(delay)) {
                    self.stats.expired += 1;
                    mixer.record_decision(
                        intent.bus(),
                        Reason::ExpiredIntent,
                        Some(AudioSourceKey(intent.key.channel)),
                        Outcome::Cancelled,
                        0,
                        0.,
                    );
                    false
                } else {
                    true
                }
            }
            Request::Direct(d) => {
                if !d.pending.waiting() {
                    return false;
                }
                if d.class
                    .ttl()
                    .is_some_and(|ttl| now_ms.saturating_add(delay).saturating_sub(d.at) >= ttl)
                {
                    d.pending.expire();
                    mixer.record_decision(
                        &d.bus,
                        Reason::ExpiredIntent,
                        d.settings.source,
                        Outcome::Cancelled,
                        d.settings.priority,
                        0.,
                    );
                    self.stats.expired += 1;
                    false
                } else {
                    true
                }
            }
        });
        if !ready {
            return;
        }
        // Rotate exactly one bounded snapshot. Requeueing the untouched suffix too
        // preserves class and insertion order even when the start budget runs out.
        let mut starts_left = 16;
        for _ in 0..self.len() {
            let request = self.queue.pop_front().expect("snapshot length");
            if starts_left == 0 {
                self.queue.push_back(request);
                continue;
            }
            let intent = match request {
                Request::Intent(intent) => intent,
                Request::Direct(d) => {
                    match mixer.realize_shot(&d.clip, &d.bus, d.settings, &d.pending) {
                        Ok(s) => {
                            d.pending.realize(s, mixer.cue_time);
                            self.stats.realized += 1;
                            starts_left -= 1;
                        }
                        Err(crate::AudioError::SoundCapacity(_)) => {
                            self.queue.push_back(Request::Direct(d))
                        }
                        Err(_) => {
                            d.pending.cancel();
                            self.stats.rejected += 1;
                        }
                    }
                    continue;
                }
            };
            let key = intent.key;
            match &intent.target {
                IntentTarget::Bgm {
                    stream,
                    settings,
                    fade,
                } => {
                    if mixer
                        .crossfade_bgm(stream, settings.clone(), *fade)
                        .is_err()
                    {
                        self.stats.rejected += 1;
                        continue;
                    }
                }
                IntentTarget::State(id) => {
                    let Some(d) = director.as_deref_mut() else {
                        self.queue.push_back(Request::Intent(intent));
                        continue;
                    };
                    if d.request(*id).is_err() {
                        self.stats.rejected += 1;
                        continue;
                    }
                    self.transition = Some(key);
                }
                IntentTarget::Clip {
                    handle,
                    bus,
                    priority,
                } => {
                    let Some(clip) = clips.get(*handle) else {
                        self.queue.push_back(Request::Intent(intent));
                        continue;
                    };
                    if intent.class == IntentClass::Loop && self.voices.contains_key(&key) {
                        self.stats.coalesced += 1;
                        continue;
                    }
                    match mixer.start_sound(
                        clip,
                        bus,
                        VoiceSettings {
                            source: Some(AudioSourceKey(key.channel)),
                            priority: *priority,
                            looping: intent.class == IntentClass::Loop,
                            ..Default::default()
                        },
                    ) {
                        Ok(voice) => {
                            if let Some(old) = self.voices.insert(key, voice) {
                                old.stop();
                            }
                        }
                        Err(_) => {
                            self.stats.rejected += 1;
                            continue;
                        }
                    }
                }
            }
            self.stats.realized += 1;
            starts_left -= 1;
        }
    }
}
impl AudioMixer {
    pub fn pending_intents(&mut self) -> &mut PendingAudioIntents {
        &mut self.intents
    }
    pub fn queue_intent(&mut self, epoch: AudioEpoch, intent: PendingAudioIntent) -> bool {
        if epoch != self.audio_epoch() {
            self.rejected(intent.bus(), Reason::StaleEpoch);
            return false;
        }
        let accepted = self.intents.push(intent.clone());
        self.record_decision(
            intent.bus(),
            if accepted {
                Reason::PendingGesture
            } else {
                Reason::EmitterLimit
            },
            Some(AudioSourceKey(intent.key.channel)),
            if accepted {
                Outcome::Deferred
            } else {
                Outcome::Rejected
            },
            0,
            0.,
        );
        accepted
    }
}
#[cfg(test)]
mod tests;
