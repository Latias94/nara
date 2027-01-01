//! Drain both bounded output pipes even when the session client is idle.
use super::{POLL_INTERVAL, SupervisedProcess, rebuild::Generation};
use crate::workflow::join_until;
use std::{
    io,
    process::ExitStatus,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Explicit shutdown allows native terminate, kill and drain deadlines. On Drop
// skip protocol handshakes and use native containment's 500 ms reap grace.
const STOP_BUDGET: Duration = Duration::from_secs(5);
const DROP_BUDGET: Duration = Duration::from_millis(750);

type Worker = JoinHandle<io::Result<ExitStatus>>;

pub(super) struct ProcessPump {
    stop: Option<Sender<()>>,
    worker: Option<Worker>,
}

impl ProcessPump {
    pub(super) fn start(
        process: SupervisedProcess,
        generation: Option<Generation>,
    ) -> io::Result<Self> {
        let (stop, requests) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("nara-session-output".into())
            .spawn(move || {
                // Even on unwind or a missed deadline the executable stays leased
                // until the native process owner has terminated its entire group.
                let _generation = generation;
                let mut process = process;
                loop {
                    if let Some(status) = process.poll(&mut |_| {})? {
                        return Ok(status);
                    }
                    match requests.recv_timeout(POLL_INTERVAL) {
                        Ok(()) => return process.wait(|| true, &mut |_| {}),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    pub(super) fn finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(super) fn stop(mut self) -> io::Result<ExitStatus> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let worker = self.worker.take().ok_or(io::ErrorKind::BrokenPipe)?;
        join_until(worker, Instant::now() + STOP_BUDGET)?
    }
}

impl Drop for ProcessPump {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = join_until(worker, Instant::now() + DROP_BUDGET);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_disconnects_before_waiting_and_bounds_a_stalled_pump() {
        let (stop, requests) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let worker = thread::spawn(move || {
            assert!(requests.recv().is_err());
            let _ = stalled.recv();
            done.send(()).unwrap();
            Err(io::ErrorKind::Interrupted.into())
        });
        let pump = ProcessPump {
            stop: Some(stop),
            worker: Some(worker),
        };
        let (returned, observed) = mpsc::channel();
        let owner = thread::spawn(move || {
            drop(pump);
            returned.send(()).unwrap();
        });
        observed.recv_timeout(Duration::from_secs(3)).unwrap();
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        owner.join().unwrap();
    }

    #[test]
    fn pump_panic_is_an_error_on_stop_and_safe_during_unwind() {
        let pump = || ProcessPump {
            stop: None,
            worker: Some(thread::spawn(|| panic!("output pump failed"))),
        };
        assert_eq!(pump().stop().unwrap_err().kind(), io::ErrorKind::Other);
        let panic = std::panic::catch_unwind(|| {
            let _pump = pump();
            panic!("owner failed");
        });
        assert!(panic.is_err());
    }
}
