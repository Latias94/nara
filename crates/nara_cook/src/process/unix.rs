use std::{
    ffi::{OsStr, OsString},
    io::{self, PipeReader, PipeWriter, Read},
    mem::MaybeUninit,
    os::{fd::AsRawFd, unix::process::CommandExt as _},
    path::Path,
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

use libc::{SIGKILL, SIGTERM, pid_t};

pub(super) struct Process {
    group: pid_t,
    child: Option<Child>,
}

impl Process {
    pub(super) fn leader_exited(&mut self) -> io::Result<bool> {
        if self.child.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        loop {
            // SAFETY: The group ID is also the owned child's PID and `info` is writable. WNOWAIT
            // keeps the exited leader waitable so its numeric group ID cannot be reused yet.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.group as libc::id_t,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: `info` started zeroed, and waitid only writes a signal information record.
                return Ok(unsafe { info.assume_init().si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return self.check_wait_error(Err(error));
        }
    }

    pub(super) fn reap_if_idle(&mut self) -> io::Result<Option<ExitStatus>> {
        if group_has_active_members(self.group)? {
            return Ok(None);
        }
        // Signal before releasing the leader in case a member forked during the scan.
        self.terminate(true)?;
        if group_has_active_members(self.group)? {
            return Ok(None);
        }
        let Some(child) = self.child.as_mut() else {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        };
        let status = child.try_wait();
        if matches!(status, Ok(Some(_))) {
            self.child = None;
        }
        self.check_wait_error(status)
    }

    pub(super) fn terminate(&mut self, force: bool) -> io::Result<()> {
        if self.child.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }
        let signal = if force { SIGKILL } else { SIGTERM };
        // SAFETY: `group` is positive and the original leader remains owned while signalling it.
        if unsafe { libc::killpg(self.group, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // Darwin can refuse a signal when only zombies remain, including the waitable leader.
        // Keep ownership of the leader while checking that the entire group has exited.
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::EPERM)
            && self.leader_exited()?
            && !group_has_active_members(self.group)?
        {
            return Ok(());
        }
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    fn check_wait_error<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if result
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
        {
            self.child = None;
        }
        result
    }

    pub(super) fn resource_usage(&self) -> (u64, u64) {
        (0, 0)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.child.is_none() {
            return;
        }
        let exited = self.leader_exited();
        let killed = self.terminate(true).is_ok();
        let Some(mut child) = self.child.take() else {
            return;
        };
        if !killed && !matches!(exited, Ok(true)) {
            let _ = child.kill();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return,
                _ if Instant::now() >= deadline => break,
                _ => thread::sleep(
                    super::POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                ),
            }
        }
        // SIGKILL can remain pending during uninterruptible kernel I/O.
        let _ = thread::Builder::new()
            .name("nara-child-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

pub(super) fn spawn(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    stdin: PipeReader,
    stdout: PipeWriter,
    stderr: PipeWriter,
) -> io::Result<Process> {
    spawn_with_limits(
        directory,
        executable,
        arguments,
        environment,
        stdin,
        stdout,
        stderr,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_with_limits(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    stdin: PipeReader,
    stdout: PipeWriter,
    stderr: PipeWriter,
    limits: Option<&super::ProcessLimits>,
) -> io::Result<Process> {
    let cpu_secs = limits.and_then(|l| l.cpu_time_secs);
    let mem_bytes = limits.and_then(|l| l.memory_bytes);
    let read_only_fs = limits.is_some_and(|l| l.read_only_fs);
    let mut command = Command::new(executable);
    command
        .current_dir(directory)
        .args(arguments)
        .envs(environment.iter().copied())
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    // SAFETY: setsid and setrlimit are async-signal-safe and configure child isolation before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(secs) = cpu_secs {
                let lim = libc::rlimit {
                    rlim_cur: secs as libc::rlim_t,
                    rlim_max: secs as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &lim) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(bytes) = mem_bytes {
                let lim = libc::rlimit {
                    rlim_cur: bytes as libc::rlim_t,
                    rlim_max: bytes as libc::rlim_t,
                };
                #[cfg(target_os = "linux")]
                let resource = libc::RLIMIT_AS;
                #[cfg(not(target_os = "linux"))]
                let resource = libc::RLIMIT_DATA;
                let _ = libc::setrlimit(resource, &lim);
            }
            if read_only_fs {
                let lim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok(Process {
        group: child.id() as pid_t,
        child: Some(child),
    })
}

pub(super) fn set_nonblocking(reader: &PipeReader) -> io::Result<()> {
    let descriptor = reader.as_raw_fd();
    // SAFETY: The reader owns a valid descriptor, and F_GETFL takes no third argument.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFL takes the integer file status flags of the same live descriptor.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn read_pipe(reader: &mut PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    reader.read(buffer)
}

#[cfg(target_os = "linux")]
fn is_skippable_proc_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || matches!(
        error.raw_os_error(),
        Some(libc::ESRCH | libc::EPERM | libc::EACCES)
    )
}

#[cfg(target_os = "linux")]
fn group_has_active_members(group: pid_t) -> io::Result<bool> {
    use std::fs;

    for entry in fs::read_dir("/proc")? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if is_skippable_proc_error(&error) => continue,
            Err(error) => return Err(error),
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<pid_t>().ok())
        else {
            continue;
        };
        if pid <= 0 || pid == group {
            continue;
        }
        // SAFETY: getpgid observes the group of a positive PID and writes no memory.
        let current_group = unsafe { libc::getpgid(pid) };
        if current_group == -1 {
            let error = io::Error::last_os_error();
            if is_skippable_proc_error(&error) {
                continue;
            }
            return Err(error);
        }
        if current_group != group {
            continue;
        }
        match fs::read(entry.path().join("stat")) {
            Ok(stat) => {
                let fields = stat
                    .rsplitn(2, |byte| *byte == b')')
                    .next()
                    .unwrap_or_default();
                if !matches!(fields.get(1), Some(b'Z' | b'X' | b'x')) {
                    return Ok(true);
                }
            }
            Err(error) if is_skippable_proc_error(&error) => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn skippable_proc_errors_include_eperm_eacces_and_esrch() {
        for code in [libc::ESRCH, libc::EPERM, libc::EACCES] {
            assert!(is_skippable_proc_error(&io::Error::from_raw_os_error(code)));
        }
        assert!(is_skippable_proc_error(&io::Error::from(
            io::ErrorKind::NotFound
        )));
        assert!(is_skippable_proc_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        assert!(!is_skippable_proc_error(&io::Error::from_raw_os_error(
            libc::EIO
        )));
    }
}

#[cfg(target_os = "macos")]
fn group_has_active_members(group: pid_t) -> io::Result<bool> {
    let mut members = vec![0 as pid_t; 32];
    loop {
        let bytes = i32::try_from(std::mem::size_of_val(members.as_slice())).map_err(|_| {
            io::Error::other("the Play group member list exceeds its native size limit")
        })?;
        // SAFETY: The buffer holds `bytes` writable bytes. errno is thread-local and cleared to
        // distinguish an empty group from a libproc failure, both represented by zero.
        let count = unsafe {
            *libc::__error() = 0;
            libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), bytes)
        };
        if count <= 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if count as usize >= members.len() {
            members.resize(members.len() * 2, 0);
            continue;
        }
        for &pid in &members[..count as usize] {
            if pid != group && macos_active_member(pid, group)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
}

#[cfg(target_os = "macos")]
fn macos_active_member(pid: pid_t, group: pid_t) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let bytes = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: PROC_PIDTBSDINFO writes at most the supplied buffer size for one proc_bsdinfo.
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            bytes,
        )
    };
    if result == bytes {
        // SAFETY: proc_pidinfo reported writing the entire structure.
        let info = unsafe { info.assume_init() };
        return Ok(info.pbi_pgid == group as u32 && info.pbi_status != libc::SZOMB);
    }
    let error = io::Error::last_os_error();
    if result == 0 && error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else if result == 0 {
        Err(error)
    } else {
        Err(io::Error::other(
            "libproc reported an incomplete process record",
        ))
    }
}
