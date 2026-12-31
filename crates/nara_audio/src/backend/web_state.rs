pub(super) const CHUNK_FRAMES: usize = 1_024;
pub(super) const CHANNELS: usize = 2;
pub(super) const CHUNK_SAMPLES: usize = CHUNK_FRAMES * CHANNELS;
// Three 4096-frame render quantums, allowing a quantum plus a round trip of headroom.
pub(super) const PCM_CHUNKS: usize = 12;

const STALL_MS: f64 = 1_500.0;
const MAX_OBSERVATION_GAP_MS: f64 = 1_000.0;
const COMMAND_TIMEOUT_MS: f64 = 3_000.0;
const CLOSE_TIMEOUT_MS: f64 = 3_000.0;
const WORKLET_TIMEOUT_MS: f64 = 10_000.0;
const REBUILD_INTERVAL_MS: f64 = 5_000.0;
const HEALTHY_MS: f64 = 3_000.0;
const MAX_REBUILDS: u8 = 3;

pub(super) use crate::AudioEpoch;

pub(super) use crate::AudioContextState as ContextState;

#[derive(Clone, Copy, Default)]
pub(super) struct WorkletReport {
    pub sequence: u64,
    pub offset: usize,
    pub underrun_frames: u64,
    pub underrun_count: u64,
    pub buffered_frames: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextOp {
    Suspend,
    Resume,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Command {
    pub(super) epoch: AudioEpoch,
    pub(super) op: ContextOp,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GestureAction {
    Open(AudioEpoch),
    Command(Command),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PendingTimeout {
    WorkletLoad,
    ContextClose,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Opening,
    Attached,
    Closing { epoch: AudioEpoch, retry: bool },
    AwaitingGesture,
    Closed,
}

enum Playback {
    Idle,
    GestureResume {
        since: Option<f64>,
        after_probe: bool,
    },
    ProbeSuspend(Option<f64>),
    ResumeOnForeground,
    ProbeResume(Option<f64>),
    VerifyProgress {
        after_probe: bool,
    },
}

pub(super) struct AudioLifecycle {
    epoch: AudioEpoch,
    phase: Phase,
    phase_since: Option<f64>,
    context: ContextState,
    ready: bool,
    started: bool,
    playback: Playback,
    probe: Option<Probe>,
    healthy_since: Option<f64>,
    last_rebuild: Option<f64>,
    rebuilds: u8,
}

struct Probe {
    since: f64,
    observed_at: f64,
    consumed_frames: u64,
}

impl AudioLifecycle {
    pub(super) fn new() -> Self {
        Self {
            epoch: crate::FIRST_EPOCH,
            phase: Phase::Opening,
            phase_since: None,
            context: ContextState::Suspended,
            ready: false,
            started: false,
            playback: Playback::Idle,
            probe: None,
            healthy_since: None,
            last_rebuild: None,
            rebuilds: 0,
        }
    }

    pub(super) fn epoch(&self) -> AudioEpoch {
        self.epoch
    }

    pub(super) fn accepts(&self, epoch: AudioEpoch) -> bool {
        self.epoch == epoch && self.phase == Phase::Attached
    }

    pub(super) fn attach(&mut self, epoch: AudioEpoch, context: ContextState) -> bool {
        if self.epoch != epoch || self.phase != Phase::Opening {
            return false;
        }
        self.phase = Phase::Attached;
        self.phase_since = None;
        self.context = context;
        self.ready = false;
        self.started = context == ContextState::Running;
        true
    }

    pub(super) fn context_changed(
        &mut self,
        epoch: AudioEpoch,
        context: ContextState,
        now: f64,
        consumed_frames: u64,
    ) {
        if !self.accepts(epoch) || self.context == context {
            return;
        }
        self.context = context;
        self.started |= context == ContextState::Running;
        if context == ContextState::Running
            && matches!(
                self.playback,
                Playback::Idle | Playback::GestureResume { .. } | Playback::VerifyProgress { .. }
            )
        {
            self.reset_progress_baseline(now, consumed_frames);
        }
    }

    pub(super) fn ready(&mut self, epoch: AudioEpoch, now: f64, consumed_frames: u64) -> bool {
        if !self.accepts(epoch) {
            return false;
        }
        self.ready = true;
        self.phase_since = None;
        if matches!(self.playback, Playback::VerifyProgress { .. }) {
            self.reset_progress_baseline(now, consumed_frames);
        }
        true
    }

    pub(super) fn gesture(
        &mut self,
        activated: bool,
        now: f64,
        consumed_frames: u64,
        in_flight: bool,
    ) -> Option<GestureAction> {
        if !activated {
            return None;
        }
        if self.phase == Phase::AwaitingGesture {
            self.epoch = crate::next_epoch(self.epoch)?;
            self.phase = Phase::Opening;
            return Some(GestureAction::Open(self.epoch));
        }
        if self.phase != Phase::Attached {
            return None;
        }
        let after_probe = match self.playback {
            Playback::Idle => false,
            Playback::ResumeOnForeground => {
                return Some(GestureAction::Command(self.resume_probe(now)));
            }
            Playback::VerifyProgress { after_probe } if self.context != ContextState::Running => {
                after_probe
            }
            _ => return None,
        };
        let command = match self.context {
            ContextState::Running if self.ready => {
                let (_, stalled) = self.sample_progress(now, consumed_frames, in_flight);
                if !stalled {
                    return None;
                }
                self.suspend_for_probe(now)
            }
            ContextState::Suspended | ContextState::Interrupted => {
                if self.ready && self.started {
                    let (_, stalled) = self.sample_progress(now, consumed_frames, in_flight);
                    if stalled {
                        return Some(GestureAction::Command(if after_probe {
                            self.retire(now)
                        } else {
                            self.suspend_for_probe(now)
                        }));
                    }
                }
                self.playback = Playback::GestureResume {
                    since: Some(now),
                    after_probe,
                };
                self.command(ContextOp::Resume)
            }
            _ => return None,
        };
        Some(GestureAction::Command(command))
    }

    pub(super) fn can_pump(&self) -> bool {
        self.phase == Phase::Attached
            && self.ready
            && self.context == ContextState::Running
            && matches!(
                self.playback,
                Playback::Idle | Playback::VerifyProgress { .. }
            )
    }

    /// Foreground deadlines cover module initialization and the barrier between contexts.
    /// A terminal shutdown keeps an outstanding close fenced but needs no further watchdog.
    pub(super) fn pending_timeout(
        &mut self,
        epoch: AudioEpoch,
        visible: bool,
        now: f64,
    ) -> Option<PendingTimeout> {
        if self.epoch != epoch {
            return None;
        }
        let (timeout, duration) = match self.phase {
            Phase::Attached if !self.ready => (PendingTimeout::WorkletLoad, WORKLET_TIMEOUT_MS),
            Phase::Closing { retry: true, .. } => (PendingTimeout::ContextClose, CLOSE_TIMEOUT_MS),
            _ => return None,
        };
        if !visible {
            self.phase_since = None;
            return None;
        }
        (now - *self.phase_since.get_or_insert(now) >= duration).then_some(timeout)
    }

    pub(super) fn observe(
        &mut self,
        epoch: AudioEpoch,
        visible: bool,
        now: f64,
        consumed_frames: u64,
        in_flight: bool,
    ) -> Option<Command> {
        if !self.accepts(epoch) {
            return None;
        }
        if !visible {
            self.reset_probe();
        } else if self.ready
            && self.started
            && matches!(self.playback, Playback::GestureResume { .. })
        {
            self.sample_progress(now, consumed_frames, in_flight);
        }
        match &mut self.playback {
            Playback::GestureResume { since, .. }
            | Playback::ProbeSuspend(since)
            | Playback::ProbeResume(since) => {
                if !visible {
                    *since = None;
                } else if now - *since.get_or_insert(now) >= COMMAND_TIMEOUT_MS {
                    // Closing invalidates the outstanding operation, even if its promise never settles.
                    return Some(self.retire(now));
                }
                return None;
            }
            _ if !visible => return None,
            Playback::ResumeOnForeground => return Some(self.resume_probe(now)),
            _ if !self.ready || !self.started || self.context == ContextState::Closed => {
                return None;
            }
            _ => {}
        }
        let (advanced, stalled) = self.sample_progress(now, consumed_frames, in_flight);
        if let Playback::VerifyProgress { after_probe } = self.playback {
            if advanced {
                self.playback = Playback::Idle;
            } else if stalled {
                return Some(if after_probe {
                    self.retire(now)
                } else {
                    self.suspend_for_probe(now)
                });
            }
        } else if (self.context != ContextState::Running || stalled)
            && self.can_retry()
            && self
                .last_rebuild
                .is_none_or(|last| now - last >= REBUILD_INTERVAL_MS)
        {
            return Some(self.suspend_for_probe(now));
        }
        None
    }

    fn reset_probe(&mut self) {
        self.probe = None;
        self.healthy_since = None;
    }

    fn reset_progress_baseline(&mut self, now: f64, consumed_frames: u64) {
        self.reset_probe();
        self.probe = Some(Probe {
            since: now,
            observed_at: now,
            consumed_frames,
        });
    }

    fn sample_progress(&mut self, now: f64, consumed_frames: u64, in_flight: bool) -> (bool, bool) {
        let probe = self.probe.get_or_insert(Probe {
            since: now,
            observed_at: now,
            consumed_frames,
        });
        let timely = now - probe.observed_at <= MAX_OBSERVATION_GAP_MS;
        let running = self.context == ContextState::Running;
        // Safari can advance currentTime while the worklet consumes no PCM.
        let advanced = timely && running && consumed_frames > probe.consumed_frames;
        if !timely || advanced || (running && !in_flight) {
            probe.since = now;
        }
        probe.observed_at = now;
        probe.consumed_frames = consumed_frames;
        let stalled = now - probe.since >= STALL_MS;
        if advanced {
            if now - *self.healthy_since.get_or_insert(now) >= HEALTHY_MS {
                self.rebuilds = 0;
            }
        } else {
            self.healthy_since = None;
        }
        (advanced, stalled)
    }

    pub(super) fn playback_finished(
        &mut self,
        command: Command,
        succeeded: bool,
        visible: bool,
        now: f64,
        consumed_frames: u64,
    ) -> Option<Command> {
        if !self.accepts(command.epoch) {
            return None;
        }
        match (command.op, &self.playback) {
            (ContextOp::Resume, Playback::GestureResume { after_probe, .. }) => {
                if succeeded {
                    self.started = true;
                    self.playback = Playback::VerifyProgress {
                        after_probe: *after_probe,
                    };
                    if self.probe.is_none() {
                        self.reset_progress_baseline(now, consumed_frames);
                    }
                } else {
                    self.playback = Playback::Idle;
                }
            }
            (ContextOp::Suspend, Playback::ProbeSuspend(_)) if succeeded => {
                self.playback = Playback::ResumeOnForeground;
                if visible {
                    return Some(self.resume_probe(now));
                }
            }
            (ContextOp::Resume, Playback::ProbeResume(_)) if succeeded => {
                self.playback = Playback::VerifyProgress { after_probe: true };
                self.reset_progress_baseline(now, consumed_frames);
            }
            (ContextOp::Suspend, Playback::ProbeSuspend(_))
            | (ContextOp::Resume, Playback::ProbeResume(_)) => return Some(self.retire(now)),
            _ => {}
        }
        None
    }

    pub(super) fn failed(&mut self, epoch: AudioEpoch, now: f64) -> Option<Command> {
        self.accepts(epoch).then(|| self.retire(now))
    }

    pub(super) fn can_retry(&self) -> bool {
        self.rebuilds < MAX_REBUILDS
    }

    pub(super) fn shutdown(&mut self) -> Option<Command> {
        match &mut self.phase {
            Phase::Attached => return Some(self.begin_close(false)),
            Phase::Closing { retry, .. } => *retry = false,
            _ => self.phase = Phase::Closed,
        }
        None
    }

    pub(super) fn close_finished(&mut self, epoch: AudioEpoch, succeeded: bool) -> bool {
        let Phase::Closing {
            epoch: pending,
            retry,
        } = self.phase
        else {
            return false;
        };
        if pending != epoch {
            return false;
        }
        // A failed close may still hold browser audio resources.
        self.phase = if succeeded && retry {
            Phase::AwaitingGesture
        } else {
            Phase::Closed
        };
        self.phase_since = None;
        true
    }

    fn suspend_for_probe(&mut self, now: f64) -> Command {
        self.reset_probe();
        self.playback = Playback::ProbeSuspend(Some(now));
        self.command(ContextOp::Suspend)
    }

    fn resume_probe(&mut self, now: f64) -> Command {
        self.playback = Playback::ProbeResume(Some(now));
        self.command(ContextOp::Resume)
    }

    fn retire(&mut self, now: f64) -> Command {
        self.last_rebuild = Some(now);
        self.rebuilds = self.rebuilds.saturating_add(1);
        self.begin_close(true)
    }

    fn begin_close(&mut self, retry: bool) -> Command {
        self.phase = Phase::Closing {
            epoch: self.epoch,
            retry,
        };
        self.phase_since = None;
        self.playback = Playback::Idle;
        self.reset_probe();
        self.command(ContextOp::Close)
    }

    fn command(&self, op: ContextOp) -> Command {
        Command {
            epoch: self.epoch,
            op,
        }
    }
}

/// Source PCM rendered ahead of the device. A new epoch starts at the last reported frame.
/// If delivery stalls, at most one fixed backlog can replay (12,288 source frames).
pub(super) struct PcmCredits {
    target_chunks: usize,
    report: Option<WorkletReport>,
    chunks: Box<[[f32; CHUNK_SAMPLES]; PCM_CHUNKS]>,
    produced: u64,
    sent: u64,
    consumed: u64,
    offset: usize,
}

impl PcmCredits {
    pub(super) fn new() -> Self {
        Self {
            target_chunks: PCM_CHUNKS,
            report: None,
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
        self.report = None;
    }

    pub(super) fn set_target(&mut self, frames: usize) -> usize {
        self.target_chunks = frames.div_ceil(CHUNK_FRAMES).clamp(4, PCM_CHUNKS);
        self.target_chunks * CHUNK_FRAMES
    }

    pub(super) fn observe_report(
        &mut self,
        lifecycle: &AudioLifecycle,
        epoch: AudioEpoch,
        report: WorkletReport,
    ) {
        // A drained ring reports the next sequence with zero offset, even before
        // its first PCM credit. Such reports must never acknowledge a chunk.
        let previous = self.report.unwrap_or_default();
        // The replacement starts empty at offset zero even if playback resumes
        // partway through a chunk. Accept that diagnostic once without seeking.
        let first_empty =
            self.report.is_none() && report.offset == 0 && report.buffered_frames == 0;
        if !lifecycle.accepts(epoch)
            || report.sequence != self.consumed
            || (report.offset < self.offset && !first_empty)
            || report.offset >= CHUNK_FRAMES
            || (report.sequence == self.sent && report.offset != 0)
            || report.buffered_frames > PCM_CHUNKS * CHUNK_FRAMES
            || report.underrun_frames < previous.underrun_frames
            || report.underrun_count < previous.underrun_count
            || report.underrun_count > report.underrun_frames
        {
            return;
        }
        if !first_empty {
            self.progress(report.sequence, report.offset);
        }
        self.report = Some(report);
    }

    pub(super) fn snapshot(
        &self,
        mut snapshot: crate::AudioBackendDiagnostics,
        context: ContextState,
        active: bool,
        latency_seconds: f64,
    ) -> crate::AudioBackendDiagnostics {
        snapshot.context_state = Some(context);
        snapshot.worklet_active = active;
        snapshot.underruns_measured =
            active && context == ContextState::Running && self.report.is_some();
        snapshot.target_buffer_frames = self.target_chunks * CHUNK_FRAMES;
        if active {
            let report = self.report.unwrap_or_default();
            snapshot.underrun_count = report.underrun_count;
            snapshot.underrun_frames = report.underrun_frames;
            snapshot.buffered_frames = report.buffered_frames;
            snapshot.estimated_output_latency_ms = Some(
                1000.0
                    * (latency_seconds
                        + snapshot.buffered_frames as f64 / f64::from(snapshot.sample_rate)),
            );
        }
        snapshot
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
        if sequence - self.consumed >= self.target_chunks as u64 {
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
