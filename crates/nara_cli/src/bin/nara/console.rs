//! Bounded workflow output. Close ingress before waiting for the final flush.
use super::{BuildEvent, Global, OutputLine};
use nara_cook::{cargo::BuildDiagnostic, process::OutputStream};
use std::{
    cell::Cell,
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod output;

const DRAIN_TIMEOUT: Duration = Duration::from_millis(150);
const CANCEL_GRACE: Duration = Duration::from_millis(50);
const INTERRUPT_POLL: Duration = Duration::from_millis(5);

enum ConsoleEvent {
    Build(BuildEvent),
    Game(OutputLine),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DrainStatus {
    #[default]
    Completed,
    TimedOut,
    Interrupted,
    Failed,
}

pub(super) struct WorkflowConsole<'a> {
    status: &'a Cell<DrainStatus>,
    sender: Option<SyncSender<ConsoleEvent>>,
    omitted: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    done: Receiver<io::Result<()>>,
    writer: Option<JoinHandle<()>>,
}

impl<'a> WorkflowConsole<'a> {
    pub(super) fn start(g: &'a Global) -> io::Result<Self> {
        let quiet = g.quiet;
        Self::start_with(&g.console_drain, move |events, skipped, cancel| {
            drain_events(
                events,
                skipped,
                cancel,
                quiet,
                output::stdout(cancel),
                output::stderr(cancel),
            )
        })
    }

    fn start_with(
        status: &'a Cell<DrainStatus>,
        run: impl FnOnce(Receiver<ConsoleEvent>, &AtomicUsize, &AtomicBool) -> io::Result<()>
        + Send
        + 'static,
    ) -> io::Result<Self> {
        let (sender, events) = mpsc::sync_channel(256);
        let (finished, done) = mpsc::channel();
        let omitted = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let skipped = omitted.clone();
        let stop = cancel.clone();
        let writer = thread::Builder::new()
            .name("nara-console".into())
            .spawn(move || {
                // Publish only after all sinks and the event receiver have been released.
                let result = run(events, &skipped, &stop);
                let _ = finished.send(result);
            })?;
        Ok(Self {
            status,
            sender: Some(sender),
            omitted,
            cancel,
            done,
            writer: Some(writer),
        })
    }

    pub(super) fn build(&self, event: BuildEvent) {
        self.send(ConsoleEvent::Build(event));
    }
    pub(super) fn game(&self, line: OutputLine) {
        self.send(ConsoleEvent::Game(line));
    }
    pub(super) fn stderr(&self, mut line: OutputLine) {
        line.stream = OutputStream::Stderr;
        self.game(line);
    }

    fn send(&self, event: ConsoleEvent) {
        if let Some(sender) = &self.sender
            && sender.try_send(event).is_err()
        {
            self.omitted.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn finish(mut self, interrupted: &AtomicBool) -> DrainStatus {
        self.drain(Some(interrupted));
        self.status.get()
    }

    fn drain(&mut self, interrupted: Option<&AtomicBool>) {
        drop(self.sender.take());
        let Some(writer) = self.writer.take() else {
            return;
        };
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        let status = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if interrupted.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                break DrainStatus::Interrupted;
            }
            if remaining.is_zero() {
                break DrainStatus::TimedOut;
            }
            let wait = if interrupted.is_some() {
                remaining.min(INTERRUPT_POLL)
            } else {
                remaining
            };
            match self.done.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Ok(Ok(())) => break DrainStatus::Completed,
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break DrainStatus::Failed;
                }
            }
        };
        self.status.set(status);
        if matches!(status, DrainStatus::Interrupted | DrainStatus::TimedOut) {
            self.cancel.store(true, Ordering::Release);
            // Retry cancellation across the race between the flag check and OS write.
            let deadline = Instant::now() + CANCEL_GRACE;
            while Instant::now() < deadline {
                #[cfg(windows)]
                output::interrupt(&writer);
                if !matches!(
                    self.done.recv_timeout(INTERRUPT_POLL),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        }
        // The completion channel covers flushing and sink disposal. Never join
        // a blocked write or thread-local destructor on the caller thread.
        drop(writer);
    }
}

impl Drop for WorkflowConsole<'_> {
    fn drop(&mut self) {
        self.drain(None);
    }
}

// A sink failure is sticky. Preserve the first error per stream, count every
// undelivered entry and keep draining the other stream through its final flush.
struct Sink<W> {
    writer: W,
    error: Option<io::Error>,
    omitted: usize,
}

impl<W: Write> Sink<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            error: None,
            omitted: 0,
        }
    }

    fn entry(&mut self, write: impl FnOnce(&mut W) -> io::Result<()>) {
        if self.error.is_none() {
            self.error = write(&mut self.writer).err();
        }
        if self.error.is_some() {
            self.omitted += 1;
        }
    }

    fn finish(self) -> io::Result<()> {
        let mut writer = self.writer;
        match self.error {
            Some(error) => Err(error),
            None => writer.flush(),
        }
    }
}

fn drain_events(
    events: Receiver<ConsoleEvent>,
    skipped: &AtomicUsize,
    cancel: &AtomicBool,
    quiet: bool,
    stdout: impl Write,
    stderr: impl Write,
) -> io::Result<()> {
    let mut out = Sink::new(stdout);
    let mut err = Sink::new(stderr);
    for event in events {
        if cancel.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if quiet {
            continue;
        }
        match event {
            ConsoleEvent::Build(BuildEvent::Diagnostic { diagnostic, .. }) => {
                err.entry(|w| write_diagnostic(w, &diagnostic))
            }
            ConsoleEvent::Game(line) if line.stream == OutputStream::Stdout => {
                out.entry(|w| writeln!(w, "{}", line.text))
            }
            ConsoleEvent::Build(BuildEvent::Output(line)) | ConsoleEvent::Game(line) => {
                err.entry(|w| writeln!(w, "{}", line.text))
            }
        }
    }
    skipped.fetch_add(out.omitted + err.omitted, Ordering::Relaxed);
    let count = skipped.load(Ordering::Relaxed);
    // Diagnostics never migrate to stdout, which can carry machine-readable output.
    if count != 0 && err.error.is_none() {
        err.entry(|w| writeln!(w, "omitted {count} buffered log entries"));
    }
    out.finish().and(err.finish())
}

pub(super) fn write_report(stdout: Vec<u8>, stderr: Vec<u8>) -> io::Result<()> {
    if stdout.is_empty() && stderr.is_empty() {
        return Ok(());
    }
    bounded_write(move |cancel| {
        let write = |stream: &mut dyn Write, bytes: &[u8]| {
            if bytes.is_empty() {
                return Ok(());
            }
            stream.write_all(bytes).and_then(|()| stream.flush())
        };
        let diagnostics = write(&mut output::stderr(cancel), &stderr);
        write(&mut output::stdout(cancel), &stdout).and(diagnostics)
    })
}

// Keep the last report under the same deadline as live logs. A competing Unix
// writer can consume pipe capacity after poll, so cancellation alone is insufficient.
fn bounded_write(
    write: impl FnOnce(&AtomicBool) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let (send, done) = mpsc::sync_channel(1);
    let writer = thread::Builder::new()
        .name("nara-report".into())
        .spawn(move || {
            let _ = send.send(write(&stop));
        })?;
    let result = match done.recv_timeout(DRAIN_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("report writer panicked"))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::Release);
            #[cfg(windows)]
            output::interrupt(&writer);
            Err(io::ErrorKind::TimedOut.into())
        }
    };
    drop(writer);
    result
}

fn write_diagnostic(output: &mut impl io::Write, diagnostic: &BuildDiagnostic) -> io::Result<()> {
    if let Some(rendered) = &diagnostic.rendered {
        return writeln!(output, "{}", rendered.trim_end_matches(['\r', '\n']));
    }
    let structured = diagnostic.diagnostic();
    if let Some(location) = structured.location {
        write!(output, "{}:", location.path.display())?;
        if let Some((line, column)) = location.line_column {
            write!(output, "{line}:{column}:")?;
        }
        write!(output, " ")?;
    }
    write!(output, "{}", diagnostic.level)?;
    if let Some(code) = structured.code {
        write!(output, "[{code}]")?;
    }
    writeln!(output, ": {}", structured.message)?;
    for child in &diagnostic.children {
        write_diagnostic(output, child)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_closes_and_joins_its_writer_during_unwind() {
        let completed = Arc::new(AtomicBool::new(false));
        let result = std::panic::catch_unwind(|| {
            let worker_completed = completed.clone();
            let status = Cell::default();
            let _console = WorkflowConsole::start_with(&status, move |events, _, _| {
                assert!(events.recv().is_err());
                worker_completed.store(true, Ordering::Release);
                Ok(())
            })
            .unwrap();
            panic!("unexpected workflow failure");
        });
        assert!(result.is_err());
        assert!(completed.load(Ordering::Acquire));
    }

    #[test]
    fn writer_failure_and_panic_do_not_claim_a_clean_flush() {
        for panic in [false, true] {
            let status = Cell::default();
            let console = WorkflowConsole::start_with(&status, move |events, _, _| {
                assert!(events.recv().is_err());
                assert!(!panic, "writer failed");
                Err(io::ErrorKind::BrokenPipe.into())
            })
            .unwrap();
            assert_eq!(console.finish(&AtomicBool::default()), DrainStatus::Failed);
            assert_eq!(status.get(), DrainStatus::Failed);
        }
    }

    #[test]
    fn stalled_writer_observes_cancellation_on_timeout_or_interrupt() {
        for interrupted in [false, true] {
            let status = Cell::default();
            let (tx, rx) = mpsc::channel();
            let console = WorkflowConsole::start_with(&status, move |events, _, cancel| {
                assert!(events.recv().is_err());
                while !cancel.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                tx.send(()).unwrap();
                Ok(())
            })
            .unwrap();
            let result = console.finish(&AtomicBool::new(interrupted));
            assert_eq!(
                result,
                if interrupted {
                    DrainStatus::Interrupted
                } else {
                    DrainStatus::TimedOut
                }
            );
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
    }

    #[test]
    fn broken_stdout_still_drains_stderr() {
        struct Broken(usize);
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("broken sink was retried")
            }
        }
        let (tx, rx) = mpsc::channel();
        for stream in [
            OutputStream::Stdout,
            OutputStream::Stderr,
            OutputStream::Stdout,
            OutputStream::Stderr,
        ] {
            tx.send(ConsoleEvent::Game(OutputLine {
                stream,
                text: "message".into(),
            }))
            .unwrap();
        }
        drop(tx);
        let mut out = Broken(0);
        let mut err = Vec::new();
        let skipped = AtomicUsize::default();
        let failure = drain_events(
            rx,
            &skipped,
            &AtomicBool::default(),
            false,
            &mut out,
            &mut err,
        )
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(out.0, 1);
        assert_eq!(skipped.load(Ordering::Relaxed), 2);
        assert_eq!(err, b"message\nmessage\nomitted 2 buffered log entries\n");
    }

    #[test]
    fn bounded_report_propagates_errors_and_detaches_blocked_writes() {
        assert_eq!(
            bounded_write(|_| Err(io::ErrorKind::BrokenPipe.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        let (release, wait) = mpsc::channel::<()>();
        let (observed, cancelled) = mpsc::channel();
        let error = bounded_write(move |cancel| {
            let _ = wait.recv();
            observed.send(cancel.load(Ordering::Acquire)).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(release);
        assert!(cancelled.recv_timeout(Duration::from_secs(2)).unwrap());
    }

    #[test]
    fn fallback_preserves_cargo_levels_positions_and_rendered_children() {
        let diagnostic = serde_json::from_value(serde_json::json!({
            "level": "failure-note",
            "code": { "code": "E0001" },
            "message": "the build failed",
            "rendered": null,
            "spans": [{
                "file_name": "game.rs",
                "line_start": 2,
                "line_end": 2,
                "column_start": 3,
                "column_end": 3,
                "is_primary": true
            }],
            "children": [{
                "level": "help",
                "message": "original help",
                "rendered": "rendered help\r\n",
                "spans": [],
                "children": []
            }]
        }))
        .unwrap();
        let mut output = Vec::new();
        write_diagnostic(&mut output, &diagnostic).unwrap();
        assert_eq!(
            output,
            b"game.rs:2:3: failure-note[E0001]: the build failed\nrendered help\n"
        );
    }
}
