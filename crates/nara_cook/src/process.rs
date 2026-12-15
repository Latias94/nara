//! Bounded output and native process containment for project tools and Play.

#[cfg(unix)]
#[path = "process/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "process/windows.rs"]
mod native;
mod output;

use std::{
    ffi::{OsStr, OsString},
    fs::TryLockError,
    io,
    path::Path,
    process::ExitStatus,
    thread,
    time::{Duration, Instant},
};

use output::LinePipe;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERMINATE_GRACE: Duration = Duration::from_millis(750);
const KILL_TIMEOUT: Duration = Duration::from_secs(3);
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Creates a private directory for intermediate tool inputs or staged exports.
#[cfg(feature = "private-tempdir")]
pub fn private_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        builder.permissions(Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

/// Waits for a file lock while honoring the caller's operation deadline or cancellation.
pub fn wait_for_lock(
    mut try_lock: impl FnMut() -> Result<(), TryLockError>,
    mut stop: impl FnMut() -> bool,
) -> io::Result<bool> {
    while !stop() {
        match try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => thread::sleep(POLL_INTERVAL),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(false)
}

/// The caller's decision to trust the project, its Cargo configuration, and build dependencies.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTrust {
    #[default]
    Untrusted,
    Trusted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// One output line, decoded as UTF-8 with replacement for invalid bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub stream: OutputStream,
    pub text: String,
}

pub fn capture_stdout(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    limit: usize,
    stop: impl FnMut() -> bool,
    mut emit_stderr: impl FnMut(OutputLine),
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut run = SupervisedProcess::spawn(directory, executable, arguments)?;
    let mut bytes = Vec::new();
    let status = run.wait_with(stop, |run| {
        let stdout = run.stdout.drain_raw(run.exit, |chunk| {
            if chunk.len() > limit - bytes.len() {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            bytes.extend_from_slice(chunk);
            Ok(())
        });
        let stderr = run.stderr.drain(run.exit, &mut emit_stderr);
        stdout.and(stderr)
    })?;
    Ok((status, bytes))
}

pub fn capture_stdout_with_timeout(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    limit: usize,
    timeout: Duration,
    mut stop: impl FnMut() -> bool,
    emit_stderr: impl FnMut(OutputLine),
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let start = Instant::now();
    let mut expired = false;
    let result = capture_stdout(
        directory,
        executable,
        arguments,
        limit,
        || {
            if stop() {
                return true;
            }
            expired |= start.elapsed() >= timeout;
            expired
        },
        emit_stderr,
    );
    if expired {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "helper exceeded its time limit",
        ))
    } else {
        result
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolWaitError {
    #[error("helper was cancelled")]
    Cancelled,
    #[error("helper exceeded its time limit")]
    TimedOut,
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn run_tool_with_env(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    timeout: Duration,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(OutputLine),
) -> Result<ExitStatus, ToolWaitError> {
    if stop() {
        return Err(ToolWaitError::Cancelled);
    }
    if timeout.is_zero() {
        return Err(ToolWaitError::TimedOut);
    }
    let started = Instant::now();
    let mut interruption = None;
    let result =
        SupervisedProcess::spawn_with_stdin(directory, executable, arguments, environment, |_| {
            Ok(())
        })?
        .wait(
            || {
                if interruption.is_none() {
                    if stop() {
                        interruption = Some(ToolWaitError::Cancelled);
                    } else if started.elapsed() >= timeout {
                        interruption = Some(ToolWaitError::TimedOut);
                    }
                }
                interruption.is_some()
            },
            &mut emit,
        );
    interruption.map_or_else(|| result.map_err(ToolWaitError::Io), Err)
}

pub fn run_tool(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    stop: impl FnMut() -> bool,
    mut emit: impl FnMut(OutputLine),
) -> io::Result<ExitStatus> {
    SupervisedProcess::spawn(directory, executable, arguments)?.wait(stop, &mut emit)
}

/// Owns a native child and its process group or job.
pub struct SupervisedProcess {
    child: Option<native::Process>,
    stdout: LinePipe,
    stderr: LinePipe,
    shutdown: Option<Shutdown>,
    exit: Option<(ExitStatus, Instant)>,
}

#[derive(Clone, Copy)]
enum Shutdown {
    Terminating(Instant),
    Killing(Instant),
}

impl SupervisedProcess {
    pub fn spawn(directory: &Path, executable: &Path, arguments: &[OsString]) -> io::Result<Self> {
        Self::spawn_with_stdin(directory, executable, arguments, &[], |_| Ok(()))
    }

    /// Launches a contained child and writes its bootstrap input before closing stdin.
    pub fn spawn_with_stdin(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        environment: &[(&str, &OsStr)],
        write_stdin: impl FnOnce(io::PipeWriter) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (stdin, stdin_writer) = io::pipe()?;
        let (stdout, stdout_writer) = LinePipe::new(OutputStream::Stdout)?;
        let (stderr, stderr_writer) = LinePipe::new(OutputStream::Stderr)?;
        let child = native::spawn(
            &nara_core::vfs::strip_verbatim_prefix(directory),
            &nara_core::vfs::strip_verbatim_prefix(executable),
            arguments,
            environment,
            stdin,
            stdout_writer,
            stderr_writer,
        )?;
        let run = Self {
            child: Some(child),
            stdout,
            stderr,
            shutdown: None,
            exit: None,
        };
        write_stdin(stdin_writer)?;
        Ok(run)
    }

    pub fn poll(&mut self, emit: &mut impl FnMut(OutputLine)) -> io::Result<Option<ExitStatus>> {
        let lifecycle = self.advance(false);
        let output = self.drain(emit);
        lifecycle.and(output)?;
        Ok(self.finished())
    }

    /// Reports whether the process leader has exited while output may still be draining.
    pub fn leader_exited(&mut self) -> io::Result<bool> {
        self.child
            .as_mut()
            .map_or(Ok(true), native::Process::leader_exited)
    }

    pub fn wait(
        &mut self,
        stop: impl FnMut() -> bool,
        emit: &mut impl FnMut(OutputLine),
    ) -> io::Result<ExitStatus> {
        self.wait_with(stop, |run| run.drain(emit))
    }

    fn wait_with(
        &mut self,
        mut stop: impl FnMut() -> bool,
        mut drain: impl FnMut(&mut Self) -> io::Result<()>,
    ) -> io::Result<ExitStatus> {
        let mut output_error = None;
        loop {
            let lifecycle = self.advance(stop() || output_error.is_some());
            if let Err(error) = drain(self) {
                output_error.get_or_insert(error);
            }
            lifecycle?;
            if let Some(status) = self.finished() {
                return output_error.map_or(Ok(status), Err);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn advance(&mut self, stop: bool) -> io::Result<()> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let leader_exited = child.leader_exited()?;
        let now = Instant::now();
        if leader_exited {
            match child.reap_if_idle() {
                Ok(Some(status)) => {
                    self.child = None;
                    self.exit = Some((status, now));
                    return Ok(());
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.terminate(true);
                    return Err(error);
                }
            }
        }

        match self.shutdown {
            None if stop || leader_exited => {
                child.terminate(false)?;
                self.shutdown = Some(Shutdown::Terminating(now + TERMINATE_GRACE));
            }
            Some(Shutdown::Terminating(until)) if now >= until => {
                child.terminate(true)?;
                self.shutdown = Some(Shutdown::Killing(now + KILL_TIMEOUT));
            }
            Some(Shutdown::Killing(until)) if now >= until => {
                child.terminate(true)?;
                self.shutdown = Some(Shutdown::Killing(now + KILL_TIMEOUT));
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the process tree did not exit after termination",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn drain(&mut self, emit: &mut impl FnMut(OutputLine)) -> io::Result<()> {
        let stdout = self.stdout.drain(self.exit, emit);
        let stderr = self.stderr.drain(self.exit, emit);
        stdout.and(stderr)
    }

    fn finished(&self) -> Option<ExitStatus> {
        if self.stdout.is_closed() && self.stderr.is_closed() {
            self.exit.map(|(status, _)| status)
        } else {
            None
        }
    }
}

/// Write the request independently of both nonblocking readers. In particular, a tool
/// may fill stderr before consuming even the first byte of a large request.
#[cfg(feature = "delivery")]
pub(crate) fn exchange_tool_frame(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    input: &[u8],
    caps: [usize; 2],
    timeout: Duration,
    mut stop: impl FnMut() -> bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), ToolWaitError> {
    use std::io::Write;
    if stop() {
        return Err(ToolWaitError::Cancelled);
    }
    let started = Instant::now();
    thread::scope(|scope| {
        let mut writer = None;
        let mut process = SupervisedProcess::spawn_with_stdin(
            directory,
            executable,
            arguments,
            &[],
            |mut pipe| {
                writer = Some(
                    thread::Builder::new().spawn_scoped(scope, move || pipe.write_all(input))?,
                );
                Ok(())
            },
        )?;
        let mut interruption = None;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let append = |output: &mut Vec<u8>, cap: usize, chunk: &[u8]| {
            if chunk.len() > cap - output.len() {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            output.extend_from_slice(chunk);
            Ok(())
        };
        let result = process.wait_with(
            || {
                if interruption.is_none() {
                    if stop() {
                        interruption = Some(ToolWaitError::Cancelled);
                    } else if started.elapsed() >= timeout {
                        interruption = Some(ToolWaitError::TimedOut);
                    }
                }
                interruption.is_some()
            },
            |run| {
                let out = run
                    .stdout
                    .drain_raw(run.exit, |chunk| append(&mut stdout, caps[0], chunk));
                let err = run
                    .stderr
                    .drain_raw(run.exit, |chunk| append(&mut stderr, caps[1], chunk));
                out.and(err)
            },
        );
        // Release all child handles before joining a possibly blocked writer, also on I/O failure.
        drop(process);
        let written = writer
            .expect("spawn invoked stdin callback")
            .join()
            .map_err(|_| io::Error::other("tool stdin writer failed"))?;
        if let Some(error) = interruption {
            return Err(error);
        }
        let status = result?;
        if status.success() {
            written?;
        }
        Ok((status, stdout, stderr))
    })
}
