use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use nara_app::RuntimeCloseProgress;

// An expired request never starts a fresh pulse after a slow startup or frame gap.
const PENDING_PULSE_LIFETIME: Duration = Duration::from_millis(500);
const ENGINE_IDLE_GRACE: Duration = Duration::from_millis(250);

#[derive(Clone, Default)]
pub(super) struct Completion(Arc<AtomicU8>);

impl Completion {
    pub(super) fn finish(&self, succeeded: bool) {
        self.0
            .store(if succeeded { 1 } else { 2 }, Ordering::Release);
    }

    fn result(&self) -> Option<bool> {
        match self.0.load(Ordering::Acquire) {
            0 => None,
            status => Some(status == 1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MotorPulse {
    pub(super) intensity: f32,
    pub(super) duration: Duration,
}

pub(super) enum Request {
    Maintain,
    Play(MotorPulse),
    Stop,
}

pub(super) trait HapticOutput {
    fn start(&mut self, completion: &Completion) -> Result<(), String>;
    fn take_invalidation(&mut self) -> bool;
    fn play(&mut self, pulse: MotorPulse) -> Result<(), String>;
    fn release_player(&mut self);
    fn stop(&mut self, completion: &Completion) -> Result<(), String>;
}

enum Phase {
    Stopped,
    Starting(Completion),
    Running { idle_at: Instant },
    Stopping(Completion),
    StopFailed,
}

pub(super) struct Playback<O> {
    output: O,
    phase: Phase,
    pending: Option<(MotorPulse, Instant)>,
}

impl<O: HapticOutput> Playback<O> {
    pub(super) fn new(output: O) -> Self {
        Self {
            output,
            phase: Phase::Stopped,
            pending: None,
        }
    }

    pub(super) fn advance(&mut self, request: Request, now: Instant) -> Result<(), String> {
        self.settle(now)?;
        match request {
            Request::Play(pulse) => self.pending = Some((pulse, now + PENDING_PULSE_LIFETIME)),
            Request::Stop => self.pending = None,
            Request::Maintain => {}
        }
        if self.pending.is_some_and(|(_, expires)| now >= expires) {
            self.pending = None;
        }

        match self.phase {
            Phase::Stopped if self.pending.is_some() => self.begin_start()?,
            Phase::Running { idle_at } => {
                if let Some((pulse, _)) = self.pending.take() {
                    if let Err(error) = self.output.play(pulse) {
                        self.begin_stop()?;
                        return Err(error);
                    }
                    self.phase = Phase::Running {
                        idle_at: now + pulse.duration + ENGINE_IDLE_GRACE,
                    };
                } else if matches!(request, Request::Stop) || now >= idle_at {
                    self.begin_stop()?;
                }
            }
            // A fresh request can retry a failed stop before attempting another start.
            Phase::StopFailed if self.pending.is_some() => self.begin_stop()?,
            _ => {}
        }
        Ok(())
    }

    fn settle(&mut self, now: Instant) -> Result<(), String> {
        match &self.phase {
            Phase::Starting(completion) => match completion.result() {
                Some(true) => self.phase = Phase::Running { idle_at: now },
                Some(false) => {
                    // Previously running engines reach Starting only after an explicit stop
                    // or an external stop/reset. A failed start created no playable output.
                    self.pending = None;
                    self.phase = Phase::Stopped;
                    return Err("CoreHaptics start failed".into());
                }
                None => {}
            },
            Phase::Stopping(completion) => {
                let Some(succeeded) = completion.result() else {
                    return Ok(());
                };
                if !succeeded && !self.output.take_invalidation() {
                    self.pending = None;
                    self.phase = Phase::StopFailed;
                    return Err("CoreHaptics stop failed".into());
                }
                self.output.release_player();
                self.phase = Phase::Stopped;
            }
            _ => {}
        }
        if matches!(self.phase, Phase::Running { .. } | Phase::StopFailed)
            && self.output.take_invalidation()
        {
            self.output.release_player();
            self.phase = Phase::Stopped;
        }
        Ok(())
    }

    fn begin_start(&mut self) -> Result<(), String> {
        let completion = Completion::default();
        if let Err(error) = self.output.start(&completion) {
            self.pending = None;
            self.begin_stop()?;
            return Err(error);
        }
        self.phase = Phase::Starting(completion);
        Ok(())
    }

    fn begin_stop(&mut self) -> Result<(), String> {
        let completion = Completion::default();
        self.phase = Phase::StopFailed;
        self.output.stop(&completion)?;
        self.phase = Phase::Stopping(completion);
        Ok(())
    }

    pub(super) fn stop_progress(&self) -> RuntimeCloseProgress {
        match self.phase {
            Phase::Stopped => RuntimeCloseProgress::Complete,
            Phase::StopFailed => STOP_FAILED,
            _ => RuntimeCloseProgress::Pending,
        }
    }
}

const STOP_FAILED: RuntimeCloseProgress = RuntimeCloseProgress::CompleteWithError {
    code: "gamepad.haptics.stop-failed",
};

pub(in crate::native_gamepad::apple) fn merge_stop_progress(
    first: RuntimeCloseProgress,
    second: RuntimeCloseProgress,
) -> RuntimeCloseProgress {
    match (first, second) {
        (RuntimeCloseProgress::Pending, _) | (_, RuntimeCloseProgress::Pending) => {
            RuntimeCloseProgress::Pending
        }
        (RuntimeCloseProgress::Complete, _) => second,
        _ => first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRONG: MotorPulse = MotorPulse {
        intensity: 1.0,
        duration: Duration::from_millis(120),
    };
    const WEAK: MotorPulse = MotorPulse {
        intensity: 0.3,
        ..STRONG
    };

    #[derive(Default)]
    struct SimulatedOutput {
        started: Option<Completion>,
        stopped: Option<Completion>,
        pulses: Vec<MotorPulse>,
        invalidated: bool,
        fail_play: bool,
    }

    impl HapticOutput for SimulatedOutput {
        fn start(&mut self, completion: &Completion) -> Result<(), String> {
            assert!(self.started.is_none(), "duplicate start");
            self.invalidated = false;
            self.started = Some(completion.clone());
            Ok(())
        }

        fn take_invalidation(&mut self) -> bool {
            std::mem::take(&mut self.invalidated)
        }

        fn play(&mut self, pulse: MotorPulse) -> Result<(), String> {
            if self.fail_play {
                return Err("simulated cancellation error".into());
            }
            self.pulses.push(pulse);
            Ok(())
        }

        fn release_player(&mut self) {}

        fn stop(&mut self, completion: &Completion) -> Result<(), String> {
            assert!(self.started.is_none(), "stop overtook an unfinished start");
            assert!(self.stopped.is_none(), "duplicate stop");
            self.stopped = Some(completion.clone());
            Ok(())
        }
    }

    #[test]
    fn async_start_plays_only_the_latest_request_and_restarts_after_reset() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.advance(Request::Play(WEAK), now).unwrap();
        assert!(playback.output.pulses.is_empty());
        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        assert_eq!(playback.output.pulses, [WEAK]);

        playback.output.invalidated = true;
        playback.advance(Request::Play(STRONG), now).unwrap();
        assert_eq!(playback.output.pulses, [WEAK]);
        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        assert_eq!(playback.output.pulses, [WEAK, STRONG]);
    }

    #[test]
    fn stop_during_start_discards_the_pulse_and_waits_for_native_stop() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Pending);
        assert!(playback.output.stopped.is_none());

        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        assert!(playback.output.pulses.is_empty());
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Pending);

        playback.output.stopped.take().unwrap().finish(true);
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Complete);
    }

    #[test]
    fn expired_start_request_cannot_play_when_completion_arrives() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.output.started.take().unwrap().finish(true);
        playback
            .advance(Request::Maintain, now + PENDING_PULSE_LIFETIME)
            .unwrap();
        assert!(playback.output.pulses.is_empty());
        assert!(playback.output.stopped.is_some());
    }

    #[test]
    fn failed_start_waits_for_a_fresh_request_before_retrying() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.output.started.take().unwrap().finish(false);
        assert!(playback.advance(Request::Maintain, now).is_err());
        playback.advance(Request::Maintain, now).unwrap();
        assert!(playback.output.started.is_none());
        assert!(playback.output.pulses.is_empty());

        playback.advance(Request::Play(WEAK), now).unwrap();
        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        assert_eq!(playback.output.pulses, [WEAK]);
    }

    #[test]
    fn failed_player_cancellation_waits_for_engine_stop_and_reports_stop_error() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        playback.output.fail_play = true;
        assert!(playback.advance(Request::Play(WEAK), now).is_err());
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Pending);

        playback.output.stopped.take().unwrap().finish(false);
        assert!(playback.advance(Request::Stop, now).is_err());
        assert!(matches!(
            playback.stop_progress(),
            RuntimeCloseProgress::CompleteWithError { .. }
        ));
    }

    #[test]
    fn invalidation_during_failed_stop_completes_close() {
        let now = Instant::now();
        let mut playback = Playback::new(SimulatedOutput::default());
        playback.advance(Request::Play(STRONG), now).unwrap();
        playback.output.started.take().unwrap().finish(true);
        playback.advance(Request::Maintain, now).unwrap();
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Pending);

        playback.output.invalidated = true;
        playback.output.stopped.take().unwrap().finish(false);
        playback.advance(Request::Stop, now).unwrap();
        assert_eq!(playback.stop_progress(), RuntimeCloseProgress::Complete);
    }

    #[test]
    fn invalidation_confirming_stop_preserves_only_a_fresh_pulse() {
        let now = Instant::now();
        for (elapsed, restarts) in [(Duration::ZERO, true), (PENDING_PULSE_LIFETIME, false)] {
            let mut playback = Playback::new(SimulatedOutput::default());
            playback.advance(Request::Play(STRONG), now).unwrap();
            playback.output.started.take().unwrap().finish(true);
            playback.advance(Request::Maintain, now).unwrap();
            playback.advance(Request::Stop, now).unwrap();
            playback.advance(Request::Play(WEAK), now).unwrap();

            playback.output.invalidated = true;
            playback.output.stopped.take().unwrap().finish(false);
            playback.advance(Request::Maintain, now + elapsed).unwrap();
            assert_eq!(playback.output.started.is_some(), restarts);
            if let Some(started) = playback.output.started.take() {
                started.finish(true);
                playback.advance(Request::Maintain, now + elapsed).unwrap();
                assert_eq!(playback.output.pulses, [STRONG, WEAK]);
            }
        }
    }

    #[test]
    fn close_waits_for_every_motor_even_if_another_stop_failed() {
        use RuntimeCloseProgress::{Complete, Pending};

        assert_eq!(merge_stop_progress(STOP_FAILED, Pending), Pending);
        assert_eq!(merge_stop_progress(Pending, STOP_FAILED), Pending);
        assert_eq!(merge_stop_progress(Complete, STOP_FAILED), STOP_FAILED);
    }
}
