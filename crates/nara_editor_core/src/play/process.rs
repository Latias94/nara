//! Incremental Cargo builds and supervised external Play for trusted projects.

use std::{
    ffi::{OsStr, OsString},
    io,
    path::{self, Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};

use nara_dev_protocol::dev_channel::{
    DEV_CHANNEL_ADDR_ENV, DevChannelFrame, DevChannelHost, DevControlCommand,
};

use nara_cook::process::SupervisedProcess;

pub use nara_cook::{
    cargo::{
        BuildDiagnostic, BuildError, BuildEvent, BuildRequest, DiagnosticSpan, build,
        build_interruptible,
    },
    process::{OutputLine, OutputStream, ProjectTrust},
};

const TERMINATE_GRACE: Duration = Duration::from_millis(750);
const CHANNEL_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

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
            PlayControl::Step => Self::StepFixed { ticks: 1 },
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
    run: SupervisedProcess,
    draining_exit: Option<(ExitStatus, Instant)>,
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
            draining_exit: None,
        })
    }

    fn spawn(
        directory: &Path,
        executable: &Path,
        arguments: &[OsString],
        controlled: bool,
    ) -> io::Result<(Option<PlayChannel>, SupervisedProcess)> {
        let mut channel = controlled.then(DevChannelHost::bind).transpose()?;
        let run = match channel.as_mut() {
            None => SupervisedProcess::spawn(directory, executable, arguments)?,
            Some(host) => {
                let address = host.address().to_string();
                SupervisedProcess::spawn_with_stdin(
                    directory,
                    executable,
                    arguments,
                    &[(DEV_CHANNEL_ADDR_ENV, OsStr::new(&address))],
                    |writer| write_dev_bootstrap(host, writer),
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
        self.run.leader_exited()
    }

    pub(crate) fn is_draining_exit(&self) -> bool {
        self.draining_exit.is_some()
    }

    /// Delivers a bounded batch of available development frames without waiting. A clean
    /// disconnect ends frame delivery. Use [`Self::poll`] to observe the process exit status.
    pub fn poll_channel_frames(&mut self, mut emit: impl FnMut(DevChannelFrame)) -> io::Result<()> {
        let Some(channel) = &mut self.channel else {
            return Ok(());
        };
        if !channel.connected {
            match channel.host.is_connected() {
                Ok(connected) => channel.connected = connected,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    self.channel = None;
                    return Ok(());
                }
                Err(error) => {
                    self.channel = None;
                    return Err(error);
                }
            }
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
        // SupervisedProcess only reports exit once both output streams are closed.
        if self.draining_exit.is_none()
            && let Some(status) = self.run.poll(&mut emit_output)?
        {
            self.draining_exit = Some((status, Instant::now() + CHANNEL_DRAIN_TIMEOUT));
        }
        self.poll_channel_frames(&mut emit_frame)?;
        let Some((status, deadline)) = self.draining_exit else {
            return Ok(None);
        };
        if self.channel.is_some() && Instant::now() < deadline {
            return Ok(None);
        }
        self.channel = None;
        self.draining_exit = None;
        Ok(Some(status))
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
        if let Some((status, _)) = self.draining_exit.take() {
            self.channel = None;
            return Ok(status);
        }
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

fn write_dev_bootstrap(host: &mut DevChannelHost, writer: impl io::Write) -> io::Result<()> {
    match host.write_bootstrap(writer) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/play_process.rs"]
mod tests;
