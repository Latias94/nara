// Activity and native window events can arrive in either order.
use super::ControlFlow;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

/// A readiness check before sleeping and a subsequent Wake must see the same event.
pub(crate) struct PeekableReceiver<T> {
    recv: mpsc::Receiver<T>,
    first: Option<T>,
}

impl<T> PeekableReceiver<T> {
    pub(crate) fn from_recv(recv: mpsc::Receiver<T>) -> Self {
        Self { recv, first: None }
    }

    pub(crate) fn has_incoming(&mut self) -> bool {
        // The event loop retains its own sender for the lifetime of the receiver.
        if self.first.is_none() {
            self.first = self.recv.try_recv().ok();
        }
        self.first.is_some()
    }

    pub(crate) fn try_recv(&mut self) -> Result<T, mpsc::TryRecvError> {
        self.first.take().map_or_else(|| self.recv.try_recv(), Ok)
    }
}

#[derive(Clone)]
pub(crate) struct ActivityFocus(Arc<AtomicBool>);

impl Default for ActivityFocus {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

impl ActivityFocus {
    pub(crate) fn set(&self, focused: bool) {
        self.0.store(focused, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub(crate) struct Lifecycle {
    running: bool,
    has_window: bool,
    destroyed: bool,
    initialized: bool,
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PumpStart {
    Init,
    Continue,
    Exited,
}

impl Lifecycle {
    pub(crate) fn begin_pump(&mut self) -> PumpStart {
        if self.destroyed {
            PumpStart::Exited
        } else if std::mem::replace(&mut self.initialized, true) {
            PumpStart::Continue
        } else {
            PumpStart::Init
        }
    }

    pub(crate) fn end_run(&mut self) {
        self.initialized = false;
    }

    pub(crate) fn transition(&mut self, change: Change) -> Action {
        if self.destroyed {
            return Action::None;
        }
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
                self.destroyed = true;
                self.running = false;
                return Action::Exit { suspend: std::mem::take(&mut self.has_window) };
            },
        }
        Action::None
    }

    pub(crate) fn destroyed(&self) -> bool {
        self.destroyed
    }

    pub(crate) fn has_work(&self, redraw: bool, user_events: bool) -> bool {
        !self.destroyed && (user_events || (redraw && self.drives_frames()))
    }

    pub(crate) fn drives_frames(&self) -> bool {
        self.running && self.has_window
    }

    pub(crate) fn timeout(
        &self,
        pump: Option<Duration>,
        flow: ControlFlow,
        start: Instant,
        redraw: bool,
        user_events: bool,
    ) -> Option<Duration> {
        if self.has_work(redraw, user_events) {
            return Some(Duration::ZERO);
        }
        // Preserve the caller's pump bound while frame scheduling is disabled.
        if !self.drives_frames() {
            return pump;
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
    fn user_events_wake_inactive_activities_without_driving_frames() {
        let mut state = Lifecycle::default();
        let (sender, receiver) = mpsc::channel();
        let mut queue = PeekableReceiver::from_recv(receiver);
        for change in [Resume, Pause, InitWindow, Stop] {
            state.transition(change);
            assert!(!state.drives_frames());
            assert!(!state.has_work(true, queue.has_incoming()));
            sender.send(42).unwrap();
            assert_eq!(
                state.timeout(None, ControlFlow::Wait, Instant::now(), true, queue.has_incoming()),
                Some(Duration::ZERO)
            );
            assert!(state.has_work(false, queue.has_incoming()));
            assert_eq!(queue.try_recv(), Ok(42));
            assert!(!state.has_work(true, queue.has_incoming()));
        }
    }

    #[test]
    fn only_an_application_exit_allows_another_init() {
        let mut state = Lifecycle::default();
        assert_eq!(state.begin_pump(), PumpStart::Init);
        assert_eq!(state.begin_pump(), PumpStart::Continue);
        state.end_run();
        assert_eq!(state.begin_pump(), PumpStart::Init);
        assert_eq!(state.transition(Destroy), Action::Exit { suspend: false });
        state.end_run();
        assert_eq!(state.begin_pump(), PumpStart::Exited);
        assert_eq!(state.begin_pump(), PumpStart::Exited);
    }

    #[test]
    fn destruction_is_terminal_and_does_not_affect_the_next_activity() {
        let first = ActivityFocus::default();
        let window = first.clone();
        first.set(false);
        assert!(!window.get());
        assert!(ActivityFocus::default().get());
        let mut state = Lifecycle::default();
        assert_eq!(state.transition(Destroy), Action::Exit { suspend: false });
        for change in [Destroy, InitWindow, Resume] {
            assert!(state.destroyed());
            assert_eq!(state.transition(change), Action::None);
            assert!(!state.has_work(true, true));
            assert!(!state.drives_frames());
        }
    }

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
                assert_eq!(state.timeout(None, flow, now, false, false), None);
                assert_eq!(state.timeout(bound, flow, now, true, false), bound);
            }
            state.transition(Resume);
            assert!(state.drives_frames());
            assert_eq!(
                state.timeout(None, ControlFlow::Poll, now, false, false),
                Some(Duration::ZERO)
            );
            assert_eq!(
                state.timeout(bound, ControlFlow::Wait, now, true, false),
                Some(Duration::ZERO)
            );
        }
    }
}
