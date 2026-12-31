// Subprocess deadlines include pipe drains. A failed assertion must also reap the child.
use std::{
    io::{self, Read},
    process::{Child, Command, Output, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

type Drain = Receiver<io::Result<Vec<u8>>>;

fn drain(mut pipe: impl Read + Send + 'static) -> Drain {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = tx.send(result);
    });
    rx
}

pub(super) struct Process {
    child: Option<Child>,
    stdout: Option<Drain>,
    stderr: Option<Drain>,
}

impl Process {
    pub(super) fn start(command: &mut Command, read_stderr: bool) -> Self {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut process = Self {
            child: Some(child),
            stdout: None,
            stderr: None,
        };
        process.stdout = process.child().stdout.take().map(drain);
        if read_stderr {
            process.stderr = process.child().stderr.take().map(drain);
        }
        process
    }

    pub(super) fn backpressure(command: &mut Command) -> Self {
        Self::start(command, false)
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("child owned until drop")
    }

    fn poll(&mut self, deadline: Instant, stage: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "child {} timed out waiting for {stage}",
            self.child().id()
        );
        thread::park_timeout(remaining.min(Duration::from_millis(5)));
    }

    pub(super) fn finish(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = self.child().try_wait().unwrap() {
                break status;
            }
            self.poll(deadline, "exit");
        };
        // A backpressure test keeps stderr open and unread until the process is gone.
        let stderr = self
            .stderr
            .take()
            .unwrap_or_else(|| drain(self.child().stderr.take().unwrap()));
        let read = |rx: Drain| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("child pipe did not close")
                .unwrap()
        };
        Output {
            status,
            stdout: read(self.stdout.take().unwrap()),
            stderr: read(stderr),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let id = child.id();
        if let Err(error) = child.kill() {
            eprintln!("failed to terminate child {id}: {error}");
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => (),
                Err(error) => {
                    eprintln!("failed to poll child {id}: {error}");
                    break;
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::park_timeout(remaining.min(Duration::from_millis(5)));
        }
        eprintln!("child {id} still unreaped, handing off to background reaper");
        if let Err(error) = thread::Builder::new()
            .name("test-child-reaper".into())
            .spawn(move || {
                if let Err(error) = child.wait() {
                    eprintln!("failed to reap child {id}: {error}");
                }
            })
        {
            eprintln!("failed to start reaper for child {id}: {error}");
        }
    }
}
