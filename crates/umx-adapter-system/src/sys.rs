//! The per-OS process calls behind the owned-tool runner (tool.rs) and the ui host.
//!
//! Unix: a tool runs in its own process group, is watched with a non-reaping waitid, and is stopped with killpg; its
//! stdout is read non-blocking. Windows: a tool runs in a Job Object that kills its whole tree when terminated or
//! closed, is watched on its process handle, and its stdout is read by a helper thread (anonymous pipes have no
//! non-blocking mode).

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd};
#[cfg(windows)]
pub(crate) use win::*;

#[cfg(unix)]
pub(crate) fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: fd is borrowed for both calls; F_GETFL/F_SETFL take no pointer arguments.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags == -1
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn exited_without_reap(pid: u32) -> io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: info is writable siginfo storage; WNOWAIT keeps our child's pid reserved.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid succeeded and siginfo was zeroed for the no-event case.
    let info = unsafe { info.assume_init() };
    #[cfg(target_os = "macos")]
    let found = info.si_pid;
    #[cfg(not(target_os = "macos"))]
    // SAFETY: waitid supplied siginfo for a child event.
    let found = unsafe { info.si_pid() };
    Ok(found != 0)
}

#[cfg(unix)]
pub(crate) fn kill_group(pgid: u32) -> io::Result<()> {
    let group = libc::pid_t::try_from(pgid).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: getpgrp has no arguments or memory preconditions.
    let ours = unsafe { libc::getpgrp() };
    if group <= 1 || group == ours {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    // Refuse to signal after an early reap; a waitable leader reserves the group id.
    let exited = exited_without_reap(pgid)?;
    // SAFETY: this is our unreaped child's group, never this process's group.
    let result = unsafe { libc::killpg(group, libc::SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH)
        || (cfg!(target_os = "macos") && exited && error.raw_os_error() == Some(libc::EPERM))
    {
        // Darwin returns EPERM for zombie-only groups. A setuid descendant may also be unsignalable;
        // bounded draining must never wait for it.
        Ok(())
    } else {
        Err(error)
    }
}

/// Prepares a tool's command: its own process group, so [`kill_group`] stops it and anything it started.
#[cfg(unix)]
pub(crate) fn own_group_command(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// After the spawn: nothing on Unix, where the group was set on the command.
#[cfg(unix)]
pub(crate) fn own_group(_child: &std::process::Child) -> io::Result<()> {
    Ok(())
}

/// A tool's stdout, read without blocking: WouldBlock when nothing is there yet, Ok(0) at the end.
#[cfg(unix)]
pub(crate) fn nonblocking_stdout(
    stdout: std::process::ChildStdout,
) -> io::Result<std::process::ChildStdout> {
    use std::os::fd::AsFd;
    set_nonblocking(stdout.as_fd())?;
    Ok(stdout)
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::io::{self, Read};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use std::os::windows::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdout, Command, ExitStatus};
    use std::sync::{Mutex, mpsc};
    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED,
        ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    use windows_sys::Win32::System::Environment::{
        FreeEnvironmentStringsW, GetEnvironmentStringsW,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, GetProcessTimes,
        INFINITE, InitializeProcThreadAttributeList, OpenProcess,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    /// Job access rights (winnt.h; windows-sys does not carry them): add a process, stop them all.
    const JOB_OBJECT_ASSIGN_PROCESS: u32 = 0x0001;
    const JOB_OBJECT_TERMINATE: u32 = 0x0008;
    const JOB_OBJECT_QUERY: u32 = 0x0004;

    /// An owned Windows handle, closed on drop.
    struct Owned(HANDLE);

    // SAFETY: a kernel handle may be used and closed from any thread.
    unsafe impl Send for Owned {}
    // SAFETY: as above; the calls made on it here are thread-safe.
    unsafe impl Sync for Owned {}

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle is ours, open, and closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Owned {
        fn new(handle: HANDLE) -> io::Result<Owned> {
            if handle.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Owned(handle))
            }
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// A Job Object: every process assigned to it, and every process they start, is stopped by [`Job::terminate`].
    pub(crate) struct Job(Owned);

    impl Job {
        /// A new job. `kill_on_close`: its processes die when the last handle to it closes (when this process
        /// exits, say). `name` (`Local\\...`) lets another process [`Job::open`] it.
        pub(crate) fn new(kill_on_close: bool, name: Option<&str>) -> io::Result<Job> {
            let name = name.map(wide);
            let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
            // SAFETY: null attributes are allowed; the name is NUL-terminated and outlives the call.
            let job = Job(Owned::new(unsafe {
                CreateJobObjectW(std::ptr::null(), name_ptr)
            })?);
            if kill_on_close {
                // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid: no limits.
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                // SAFETY: `info` is the struct this class takes, with its exact size, and outlives the call.
                let ok = unsafe {
                    SetInformationJobObject(
                        (job.0).0,
                        JobObjectExtendedLimitInformation,
                        (&raw const info).cast(),
                        size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(job)
        }

        /// The job named `name`, or None when there is none.
        pub(crate) fn open(name: &str) -> io::Result<Option<Job>> {
            let name = wide(name);
            // SAFETY: the name is NUL-terminated and outlives the call.
            let handle = unsafe {
                OpenJobObjectW(
                    JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE,
                    0,
                    name.as_ptr(),
                )
            };
            match Owned::new(handle) {
                Ok(h) => Ok(Some(Job(h))),
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(None),
                Err(e) => Err(e),
            }
        }

        pub(crate) fn assign(&self, child: &impl AsRawHandle) -> io::Result<()> {
            // SAFETY: both handles are open for the call; the child's handle is borrowed, not closed.
            let ok = unsafe { AssignProcessToJobObject((self.0).0, child.as_raw_handle()) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        /// The pids in the job, oldest first (at most 64).
        pub(crate) fn processes(&self) -> io::Result<Vec<u32>> {
            // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts, then the ids as usize, here 64 of them.
            let mut buf = [0usize; 1 + 64];
            // SAFETY: `buf` is writable, aligned for the struct and holds the size given.
            let ok = unsafe {
                QueryInformationJobObject(
                    (self.0).0,
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    size_of_val(&buf) as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the call filled the header; read its second count.
            let listed = unsafe { *buf.as_ptr().cast::<u32>().add(1) } as usize;
            Ok(buf[1..=listed.min(64)].iter().map(|&p| p as u32).collect())
        }

        /// Gives `child` a handle to this job, which keeps the job's name while the child runs: a name lasts only as
        /// long as some handle to the job is open, and the process that made the job may exit first.
        pub(crate) fn give_to(&self, child: &impl AsRawHandle) -> io::Result<()> {
            let mut theirs: HANDLE = std::ptr::null_mut();
            // SAFETY: both process handles and the job handle are open for the call; `theirs` is written on
            // success and belongs to the child (it closes when the child exits).
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    (self.0).0,
                    child.as_raw_handle(),
                    &mut theirs,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        pub(crate) fn terminate(&self) -> io::Result<()> {
            // SAFETY: the job handle is open.
            let ok = unsafe { TerminateJobObject((self.0).0, 1) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    /// The jobs of tools still owned, by pid: [`own_group`] adds one, [`kill_group`] takes it.
    static JOBS: Mutex<Vec<(u32, Job)>> = Mutex::new(Vec::new());

    /// Prepares a tool's command: no console window. Its job is made by [`own_group`] once it runs.
    pub(crate) fn own_group_command(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    /// Puts a just-spawned tool in a job that dies with this process, so [`kill_group`] stops it and its children.
    pub(crate) fn own_group(child: &Child) -> io::Result<()> {
        let job = Job::new(true, None)?;
        job.assign(child)?;
        JOBS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((child.id(), job));
        Ok(())
    }

    /// Stops a tool's job: the tool and everything it started. Err for a pid with no owned job (never one of ours,
    /// or already stopped).
    pub(crate) fn kill_group(pid: u32) -> io::Result<()> {
        let job = {
            let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
            let at = jobs
                .iter()
                .position(|(p, _)| *p == pid)
                .ok_or(io::ErrorKind::InvalidInput)?;
            jobs.swap_remove(at).1
        };
        job.terminate()
    }

    /// True once the process has exited. The caller holds the child (std keeps its handle open), so the pid is not
    /// reused before it is reaped.
    pub(crate) fn exited_without_reap(pid: u32) -> io::Result<bool> {
        // SAFETY: OpenProcess takes no pointers.
        let process = Owned::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) })?;
        // SAFETY: the handle is open; a zero timeout only polls.
        Ok(unsafe { WaitForSingleObject(process.0, 0) } == WAIT_OBJECT_0)
    }

    /// Stops one process at once (Windows has no SIGTERM). Ok when it is already gone.
    pub(crate) fn terminate_pid(pid: u32) -> io::Result<()> {
        // SAFETY: OpenProcess takes no pointers.
        let process = match Owned::new(unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) }) {
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => return Ok(()),
            other => other?,
        };
        // SAFETY: the handle is open with PROCESS_TERMINATE.
        if unsafe { TerminateProcess(process.0, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A process's creation time (100 ns ticks since 1601) and full executable path, or None when there is no
    /// such process. The pair tells a process from a later one that reused its pid.
    pub(crate) fn process_identity(pid: u32) -> io::Result<Option<(u64, PathBuf)>> {
        use std::os::windows::ffi::OsStringExt;
        // SAFETY: OpenProcess takes no pointers.
        let process =
            match Owned::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }) {
                Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                    return Ok(None);
                }
                other => other?,
            };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the handle is open; the four FILETIMEs are writable.
        let ok = unsafe {
            GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u16; 32 * 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` u16s and the call writes at most that many, setting `len` to what it wrote.
        if unsafe { QueryFullProcessImageNameW(process.0, 0, buf.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize]));
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Ok(Some((ticks, path)))
    }

    /// Fills `buf` from the system's preferred random number generator.
    pub(crate) fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
        for chunk in buf.chunks_mut(u32::MAX as usize) {
            // SAFETY: `chunk` is writable for its length; a null algorithm handle is allowed with this flag.
            let status = unsafe {
                BCryptGenRandom(
                    std::ptr::null_mut(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status != 0 {
                return Err(io::Error::other(format!("BCryptGenRandom: {status:#x}")));
            }
        }
        Ok(())
    }

    /// A process started by [`spawn_detached`]: its pid and a handle to it, closed on drop (the process runs on).
    pub(crate) struct Detached {
        pid: u32,
        process: Owned,
    }

    impl Detached {
        pub(crate) fn id(&self) -> u32 {
            self.pid
        }

        fn exit_code(&self, wait_ms: u32) -> io::Result<Option<ExitStatus>> {
            // SAFETY: the process handle is open.
            match unsafe { WaitForSingleObject(self.process.0, wait_ms) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Ok(None),
                _ => return Err(io::Error::last_os_error()),
            }
            let mut code = 0u32;
            // SAFETY: the handle is open and `code` is written on success.
            if unsafe { GetExitCodeProcess(self.process.0, &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(ExitStatus::from_raw(code)))
        }

        pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.exit_code(0)
        }

        pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
            self.exit_code(INFINITE)?
                .ok_or_else(|| io::Error::other("the process did not end"))
        }

        pub(crate) fn kill(&mut self) -> io::Result<()> {
            // SAFETY: the process handle is open, with terminate access (it is the creator's handle).
            if unsafe { TerminateProcess(self.process.0, 1) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl AsRawHandle for Detached {
        fn as_raw_handle(&self) -> RawHandle {
            self.process.0
        }
    }

    /// An inheritable copy of `handle`, for one child's standard handle; closed on drop.
    fn inheritable(handle: HANDLE) -> io::Result<Owned> {
        let mut copy: HANDLE = std::ptr::null_mut();
        // SAFETY: `handle` is open in this process; `copy` is written on success and owned by the result.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle,
                GetCurrentProcess(),
                &mut copy,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Owned(copy))
        }
    }

    /// One argument in the command line CreateProcess parses back (the C runtime's rules): quoted when it is empty or
    /// holds a space, tab or quote, with a quote and the backslashes before it escaped.
    fn push_arg(line: &mut Vec<u16>, arg: &OsStr, always_quote: bool) {
        let wide: Vec<u16> = arg.encode_wide().collect();
        let plain = !wide.is_empty() && !wide.iter().any(|&c| c == 32 || c == 9 || c == 34);
        if plain && !always_quote {
            line.extend(&wide);
            return;
        }
        line.push(34);
        let mut slashes = 0;
        for &c in &wide {
            if c == 92 {
                slashes += 1;
            } else {
                if c == 34 {
                    line.extend(std::iter::repeat_n(92, slashes + 1));
                }
                slashes = 0;
            }
            line.push(c);
        }
        line.extend(std::iter::repeat_n(92, slashes));
        line.push(34);
    }

    /// The child's environment block: this process's, with the command's own settings over it (case-insensitive
    /// names, as Windows has them), sorted by name. Read with GetEnvironmentStringsW to copy it whole, as a spawn
    /// would; nothing here decides on a value.
    fn environment(command: &Command) -> io::Result<Vec<u16>> {
        let mut vars: Vec<Vec<u16>> = Vec::new();
        // SAFETY: the block is this process's, NUL-separated and ended by an empty string; read before it is freed.
        unsafe {
            let block = GetEnvironmentStringsW();
            if block.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut at = block;
            loop {
                let mut len = 0;
                while *at.add(len) != 0 {
                    len += 1;
                }
                if len == 0 {
                    break;
                }
                vars.push(std::slice::from_raw_parts(at, len).to_vec());
                at = at.add(len + 1);
            }
            FreeEnvironmentStringsW(block);
        }
        let upper = |w: &[u16]| String::from_utf16_lossy(w).to_uppercase();
        // A name ends at the first '=' after its first character: "=C:=C:\x" is named "=C:".
        let name_of = |var: &[u16]| {
            let end = var
                .iter()
                .skip(1)
                .position(|&c| c == 61)
                .map_or(var.len(), |i| i + 1);
            upper(&var[..end])
        };
        for (name, value) in command.get_envs() {
            let key = upper(&name.encode_wide().collect::<Vec<_>>());
            vars.retain(|var| name_of(var) != key);
            if let Some(value) = value {
                let mut var: Vec<u16> = name.encode_wide().collect();
                var.push(61);
                var.extend(value.encode_wide());
                vars.push(var);
            }
        }
        vars.sort_by_cached_key(|var| name_of(var));
        let mut out = Vec::new();
        for var in vars {
            out.extend(var);
            out.push(0);
        }
        out.push(0);
        Ok(out)
    }

    /// Starts `command`'s program, arguments and environment as a long-lived process: no console, a process group of
    /// its own and, where the parent's job allows it, outside that job, so it outlives the terminal that started it.
    /// Its stdin is NUL and its stdout and stderr go to `output` (NUL when none); `command`'s own Stdio and current
    /// folder are not used.
    ///
    /// It inherits those three handles and nothing else (PROC_THREAD_ATTRIBUTE_HANDLE_LIST). A plain spawn passes on
    /// every inheritable handle this process holds, and this process was itself started holding its caller's (a
    /// shell or an agent's harness that captures the output): the long-lived child would keep that caller's pipe
    /// open, and the caller would wait for it to exit.
    pub(crate) fn spawn_detached(
        command: &Command,
        output: Option<&std::fs::File>,
    ) -> io::Result<Detached> {
        let nul_in = std::fs::File::open("NUL")?;
        let nul_out = std::fs::OpenOptions::new().write(true).open("NUL")?;
        let out = output.unwrap_or(&nul_out);
        let stdin = inheritable(nul_in.as_raw_handle())?;
        let stdout = inheritable(out.as_raw_handle())?;
        let stderr = inheritable(out.as_raw_handle())?;
        let handles = [stdin.0, stdout.0, stderr.0];

        let program = command.get_program();
        let mut line = Vec::new();
        push_arg(&mut line, program, true);
        for arg in command.get_args() {
            line.push(32);
            push_arg(&mut line, arg, false);
        }
        line.push(0);
        let application: Option<Vec<u16>> = std::path::Path::new(program)
            .is_absolute()
            .then(|| program.encode_wide().chain(Some(0)).collect());
        let mut env = environment(command)?;

        let mut size = 0usize;
        // SAFETY: a size query: no list is written, and `size` receives the bytes one attribute needs.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        let mut list = vec![0u64; size.div_ceil(8).max(1)];
        let list_ptr = list.as_mut_ptr().cast::<core::ffi::c_void>();
        // SAFETY: `list` holds at least `size` bytes, 8-aligned, and lives until DeleteProcThreadAttributeList.
        if unsafe { InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        struct List(*mut core::ffi::c_void);
        impl Drop for List {
            fn drop(&mut self) {
                // SAFETY: initialised above and deleted once, here.
                unsafe { DeleteProcThreadAttributeList(self.0) };
            }
        }
        let _list = List(list_ptr);
        // SAFETY: `handles` is open, inheritable and outlives CreateProcessW below, as the attribute requires.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(&handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: plain data; zero is valid for every field.
        let mut info: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        info.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdInput = stdin.0;
        info.StartupInfo.hStdOutput = stdout.0;
        info.StartupInfo.hStdError = stderr.0;
        info.lpAttributeList = list_ptr;
        let flags = EXTENDED_STARTUPINFO_PRESENT
            | CREATE_UNICODE_ENVIRONMENT
            | CREATE_NO_WINDOW
            | CREATE_NEW_PROCESS_GROUP;
        let mut spawn = |flags| {
            // SAFETY: plain data; zero is valid.
            let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: every pointer is valid for the call: the NUL-ended application name and command line (which
            // CreateProcessW may write to), the environment block, and `info` with its attribute list and handles.
            let ok = unsafe {
                CreateProcessW(
                    application
                        .as_ref()
                        .map_or(std::ptr::null(), |a| a.as_ptr()),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    flags,
                    env.as_mut_ptr().cast(),
                    std::ptr::null(),
                    &info.StartupInfo,
                    &mut process,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(process)
            }
        };
        let process = match spawn(flags | CREATE_BREAKAWAY_FROM_JOB) {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => spawn(flags),
            other => other,
        }?;
        drop(Owned(process.hThread));
        Ok(Detached {
            pid: process.dwProcessId,
            process: Owned(process.hProcess),
        })
    }

    /// A tool's stdout, read by a helper thread so it never blocks: WouldBlock when nothing is there yet, Ok(0) at
    /// the end. The thread ends when the pipe closes, which stopping the tool's job ensures.
    pub(crate) fn nonblocking_stdout(stdout: ChildStdout) -> io::Result<PipeReader> {
        let (send, chunks) = mpsc::channel();
        std::thread::Builder::new()
            .name("umx-tool-stdout".into())
            .spawn(move || {
                let mut stdout = stdout;
                let mut buf = vec![0u8; 8192];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if send.send(Ok(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            let _ = send.send(Err(e));
                            break;
                        }
                    }
                }
            })?;
        Ok(PipeReader {
            chunks,
            held: Vec::new(),
            at: 0,
        })
    }

    pub(crate) struct PipeReader {
        chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
        held: Vec<u8>,
        at: usize,
    }

    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.at == self.held.len() {
                match self.chunks.try_recv() {
                    Ok(chunk) => {
                        self.held = chunk?;
                        self.at = 0;
                    }
                    Err(mpsc::TryRecvError::Empty) => return Err(io::ErrorKind::WouldBlock.into()),
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(0),
                }
            }
            let n = out.len().min(self.held.len() - self.at);
            out[..n].copy_from_slice(&self.held[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
}

#[cfg(all(test, unix))] // drives /usr/bin/true in a Unix process group
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn an_exited_owned_group_is_cleaned_before_the_leader_is_reaped() {
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while !exited_without_reap(child.id()).unwrap() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(exited_without_reap(child.id()).unwrap());
        let stopped = kill_group(child.id());
        let status = child.wait().unwrap();
        stopped.expect("an owned zombie-only group is harmless, including Darwin EPERM");
        assert!(status.success());
        assert!(
            kill_group(child.id()).is_err(),
            "a reaped leader is not owned"
        );
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    /// A shell or an agent's harness starts umx holding the write end of the pipe it captures, inheritable. A daemon
    /// umx starts must not hold it too: the caller reads to end of file, so it would wait until the daemon exits.
    #[test]
    fn a_detached_child_holds_no_inheritable_handle_of_its_parent() {
        let (mut reader, writer) = std::io::pipe().unwrap();
        // SAFETY: the handle is the open write end; only its inherit flag changes.
        let ok = unsafe {
            SetHandleInformation(
                writer.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        let mut ping = Command::new(r"C:\Windows\System32\PING.EXE");
        ping.args(["-n", "30", "127.0.0.1"]);
        let mut child = spawn_detached(&ping, None).unwrap();
        drop(writer);
        let (done, got) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = done.send(reader.read_to_end(&mut buf).map(|_| buf.len()));
        });
        let eof = got.recv_timeout(Duration::from_secs(10));
        let running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            running,
            "the child exited before the check, so it proves nothing"
        );
        assert!(
            matches!(eof, Ok(Ok(0))),
            "the parent's pipe stayed open while the detached child ran: {eof:?}"
        );
    }

    /// The program gets the command's arguments (one with a space, quoted) and environment, and writes to the file.
    #[test]
    fn a_detached_child_gets_its_arguments_environment_and_output_file() {
        let path = std::env::temp_dir().join(format!("umx-detach-{}.txt", std::process::id()));
        let out = std::fs::File::create(&path).unwrap();
        let mut cmd = Command::new(r"C:\Windows\System32\cmd.exe");
        cmd.args(["/d", "/c", "echo", "%UMX_DETACH_TEST%", "x y"])
            .env("UMX_DETACH_TEST", "a b");
        let mut child = spawn_detached(&cmd, Some(&out)).unwrap();
        let status = child.wait().unwrap();
        drop(out);
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(status.success(), "{status:?}");
        assert_eq!(text.trim_end(), r#"a b "x y""#);
    }
}
