use super::{POLL_INTERVAL, native};
use std::{
    io::{self, Write},
    time::Duration,
};

/// Pump stdin alongside both output streams. A blocked reader, even one surviving
/// the process group, cannot keep a writer thread alive past the kill deadline.
pub(super) struct RequestPipe<'a> {
    writer: Option<io::PipeWriter>,
    pending: &'a [u8],
}

impl<'a> RequestPipe<'a> {
    pub(super) fn new(writer: io::PipeWriter, input: &'a [u8]) -> io::Result<Self> {
        native::set_nonblocking(&writer)?;
        Ok(Self {
            writer: (!input.is_empty()).then_some(writer),
            pending: input,
        })
    }

    /// Try one bounded write per poll, then give output and cancellation a turn.
    pub(super) fn pump(&mut self, stopping: bool) -> io::Result<Duration> {
        if stopping {
            self.writer = None;
        }
        let Some(writer) = &mut self.writer else {
            return Ok(POLL_INTERVAL);
        };
        // Windows NOWAIT pipes may report zero when a whole write won't fit.
        let chunk = &self.pending[..self.pending.len().min(4096)];
        let retry = Duration::from_millis(1);
        match writer.write(chunk) {
            Ok(0) => Ok(retry),
            Ok(n) => {
                self.pending = &self.pending[n..];
                if self.pending.is_empty() {
                    self.writer = None;
                }
                Ok(Duration::ZERO)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(retry),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(Duration::ZERO),
            // An early exit may have more useful diagnostics. Reject a short
            // write in finish() if the child claims to have succeeded.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                self.writer = None;
                Ok(POLL_INTERVAL)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn finish(self) -> io::Result<()> {
        if !self.pending.is_empty() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

#[test]
fn full_stdin_pipe_yields_and_resumes_without_losing_bytes() {
    use std::{io::Read, thread, time::Instant};
    let (mut reader, writer) = io::pipe().unwrap();
    let input = (0..4 << 20).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    let mut request = RequestPipe::new(writer, &input).unwrap();
    while request.pump(false).unwrap().is_zero() {}
    assert!(!request.pending.is_empty() && request.pending.len() < input.len());
    assert!(request.writer.is_some());
    let received = thread::spawn(move || {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while request.writer.is_some() {
        assert!(Instant::now() < deadline);
        if !request.pump(false).unwrap().is_zero() {
            thread::yield_now();
        }
    }
    request.finish().unwrap();
    assert_eq!(received.join().unwrap(), input);
}
