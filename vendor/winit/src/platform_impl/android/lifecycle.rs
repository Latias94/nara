//! Activity and native window events can arrive in either order.
use super::{ControlFlow, Duration, Instant};

#[derive(Default)]
pub(crate) struct Lifecycle {
    running: bool,
    has_window: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    InitWindow,
    TerminateWindow,
    Resume,
    Pause,
    Stop,
    Destroy,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    None,
    Resume,
    Suspend,
    Exit { suspend: bool },
}

impl Lifecycle {
    pub(crate) fn transition(&mut self, change: Change) -> Action {
        match change {
            Change::InitWindow => {
                self.has_window = true;
                return Action::Resume;
            },
            Change::TerminateWindow => {
                if std::mem::take(&mut self.has_window) {
                    return Action::Suspend;
                }
            },
            Change::Resume => self.running = true,
            Change::Pause | Change::Stop => self.running = false,
            Change::Destroy => {
                self.running = false;
                return Action::Exit { suspend: std::mem::take(&mut self.has_window) };
            },
        }
        Action::None
    }

    pub(crate) fn drives_frames(&self) -> bool {
        self.running && self.has_window
    }

    pub(crate) fn timeout(
        &self,
        pump: Option<Duration>,
        flow: ControlFlow,
        start: Instant,
        pending: bool,
    ) -> Option<Duration> {
        // Preserve the caller's pump bound while frame scheduling is disabled.
        if !self.drives_frames() {
            return pump;
        }
        if pending {
            return Some(Duration::ZERO);
        }
        match flow {
            ControlFlow::Wait => pump,
            ControlFlow::Poll => Some(Duration::ZERO),
            ControlFlow::WaitUntil(deadline) => {
                let wait = deadline.saturating_duration_since(start);
                Some(pump.map_or(wait, |bound| bound.min(wait)))
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Change::*, *};

    #[test]
    fn destroy_retires_a_live_window_before_exit() {
        let mut state = Lifecycle::default();
        for (change, action, drives) in [
            (InitWindow, Action::Resume, false),
            (Resume, Action::None, true),
            (Pause, Action::None, false),
            (Stop, Action::None, false),
            (Destroy, Action::Exit { suspend: true }, false),
        ] {
            assert_eq!(state.transition(change), action);
            assert_eq!(state.drives_frames(), drives);
        }
    }

    #[test]
    fn window_loss_suspends_once_even_when_destroy_follows() {
        let mut state = Lifecycle::default();
        state.transition(Resume);
        assert!(!state.drives_frames());
        assert_eq!(state.transition(InitWindow), Action::Resume);
        assert!(state.drives_frames());
        assert_eq!(state.transition(TerminateWindow), Action::Suspend);
        assert!(!state.drives_frames());
        assert_eq!(state.transition(TerminateWindow), Action::None);
        assert_eq!(state.transition(Destroy), Action::Exit { suspend: false });
    }

    #[test]
    fn inactive_activities_ignore_poll_deadlines_and_redraws_until_resume() {
        let mut state = Lifecycle::default();
        let now = Instant::now();
        let bound = Some(Duration::from_secs(1));
        state.transition(InitWindow);
        state.transition(Resume);
        for change in [Pause, Stop] {
            state.transition(change);
            assert!(!state.drives_frames());
            for flow in [ControlFlow::Poll, ControlFlow::WaitUntil(now)] {
                assert_eq!(state.timeout(None, flow, now, false), None);
                assert_eq!(state.timeout(bound, flow, now, true), bound);
            }
            state.transition(Resume);
            assert!(state.drives_frames());
            assert_eq!(state.timeout(None, ControlFlow::Poll, now, false), Some(Duration::ZERO));
            assert_eq!(state.timeout(bound, ControlFlow::Wait, now, true), Some(Duration::ZERO));
        }
    }
}
