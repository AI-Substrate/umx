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
    use std::io::{self, Read};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, ChildStdout, Command};
    use std::sync::{Mutex, mpsc};
    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_FILE_NOT_FOUND,
        ERROR_INVALID_PARAMETER, FILETIME, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetCurrentProcess,
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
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

        pub(crate) fn assign(&self, child: &Child) -> io::Result<()> {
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
        pub(crate) fn give_to(&self, child: &Child) -> io::Result<()> {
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

    /// Starts `command` with no console and outside this process's console group and, where the parent's job
    /// allows it, outside that job too, so it outlives the terminal that started it.
    pub(crate) fn spawn_detached(command: &mut Command) -> io::Result<Child> {
        // A spawn inherits every inheritable handle, so a long-lived child would also hold this process's own
        // stdin, stdout and stderr (a caller's pipe), and that caller would wait for the child to exit. The command's
        // own Stdio are made inheritable for it anyway.
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle takes no pointers; a null or invalid handle is skipped.
            let handle = unsafe { GetStdHandle(which) };
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                // SAFETY: the handle is this process's open std handle; only its inherit flag changes.
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            }
        }
        let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        match command
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                command.creation_flags(flags).spawn()
            }
            other => other,
        }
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
