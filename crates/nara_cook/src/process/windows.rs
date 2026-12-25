use std::{
    env,
    ffi::{OsStr, OsString, c_void},
    io::{self, PipeReader, PipeWriter, Read},
    mem::{offset_of, size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::ExitStatus,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HANDLE,
        HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Pipes::PeekNamedPipe,
        Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, OpenProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use nara_core::vfs::encode_wide_nul;

use crate::windows_command_line::encode_command_line;

pub(super) struct Process {
    job: Option<OwnedHandle>,
    leader: OwnedHandle,
    terminating_members: Vec<OwnedHandle>,
}

impl Process {
    pub(super) fn leader_exited(&mut self) -> io::Result<bool> {
        wait_for_exit(&self.leader, 0)
    }

    pub(super) fn reap_if_idle(&mut self) -> io::Result<Option<ExitStatus>> {
        let job = self.job.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        if active_processes(job)? > 0 {
            return Ok(None);
        }
        // Job accounting can reach zero while a terminating descendant's process handle is
        // still unsignaled. Wait for the members we observed before requesting termination.
        for member in &self.terminating_members {
            if !wait_for_exit(member, 0)? {
                return Ok(None);
            }
        }
        let mut code = 0;
        // SAFETY: The leader was observed exited and `code` is writable for one DWORD.
        check(unsafe { GetExitCodeProcess(self.leader.as_raw_handle(), &mut code) })?;
        Ok(Some(ExitStatus::from_raw(code)))
    }

    pub(super) fn terminate(&mut self, _force: bool) -> io::Result<()> {
        let job = self.job.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let observation =
            member_handles(job).map(|members| self.terminating_members.extend(members));
        // SAFETY: The non-inheritable Job handle is valid for the termination call.
        check(unsafe { TerminateJobObject(job.as_raw_handle(), 1) })?;
        observation
    }

    pub(super) fn resource_usage(&self) -> super::ProcessResourceUsage {
        let Some(job) = self.job.as_ref() else {
            return super::ProcessResourceUsage::default();
        };
        let mut extended = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let peak_memory_bytes = unsafe {
            (QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut extended).cast(),
                size_of_val(&extended) as u32,
                null_mut(),
            ) != 0)
                .then_some(extended.PeakJobMemoryUsed as u64)
        };
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let cpu_time_ms = unsafe {
            (QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast(),
                size_of_val(&accounting) as u32,
                null_mut(),
            ) != 0)
                // TotalUserTime is in 100-nanosecond ticks.
                .then_some((accounting.TotalUserTime.max(0) as u64) / 10_000)
        };
        super::ProcessResourceUsage {
            peak_memory_bytes,
            cpu_time_ms,
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            if let Ok(members) = member_handles(&job) {
                self.terminating_members.extend(members);
            }
            drop(job);
        }
        // Closing the last Job handle requests termination. Share one grace period across
        // the entire process tree, even if the supervisor already timed out killing it.
        let deadline = Instant::now() + Duration::from_millis(500);
        for process in std::iter::once(&self.leader).chain(&self.terminating_members) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = wait_for_exit(process, remaining.as_millis() as u32);
        }
    }
}

fn wait_for_exit(process: &OwnedHandle, timeout: u32) -> io::Result<bool> {
    // SAFETY: The owned process handle remains valid for the wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), timeout) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn member_handles(job: &OwnedHandle) -> io::Result<Vec<OwnedHandle>> {
    let header_words =
        offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let mut slots = (active_processes(job)? as usize).max(1);
    let ids = loop {
        let mut storage = vec![0usize; header_words + slots];
        let size = u32::try_from(size_of_val(storage.as_slice()))
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let list = storage
            .as_mut_ptr()
            .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        // SAFETY: The aligned buffer covers the header and `slots` process IDs.
        let result = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                list.cast(),
                size,
                null_mut(),
            )
        };
        match check(result) {
            Ok(()) => {
                // SAFETY: A successful query initialized the header and listed IDs.
                let count = unsafe { (*list).NumberOfProcessIdsInList } as usize;
                storage.truncate(header_words + count.min(slots));
                break storage;
            }
            Err(error) if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) => {
                slots = slots.checked_mul(2).ok_or(io::ErrorKind::InvalidData)?;
            }
            Err(error) => return Err(error),
        }
    };
    let mut members = Vec::new();
    for id in ids.into_iter().skip(header_words) {
        // SAFETY: OpenProcess takes the numeric ID and returns a new handle on success.
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                id as u32,
            )
        };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_INVALID_PARAMETER | ERROR_ACCESS_DENIED)
            ) {
                continue;
            }
            return Err(error);
        }
        // SAFETY: Successful OpenProcess transferred the handle. Recheck membership in case
        // this process exited after enumeration and Windows reused its ID before OpenProcess.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut member = 0;
        // SAFETY: Both handles are owned and `member` is writable for one BOOL.
        check(unsafe {
            IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut member)
        })?;
        if member != 0 {
            members.push(process);
        }
    }
    Ok(members)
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
    let application = encode_wide_nul(executable)?;
    let directory = encode_wide_nul(directory)?;
    let mut command_line = encode_command_line(executable, arguments)?;
    let environment = (!environment.is_empty())
        .then(|| environment_block(environment))
        .transpose()?;
    let job = create_job(limits)?;
    let inherited = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    for handle in inherited {
        // SAFETY: These three child ends remain exclusively owned during process creation.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let jobs = [job.as_raw_handle()];
    let attributes = Attributes::new(&jobs, &inherited)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: inherited[0],
            hStdOutput: inherited[1],
            hStdError: inherited[2],
            ..Default::default()
        },
        lpAttributeList: attributes.pointer,
    };
    let mut information = PROCESS_INFORMATION::default();
    // SAFETY: All pointers refer to live storage of the required sizes. The attribute list assigns
    // the process to the Job during creation, before any of its instructions can execute.
    check(unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment
                .as_ref()
                .map_or(null(), |block| block.as_ptr().cast()),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut information,
        )
    })?;
    // SAFETY: Successful CreateProcessW transfers ownership of both handles to this caller.
    let (leader, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(information.hProcess),
            OwnedHandle::from_raw_handle(information.hThread),
        )
    };
    drop(thread);
    Ok(Process {
        job: Some(job),
        leader,
        terminating_members: Vec::new(),
    })
}

fn environment_block(overrides: &[(&str, &OsStr)]) -> io::Result<Vec<u16>> {
    let mut variables: Vec<_> = env::vars_os()
        .filter(|(name, _)| {
            !overrides
                .iter()
                .any(|(key, _)| name.eq_ignore_ascii_case(key))
        })
        .collect();
    variables.extend(
        overrides
            .iter()
            .map(|(key, value)| (OsString::from(key), value.to_os_string())),
    );
    variables.sort_by_cached_key(|(name, _)| {
        name.to_ascii_uppercase().encode_wide().collect::<Vec<_>>()
    });
    let mut block = Vec::new();
    for (mut name, value) in variables {
        name.push("=");
        name.push(value);
        block.extend(encode_wide_nul(&name)?);
    }
    block.push(0);
    Ok(block)
}

pub(super) fn read_pipe(reader: &mut PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    let mut available = 0;
    // SAFETY: Peek writes only the available byte count. This is the pipe's sole reader.
    let result = unsafe {
        PeekNamedPipe(
            reader.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if let Err(error) = check(result) {
        return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let count = (available as usize).min(buffer.len());
    reader.read(&mut buffer[..count])
}

fn create_job(spec: Option<&super::ProcessLimits>) -> io::Result<OwnedHandle> {
    // SAFETY: Null arguments create an unnamed, non-inheritable Job.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The successful call transferred ownership of the Job handle.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(spec) = spec {
        if let Some(memory) = spec.memory_bytes {
            let cap = usize::try_from(memory).unwrap_or(usize::MAX);
            flags |= JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            limits.JobMemoryLimit = cap;
            limits.ProcessMemoryLimit = cap;
        }
        if let Some(cpu_secs) = spec.cpu_time_secs {
            flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
            limits.BasicLimitInformation.PerProcessUserTimeLimit =
                i64::try_from(cpu_secs.saturating_mul(10_000_000)).unwrap_or(i64::MAX);
        }
        if let Some(max_procs) = spec.max_active_processes {
            flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            limits.BasicLimitInformation.ActiveProcessLimit = max_procs.max(1);
        }
    }
    limits.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: `limits` has the layout and size required by this information class.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

fn active_processes(job: &OwnedHandle) -> io::Result<u32> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: `accounting` is writable and has the size required by this information class.
    check(unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut accounting).cast(),
            size_of_val(&accounting) as u32,
            null_mut(),
        )
    })?;
    Ok(accounting.ActiveProcesses)
}

struct Attributes<'handles> {
    pointer: *mut c_void,
    _storage: Vec<usize>,
    _handles: (&'handles [HANDLE; 1], &'handles [HANDLE; 3]),
}

impl<'handles> Attributes<'handles> {
    fn new(jobs: &'handles [HANDLE; 1], inherited: &'handles [HANDLE; 3]) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: A null list queries the allocation size into `bytes`.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
        let pointer = storage.as_mut_ptr().cast();
        // SAFETY: The storage is pointer-aligned and holds at least the requested byte count.
        check(unsafe { InitializeProcThreadAttributeList(pointer, 2, 0, &mut bytes) })?;
        let attributes = Self {
            pointer,
            _storage: storage,
            _handles: (jobs, inherited),
        };
        for (kind, handles) in [
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs.as_slice()),
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited.as_slice()),
        ] {
            // SAFETY: The initialized list only borrows handle values that outlive it.
            check(unsafe {
                UpdateProcThreadAttribute(
                    pointer,
                    0,
                    kind as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    null_mut(),
                    null_mut(),
                )
            })?;
        }
        Ok(attributes)
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: The list is initialized and its storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.pointer) };
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
