pub(super) const CHUNK_FRAMES: usize = 1_024;
pub(super) const CHANNELS: usize = 2;
pub(super) const CHUNK_SAMPLES: usize = CHUNK_FRAMES * CHANNELS;
// Three 4096-frame render quantums, allowing a quantum plus a round trip of headroom.
pub(super) const PCM_CHUNKS: usize = 12;

const STALL_MS: f64 = 1_500.0;
const MAX_OBSERVATION_GAP_MS: f64 = 1_000.0;
const REBUILD_INTERVAL_MS: f64 = 5_000.0;
const HEALTHY_MS: f64 = 3_000.0;
const MAX_REBUILDS: u8 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AudioEpoch(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioState {
    Suspended,
    StartingWorklet,
    Running,
    Interrupted,
    Rebuilding,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ContextState {
    #[default]
    Suspended,
    Running,
    Interrupted,
    Closed,
}

pub(super) struct AudioLifecycle {
    epoch: AudioEpoch,
    state: AudioState,
    context: ContextState,
    attached: bool,
    ready: bool,
    wait_for_gesture: bool,
    probe: Option<Probe>,
    healthy_since: Option<f64>,
    last_rebuild: Option<f64>,
    rebuilds: u8,
}

struct Probe {
    since: f64,
    observed_at: f64,
    context_time: f64,
    consumed_frames: u64,
}

impl AudioLifecycle {
    pub(super) fn new() -> Self {
        Self {
            epoch: AudioEpoch::default(),
            state: AudioState::Suspended,
            context: ContextState::Suspended,
            attached: false,
            ready: false,
            wait_for_gesture: false,
            probe: None,
            healthy_since: None,
            last_rebuild: None,
            rebuilds: 0,
        }
    }

    pub(super) fn epoch(&self) -> AudioEpoch {
        self.epoch
    }

    pub(super) fn state(&self) -> AudioState {
        self.state
    }

    pub(super) fn accepts(&self, epoch: AudioEpoch) -> bool {
        self.epoch == epoch && self.attached && self.state != AudioState::Closed
    }

    pub(super) fn attach(&mut self, epoch: AudioEpoch, context: ContextState) -> bool {
        if self.epoch != epoch || self.attached || self.state == AudioState::Closed {
            return false;
        }
        self.attached = true;
        self.context_changed(epoch, context);
        self.update_state();
        true
    }

    pub(super) fn context_changed(&mut self, epoch: AudioEpoch, context: ContextState) {
        if !self.accepts(epoch) || self.context == context {
            return;
        }
        self.context = context;
        if context == ContextState::Interrupted {
            self.wait_for_gesture = true;
        }
        self.reset_probe();
        self.update_state();
    }

    pub(super) fn ready(&mut self, epoch: AudioEpoch) -> bool {
        if !self.accepts(epoch) {
            return false;
        }
        self.ready = true;
        self.update_state();
        true
    }

    pub(super) fn gesture(&mut self, epoch: AudioEpoch, trusted: bool) -> bool {
        if !trusted
            || !self.accepts(epoch)
            || (self.context == ContextState::Running && !self.wait_for_gesture)
        {
            return false;
        }
        self.wait_for_gesture = false;
        self.reset_probe();
        self.update_state();
        true
    }

    pub(super) fn reset_probe(&mut self) {
        self.probe = None;
        self.healthy_since = None;
    }

    pub(super) fn observe(
        &mut self,
        epoch: AudioEpoch,
        visible: bool,
        now: f64,
        context_time: f64,
        consumed_frames: u64,
    ) -> Option<AudioEpoch> {
        if !self.accepts(epoch) {
            return None;
        }
        if !visible || self.context != ContextState::Running || !self.ready {
            self.reset_probe();
            return None;
        }
        let probe = self.probe.get_or_insert(Probe {
            since: now,
            observed_at: now,
            context_time,
            consumed_frames,
        });
        let timely = now - probe.observed_at <= MAX_OBSERVATION_GAP_MS;
        let clock_advanced = context_time > probe.context_time;
        let playback_advanced = consumed_frames > probe.consumed_frames;
        if !timely || clock_advanced || playback_advanced {
            probe.since = now;
        }
        probe.observed_at = now;
        probe.context_time = context_time;
        probe.consumed_frames = consumed_frames;
        let stalled = now - probe.since >= STALL_MS;
        if timely && clock_advanced && playback_advanced {
            if self.wait_for_gesture {
                self.wait_for_gesture = false;
                self.update_state();
            }
            if now - *self.healthy_since.get_or_insert(now) >= HEALTHY_MS {
                self.rebuilds = 0;
            }
        } else {
            self.healthy_since = None;
        }
        if self.wait_for_gesture
            || !stalled
            || self.rebuilds >= MAX_REBUILDS
            || self
                .last_rebuild
                .is_some_and(|last| now - last < REBUILD_INTERVAL_MS)
        {
            return None;
        }
        self.last_rebuild = Some(now);
        self.rebuilds += 1;
        Some(self.new_epoch())
    }

    pub(super) fn gesture_rebuild(&mut self, epoch: AudioEpoch, now: f64) -> Option<AudioEpoch> {
        if self.accepts(epoch)
            && self.rebuilds >= MAX_REBUILDS
            && self.probe.as_ref().is_some_and(|probe| {
                now - probe.since >= STALL_MS && now - probe.observed_at <= MAX_OBSERVATION_GAP_MS
            })
        {
            self.last_rebuild = Some(now);
            return Some(self.new_epoch());
        }
        None
    }

    pub(super) fn failed(&mut self, epoch: AudioEpoch) {
        if self.accepts(epoch) {
            self.attached = false;
            self.ready = false;
            self.state = AudioState::Suspended;
            self.reset_probe();
        }
    }

    pub(super) fn retry(&mut self) -> Option<AudioEpoch> {
        if !self.attached && self.state == AudioState::Suspended && self.can_retry() {
            self.rebuilds += 1;
            return Some(self.new_epoch());
        }
        None
    }

    pub(super) fn can_retry(&self) -> bool {
        self.rebuilds < MAX_REBUILDS
    }

    pub(super) fn can_prime(&self) -> bool {
        self.wait_for_gesture && self.ready && self.context == ContextState::Running
    }

    pub(super) fn close(&mut self) {
        self.state = AudioState::Closed;
        self.attached = false;
        self.reset_probe();
    }

    fn new_epoch(&mut self) -> AudioEpoch {
        self.epoch.0 += 1;
        self.state = AudioState::Rebuilding;
        self.context = ContextState::Suspended;
        self.ready = false;
        self.attached = false;
        self.wait_for_gesture = false;
        self.reset_probe();
        self.epoch
    }

    fn update_state(&mut self) {
        self.state = match self.context {
            ContextState::Closed => AudioState::Closed,
            ContextState::Interrupted => AudioState::Interrupted,
            _ if self.wait_for_gesture => AudioState::Interrupted,
            _ if !self.ready => AudioState::StartingWorklet,
            ContextState::Running => AudioState::Running,
            ContextState::Suspended => AudioState::Suspended,
        };
    }
}

/// Source PCM rendered ahead of the device. A new epoch starts at the last reported frame.
/// If delivery stalls, at most one fixed backlog can replay (12,288 source frames).
pub(super) struct PcmCredits {
    chunks: Box<[[f32; CHUNK_SAMPLES]; PCM_CHUNKS]>,
    produced: u64,
    sent: u64,
    consumed: u64,
    offset: usize,
}

impl PcmCredits {
    pub(super) fn new() -> Self {
        Self {
            chunks: vec![[0.0; CHUNK_SAMPLES]; PCM_CHUNKS]
                .into_boxed_slice()
                .try_into()
                .expect("fixed PCM pool size"),
            produced: 0,
            sent: 0,
            consumed: 0,
            offset: 0,
        }
    }

    pub(super) fn consumed(&self) -> u64 {
        self.consumed
    }

    pub(super) fn consumed_frames(&self) -> u64 {
        self.consumed * CHUNK_FRAMES as u64 + self.offset as u64
    }

    pub(super) fn in_flight(&self) -> bool {
        self.sent != self.consumed
    }

    pub(super) fn begin_epoch(&mut self) {
        self.sent = self.consumed;
    }

    pub(super) fn acknowledge(&mut self, sequence: u64) -> bool {
        if sequence != self.consumed || sequence >= self.sent {
            return false;
        }
        self.consumed += 1;
        self.offset = 0;
        true
    }

    pub(super) fn progress(&mut self, sequence: u64, offset: usize) {
        if sequence == self.consumed
            && sequence < self.sent
            && (self.offset..CHUNK_FRAMES).contains(&offset)
        {
            self.offset = offset;
        }
    }

    pub(super) fn next(&mut self, render: impl FnOnce(&mut [f32])) -> Option<(u64, usize, &[f32])> {
        let sequence = self.sent;
        if sequence - self.consumed >= PCM_CHUNKS as u64 {
            return None;
        }
        let chunk = &mut self.chunks[(sequence % PCM_CHUNKS as u64) as usize];
        if sequence == self.produced {
            render(chunk);
            self.produced += 1;
        }
        let offset = if sequence == self.consumed {
            self.offset
        } else {
            0
        };
        Some((sequence, offset, chunk))
    }

    pub(super) fn mark_sent(&mut self) {
        self.sent += 1;
    }
}

#[cfg(test)]
mod tests;
