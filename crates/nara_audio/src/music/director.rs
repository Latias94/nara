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
    pub(super) scheduled: AtomicU64,
}
impl LiveMusic {
    pub(crate) fn snapshot(&self) -> AudioMusicSnapshot {
        let rate = self.rate.load(Ordering::Acquire);
        let t = MusicTransport {
            sample_rate: rate,
            tempo: self.def.tempo,
            origin_frame: 0,
        };
        let beat = t.beat(self.frame.load(Ordering::Acquire));
        let pending = self.pending.load(Ordering::Acquire);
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
    incoming: Option<(u64, MusicPrefetch)>,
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
            incoming: None,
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
        self.incoming = None;
        self.sender.discard_pending();
        self.live.armed.store(0, Ordering::Release);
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
        Ok(self.sender.has_space())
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
        self.live.scheduled.store(frame, Ordering::Release);
        self.live.pending.store(to, Ordering::Release);
    }
    fn arm(&mut self, r: MusicRule, frame: u64, stream: Option<MusicPrefetch>) {
        self.sync();
        self.waiting = None;
        self.sender.discard_pending();
        self.deck.order += 1;
        let order = self.deck.order;
        self.live.armed.store(order, Ordering::Release);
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
        self.incoming = stream.map(|mut s| {
            self.sender.publish(s.arm(order));
            (order, s)
        });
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
        self.sender.reap();
        let applied = self.live.applied.load(Ordering::Acquire);
        if self.incoming.as_ref().is_some_and(|(id, _)| *id <= applied) {
            let (id, mut s) = self.incoming.take().unwrap();
            if id == applied {
                s.playing();
                self.playing = Some(s);
            }
        }
        if self.playing.as_ref().is_some_and(|s| s.abandoned()) {
            self.playing.take().unwrap().retire();
        }
    }
    /// Call once per control update, including while waiting for residency.
    pub fn update(&mut self) -> Result<(), AudioError> {
        self.sync();
        if let Some(s) = &mut self.playing {
            s.fill()?;
        }
        if let Some((to, s)) = self.waiting.take() {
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
