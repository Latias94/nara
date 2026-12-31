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
            resource_usage: ProcessResourceUsage::default(),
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
        self.wait_with(stop, |run| run.drain(emit))
    }

    fn wait_with(
        &mut self,
        mut stop: impl FnMut() -> bool,
        mut drain: impl FnMut(&mut Self) -> io::Result<()>,
    ) -> io::Result<ExitStatus> {
        let mut output_error = None;
        loop {
            // Once draining fails, stop polling the caller's deadline. The shutdown
            // state in advance owns the independent termination and kill deadlines.
            if let Err(error) = self.advance(output_error.is_some() || stop()) {
                return Err(output_error.unwrap_or(error));
            }
            if let Err(error) = drain(self) {
                output_error.get_or_insert(error);
            }
            if let Some(status) = self.finished() {
                return output_error.map_or(Ok(status), Err);
            }
            thread::sleep(POLL_INTERVAL);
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

    fn sample_resource_usage(&mut self) {
        if let Some(child) = self.child.as_ref() {
            self.resource_usage.merge_max(child.resource_usage());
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
    exchange_worker(
        directory,
        executable,
        arguments,
        environment,
        input,
        limits,
        &mut stop,
    )
}

fn exchange_worker(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    input: &[u8],
    limits: &ProcessLimits,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<IsolatedRun> {
    use std::io::Write;
    if stop() {
        return Ok(IsolatedRun {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            breach: Some(IsolatedBreach::Cancelled),
            peak_memory_bytes: None,
            cpu_time_ms: None,
        });
    }
    let started = Instant::now();
    thread::scope(|scope| {
        let (stdin, mut stdin_writer) = io::pipe()?;
        let (stdout_pipe, stdout_writer) = LinePipe::new(OutputStream::Stdout)?;
        let (stderr_pipe, stderr_writer) = LinePipe::new(OutputStream::Stderr)?;
        let child = native::spawn_with_limits(
            &nara_core::vfs::strip_verbatim_prefix(directory),
            &nara_core::vfs::strip_verbatim_prefix(executable),
            arguments,
            environment,
            stdin,
            stdout_writer,
            stderr_writer,
            Some(limits),
        )?;
        let mut process = SupervisedProcess {
            child: Some(child),
            stdout: stdout_pipe,
            stderr: stderr_pipe,
            shutdown: None,
            exit: None,
            resource_usage: ProcessResourceUsage::default(),
        };
        let writer = thread::Builder::new()
            .name("nara-isolated-stdin".into())
            .spawn_scoped(scope, move || stdin_writer.write_all(input))?;
        let mut breach = None;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let append = |output: &mut Vec<u8>, cap: usize, chunk: &[u8]| {
            if chunk.len() > cap.saturating_sub(output.len()) {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            output.extend_from_slice(chunk);
            Ok(())
        };
        let wait_result = process.wait_with(
            || {
                if breach.is_none() {
                    if stop() {
                        breach = Some(IsolatedBreach::Cancelled);
                    } else if started.elapsed() >= limits.wall_time {
                        breach = Some(IsolatedBreach::WallTime);
                    }
                }
                breach.is_some()
            },
            |run| {
                run.sample_resource_usage();
                let out = run.stdout.drain_raw(run.exit, |chunk| {
                    append(&mut stdout, limits.max_stdout_bytes, chunk)
                });
                let err = run.stderr.drain_raw(run.exit, |chunk| {
                    append(&mut stderr, limits.max_stderr_bytes, chunk)
                });
                out.and(err)
            },
        );
        process.sample_resource_usage();
        let usage = process.resource_usage();
        drop(process);
        let written = writer
            .join()
            .map_err(|_| io::Error::other("isolated stdin writer panicked"))?;
        let status = match wait_result {
            Ok(status) => Some(status),
            Err(_) if breach.is_some() => None,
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
                // A worker that exits early can otherwise appear to have accepted a
                // truncated request. Preserve failure and cancellation diagnostics.
                written?;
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
    })
}

fn classify_exit_breach(
    status: ExitStatus,
    limits: &ProcessLimits,
    usage: ProcessResourceUsage,
) -> Option<IsolatedBreach> {
    let near_memory_cap = limits.memory_bytes.is_some_and(|cap| {
        usage
            .peak_memory_bytes
            .is_some_and(|peak| peak >= cap - cap / 10)
    });
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if status.signal() == Some(libc::SIGXCPU) {
            return Some(IsolatedBreach::CpuTime);
        }
        // SIGABRT also covers assertions and panics. Require supporting RSS
        // evidence for aborts, retaining SIGKILL as the hard-limit fallback.
        if (status.signal() == Some(libc::SIGKILL) && limits.memory_bytes.is_some())
            || (status.signal() == Some(libc::SIGABRT) && near_memory_cap)
        {
            return Some(IsolatedBreach::Memory);
        }
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_ENOUGH_QUOTA (1816) is Windows Job Object CPU time termination code.
        if status.code() == Some(1816)
            || limits.cpu_time_secs.is_some_and(|secs| {
                usage.cpu_time_ms.is_some_and(|cpu_time_ms| {
                    cpu_time_ms >= secs.saturating_mul(1000).saturating_sub(100)
                })
            })
        {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn test_limits() -> ProcessLimits {
        ProcessLimits {
            memory_bytes: Some(512 << 20),
            cpu_time_secs: None,
            wall_time: Duration::from_millis(500),
            max_active_processes: None,
            read_only_fs: false,
            max_stdout_bytes: 1,
            max_stderr_bytes: 1024,
        }
    }

    #[cfg(unix)]
    #[test]
    fn abort_requires_memory_pressure() {
        use std::os::unix::process::ExitStatusExt;
        let limits = test_limits();
        let classify = |peak_memory_bytes| {
            classify_exit_breach(
                ExitStatus::from_raw(libc::SIGABRT),
                &limits,
                ProcessResourceUsage {
                    peak_memory_bytes,
                    cpu_time_ms: None,
                },
            )
        };
        assert_eq!(classify(None), None);
        assert_eq!(classify(Some(4 << 20)), None);
        assert_eq!(classify(Some(500 << 20)), Some(IsolatedBreach::Memory));
    }

    #[cfg(unix)]
    #[test]
    fn output_cap_survives_wall_deadline_during_termination_grace() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new("/bin/sh");
        let args = [
            "-c".into(),
            "trap '' TERM; printf overflow; exec sleep 5".into(),
        ];
        let limits = test_limits();
        let run = exchange_isolated(dir.path(), exe, &args, &[], b"", &limits, || false).unwrap();
        assert_eq!(run.breach, Some(IsolatedBreach::OutputCap));

        #[cfg(feature = "delivery")]
        {
            let result = exchange_tool_frame(
                dir.path(),
                exe,
                &args,
                b"",
                [1, 1024],
                limits.wall_time,
                || false,
            );
            assert!(
                matches!(result, Err(ToolWaitError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge)
            );
        }
    }

    #[test]
    fn process_resource_usage_distinguishes_unavailable_from_measured_zero() {
        let mut usage = ProcessResourceUsage::default();
        assert_eq!(usage.peak_memory_bytes, None);
        assert_eq!(usage.cpu_time_ms, None);

        // Merging an unavailable sample keeps fields as `None`.
        usage.merge_max(ProcessResourceUsage::default());
        assert_eq!(usage.peak_memory_bytes, None);
        assert_eq!(usage.cpu_time_ms, None);

        // Merging a measured zero transitions from `None` to `Some(0)` and retains peaks.
        usage.merge_max(ProcessResourceUsage {
            peak_memory_bytes: Some(4096),
            cpu_time_ms: Some(0),
        });
        assert_eq!(usage.peak_memory_bytes, Some(4096));
        assert_eq!(usage.cpu_time_ms, Some(0));

        usage.merge_max(ProcessResourceUsage {
            peak_memory_bytes: Some(2048),
            cpu_time_ms: Some(15),
        });
        assert_eq!(usage.peak_memory_bytes, Some(4096));
        assert_eq!(usage.cpu_time_ms, Some(15));
    }

    #[test]
    fn supervised_process_samples_resource_usage_before_dropping_reaped_child() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        // Produce minimal stdout so the child exits immediately without blocking on a full pipe.
        let args = vec![
            OsString::from("--list"),
            OsString::from("--exact"),
            OsString::from("__nonexistent_nara_process_probe__"),
        ];

        let mut process = SupervisedProcess::spawn(dir.path(), &exe, &args).unwrap();
        // Wait for the child to exit before calling `wait()` so `advance()` reaps and drops
        // `self.child` on its very first poll before any caller drain callback runs.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !process.leader_exited().unwrap() {
            assert!(
                Instant::now() < deadline,
                "test helper did not exit in time"
            );
            thread::sleep(POLL_INTERVAL);
        }
        let status = process.wait(|| false, &mut |_| {}).unwrap();
        assert!(status.success());

        let usage = process.resource_usage();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            assert!(
                usage.peak_memory_bytes.is_some_and(|bytes| bytes > 0),
                "reaped child must report positive peak memory on Windows/Linux/macOS, got {usage:?}"
            );
            assert!(
                usage.cpu_time_ms.is_some(),
                "reaped child must report explicit CPU measurement on Windows/Linux/macOS, got {usage:?}"
            );
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        assert_eq!(usage.peak_memory_bytes, None);
    }

    #[test]
    fn successful_worker_cannot_discard_an_unwritten_request() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let limits = ProcessLimits {
            memory_bytes: None,
            cpu_time_secs: None,
            wall_time: Duration::from_secs(10),
            max_active_processes: None,
            read_only_fs: false,
            max_stdout_bytes: 256 * 1024,
            max_stderr_bytes: 64 * 1024,
        };
        // The test harness exits successfully without reading stdin. Use a request
        // larger than the pipe so the writer observes the closed reader.
        let args = ["--list".into(), "--exact".into(), "__no_test__".into()];
        let error = exchange_isolated(
            dir.path(),
            &exe,
            &args,
            &[],
            &vec![0; 4 << 20],
            &limits,
            || false,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn exchange_isolated_preserves_resource_usage_for_fast_exiting_worker() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let args = vec![
            OsString::from("--list"),
            OsString::from("--exact"),
            OsString::from("__nonexistent_nara_process_probe__"),
        ];
        let limits = ProcessLimits {
            memory_bytes: Some(512 * 1024 * 1024),
            cpu_time_secs: Some(5),
            wall_time: Duration::from_secs(10),
            max_active_processes: Some(4),
            read_only_fs: false,
            max_stdout_bytes: 256 * 1024,
            max_stderr_bytes: 64 * 1024,
        };
        let cancelled =
            exchange_isolated(dir.path(), &exe, &args, &[], b"", &limits, || true).unwrap();
        assert_eq!(cancelled.breach, Some(IsolatedBreach::Cancelled));
        assert_eq!(cancelled.peak_memory_bytes, None);
        assert_eq!(cancelled.cpu_time_ms, None);

        let run = exchange_isolated(dir.path(), &exe, &args, &[], b"", &limits, || false).unwrap();
        assert!(run.status.is_some_and(|status| status.success()));
        assert_eq!(run.breach, None);
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            assert!(
                run.peak_memory_bytes.is_some_and(|bytes| bytes > 0),
                "exchange_isolated must report positive peak memory after child exit, got {:?}",
                run.peak_memory_bytes
            );
            assert!(
                run.cpu_time_ms.is_some(),
                "exchange_isolated must report explicit CPU measurement after child exit"
            );
        }
    }
}
