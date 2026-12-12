//! Incremental Cargo builds and supervised external Play for trusted projects.

mod build;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "play/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "play/windows.rs"]
mod native;
mod output;

use std::{
    ffi::{OsStr, OsString},
    io,
    path::{self, Path, PathBuf},
    process::ExitStatus,
    thread,
    time::{Duration, Instant},
};

use nara_dev_protocol::dev_channel::{
    DEV_CHANNEL_ADDR_ENV, DevChannelFrame, DevChannelHost, DevControlCommand,
};

#[cfg(any(feature = "delivery", feature = "replay"))]
pub(crate) use build::program_path;
pub use build::{
    BuildDiagnostic, BuildError, BuildEvent, BuildRequest, DiagnosticSpan, build,
    build_interruptible,
};
#[cfg(feature = "delivery")]
pub(crate) use build::{build_interruptible_in_profile, cargo_executable};
use output::LinePipe;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERMINATE_GRACE: Duration = Duration::from_millis(750);
const KILL_TIMEOUT: Duration = Duration::from_secs(3);
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const CHANNEL_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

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

/// Interactive controls for games that opt into supervised Play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayControl {
    Pause,
    Resume,
    Step,
}

impl From<PlayControl> for DevControlCommand {
    fn from(control: PlayControl) -> Self {
        match control {
            PlayControl::Pause => Self::Pause,
            PlayControl::Resume => Self::Resume,
            PlayControl::Step => Self::Step,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayChannelState {
    Pending,
    Connected,
    Disconnected,
}

struct PlayChannel {
    host: DevChannelHost,
    connected: bool,
}

/// Owns one game process and its platform containment. Poll regularly to consume output and
/// finish natural exits. On Unix, descendants that leave the Play process group leave its scope.
pub struct PlayProcess {
    directory: PathBuf,
    executable: PathBuf,
    arguments: Vec<OsString>,
    controlled: bool,
    channel: Option<PlayChannel>,
    run: Run,
}

impl PlayProcess {
    /// Launches a binary directly with closed stdin and the inherited environment. A relative
    /// executable path is resolved in `project_dir`.
    pub fn launch(
        project_dir: &Path,
        executable: &Path,
        arguments: &[OsString],
        trust: ProjectTrust,
    ) -> io::Result<Self> {
        Self::launch_inner(project_dir, executable, arguments, trust, false)
    }

    /// Launches an opt-in game with a fresh local development channel.
    pub fn launch_controlled(
        project_dir: &Path,
        executable: &Path,
        arguments: &[OsString],
        trust: ProjectTrust,
    ) -> io::Result<Self> {
        Self::launch_inner(project_dir, executable, arguments, trust, true)
    }

    fn launch_inner(
        project_dir: &Path,
        executable: &Path,
        arguments: &[OsString],
        trust: ProjectTrust,
        controlled: bool,
    ) -> io::Result<Self> {
        if trust != ProjectTrust::Trusted {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "launching a game requires a trusted project",
            ));
        }
        let directory = path::absolute(project_dir)?;
        let executable = directory.join(executable);
        if !executable.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the Play executable must resolve to an absolute path",
            ));
        }
        let (channel, run) = Self::spawn(&directory, &executable, arguments, controlled)?;
        Ok(Self {
            directory,
            executable,
            arguments: arguments.to_vec(),
            controlled,
            channel,
            run,
        })
    }

    fn spawn(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        controlled: bool,
    ) -> io::Result<(Option<PlayChannel>, Run)> {
        let mut channel = controlled.then(DevChannelHost::bind).transpose()?;
        let run = match channel.as_mut() {
            None => Run::spawn(directory, executable, arguments)?,
            Some(host) => {
                let address = host.address().to_string();
                Run::spawn_configured(
                    directory,
                    executable,
                    arguments,
                    &[(DEV_CHANNEL_ADDR_ENV, OsStr::new(&address))],
                    Some(host),
                )?
            }
        };
        Ok((
            channel.map(|host| PlayChannel {
                host,
                connected: false,
            }),
            run,
        ))
    }

    /// Sends one control and returns its correlation sequence. Wait for the matching reply
    /// before sending another control.
    pub fn send_control(&mut self, control: PlayControl) -> io::Result<u64> {
        self.send_channel_frame(DevControlCommand::from(control).into_frame())
    }

    /// Queues a frame on the authenticated connection and returns its wire sequence.
    pub fn send_channel_frame(&mut self, frame: DevChannelFrame) -> io::Result<u64> {
        self.channel
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .host
            .send_frame(frame)
    }

    /// The last observed lifecycle state. External games have no development channel.
    pub fn channel_state(&self) -> Option<PlayChannelState> {
        self.controlled.then_some(match &self.channel {
            Some(channel) if channel.connected => PlayChannelState::Connected,
            Some(_) => PlayChannelState::Pending,
            None => PlayChannelState::Disconnected,
        })
    }

    /// Reports whether the game leader has exited, even if output is still being drained.
    pub fn leader_exited(&mut self) -> io::Result<bool> {
        self.run
            .child
            .as_mut()
            .map_or(Ok(true), native::Process::leader_exited)
    }

    /// Delivers a bounded batch of available development frames without waiting. A clean
    /// disconnect ends frame delivery. Use [`Self::poll`] to observe the process exit status.
    pub fn poll_channel_frames(&mut self, mut emit: impl FnMut(DevChannelFrame)) -> io::Result<()> {
        let Some(channel) = &mut self.channel else {
            return Ok(());
        };
        if !channel.connected {
            channel.connected = channel.host.is_connected()?;
        }
        for _ in 0..16 {
            match channel.host.try_recv() {
                Ok(Some(frame)) => emit(frame),
                Ok(None) => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    self.channel = None;
                    break;
                }
                Err(error) => {
                    self.channel = None;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Delivers available lines without waiting. A returned exit status means containment has
    /// finished, the leader has been reaped, and output delivery has completed.
    pub fn poll(&mut self, emit: impl FnMut(OutputLine)) -> io::Result<Option<ExitStatus>> {
        self.poll_with_channel_frames(emit, |_| {})
    }

    /// Delivers output and channel frames together. On exit, allows the channel reader a brief
    /// window to deliver final frames before returning the process status.
    pub fn poll_with_channel_frames(
        &mut self,
        mut emit_output: impl FnMut(OutputLine),
        mut emit_frame: impl FnMut(DevChannelFrame),
    ) -> io::Result<Option<ExitStatus>> {
        let status = self.run.poll(&mut emit_output)?;
        self.poll_channel_frames(&mut emit_frame)?;
        if status.is_some() {
            let deadline = Instant::now() + CHANNEL_DRAIN_TIMEOUT;
            while self.channel.is_some() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
                self.poll_channel_frames(&mut emit_frame)?;
            }
            self.channel = None;
        }
        Ok(status)
    }

    /// Waits for the game to exit, delivering output as it arrives.
    pub fn wait(&mut self, emit: impl FnMut(OutputLine)) -> io::Result<ExitStatus> {
        self.wait_interruptible(|| false, emit)
    }

    /// Stops and reaps the game and waits for active members of its containment to exit.
    pub fn stop(&mut self, emit: impl FnMut(OutputLine)) -> io::Result<ExitStatus> {
        self.wait_interruptible(|| true, emit)
    }

    /// Waits for the game to exit or stops and reaps it when `stop` returns true.
    pub fn wait_interruptible(
        &mut self,
        mut stop: impl FnMut() -> bool,
        mut emit: impl FnMut(OutputLine),
    ) -> io::Result<ExitStatus> {
        let mut disconnect_deadline = None;
        let status = self.run.wait(
            || {
                if let Some(deadline) = disconnect_deadline {
                    return Instant::now() >= deadline;
                }
                if !stop() {
                    return false;
                }
                if self.channel.take().is_some() {
                    disconnect_deadline = Some(Instant::now() + TERMINATE_GRACE);
                    return false;
                }
                true
            },
            &mut emit,
        );
        self.channel = None;
        status
    }

    /// Stops the previous run before launching the same command. For a rebuild, stop the game
    /// before calling [`build()`] so Cargo can replace the binary on Windows.
    pub fn restart(&mut self, emit: impl FnMut(OutputLine)) -> io::Result<()> {
        self.stop(emit)?;
        (self.channel, self.run) = Self::spawn(
            &self.directory,
            &self.executable,
            &self.arguments,
            self.controlled,
        )?;
        Ok(())
    }
}

pub(crate) fn capture_stdout(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    limit: usize,
    stop: impl FnMut() -> bool,
    mut emit_stderr: impl FnMut(OutputLine),
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut run = Run::spawn(directory, executable, arguments)?;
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

#[cfg(any(feature = "delivery", feature = "replay"))]
pub(crate) fn capture_stdout_with_timeout(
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

#[cfg(feature = "replay")]
pub(crate) fn run_tool_with_env(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    stop: impl FnMut() -> bool,
    mut emit: impl FnMut(OutputLine),
) -> io::Result<ExitStatus> {
    Run::spawn_configured(directory, executable, arguments, environment, None)?
        .wait(stop, &mut emit)
}

#[cfg(feature = "delivery")]
pub(crate) fn run_tool(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    stop: impl FnMut() -> bool,
    mut emit: impl FnMut(OutputLine),
) -> io::Result<ExitStatus> {
    Run::spawn(directory, executable, arguments)?.wait(stop, &mut emit)
}

struct Run {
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

impl Run {
    fn spawn(directory: &Path, executable: &Path, arguments: &[OsString]) -> io::Result<Self> {
        Self::spawn_configured(directory, executable, arguments, &[], None)
    }

    fn spawn_configured(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        environment: &[(&str, &OsStr)],
        bootstrap: Option<&mut DevChannelHost>,
    ) -> io::Result<Self> {
        let (stdin, stdin_writer) = io::pipe()?;
        let stdin_writer = bootstrap.is_some().then_some(stdin_writer);
        let (stdout, stdout_writer) = LinePipe::new(OutputStream::Stdout)?;
        let (stderr, stderr_writer) = LinePipe::new(OutputStream::Stderr)?;
        let child = native::spawn(
            directory,
            executable,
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
        if let (Some(host), Some(writer)) = (bootstrap, stdin_writer) {
            write_dev_bootstrap(host, writer)?;
        }
        Ok(run)
    }

    fn poll(&mut self, emit: &mut impl FnMut(OutputLine)) -> io::Result<Option<ExitStatus>> {
        let lifecycle = self.advance(false);
        let output = self.drain(emit);
        lifecycle.and(output)?;
        Ok(self.finished())
    }

    fn wait(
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
                    "the Play process tree did not exit after termination",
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

fn write_dev_bootstrap(host: &mut DevChannelHost, writer: impl io::Write) -> io::Result<()> {
    match host.write_bootstrap(writer) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests;
