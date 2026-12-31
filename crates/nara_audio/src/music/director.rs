use super::*;
use crate::{
    AudioMusicSnapshot,
    handoff::{AudioSender, handoff},
};
use prefetch::StreamStem;
const COMMITTING: u64 = u64::MAX;
const NONE: u32 = u32::MAX;
pub(crate) struct LiveMusic {
    #[cfg(test)]
    pub(super) after_claim: std::sync::OnceLock<std::sync::Barrier>,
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
            .compare_exchange(order, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub(super) fn committed(&self, order: u64) {
        self.applied.store(order, Ordering::Release);
        self.armed.store(0, Ordering::Release);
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
    waiting: Option<(u32, Option<MusicPrefetch>)>,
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
            #[cfg(test)]
            after_claim: Default::default(),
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
    /// Cancel only uncommitted stream work. A renderer that claimed a stem
    /// retains its producer until the normal applied/retired acknowledgement.
    pub(crate) fn discard_prefetch(&mut self) {
        self.sync();
        if matches!(self.waiting, Some((_, Some(_)))) {
            self.cancel();
            return;
        }
        let armed = self.live.armed.load(Ordering::Acquire);
        if self.incoming.iter().any(|(order, _)| *order == armed) {
            self.cancel();
            self.sync();
        }
    }
    pub fn cancel(&mut self) {
        self.sync();
        self.waiting = None;
        let _ = self
            .live
            .armed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |id| {
                (id != COMMITTING).then_some(0)
            });
        self.sender.discard_pending();
        self.live.pending.store(NONE, Ordering::Release);
        self.deck.cues = Cues::default();
        self.deck.transitions.write(self.deck.cues);
    }
    /// During a render commit the returned frame is provisional. The next
    /// update selects the rule against the newly published state and origin.
    pub fn request(&mut self, to: u32) -> Result<u64, MusicError> {
        self.schedule(to, None)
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
        self.schedule(to, Some(prefetch))
    }
    fn schedule(&mut self, to: u32, stream: Option<MusicPrefetch>) -> Result<u64, MusicError> {
        if to as usize >= self.deck.states.len() {
            return Err(MusicError::UnknownState);
        }
        let ready = match &stream {
            Some(s) => self.stream_ready(s)?,
            None => true,
        };
        // Only control can arm. If the renderer wins the race during rule
        // selection, discard that calculation and observe the commit again.
        loop {
            let order = self.live.armed.load(Ordering::Acquire);
            if order == COMMITTING {
                let frame = self.rendered_frame();
                self.waiting = Some((to, stream));
                self.publish(to, frame);
                return Ok(frame);
            }
            let boundary = self.boundary(to);
            let next = if boundary.is_ok() { 0 } else { order };
            if self
                .live
                .armed
                .compare_exchange(order, next, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let (rule, frame) = boundary?;
            if ready {
                self.arm(rule, frame, stream);
            } else {
                self.cancel();
                self.waiting = Some((to, stream));
                self.publish(to, frame);
            }
            return Ok(frame);
        }
    }
    pub fn waiting_mut(&mut self) -> Option<&mut MusicPrefetch> {
        self.waiting.as_mut()?.1.as_mut()
    }
    /// Reclaim a failed source for an explicit prime or replacement.
    pub fn take_failed_stream(&mut self) -> Option<MusicPrefetch> {
        self.sync();
        self.playing
            .take_if(|s| s.state() == MusicPrefetchState::Failed)
            .map(MusicPrefetch::restart)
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
        if self.playing.as_mut().is_some_and(|s| {
            s.order() != applied || (s.state() != MusicPrefetchState::Failed && s.abandoned())
        }) {
            self.playing.take().unwrap().retire();
        }
    }
    /// Call once per control update, including while waiting for residency.
    pub fn update(&mut self) -> Result<(), AudioError> {
        self.sync();
        // A failed active stream must not starve its replacement.
        let active = self.playing.as_mut().map(MusicPrefetch::fill).transpose();
        if let Some((to, mut stream)) = self.waiting.take() {
            if let Some(s) = &mut stream {
                if matches!(
                    s.state(),
                    MusicPrefetchState::Failed | MusicPrefetchState::Cancelled
                ) {
                    self.cancel();
                    return active.map(|_| ()).map_err(Into::into);
                }
                if s.state() == MusicPrefetchState::Priming
                    && let Err(e) = s.fill()
                {
                    self.cancel();
                    return Err(e.into());
                }
            }
            if let Err(error) = self.schedule(to, stream) {
                self.cancel();
                return Err(match error {
                    MusicError::StalePrefetch => AudioError::OutputChanged,
                    other => AudioError::Music(other),
                });
            }
        }
        active?;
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
                        live.committed(order);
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

#[cfg(all(test, not(target_family = "wasm")))]
mod regressions {
    use super::*;
    use kira::{Frame, sound::Sound};
    fn setup() -> (MusicDirector, Assets<AudioClip>) {
        let deck = super::super::tests::test_deck();
        let mut clips = Assets::default();
        for stem in deck.stems() {
            clips.insert(stem.clip, super::super::tests::clip(&[Frame::ZERO; 8]));
        }
        let score = MusicScore {
            tempo: Default::default(),
            initial_state: 0,
            segments: vec![],
            transitions: [1, 2]
                .map(|to| MusicRule {
                    from: Some(0),
                    to,
                    quantize: MusicQuantization::Immediate,
                    fade_frames: 0,
                    stinger: None,
                })
                .into(),
            default_transition: None,
            stingers: vec![],
        };
        (MusicDirector::new(deck, score, 48000).unwrap(), clips)
    }
    #[test]
    fn rule_selection_waits_for_state_publication_after_real_claim() {
        let (mut d, clips) = setup();
        let live = d.live.clone();
        let gate = live.after_claim.get_or_init(|| std::sync::Barrier::new(2));
        let readers = d.deck.readers.take().unwrap().into_inner().unwrap();
        let mut sound = MusicSound::new(&d.deck, readers, &clips, Default::default());
        d.request(1).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| sound.on_start_processing());
            gate.wait();
            let second = d.request(2);
            let before = d.snapshot().state_id;
            gate.wait();
            assert!(second.is_ok());
            assert_eq!(before, Some(0));
        });
        assert!(matches!(
            d.update(),
            Err(AudioError::Music(MusicError::NoTransition))
        ));
        sound.on_start_processing();
        assert_eq!(d.snapshot().state_id, Some(1));
        assert_eq!(d.snapshot().pending_id, None);
        assert_eq!(d.deck.order, 1);
    }
    #[test]
    fn active_decode_failure_survives_retirement_until_explicit_recovery() {
        let (mut d, clips) = setup();
        let mut m = AudioMixer::mock().unwrap();
        d.start(&mut m, &clips).unwrap();
        let stream =
            crate::AudioStream::from_bytes(crate::stream::test_ogg::corrupt_middle_page()).unwrap();
        let n = stream.frame_count();
        let mut p = MusicPrefetch::from_stream_with_profile(
            stream,
            crate::AudioRuntimeProfile {
                music_prime_frames: 128,
                music_fill_frames: 1024,
                ..Default::default()
            },
        );
        p.prime(&m, 0..n).unwrap();
        d.request_stream(1, p).unwrap();
        m.advance_mock(std::time::Duration::from_millis(10));
        assert!((0..16).any(|_| d.update().is_err()));
        for _ in 0..3 {
            m.advance_mock(std::time::Duration::from_millis(10));
            assert!(
                d.update()
                    .unwrap_err()
                    .to_string()
                    .contains("gap in Ogg audio")
            );
            assert_eq!(
                d.playing_stream().unwrap().state(),
                MusicPrefetchState::Failed
            );
        }
        let mut retry = d.take_failed_stream().unwrap();
        retry.prime(&m, 0..4096).unwrap();
        assert_eq!(retry.state(), MusicPrefetchState::Ready);
        d.update().unwrap();
    }
}
