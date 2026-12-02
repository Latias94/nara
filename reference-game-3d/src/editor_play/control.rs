use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::mpsc::{self, Receiver, SyncSender, TrySendError},
    thread::{self, JoinHandle},
    time::Duration,
};

use nara::{
    app::{
        App, RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus,
        RuntimeControlTicket, RuntimeInstance,
    },
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    winit::{WinitControlFlow, WinitRunProgress, WinitRunner},
};

use crate::GameResult;

#[derive(Clone, Copy)]
struct Command {
    control: RuntimeControl,
    reply: &'static str,
}

struct EditorInput {
    commands: Receiver<Command>,
    reader: JoinHandle<()>,
}

pub(crate) fn run(app: App) -> GameResult<()> {
    let input = EditorInput::start()?;
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        Box::new(DesktopPresentationDriver::default()),
        Duration::from_secs(5),
        None,
    );
    let mut ready = false;
    let mut pending = None::<(Command, RuntimeControlTicket)>;
    let protocol = (|| -> GameResult<()> {
        loop {
            if input
                .as_ref()
                .is_some_and(|input| input.reader.is_finished())
            {
                session.request_close();
                session.execute();
                break;
            }
            let progress = session.poll(Duration::from_millis(16));
            if let Some((command, ticket)) = pending {
                match session.control_status(ticket) {
                    Some(RuntimeControlStatus::Pending) => {}
                    Some(RuntimeControlStatus::Applied) => {
                        pending = None;
                        if progress == WinitRunProgress::Running {
                            match command.control {
                                RuntimeControl::Pause => {
                                    session.set_control_flow(WinitControlFlow::Wait)?
                                }
                                RuntimeControl::Resume => {
                                    session.set_control_flow(WinitControlFlow::Poll)?
                                }
                                RuntimeControl::StepFixedTick
                                | RuntimeControl::Stop
                                | RuntimeControl::RetryClose => {}
                            }
                        }
                        report(command.reply)?;
                    }
                    status => {
                        pending = None;
                        eprintln!(
                            "editor control {:?} did not complete: {status:?}",
                            command.control
                        );
                    }
                }
            }
            match progress {
                WinitRunProgress::Running => {}
                WinitRunProgress::Retiring => continue,
                WinitRunProgress::Retired | WinitRunProgress::Incomplete => break,
            }
            if !ready {
                let world = session.runtime().world();
                if !world
                    .resource::<DesktopPresentation>()
                    .latest()
                    .is_some_and(|frame| frame.direct_surface && frame.world_instances > 0)
                {
                    continue;
                }
                report("ready")?;
                ready = true;
            }
            if let (None, Some(input)) = (pending, &input)
                && let Ok(command) = input.commands.try_recv()
            {
                match session.request_control(command.control) {
                    RuntimeControlRequestResult::Accepted(ticket) => {
                        pending = Some((command, ticket))
                    }
                    RuntimeControlRequestResult::Rejected(reason) => {
                        eprintln!(
                            "editor control {:?} was rejected: {reason:?}",
                            command.control
                        );
                    }
                }
            }
        }
        Ok(())
    })();
    if protocol.is_err() {
        session.request_close();
        session.execute();
    }
    let retired = session
        .into_retired()
        .map_err(|_| "could not finish retiring the Relay Vault window")?;
    protocol?;
    retired.result?;
    Ok(())
}

fn report(event: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "NARA_EDITOR {event}")?;
    stdout.flush()
}

impl EditorInput {
    fn start() -> io::Result<Option<Self>> {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            return Ok(None);
        }
        let (sender, commands) = mpsc::sync_channel(16);
        let reader = thread::Builder::new()
            .name("editor-control-stdin".into())
            .spawn(move || {
                if let Err(error) = read_commands(stdin.lock(), sender) {
                    eprintln!("could not read editor controls: {error}");
                }
            })?;
        Ok(Some(Self { commands, reader }))
    }
}

fn read_commands(mut input: impl BufRead, sender: SyncSender<Command>) -> io::Result<()> {
    let mut line = [0; b"resume\r".len()];
    let mut length = 0;
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok(());
        }
        let available = bytes.len();
        for &byte in bytes {
            if byte != b'\n' {
                if let Some(slot) = line.get_mut(length) {
                    *slot = byte;
                }
                length = (length + 1).min(line.len() + 1);
                continue;
            }
            let command = line.get(..length).and_then(parse);
            length = 0;
            if let Some(command) = command {
                match sender.try_send(command) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
        }
        input.consume(available);
    }
}

fn parse(line: &[u8]) -> Option<Command> {
    let (control, reply) = match line.strip_suffix(b"\r").unwrap_or(line) {
        b"pause" => (RuntimeControl::Pause, "paused"),
        b"resume" => (RuntimeControl::Resume, "running"),
        b"step" => (RuntimeControl::StepFixedTick, "stepped"),
        _ => return None,
    };
    Some(Command { control, reply })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_protocol_commands_are_admitted() -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(3);
        read_commands(
            &b"pause\r\nstep extra\n\xff\nstep\nresume\npause"[..],
            sender,
        )?;
        assert_eq!(
            receiver
                .into_iter()
                .map(|command| (command.control, command.reply))
                .collect::<Vec<_>>(),
            [
                (RuntimeControl::Pause, "paused"),
                (RuntimeControl::StepFixedTick, "stepped"),
                (RuntimeControl::Resume, "running"),
            ]
        );
        Ok(())
    }
}
