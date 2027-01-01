//! Avoid leaving a blocked pipe write holding a global stdio lock at shutdown.
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
use std::{
    fs::File,
    io::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
};
#[cfg(windows)]
use std::{
    io::IsTerminal,
    os::windows::io::{AsHandle, AsRawHandle},
};

pub(super) fn stdout(cancel: &AtomicBool) -> impl Write + '_ {
    stream(io::stdout(), cancel)
}

pub(super) fn stderr(cancel: &AtomicBool) -> impl Write + '_ {
    stream(io::stderr(), cancel)
}

#[cfg(windows)]
fn stream<W: Write + IsTerminal + AsHandle + 'static>(
    stdio: W,
    cancel: &AtomicBool,
) -> impl Write + '_ {
    // Preserve console UTF-8 conversion, but bypass line buffering for pipes.
    let sink: Box<dyn Write> = if !stdio.is_terminal()
        && let Ok(handle) = stdio.as_handle().try_clone_to_owned()
    {
        Box::new(File::from(handle))
    } else {
        Box::new(stdio)
    };
    Output { sink, cancel }
}

#[cfg(windows)]
pub(super) fn interrupt<T>(thread: &std::thread::JoinHandle<T>) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CancelSynchronousIo(thread: std::os::windows::io::RawHandle) -> i32;
    }
    // SAFETY: The live join handle owns this thread handle throughout the call.
    // No pending IO is a normal race with writer completion.
    unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
}

#[cfg(unix)]
fn stream(stdio: impl AsFd, cancel: &AtomicBool) -> impl Write + '_ {
    Output {
        sink: stdio.as_fd().try_clone_to_owned().map(File::from),
        cancel,
    }
}

struct Output<'a> {
    #[cfg(windows)]
    sink: Box<dyn Write>,
    #[cfg(unix)]
    sink: io::Result<File>,
    cancel: &'a AtomicBool,
}

impl Write for Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        #[cfg(windows)]
        return self.sink.write(bytes);
        #[cfg(unix)]
        {
            let file = self.sink.as_mut().map_err(|error| error.kind())?;
            wait_writable(file, self.cancel)?;
            // Readiness is advisory. A concurrent writer may refill the pipe.
            // Bound each attempt and let the owner detach at its deadline. The
            // duplicated file description shares flags, so never set O_NONBLOCK.
            file.write(&bytes[..bytes.len().min(512)])
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        return self.sink.flush();
        #[cfg(unix)]
        self.sink.as_mut().map_err(|error| error.kind())?.flush()
    }
}

#[cfg(unix)]
fn wait_writable(file: &File, cancel: &AtomicBool) -> io::Result<()> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    #[cfg(any(
        target_vendor = "apple",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
    ))]
    type Count = std::ffi::c_uint;
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
    )))]
    type Count = std::ffi::c_ulong;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: Count, timeout: i32) -> i32;
    }
    const POLLOUT: i16 = 4;
    let mut fd = PollFd {
        fd: file.as_raw_fd(),
        events: POLLOUT,
        revents: 0,
    };
    wait_until_ready(cancel, || {
        // SAFETY: One initialized pollfd with a borrowed, live descriptor.
        let rc = unsafe { poll(&mut fd, 1, 5) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc > 0)
        }
    })
}

#[cfg(unix)]
fn wait_until_ready(
    cancel: &AtomicBool,
    mut poll: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    while !cancel.load(Ordering::Acquire) {
        match poll() {
            Ok(true) => return Ok(()),
            Ok(false) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::BrokenPipe.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::console::{DrainStatus, WorkflowConsole};
    use std::{cell::Cell, sync::mpsc, time::Duration};

    #[cfg(unix)]
    #[test]
    fn interrupted_poll_rechecks_cancellation_before_retrying() {
        let cancel = AtomicBool::default();
        let mut results = [Err(io::ErrorKind::Interrupted.into()), Ok(false), Ok(true)].into_iter();
        wait_until_ready(&cancel, || results.next().unwrap()).unwrap();
        assert_eq!(results.len(), 0);
        let error = wait_until_ready(&cancel, || {
            assert!(!cancel.swap(true, Ordering::Release));
            Err(io::ErrorKind::Interrupted.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn timeout_releases_a_writer_even_if_the_pipe_stays_full() {
        let (_reader, pipe) = io::pipe().unwrap();
        let status = Cell::default();
        let (ready, started) = mpsc::channel();
        let (done, stopped) = mpsc::channel();
        let console = WorkflowConsole::start_with(&status, move |_, _, cancel| {
            #[cfg(windows)]
            let mut stream = Output {
                sink: Box::new(pipe),
                cancel,
            };
            #[cfg(unix)]
            let mut stream = stream(pipe, cancel);
            ready.send(()).unwrap();
            let result = stream.write_all(&vec![1; 4 * 1024 * 1024]);
            done.send(result.is_err()).unwrap();
            result
        })
        .unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            console.finish(&AtomicBool::default()),
            DrainStatus::TimedOut
        );
        assert!(stopped.recv_timeout(Duration::from_secs(2)).unwrap());
    }
}
