//! Bounded output and native process containment for project tools and Play.

mod input;
#[cfg(unix)]
#[path = "process/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "process/windows.rs"]
mod native;
mod output;
#[cfg(any(unix, test))]
mod reaper;

use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::ExitStatus,
    thread,
    time::{Duration, Instant},
};

use input::RequestPipe;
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
        stdout.and(stderr).map(|()| POLL_INTERVAL)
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
    if stop() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if timeout.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let start = Instant::now();
    let mut interruption = None;
    let result = capture_stdout(
        directory,
        executable,
        arguments,
        limit,
        || {
            if stop() {
                interruption = Some(io::Error::from(io::ErrorKind::Interrupted));
            } else if start.elapsed() >= timeout {
                interruption = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "helper exceeded its time limit",
                ));
            }
            interruption.is_some()
        },
        emit_stderr,
    );
    interruption.map_or(result, Err)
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
                if stop() {
                    interruption = Some(ToolWaitError::Cancelled);
                } else if started.elapsed() >= timeout {
                    interruption = Some(ToolWaitError::TimedOut);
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

/// OS-measured resource usage observed for a supervised process tree.
///
/// Fields are `None` when the host platform did not report a measurement (for example,
/// before a Unix child has been reaped, when a worker was cancelled before spawn, or when
/// an OS accounting query failed), distinguishing "unavailable" from a measured zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessResourceUsage {
    pub peak_memory_bytes: Option<u64>,
    pub cpu_time_ms: Option<u64>,
}

impl ProcessResourceUsage {
    pub(crate) fn merge_max(&mut self, sample: Self) {
        if let Some(mem) = sample.peak_memory_bytes {
            self.peak_memory_bytes = Some(self.peak_memory_bytes.map_or(mem, |prev| prev.max(mem)));
        }
        if let Some(cpu) = sample.cpu_time_ms {
            self.cpu_time_ms = Some(self.cpu_time_ms.map_or(cpu, |prev| prev.max(cpu)));
        }
    }
}

/// Owns a native child and its process group or job.
pub struct SupervisedProcess {
    child: Option<native::Process>,
    stdout: LinePipe,
    stderr: LinePipe,
    shutdown: Option<Shutdown>,
    exit: Option<(ExitStatus, Instant)>,
    resource_usage: ProcessResourceUsage,
}

#[derive(Clone, Copy)]
enum Shutdown {
    Terminating(Instant),
    Killing(Instant),
}

struct ChildPipes {
    stdin: io::PipeReader,
    stdout: io::PipeWriter,
    stderr: io::PipeWriter,
}

impl SupervisedProcess {
    pub fn spawn(directory: &Path, executable: &Path, arguments: &[OsString]) -> io::Result<Self> {
        Self::spawn_with_stdin(directory, executable, arguments, &[], |_| Ok(()))
    }

    /// Launches a contained child and passes its stdin to the callback synchronously.
    /// Keep bootstrap writes small because output polling starts after the callback returns.
    pub fn spawn_with_stdin(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        environment: &[(&str, &OsStr)],
        write_stdin: impl FnOnce(io::PipeWriter) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (run, writer) = Self::spawn_piped(directory, executable, arguments, environment, None)?;
        write_stdin(writer)?;
        Ok(run)
    }

    fn spawn_piped(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        environment: &[(&str, &OsStr)],
        limits: Option<&ProcessLimits>,
    ) -> io::Result<(Self, io::PipeWriter)> {
        let (stdin, stdin_writer) = io::pipe()?;
        let (stdout, stdout_writer) = LinePipe::new(OutputStream::Stdout)?;
        let (stderr, stderr_writer) = LinePipe::new(OutputStream::Stderr)?;
        let child = native::spawn(
            &nara_core::vfs::strip_verbatim_prefix(directory),
            &nara_core::vfs::strip_verbatim_prefix(executable),
            arguments,
            environment,
            ChildPipes {
                stdin,
                stdout: stdout_writer,
                stderr: stderr_writer,
            },
            limits,
        )?;
        let run = Self {
            child: Some(child),
            stdout,
            stderr,
            shutdown: None,
            exit: None,
            resource_usage: ProcessResourceUsage::default(),
        };
        Ok((run, stdin_writer))
    }

    pub fn poll(&mut self, emit: &mut impl FnMut(OutputLine)) -> io::Result<Option<ExitStatus>> {
        let lifecycle = self.advance(false);
        let output = self.drain(emit);
        lifecycle.and(output)?;
        Ok(self.finished())
    }

    /// Poll a persistent protocol without lossy UTF-8 decoding or line truncation.
    /// Both streams use the same per-poll read budget as ordinary output.
    pub fn poll_raw(
        &mut self,
        stdout: impl FnMut(&[u8]) -> io::Result<()>,
        stderr: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<ExitStatus>> {
        self.advance(false)?;
        self.stdout.drain_raw(self.exit, stdout)?;
        self.stderr.drain_raw(self.exit, stderr)?;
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
        self.wait_with(stop, |run| run.drain(emit).map(|()| POLL_INTERVAL))
    }

    fn wait_with(
        &mut self,
        mut stop: impl FnMut() -> bool,
        mut drain: impl FnMut(&mut Self) -> io::Result<Duration>,
    ) -> io::Result<ExitStatus> {
        let mut output_error = None;
        let mut stopping = false;
        loop {
            // Once draining fails, stop polling the caller's deadline. The shutdown
            // state in advance owns the independent termination and kill deadlines.
            stopping = stopping || output_error.is_some() || stop();
            if let Err(error) = self.advance(stopping) {
                return Err(output_error.unwrap_or(error));
            }
            let delay = drain(self).unwrap_or_else(|error| {
                output_error.get_or_insert(error);
                POLL_INTERVAL
            });
            if let Some(status) = self.finished() {
                return output_error.map_or(Ok(status), Err);
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
    }

    /// Returns the peak OS-measured resource usage observed before the child handle closed.
    ///
    /// Fields remain `None` when the host platform has not reported a measurement (for instance,
    /// on Unix prior to reaping the exited leader, or if an OS accounting call fails), so callers
    /// can distinguish unavailable telemetry from a measured zero.
    #[must_use]
    pub const fn resource_usage(&self) -> ProcessResourceUsage {
        self.resource_usage
    }

    fn sample_resource_usage(&mut self) -> io::Result<()> {
        if let Some(child) = self.child.as_ref() {
            self.resource_usage.merge_max(child.resource_usage());
            #[cfg(target_os = "macos")]
            self.resource_usage.merge_max(ProcessResourceUsage {
                peak_memory_bytes: child.sample_live_memory_bytes()?,
                cpu_time_ms: None,
            });
        }
        Ok(())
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
                    // Sample Job Object / wait4 rusage accounting before dropping `self.child`.
                    self.resource_usage.merge_max(child.resource_usage());
                    self.child = None;
                    self.exit = Some((status, now));
                    return Ok(());
                }
                Ok(None) => {}
                Err(error) => {
                    self.resource_usage.merge_max(child.resource_usage());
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

/// Parent-enforced OS containment limits for short-lived isolated workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessLimits {
    pub memory_bytes: Option<u64>,
    pub cpu_time_secs: Option<u64>,
    pub wall_time: Duration,
    pub max_active_processes: Option<u32>,
    pub read_only_fs: bool,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
}

/// Reason an isolated worker was terminated or bounded by the parent supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolatedBreach {
    Memory,
    CpuTime,
    WallTime,
    OutputCap,
    Cancelled,
}

/// Completed isolated worker run with bounded output and OS resource observations.
#[derive(Debug)]
pub struct IsolatedRun {
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub breach: Option<IsolatedBreach>,
    pub peak_memory_bytes: Option<u64>,
    pub cpu_time_ms: Option<u64>,
}

/// Runs a short-lived isolated worker under OS Job Object / `setrlimit` caps and wallclock bounds.
pub fn exchange_isolated(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    input: &[u8],
    limits: &ProcessLimits,
    mut stop: impl FnMut() -> bool,
) -> io::Result<IsolatedRun> {
    let started = Instant::now();
    let breach = if stop() {
        Some(IsolatedBreach::Cancelled)
    } else if limits.wall_time.is_zero() {
        Some(IsolatedBreach::WallTime)
    } else {
        None
    };
    if breach.is_some() {
        return Ok(IsolatedRun {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            breach,
            peak_memory_bytes: None,
            cpu_time_ms: None,
        });
    }
    let (process, writer) = SupervisedProcess::spawn_piped(
        directory,
        executable,
        arguments,
        environment,
        Some(limits),
    )?;
    exchange_worker(
        process,
        RequestPipe::new(writer, input)?,
        started,
        limits,
        &mut stop,
    )
}

fn exchange_worker(
    mut process: SupervisedProcess,
    mut request: RequestPipe<'_>,
    started: Instant,
    limits: &ProcessLimits,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<IsolatedRun> {
    let breach = std::cell::Cell::new(None);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let append = |output: &mut Vec<u8>, cap: usize, chunk: &[u8]| {
        if chunk.len() > cap.saturating_sub(output.len()) {
            if breach.get().is_none() {
                breach.set(Some(IsolatedBreach::OutputCap));
            }
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        output.extend_from_slice(chunk);
        Ok(())
    };
    let wait_result = process.wait_with(
        || {
            if breach.get().is_some() {
                return true;
            }
            if stop() {
                breach.set(Some(IsolatedBreach::Cancelled));
            } else if started.elapsed() >= limits.wall_time {
                breach.set(Some(IsolatedBreach::WallTime));
            }
            breach.get().is_some()
        },
        |run| {
            run.sample_resource_usage()?;
            // Enforce macOS memory caps strictly while the child is still live (using
            // `ri_phys_footprint`, never post-reap `ru_maxrss` which includes clean mappings).
            #[cfg(target_os = "macos")]
            if breach.get().is_none()
                && let Some(cap) = limits.memory_bytes.filter(|&cap| cap > 0)
                && let Some(child) = &mut run.child
                && run
                    .resource_usage
                    .peak_memory_bytes
                    .is_some_and(|bytes| bytes > cap)
            {
                breach.set(Some(IsolatedBreach::Memory));
                // Do not give an over-budget allocator a termination grace period.
                run.shutdown = Some(Shutdown::Killing(Instant::now() + KILL_TIMEOUT));
                child.terminate(true)?;
            }
            let out = run.stdout.drain_raw(run.exit, |chunk| {
                append(&mut stdout, limits.max_stdout_bytes, chunk)
            });
            let err = run.stderr.drain_raw(run.exit, |chunk| {
                append(&mut stderr, limits.max_stderr_bytes, chunk)
            });
            out.and(err)?;
            request.pump(run.shutdown.is_some() || run.exit.is_some())
        },
    );
    let mut breach = breach.get();
    let usage = process.resource_usage();
    let status = match wait_result {
        Ok(status) => Some(status),
        // Preserve `None` status on OutputCap; otherwise keep any observed exit status.
        Err(_) if breach == Some(IsolatedBreach::OutputCap) => None,
        // A late pipe error cannot change why the supervisor stopped the worker.
        Err(_) if breach.is_some() => process.exit.map(|(status, _)| status),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            breach = Some(IsolatedBreach::OutputCap);
            None
        }
        Err(error) => return Err(error),
    };
    if breach.is_none()
        && let Some(status) = status
    {
        if status.success() {
            request.finish()?;
        } else {
            breach = classify_exit_breach(status, limits, usage);
        }
    }
    Ok(IsolatedRun {
        status,
        stdout,
        stderr,
        breach,
        peak_memory_bytes: usage.peak_memory_bytes,
        cpu_time_ms: usage.cpu_time_ms,
    })
}

fn classify_exit_breach(
    status: ExitStatus,
    limits: &ProcessLimits,
    usage: ProcessResourceUsage,
) -> Option<IsolatedBreach> {
    let near_cpu_cap = limits
        .cpu_time_secs
        .filter(|&secs| secs > 0)
        .is_some_and(|secs| {
            usage
                .cpu_time_ms
                .is_some_and(|ms| ms >= secs.saturating_mul(1000).saturating_sub(100))
        });
    let near_memory_cap = limits
        .memory_bytes
        .filter(|&cap| cap > 0)
        .is_some_and(|cap| {
            usage
                .peak_memory_bytes
                .is_some_and(|peak| peak >= cap - cap / 10)
        });
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if status.signal() == Some(libc::SIGXCPU)
            || (status.signal() == Some(libc::SIGKILL) && near_cpu_cap)
        {
            return Some(IsolatedBreach::CpuTime);
        }
        // SIGABRT also covers assertions and panics. Require supporting RSS
        // evidence for aborts, retaining SIGKILL as the hard-limit fallback.
        if (status.signal() == Some(libc::SIGKILL)
            && limits.memory_bytes.is_some_and(|cap| cap > 0))
            || (status.signal() == Some(libc::SIGABRT) && near_memory_cap)
        {
            return Some(IsolatedBreach::Memory);
        }
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_ENOUGH_QUOTA (1816) is Windows Job Object CPU time termination code.
        if status.code() == Some(1816) || near_cpu_cap {
            return Some(IsolatedBreach::CpuTime);
        }
        if near_memory_cap {
            return Some(IsolatedBreach::Memory);
        }
        // STATUS_NO_MEMORY (0xC0000017) or Rust abort on alloc failure.
        if matches!(status.code(), Some(code) if code as u32 == 0xC000_0017) {
            return Some(IsolatedBreach::Memory);
        }
    }
    None
}

/// Use the same bounded duplex exchange as isolated workers, without OS resource caps.
#[cfg(feature = "delivery")]
pub(crate) fn exchange_tool_frame(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    input: &[u8],
    caps: [usize; 2],
    timeout: Duration,
    stop: impl FnMut() -> bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), ToolWaitError> {
    let limits = ProcessLimits {
        memory_bytes: None,
        cpu_time_secs: None,
        wall_time: timeout,
        max_active_processes: None,
        read_only_fs: false,
        max_stdout_bytes: caps[0],
        max_stderr_bytes: caps[1],
    };
    let run = exchange_isolated(directory, executable, arguments, &[], input, &limits, stop)?;
    match run.breach {
        Some(IsolatedBreach::Cancelled) => return Err(ToolWaitError::Cancelled),
        Some(IsolatedBreach::WallTime) => return Err(ToolWaitError::TimedOut),
        Some(IsolatedBreach::OutputCap) => {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
        }
        _ => {}
    }
    let status = run
        .status
        .ok_or_else(|| io::Error::other("tool exited without a status"))?;
    Ok((status, run.stdout, run.stderr))
}

#[cfg(test)]
mod tests;
