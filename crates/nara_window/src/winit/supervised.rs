//! Desktop game-side control for editor-supervised Play.

use std::{
    error::Error,
    io::{self, BufRead, IsTerminal, Write},
    sync::mpsc::{self, Receiver, SyncSender, TrySendError},
    thread::{self, JoinHandle},
    time::Duration,
};

use nara_app::{
    App, RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket,
    RuntimeInstance,
};
use nara_ecs::World;

use super::{
    WinitControlFlow, WinitPresentationDriver, WinitRunProgress, WinitRunner, WinitSession,
};

/// Game-owned readiness and maintenance for a supervised desktop session.
pub trait SupervisedPlayHooks {
    /// Called after every live poll, including while the runtime is paused.
    fn on_running(&mut self, _session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
        Ok(())
    }

    /// Controls when the session announces readiness and starts accepting commands.
    fn is_ready(&mut self, _world: &World) -> bool {
        true
    }

    /// Called once immediately before the readiness acknowledgement.
    fn on_ready(&mut self, _world: &World) {}
}

/// Runs a desktop session with `NARA_EDITOR` acknowledgements on stdout.
///
/// Reads newline-delimited controls from piped stdin. A full queue drops additional commands
/// so the reader can still reach EOF and close the session. Terminal stdin stays untouched.
pub fn run_supervised_play(
    app: App,
    presentation: Box<dyn WinitPresentationDriver>,
    mut hooks: impl SupervisedPlayHooks,
) -> Result<(), Box<dyn Error>> {
    let input = EditorInput::start()?;
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        presentation,
        Duration::from_secs(5),
        None,
    );
    let protocol = drive_protocol(&mut session, input.as_ref(), &mut hooks);
    if protocol.is_err() {
        session.request_close();
        session.execute();
    }
    let retired = session
        .into_retired()
        .map_err(|_| "could not finish retiring the desktop window")?;
    protocol?;
    retired.result?;
    Ok(())
}

#[derive(Clone, Copy)]
struct EditorCommand {
    control: RuntimeControl,
    acknowledgement: &'static str,
    flow: Option<WinitControlFlow>,
}

fn drive_protocol(
    session: &mut WinitSession,
    input: Option<&EditorInput>,
    hooks: &mut impl SupervisedPlayHooks,
) -> Result<(), Box<dyn Error>> {
    let mut ready = false;
    let mut pending = None::<(EditorCommand, RuntimeControlTicket)>;
    loop {
        if input.is_some_and(|input| input.reader.is_finished()) {
            session.request_close();
            session.execute();
            return Ok(());
        }
        let progress = session.poll(Duration::from_millis(16));
        if let Some((command, ticket)) = pending {
            match session.control_status(ticket) {
                Some(RuntimeControlStatus::Pending) => {}
                Some(RuntimeControlStatus::Applied) => {
                    pending = None;
                    if progress == WinitRunProgress::Running
                        && let Some(flow) = command.flow
                    {
                        session.set_control_flow(flow)?;
                    }
                    report(command.acknowledgement)?;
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
            WinitRunProgress::Retired | WinitRunProgress::Incomplete => return Ok(()),
        }
        hooks.on_running(session)?;
        if !ready {
            let world = session.runtime().world();
            if !hooks.is_ready(world) {
                continue;
            }
            hooks.on_ready(world);
            report("ready")?;
            ready = true;
        }
        if let (None, Some(input)) = (pending, input)
            && let Ok(command) = input.commands.try_recv()
        {
            match session.request_control(command.control) {
                RuntimeControlRequestResult::Accepted(ticket) => pending = Some((command, ticket)),
                RuntimeControlRequestResult::Rejected(reason) => {
                    eprintln!(
                        "editor control {:?} was rejected: {reason:?}",
                        command.control
                    );
                }
            }
        }
    }
}

fn report(event: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "NARA_EDITOR {event}")?;
    stdout.flush()
}

struct EditorInput {
    commands: Receiver<EditorCommand>,
    reader: JoinHandle<()>,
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

fn read_commands(mut input: impl BufRead, sender: SyncSender<EditorCommand>) -> io::Result<()> {
    let mut line = [0; b"resume\r".len()];
    let mut length = 0;
    loop {
        let bytes = match input.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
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
            let command = line.get(..length).and_then(parse_command);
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

fn parse_command(line: &[u8]) -> Option<EditorCommand> {
    let (control, acknowledgement, flow) = match line.strip_suffix(b"\r").unwrap_or(line) {
        b"pause" => (
            RuntimeControl::Pause,
            "paused",
            Some(WinitControlFlow::Wait),
        ),
        b"resume" => (
            RuntimeControl::Resume,
            "running",
            Some(WinitControlFlow::Poll),
        ),
        b"step" => (RuntimeControl::StepFixedTick, "stepped", None),
        _ => return None,
    };
    Some(EditorCommand {
        control,
        acknowledgement,
        flow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_input_admits_only_complete_protocol_lines() -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let bytes = &b"pause\r\n\xff\nresume\rX\nstep\nstop\nstep extra\nresume\npause"[..];
        read_commands(io::BufReader::with_capacity(3, bytes), sender)?;
        let commands: Vec<_> = receiver
            .into_iter()
            .map(|command| (command.control, command.acknowledgement, command.flow))
            .collect();
        assert_eq!(
            commands,
            [
                (
                    RuntimeControl::Pause,
                    "paused",
                    Some(WinitControlFlow::Wait)
                ),
                (RuntimeControl::StepFixedTick, "stepped", None),
                (
                    RuntimeControl::Resume,
                    "running",
                    Some(WinitControlFlow::Poll)
                ),
            ]
        );
        Ok(())
    }

    #[test]
    fn control_input_reaches_eof_with_a_full_queue() {
        let (sender, commands) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            read_commands(&b"pause\nstep\nresume\n"[..], sender).unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "queued controls blocked the stdin reader from reaching EOF"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(commands.try_recv().unwrap().control, RuntimeControl::Pause);
        reader.join().unwrap();
    }
}
