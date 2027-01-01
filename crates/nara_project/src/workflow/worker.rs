use nara_cook::process::SupervisedProcess;
use std::{
    io,
    process::ExitStatus,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// Completion covers the task and its owned resources. Native thread teardown
/// (including arbitrary TLS destructors) must never extend a caller deadline.
pub(crate) struct Completion<T>(mpsc::Receiver<T>);

impl<T: Send + 'static> Completion<T> {
    pub(crate) fn spawn(name: &str, task: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let (send, done) = mpsc::sync_channel(1);
        thread::Builder::new().name(name.into()).spawn(move || {
            let _ = send.send(task());
        })?;
        Ok(Self(done))
    }

    pub(crate) fn poll(&self) -> Option<io::Result<T>> {
        match self.0.try_recv() {
            Ok(value) => Some(Ok(value)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(io::Error::other("workflow worker panicked")))
            }
        }
    }

    pub(crate) fn wait_until(&self, deadline: Instant) -> io::Result<T> {
        self.0
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::other("workflow worker panicked")
                }
            })
    }
}

/// Only a successful wait proves the entire group was reaped. Native kill
/// deadlines can expire repeatedly. Keep retrying on the retirement thread.
pub(crate) fn retire_group(process: &mut SupervisedProcess) -> ExitStatus {
    loop {
        match process.wait(|| true, &mut |_| {}) {
            Ok(status) => return status,
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[test]
fn task_completion_does_not_wait_for_tls_destructors() {
    struct Stall(mpsc::Receiver<()>);
    impl Drop for Stall {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }
    thread_local! { static STALL: std::cell::OnceCell<Stall> = const { std::cell::OnceCell::new() }; }
    let (release, wait) = mpsc::channel();
    let done = Completion::spawn("tls", move || {
        STALL.with(|cell| {
            cell.get_or_init(|| Stall(wait));
        });
        42
    })
    .unwrap();
    assert_eq!(
        done.wait_until(Instant::now() + Duration::from_secs(2))
            .unwrap(),
        42
    );
    drop(release);
}
