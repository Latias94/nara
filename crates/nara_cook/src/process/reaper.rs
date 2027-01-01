//! Last-resort Unix child ownership after the synchronous kill deadline.
use std::{
    io,
    process::{Child, Command},
    sync::{Mutex, mpsc},
    thread,
};

type Queue = mpsc::Sender<Child>;

pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, Queue)> {
    static SERVICE: Mutex<Option<Queue>> = Mutex::new(None);
    spawn_with(command, &SERVICE, |receiver| {
        thread::Builder::new()
            .name("nara-child-reaper".into())
            .spawn(move || reap_children(receiver))?;
        Ok(())
    })
}

fn spawn_with(
    command: &mut Command,
    service: &Mutex<Option<Queue>>,
    start: impl FnOnce(mpsc::Receiver<Child>) -> io::Result<()>,
) -> io::Result<(Child, Queue)> {
    let mut slot = service.lock().unwrap_or_else(|error| error.into_inner());
    let reaper = if let Some(sender) = slot.as_ref() {
        sender.clone()
    } else {
        let (sender, receiver) = mpsc::channel();
        // Publish only after successful startup so transient exhaustion is retryable.
        start(receiver)?;
        *slot = Some(sender.clone());
        sender
    };
    drop(slot);
    Ok((command.spawn()?, reaper))
}

fn reap_children(receiver: mpsc::Receiver<Child>) {
    // Poll every pending PID so one stuck child cannot block the others.
    let mut pending = Vec::new();
    loop {
        if pending.is_empty() {
            let Ok(child) = receiver.recv() else { return };
            pending.push(child);
        } else if let Ok(child) = receiver.recv_timeout(super::POLL_INTERVAL) {
            pending.push(child);
        }
        pending.retain_mut(|child| match child.try_wait() {
            Ok(status) => status.is_none(),
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => false,
            Err(_) => true,
        });
    }
}

#[test]
fn unavailable_reaper_fails_before_attempting_exec() {
    let service = Mutex::new(None);
    let mut command = Command::new("__missing_supervised_child__");
    let result = spawn_with(&mut command, &service, |_| {
        Err(io::ErrorKind::WouldBlock.into())
    });
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert!(service.lock().unwrap().is_none());
    // A working service lets the same command reach the OS.
    assert!(matches!(spawn(&mut command), Err(error) if error.kind() == io::ErrorKind::NotFound));
}
