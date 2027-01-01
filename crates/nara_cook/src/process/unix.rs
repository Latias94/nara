use std::{
    ffi::{OsStr, OsString},
    io::{self, PipeReader, Read},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt as _, ExitStatusExt as _},
    },
    path::Path,
    process::{Child, Command, ExitStatus},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use libc::{SIGKILL, SIGTERM, pid_t};

pub(super) struct Process {
    group: pid_t,
    child: Option<Child>,
    reaper: mpsc::Sender<Child>,
    usage: super::ProcessResourceUsage,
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
        if self.child.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }
        let mut raw_status: libc::c_int = 0;
        let mut rusage = MaybeUninit::<libc::rusage>::zeroed();
        let waited = loop {
            // SAFETY: `self.group` is the owned child leader PID, and `raw_status` and `rusage`
            // are writable. `wait4` reaps the exited leader and returns its kernel `rusage`.
            let pid = unsafe {
                libc::wait4(
                    self.group,
                    &mut raw_status,
                    libc::WNOHANG,
                    rusage.as_mut_ptr(),
                )
            };
            if pid == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return self.check_wait_error(Err(error));
            }
            break pid;
        };
        if waited == 0 {
            return Ok(None);
        }
        // SAFETY: `wait4` reaped the child (`waited > 0`) and initialized `rusage`.
        let rusage = unsafe { rusage.assume_init() };
        self.usage = rusage_to_resource_usage(&rusage);
        self.child = None;
        Ok(Some(ExitStatus::from_raw(raw_status)))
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

    #[cfg(target_os = "macos")]
    pub(super) fn sample_live_memory_bytes(&self) -> io::Result<Option<u64>> {
        let mut current = 0u64;
        let mut peak = None;
        visit_group(self.group, |pid| {
            if !macos_active_member(pid, self.group)? {
                return Ok(false);
            }
            let mut info = MaybeUninit::<libc::rusage_info_v4>::zeroed();
            // SAFETY: The aligned output buffer matches the requested libproc flavor.
            let result = unsafe {
                libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast())
            };
            if result != 0 {
                let error = io::Error::last_os_error();
                if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
                    return Ok(false);
                }
                return Err(error);
            }
            // SAFETY: libproc filled the V4 record on success.
            let info = unsafe { info.assume_init() };
            current = current.saturating_add(info.ri_phys_footprint);
            // Individual lifetime highs may have occurred at different times. Only sum live values.
            peak = Some(
                peak.unwrap_or(0u64)
                    .max(info.ri_lifetime_max_phys_footprint),
            );
            Ok(false)
        })?;
        Ok(peak.map(|bytes| bytes.max(current)))
    }

    pub(super) fn resource_usage(&self) -> super::ProcessResourceUsage {
        self.usage
    }
}

fn rusage_to_resource_usage(rusage: &libc::rusage) -> super::ProcessResourceUsage {
    #[cfg(target_os = "linux")]
    let peak_memory_bytes = u64::try_from(rusage.ru_maxrss)
        .ok()
        .map(|kib| kib.saturating_mul(1024));
    #[cfg(target_os = "macos")]
    let peak_memory_bytes = u64::try_from(rusage.ru_maxrss).ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let peak_memory_bytes = None;

    let timeval_to_ms = |tv: libc::timeval| -> Option<u64> {
        let secs = u64::try_from(tv.tv_sec).ok()?;
        let usecs = u64::try_from(tv.tv_usec).ok()?;
        Some(secs.saturating_mul(1000).saturating_add(usecs / 1000))
    };
    let cpu_time_ms = timeval_to_ms(rusage.ru_utime)
        .zip(timeval_to_ms(rusage.ru_stime))
        .map(|(user, sys)| user.saturating_add(sys));

    super::ProcessResourceUsage {
        peak_memory_bytes,
        cpu_time_ms,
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
        // SIGKILL can remain pending during uninterruptible kernel I/O. The
        // process-wide sender keeps the receiver alive for the host lifetime.
        let _ = self.reaper.send(child);
    }
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc")))]
type Resource = libc::__rlimit_resource_t;
#[cfg(not(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc"))))]
type Resource = libc::c_int;

pub(super) fn clamped_limits(inherited: libc::rlimit, cap: u64) -> libc::rlimit {
    // An unrepresentable request leaves the inherited ceiling intact. On Darwin even an
    // unlimited inherited ceiling is below rlim_t::MAX, so it also bounds a wide request.
    let cap = libc::rlim_t::try_from(cap).unwrap_or(libc::RLIM_INFINITY);
    let rlim_max = inherited.rlim_max.min(cap);
    libc::rlimit {
        rlim_cur: inherited.rlim_cur.min(rlim_max),
        rlim_max,
    }
}

fn clamp_setrlimit(resource: Resource, cap: u64) -> io::Result<()> {
    let mut inherited = MaybeUninit::uninit();
    // SAFETY: getrlimit initializes the entire writable record on success.
    if unsafe { libc::getrlimit(resource, inherited.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrlimit succeeded and setrlimit reads the initialized record synchronously.
    unsafe {
        let limits = clamped_limits(inherited.assume_init(), cap);
        if libc::setrlimit(resource, &limits) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn spawn(
    directory: &Path,
    executable: &Path,
    arguments: &[OsString],
    environment: &[(&str, &OsStr)],
    pipes: super::ChildPipes,
    limits: Option<&super::ProcessLimits>,
) -> io::Result<Process> {
    let super::ChildPipes {
        stdin,
        stdout,
        stderr,
    } = pipes;
    let cpu_secs = limits.and_then(|l| l.cpu_time_secs);
    #[cfg(not(target_os = "macos"))]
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
    // SAFETY: setsid, getrlimit and setrlimit are async-signal-safe and configure child isolation before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(secs) = cpu_secs {
                clamp_setrlimit(libc::RLIMIT_CPU, secs)?;
            }
            // Darwin rejects finite DATA and AS limits. The supervisor samples the group instead.
            #[cfg(not(target_os = "macos"))]
            if let Some(bytes) = mem_bytes {
                #[cfg(target_os = "linux")]
                clamp_setrlimit(libc::RLIMIT_AS, bytes)?;
                #[cfg(not(target_os = "linux"))]
                clamp_setrlimit(libc::RLIMIT_DATA, bytes)?;
            }
            if read_only_fs {
                clamp_setrlimit(libc::RLIMIT_FSIZE, 0)?;
            }
            Ok(())
        });
    }
    let (child, reaper) = super::reaper::spawn(&mut command)?;
    Ok(Process {
        group: child.id() as pid_t,
        child: Some(child),
        reaper,
        usage: super::ProcessResourceUsage::default(),
    })
}

pub(super) fn set_nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    let descriptor = pipe.as_raw_fd();
    // SAFETY: The pipe owns a valid descriptor, and F_GETFL takes no third argument.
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
    visit_group(group, |pid| {
        Ok(pid != group && macos_active_member(pid, group)?)
    })
}

#[cfg(target_os = "macos")]
fn visit_group(group: pid_t, mut visit: impl FnMut(pid_t) -> io::Result<bool>) -> io::Result<bool> {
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
            if visit(pid)? {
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
        *libc::__error() = 0;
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
    if result == 0 && matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
        Ok(false)
    } else if result == 0 {
        Err(error)
    } else {
        Err(io::Error::other(
            "libproc reported an incomplete process record",
        ))
    }
}
