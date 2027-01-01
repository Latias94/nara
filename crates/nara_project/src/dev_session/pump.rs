//! Drain output even when the client is idle. The worker owns the process
//! and its executable lease through whole-group retirement.
use super::{POLL_INTERVAL, SupervisedProcess};
use crate::workflow::{Completion, retire_group};
use std::{
    io,
    process::ExitStatus,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

pub(super) const STOP_BUDGET: Duration = Duration::from_secs(5);
const DROP_BUDGET: Duration = Duration::from_millis(750);

pub(super) struct ProcessPump {
    stop: Option<Sender<()>>,
    done: Completion<io::Result<ExitStatus>>,
}

impl ProcessPump {
    pub(super) fn start(
        launch: impl FnOnce() -> io::Result<SupervisedProcess>,
        guard: Option<Box<dyn Send>>,
    ) -> io::Result<Self> {
        Self::spawn(
            launch,
            guard,
            |process| process.poll(&mut |_| {}),
            retire_group,
        )
    }

    fn spawn<P: Send + 'static>(
        launch: impl FnOnce() -> io::Result<P>,
        guard: Option<Box<dyn Send>>,
        poll: impl Fn(&mut P) -> io::Result<Option<ExitStatus>> + Send + 'static,
        retire: impl FnOnce(&mut P) -> ExitStatus + Send + 'static,
    ) -> io::Result<Self> {
        // Reserve the pump before launching. Thread creation failure must never
        // send a live process through native Drop without a supervising owner.
        let (start, pending) = mpsc::sync_channel(1);
        let (stop, requests) = mpsc::channel();
        let done = Completion::spawn("nara-session-output", move || {
            let _guard = guard;
            let mut process = pending.recv().map_err(|_| io::ErrorKind::Interrupted)?;
            loop {
                match poll(&mut process) {
                    Ok(Some(status)) => return Ok(status),
                    Err(error) => {
                        retire(&mut process);
                        return Err(error);
                    }
                    Ok(None) => (),
                }
                match requests.recv_timeout(POLL_INTERVAL) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                        return Ok(retire(&mut process));
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                }
            }
        })?;
        let process = launch()?;
        start
            .send(process)
            .map_err(|_| io::Error::other("process pump unavailable"))?;
        Ok(Self {
            stop: Some(stop),
            done,
        })
    }

    pub(super) fn stopping(&self) -> bool {
        self.stop.is_none()
    }

    pub(super) fn poll(&self) -> io::Result<Option<ExitStatus>> {
        self.done.poll().map(|result| result?).transpose()
    }

    pub(super) fn stop(&mut self, budget: Duration) -> io::Result<ExitStatus> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.done.wait_until(Instant::now() + budget)?
    }
}

impl Drop for ProcessPump {
    fn drop(&mut self) {
        drop(self.stop.take());
        let _ = self.done.wait_until(Instant::now() + DROP_BUDGET);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev_session::{DevChannelHost, DevLaunchMode, DevSession, SessionReadiness, rpc};
    use std::sync::Arc;

    #[test]
    fn disconnect_and_stop_timeout_hold_lease_until_reap() {
        for explicit in [false, true] {
            let (release, stalled) = mpsc::channel();
            let (started, waiting) = mpsc::channel();
            let guard = Arc::new(tempfile::tempdir().unwrap());
            let path = guard.path().join(".active");
            let file = std::fs::File::create_new(&path).unwrap();
            file.lock().unwrap();
            let (released, finished) = mpsc::channel::<()>();
            let mut pump = ProcessPump::spawn(
                || Ok(()),
                Some(Box::new((file, guard, released))),
                |_| Ok(None),
                move |_| {
                    started.send(()).unwrap();
                    stalled.recv().unwrap();
                    ExitStatus::default()
                },
            )
            .unwrap();
            if explicit {
                assert_eq!(
                    pump.stop(Duration::ZERO).unwrap_err().kind(),
                    io::ErrorKind::TimedOut
                );
            }
            drop(pump);
            waiting.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                std::fs::File::open(&path).unwrap().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            release.send(()).unwrap();
            assert_eq!(
                finished.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            assert!(!path.exists());
        }
    }

    #[test]
    fn stop_timeout_keeps_retirement_observable() {
        let (release, stalled) = mpsc::channel();
        let pump = ProcessPump::spawn(
            || Ok(()),
            None,
            |_| Ok(None),
            move |_| {
                stalled.recv().unwrap();
                ExitStatus::default()
            },
        )
        .unwrap();
        let mut session = DevSession {
            process: Some(pump),
            exit: None,
            outcome_unknown: false,
            pending_lease: Some(3),
            channel: DevChannelHost::bind().unwrap(),
            readiness: SessionReadiness::starting(DevLaunchMode::Windowed),
            lease_id: Some(2),
            connected: false,
            inbox: rpc::Inbox::default(),
            last_runtime_dropped: 0,
        };
        assert!(session.force_stop(Duration::ZERO).is_err());
        assert!(session.poll_exit().unwrap().is_none());
        assert!(
            matches!(session.stop_with_reap_budget(Duration::ZERO),Err(crate::dev_session::DevSessionError::Io(e)) if e.kind()==io::ErrorKind::TimedOut)
        );
        assert_eq!(session.lease_id, Some(2));
        release.send(()).unwrap();
        session.stop().unwrap();
        assert!(session.poll_exit().unwrap().is_some());
        assert_eq!((session.lease_id, session.pending_lease), (None, None));
    }

    #[test]
    fn pump_panic_is_an_error_on_stop_and_safe_during_unwind() {
        let pump = || ProcessPump {
            stop: None,
            done: Completion::spawn("panic", || panic!("output pump failed")).unwrap(),
        };
        assert_eq!(
            pump().stop(STOP_BUDGET).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        let panic = std::panic::catch_unwind(|| {
            let _pump = pump();
            panic!("owner failed");
        });
        assert!(panic.is_err());
    }
}
