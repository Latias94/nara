use super::*;
use crate::{
    AudioMusicSnapshot,
    handoff::{AudioSender, handoff},
};
use prefetch::StreamStem;
const NONE: u32 = u32::MAX;
pub(crate) struct LiveMusic {
    pub(super) def: MusicScore,
    pub(super) rate: AtomicU32,
    pub(super) frame: AtomicU64,
    pub(super) entered: AtomicU64,
    pub(super) origin: AtomicU64,
    pub(super) state: AtomicU32,
    pub(super) armed: AtomicU64,
    pub(super) applied: AtomicU64,
    pub(super) hits: AtomicU64,
    pub(super) pending: AtomicU32,
    pending_order: AtomicU64,
    pub(super) scheduled: AtomicU64,
}
impl LiveMusic {
    pub(super) fn claim(&self, order: u64) -> bool {
        self.armed
            .compare_exchange(order, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub(crate) fn snapshot(&self) -> AudioMusicSnapshot {
        let rate = self.rate.load(Ordering::Acquire);
        let t = MusicTransport {
            sample_rate: rate,
            tempo: self.def.tempo,
            origin_frame: 0,
        };
        let beat = t.beat(self.frame.load(Ordering::Acquire));
        let order = self.pending_order.load(Ordering::Acquire);
        let pending = if order != 0 && self.applied.load(Ordering::Acquire) >= order {
            NONE
        } else {
            self.pending.load(Ordering::Acquire)
        };
        AudioMusicSnapshot {
            state_id: Some(self.state.load(Ordering::Acquire)),
            pending_id: (pending != NONE).then_some(pending),
            transition_frame: (pending != NONE).then(|| self.scheduled.load(Ordering::Acquire)),
            beat,
            bar: beat / t.tempo.beats_per_bar as u64,
        }
    }
}
#[derive(Resource)]
pub struct MusicDirector {
    pub(super) deck: MusicDeck,
    live: Arc<LiveMusic>,
    sender: AudioSender<StreamStem>,
    playing: Option<MusicPrefetch>,
    incoming: Vec<(u64, MusicPrefetch)>,
    waiting: Option<(u32, MusicPrefetch)>,
    output: Option<crate::mixer::OutputIdentity>,
}
impl MusicDirector {
    pub fn new(mut deck: MusicDeck, def: MusicScore, sample_rate: u32) -> Result<Self, MusicError> {
        def.validate(&deck)?;
        MusicTransport::new(sample_rate, 0, def.tempo)?;
        deck.clock = MusicClock::new(
            def.tempo.bpm_numerator as f32 / def.tempo.bpm_denominator as f32,
            def.tempo.beats_per_bar as u32,
        )?;
        for (stem, w) in deck
            .stems
            .iter_mut()
            .zip(&deck.states[def.initial_state as usize].weights)
        {
            stem.initial_weight = *w;
        }
        let live = Arc::new(LiveMusic {
            rate: sample_rate.into(),
            state: def.initial_state.into(),
            frame: 0.into(),
            entered: 0.into(),
            origin: 0.into(),
            armed: 0.into(),
            applied: 0.into(),
            hits: 0.into(),
            pending: NONE.into(),
            pending_order: 0.into(),
            scheduled: 0.into(),
            def,
        });
        let (sender, receiver) = handoff();
        deck.readers.as_mut().unwrap().get_mut().unwrap().streams = Some(receiver);
        deck.director = Some(live.clone());
        Ok(Self {
            deck,
            live,
            sender,
            playing: None,
            incoming: Vec::with_capacity(crate::handoff::CAPACITY),
            waiting: None,
            output: None,
        })
    }
    pub fn deck(&self) -> &MusicDeck {
        &self.deck
    }
    pub fn start(
        &mut self,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), AudioError> {
        if mixer.backend.waiting() {
            return Err(AudioError::PendingGesture);
        }
        if self.deck.readers.is_some() {
            self.live
                .rate
                .store(mixer.render_control()?.sample_rate(), Ordering::Release);
            self.deck.start(mixer, clips)?;
            self.output = Some(mixer.output_identity());
        } else if self
            .output
            .as_ref()
            .is_none_or(|owner| !owner.same_output(&mixer.output_identity()))
        {
            return Err(AudioError::OutputChanged);
        }
        Ok(())
    }
    pub fn snapshot(&self) -> AudioMusicSnapshot {
        self.live.snapshot()
    }
    pub fn scheduled_frame(&self) -> Option<u64> {
        self.snapshot().transition_frame
    }
    pub fn rendered_frame(&self) -> u64 {
        self.live.frame.load(Ordering::Acquire)
    }
    pub fn last_transition_frame(&self) -> Option<u64> {
        (self.live.applied.load(Ordering::Acquire) > 0)
            .then(|| self.live.entered.load(Ordering::Acquire))
    }
    pub fn estimated_audible_frame(&self, mixer: &AudioMixer) -> Option<u64> {
        let t = mixer.causal_snapshot().transport;
        Some(
            self.rendered_frame()
                .saturating_sub(t.rendered_frame.saturating_sub(t.estimated_audible_frame?)),
        )
    }
    pub fn stinger_starts(&self) -> u64 {
        self.live.hits.load(Ordering::Acquire)
    }
    fn boundary(&self, to: u32) -> Result<(MusicRule, u64), MusicError> {
        if to as usize >= self.deck.states.len() {
            return Err(MusicError::UnknownState);
        }
        let state = self.live.state.load(Ordering::Acquire);
        let def = &self.live.def;
        let rule = def.transition(state, to)?;
        let t = MusicTransport::new(self.live.rate.load(Ordering::Acquire), 0, def.tempo)?;
        let frame = def.boundary(
            t,
            self.rendered_frame(),
            state,
            self.live.origin.load(Ordering::Acquire),
            rule.quantize,
        )?;
        Ok((rule, frame))
    }
    pub fn cancel(&mut self) {
        self.sync();
        self.waiting = None;
        self.live.armed.swap(0, Ordering::AcqRel);
        self.sender.discard_pending();
        self.live.pending.store(NONE, Ordering::Release);
        self.deck.cues = Cues::default();
        self.deck.transitions.write(self.deck.cues);
    }
    pub fn request(&mut self, to: u32) -> Result<u64, MusicError> {
        let (r, frame) = self.boundary(to)?;
        self.arm(r, frame, None);
        Ok(frame)
    }
    fn stream_ready(&mut self, prefetch: &MusicPrefetch) -> Result<bool, MusicError> {
        if prefetch.state() != MusicPrefetchState::Ready {
            return Ok(false);
        }
        if self
            .output
            .as_ref()
            .is_none_or(|output| !prefetch.owned_by(output))
        {
            return Err(MusicError::StalePrefetch);
        }
        self.sync();
        Ok(self.incoming.len() < crate::handoff::CAPACITY && self.sender.has_space())
    }
    pub fn request_stream(&mut self, to: u32, prefetch: MusicPrefetch) -> Result<u64, MusicError> {
        let (r, frame) = self.boundary(to)?;
        if self.stream_ready(&prefetch)? {
            self.arm(r, frame, Some(prefetch));
        } else {
            self.cancel();
            self.waiting = Some((to, prefetch));
            self.publish(to, frame);
        }
        Ok(frame)
    }
    pub fn waiting_mut(&mut self) -> Option<&mut MusicPrefetch> {
        self.waiting.as_mut().map(|w| &mut w.1)
    }
    pub fn playing_stream(&self) -> Option<&MusicPrefetch> {
        self.playing.as_ref()
    }
    fn publish(&self, to: u32, frame: u64) {
        self.live
            .pending_order
            .store(self.live.armed.load(Ordering::Acquire), Ordering::Release);
        self.live.scheduled.store(frame, Ordering::Release);
        self.live.pending.store(to, Ordering::Release);
    }
    fn arm(&mut self, r: MusicRule, frame: u64, stream: Option<MusicPrefetch>) {
        self.sync();
        self.waiting = None;
        self.deck.order += 1;
        let order = self.deck.order;
        self.live.armed.swap(order, Ordering::AcqRel);
        self.sender.discard_pending();
        let rate = self.live.rate.load(Ordering::Acquire);
        let cue = Transition {
            order,
            state: r.to as usize,
            start: frame as f64 / rate as f64,
            duration: r.fade_frames as f64 / rate as f64,
            exact: Some(Exact {
                frame,
                rate,
                requested: self.rendered_frame(),
                quantize: r.quantize,
                stinger: r.stinger,
                stream: stream.is_some(),
            }),
        };
        if let Some(mut s) = stream {
            let consumer = s.arm(order);
            self.incoming.push((order, s));
            self.sender.publish_reserved(consumer);
        }
        self.publish(r.to, frame);
        if r.quantize == MusicQuantization::Immediate {
            self.deck.cues = Cues {
                immediate: Some(cue),
                pending: None,
            };
        } else {
            self.deck.cues = Cues {
                immediate: None,
                pending: Some(cue),
            };
        }
        self.deck.transitions.write(self.deck.cues);
    }
    fn sync(&mut self) {
        // A returned consumer acknowledges rejection or retirement. No producer
        // is displaced by cancel/re-arm, even between take and the applied ACK.
        self.sender.reap_with(|stem| {
            if let Some(i) = self.incoming.iter().position(|(id, _)| *id == stem.order) {
                self.incoming.swap_remove(i).1.retire();
            }
        });
        let applied = self.live.applied.load(Ordering::Acquire);
        if let Some(i) = self.incoming.iter().position(|(id, _)| *id == applied) {
            let (_, mut s) = self.incoming.swap_remove(i);
            s.playing();
            self.playing = Some(s);
        }
        if self.playing.as_mut().is_some_and(|s| s.abandoned()) {
            self.playing.take().unwrap().retire();
        }
    }
    /// Call once per control update, including while waiting for residency.
    pub fn update(&mut self) -> Result<(), AudioError> {
        self.sync();
        if let Some(s) = &mut self.playing {
            s.fill()?;
        }
        if let Some((to, mut s)) = self.waiting.take() {
            if matches!(
                s.state(),
                MusicPrefetchState::Failed | MusicPrefetchState::Cancelled
            ) {
                self.cancel();
                return Ok(());
            }
            if s.state() == MusicPrefetchState::Priming
                && let Err(e) = s.fill()
            {
                self.cancel();
                return Err(e.into());
            }
            let Ok(ready) = self.stream_ready(&s) else {
                self.cancel();
                return Err(AudioError::OutputChanged);
            };
            let Ok((rule, frame)) = self.boundary(to) else {
                self.cancel();
                return Ok(());
            };
            // A new device rate or a missed deadline invalidates the old frame.
            // Always derive the next boundary from the current transport.
            if ready {
                self.arm(rule, frame, Some(s));
            } else {
                self.publish(to, frame);
                self.waiting = Some((to, s));
            }
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn taken_stream_survives_cancel_or_rearm_until_render_ack() {
    use std::sync::Barrier;
    for replace in [false, true] {
        for claim_first in [false, true] {
            let mixer = AudioMixer::mock().unwrap();
            let score = MusicScore {
                tempo: Default::default(),
                initial_state: 0,
                segments: vec![],
                transitions: vec![MusicRule {
                    from: None,
                    to: 1,
                    quantize: MusicQuantization::Immediate,
                    fade_frames: 0,
                    stinger: None,
                }],
                default_transition: None,
                stingers: vec![],
            };
            let mut d = MusicDirector::new(super::tests::test_deck(), score, 48000).unwrap();
            d.output = Some(mixer.output_identity());
            let mut rx = d
                .deck
                .readers
                .as_mut()
                .unwrap()
                .get_mut()
                .unwrap()
                .streams
                .take()
                .unwrap();
            let prime = || {
                let stream =
                    crate::AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
                let n = stream.frame_count();
                let mut p = MusicPrefetch::from_stream(stream);
                p.prime(&mixer, 0..n).unwrap();
                p
            };
            d.request_stream(1, prime()).unwrap();
            let order = d.deck.order;
            let live = d.live.clone();
            let barrier = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let stem = rx.take_matching(|s| s.order == order).unwrap();
                    if claim_first {
                        assert!(live.claim(order));
                    }
                    barrier.wait();
                    barrier.wait();
                    if claim_first {
                        live.applied.store(order, Ordering::Release);
                    } else {
                        assert!(!live.claim(order));
                    }
                    barrier.wait();
                    barrier.wait();
                    rx.retire(stem);
                });
                barrier.wait();
                if replace {
                    d.request_stream(1, prime()).unwrap();
                } else {
                    d.cancel();
                }
                assert!(d.incoming.iter().any(|(id, _)| *id == order));
                barrier.wait();
                barrier.wait();
                d.update().unwrap();
                assert_eq!(d.playing_stream().is_some(), claim_first);
                barrier.wait();
            });
            d.update().unwrap();
            assert!(d.playing_stream().is_none());
            assert_eq!(d.incoming.len(), usize::from(replace));
        }
    }
}
