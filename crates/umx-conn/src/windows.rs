//! Windows: owner-only named pipes, overlapped I/O for timeouts, chunk framing for the end of writes.

use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SUCCESS, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeInfo, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};

/// The most bytes one chunk carries; less on a pipe whose buffer is smaller ([`Pipe::chunk`]).
const CHUNK: usize = 64 * 1024 - 4;
/// Each pipe instance's buffers, each way.
const BUFFER: u32 = 64 * 1024;
/// How long a connect keeps trying while every pipe instance is busy.
const BUSY_WAIT: Duration = Duration::from_secs(10);

/// FNV-1a: the folder in a pipe name only has to be stable, not secret (the descriptor is the guard).
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub(crate) fn endpoint(path: &Path) -> String {
    let folder = path
        .parent()
        .map(|p| p.to_string_lossy().replace('/', "\\").to_lowercase())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(r"\\.\pipe\umx-{:016x}-{stem}", fnv(folder.as_bytes()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// An owned kernel handle.
struct Handle(HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: the handle is owned and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn event() -> io::Result<Handle> {
    // SAFETY: plain arguments; a manual-reset event, initially unset, unnamed.
    let e = unsafe { CreateEventW(null(), 1, 0, null()) };
    if e.is_null() {
        Err(last_error())
    } else {
        Ok(Handle(e))
    }
}

/// The milliseconds left until `deadline` (rounded up), or INFINITE for none.
fn millis(deadline: Option<Instant>) -> u32 {
    deadline.map_or(INFINITE, |d| {
        let left = d.saturating_duration_since(Instant::now());
        u32::try_from(left.as_nanos().div_ceil(1_000_000))
            .map_or(INFINITE - 1, |m| m.min(INFINITE - 1))
    })
}

/// Runs one overlapped read or write on `h` by `deadline`: the bytes moved, `TimedOut` if none moved in time.
fn overlapped(
    h: HANDLE,
    deadline: Option<Instant>,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let done = event()?;
    // SAFETY: OVERLAPPED is plain data; all zero is its documented initial state.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = done.0;
    if start(&mut ov) == 0 {
        // SAFETY: no arguments.
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        // SAFETY: the event lives until this function returns.
        let woke = unsafe { WaitForSingleObject(done.0, millis(deadline)) };
        if woke == WAIT_TIMEOUT {
            // SAFETY: cancels this one operation; `ov` stays alive until GetOverlappedResult below has waited.
            unsafe { CancelIoEx(h, &ov) };
        } else if woke != WAIT_OBJECT_0 {
            let e = last_error();
            // SAFETY: as above; the operation must end before `ov` goes away.
            unsafe { CancelIoEx(h, &ov) };
            let mut n = 0;
            // SAFETY: waits for the cancelled operation to finish with `ov`.
            unsafe { GetOverlappedResult(h, &ov, &mut n, 1) };
            return Err(e);
        }
    }
    let mut n = 0u32;
    // SAFETY: waits (if still running after a cancel) for the operation that owns `ov` to end.
    if unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } == 0 {
        // SAFETY: no arguments.
        return match unsafe { GetLastError() } {
            // Bytes a cancelled operation already moved still count, or the chunk framing would lose its place.
            ERROR_OPERATION_ABORTED if n > 0 => Ok(n as usize),
            ERROR_OPERATION_ABORTED => Err(ErrorKind::TimedOut.into()),
            err => Err(io::Error::from_raw_os_error(err as i32)),
        };
    }
    Ok(n as usize)
}

/// The current user's SID, held in its TOKEN_USER buffer.
struct User(Vec<u64>);

impl User {
    fn current() -> io::Result<User> {
        let mut token = null_mut();
        // SAFETY: the pseudo-handle of this process; the token handle is closed by `Handle`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_error());
        }
        let token = Handle(token);
        let mut len = 0u32;
        // SAFETY: asks only for the size.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len) };
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        // SAFETY: `buf` holds `len` bytes, 8-aligned, as TOKEN_USER needs.
        if unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        } == 0
        {
            return Err(last_error());
        }
        Ok(User(buf))
    }

    fn sid(&self) -> PSID {
        // SAFETY: the buffer was filled with a TOKEN_USER by GetTokenInformation.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn sid_string(&self) -> io::Result<String> {
        let mut text = null_mut();
        // SAFETY: the SID is valid; the string is freed with LocalFree below.
        if unsafe { ConvertSidToStringSidW(self.sid(), &mut text) } == 0 {
            return Err(last_error());
        }
        // SAFETY: a NUL-terminated wide string from the call above.
        let out = unsafe {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
        };
        // SAFETY: allocated by ConvertSidToStringSidW.
        unsafe { LocalFree(text.cast()) };
        Ok(out)
    }
}

/// A security descriptor from LocalAlloc.
struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: read-only after creation; used only as an argument to CreateNamedPipeW.
unsafe impl Send for Descriptor {}
unsafe impl Sync for Descriptor {}

impl Descriptor {
    /// Owned by the current user, who alone gets access; no inherited entries.
    fn owner_only() -> io::Result<Descriptor> {
        let sid = User::current()?.sid_string()?;
        let sddl = wide(&format!("O:{sid}D:P(A;;GA;;;{sid})"));
        let mut sd = null_mut();
        // SAFETY: a valid NUL-terminated SDDL string; the result is freed in Drop.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(last_error());
        }
        Ok(Descriptor(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

/// Refuses a pipe whose owner is not the current user (a squatter's pipe).
fn check_owner(h: &Handle) -> io::Result<()> {
    let mut owner: PSID = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the handle is open with READ_CONTROL (GENERIC_READ); `sd` is freed below.
    let err = unsafe {
        GetSecurityInfo(
            h.0,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let me = User::current();
    // SAFETY: both SIDs are valid while `sd` and `me` live.
    let ours = me
        .as_ref()
        .is_ok_and(|me| unsafe { EqualSid(owner, me.sid()) } != 0);
    // SAFETY: allocated by GetSecurityInfo.
    unsafe { LocalFree(sd) };
    me?;
    if ours {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the pipe is not owned by this user",
        ))
    }
}

/// One pipe instance waiting for a client.
struct Instance {
    pipe: Handle,
    done: Handle,
    ov: Box<OVERLAPPED>,
    pending: bool,
}

// SAFETY: the OVERLAPPED is owned by this instance and only touched under the listener's lock.
unsafe impl Send for Instance {}

impl Instance {
    fn take(mut self) -> Handle {
        self.pending = false;
        std::mem::replace(&mut self.pipe, Handle(INVALID_HANDLE_VALUE))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.pending {
            let mut n = 0;
            // SAFETY: the connect still uses `ov`; cancel it and wait for it to let go before `ov` is freed.
            unsafe {
                CancelIoEx(self.pipe.0, &*self.ov);
                GetOverlappedResult(self.pipe.0, &*self.ov, &mut n, 1);
            }
        }
    }
}

pub(crate) struct Listener {
    name: Vec<u16>,
    /// Each instance's buffer, each way: [`BUFFER`], or smaller in a test.
    buffer: u32,
    descriptor: Descriptor,
    next: Mutex<Option<Instance>>,
    nonblocking: AtomicBool,
}

impl Listener {
    pub(crate) fn bind(path: &Path) -> io::Result<Listener> {
        Listener::bind_name(&endpoint(path))
    }

    fn bind_name(name: &str) -> io::Result<Listener> {
        Listener::bind_sized(name, BUFFER)
    }

    fn bind_sized(name: &str, buffer: u32) -> io::Result<Listener> {
        let listener = Listener {
            name: wide(name),
            buffer,
            descriptor: Descriptor::owner_only()?,
            next: Mutex::new(None),
            nonblocking: AtomicBool::new(false),
        };
        let first = listener.instance(true).map_err(|e| {
            if e.kind() == ErrorKind::PermissionDenied {
                io::Error::new(ErrorKind::AddrInUse, "the pipe already exists")
            } else {
                e
            }
        })?;
        *listener.lock() = Some(first);
        Ok(listener)
    }

    fn lock(&self) -> MutexGuard<'_, Option<Instance>> {
        self.next.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn instance(&self, first: bool) -> io::Result<Instance> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        };
        let open = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        // SAFETY: a NUL-terminated name and a descriptor that outlives the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                open,
                mode,
                PIPE_UNLIMITED_INSTANCES,
                self.buffer,
                self.buffer,
                0,
                &sa,
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        let pipe = Handle(pipe);
        let done = event()?;
        // SAFETY: OVERLAPPED is plain data; all zero is its documented initial state.
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = done.0;
        Ok(Instance {
            pipe,
            done,
            ov,
            pending: false,
        })
    }

    pub(crate) fn accept(&self) -> io::Result<Stream> {
        let mut next = self.lock();
        let mut inst = loop {
            let mut inst = match next.take() {
                Some(inst) => inst,
                None => self.instance(false)?,
            };
            if inst.pending {
                break inst;
            }
            // SAFETY: `ov` is boxed and owned by `inst`, which waits for the connect before it is freed.
            if unsafe { ConnectNamedPipe(inst.pipe.0, &mut *inst.ov) } != 0 {
                break inst;
            }
            // SAFETY: no arguments.
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => break inst,
                ERROR_IO_PENDING => {
                    inst.pending = true;
                    break inst;
                }
                // A client came and went before the connect: a fresh instance listens before this one closes, so
                // the name never goes missing.
                ERROR_NO_DATA => *next = Some(self.instance(false)?),
                err => {
                    *next = self.instance(false).ok();
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
            }
        };
        if inst.pending {
            let wait = if self.nonblocking.load(Ordering::SeqCst) {
                0
            } else {
                INFINITE
            };
            // SAFETY: the event lives in `inst`.
            match unsafe { WaitForSingleObject(inst.done.0, wait) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => {
                    *next = Some(inst);
                    return Err(ErrorKind::WouldBlock.into());
                }
                _ => return Err(last_error()),
            }
            let mut n = 0;
            // SAFETY: the connect has completed; this reads its result.
            let ok = unsafe { GetOverlappedResult(inst.pipe.0, &*inst.ov, &mut n, 0) } != 0;
            inst.pending = false;
            if !ok {
                let e = last_error();
                *next = self.instance(false).ok();
                return Err(e);
            }
        }
        // Keep one instance listening, so a client never finds the name missing between accepts.
        *next = self.instance(false).ok();
        Ok(Stream::from_handle(inst.take()))
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Default)]
struct Reading {
    header: [u8; 4],
    got: usize,
    left: u32,
    ended: bool,
}

/// The write side. `write` reports only bytes that are in the pipe, as a Unix partial write does, so a caller's
/// own deadline covers every byte; nothing it was told went out waits for a later flush or shutdown.
#[derive(Default)]
struct Writing {
    /// Header bytes of the open chunk not yet in the pipe (never payload).
    pending: Vec<u8>,
    /// Payload bytes the open chunk still owes; the caller's next bytes fill them, with no new header.
    open: u32,
    ended: bool,
}

struct Pipe {
    handle: Handle,
    /// The most payload one write sends: with its 4-byte header, never more than the pipe's buffer. A pipe write
    /// bigger than the buffer waits while the reader drains it, and a timeout then cancels it part way with none of
    /// it reported (Windows CI, review of PR 101): the caller sends it again and the reader gets bytes twice. One
    /// that fits is either taken whole or cancelled before the reader sees any of it.
    chunk: usize,
    reading: Mutex<Reading>,
    writing: Mutex<Writing>,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn deadline(m: &Mutex<Option<Duration>>) -> Option<Instant> {
    lock(m).map(|d| Instant::now() + d)
}

impl Pipe {
    /// Reads raw pipe bytes; 0 once the other end has closed.
    fn raw_read(&self, buf: &mut [u8], by: Option<Instant>) -> io::Result<usize> {
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let h = self.handle.0;
        // SAFETY: `buf` outlives the operation, which `overlapped` waits for.
        match overlapped(h, by, |ov| unsafe {
            ReadFile(h, buf.as_mut_ptr(), len, null_mut(), ov)
        }) {
            Err(e)
                if matches!(
                    e.raw_os_error().map(|c| c as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                ) =>
            {
                Ok(0)
            }
            r => r,
        }
    }

    /// Writes as much of `w.pending` (header or end bytes) as goes by `by`; the bytes that went.
    fn drain(&self, w: &mut Writing, by: Option<Instant>) -> (usize, io::Result<()>) {
        let h = self.handle.0;
        let mut sent = 0;
        while !w.pending.is_empty() {
            let len = u32::try_from(w.pending.len()).unwrap_or(u32::MAX);
            let buf = w.pending.as_ptr();
            // SAFETY: `pending` is not touched until the operation, which `overlapped` waits for, has ended.
            match overlapped(h, by, |ov| unsafe {
                WriteFile(h, buf, len, null_mut(), ov)
            }) {
                Ok(0) => return (sent, Err(ErrorKind::WriteZero.into())),
                Ok(n) => {
                    w.pending.drain(..n);
                    sent += n;
                }
                Err(e) => return (sent, Err(e)),
            }
        }
        (sent, Ok(()))
    }

    fn end_writes(&self) -> io::Result<()> {
        let mut w = lock(&self.writing);
        if w.ended {
            return Ok(());
        }
        w.ended = true;
        // A chunk the caller never finished: no end chunk can follow it, so the peer sees the stream end, after the
        // bytes that went, when this end closes, as a Unix reader does after a cut-off write.
        if w.open > 0 {
            return Ok(());
        }
        w.pending.extend_from_slice(&0u32.to_le_bytes());
        let by = deadline(&self.write_timeout);
        self.drain(&mut w, by).1
    }
}

pub(crate) struct Stream(Arc<Pipe>);

static PAIRS: AtomicU64 = AtomicU64::new(0);

fn timeout(wait: Option<Duration>) -> io::Result<Option<Duration>> {
    if wait == Some(Duration::ZERO) {
        Err(io::Error::new(ErrorKind::InvalidInput, "a zero timeout"))
    } else {
        Ok(wait)
    }
}

impl Stream {
    fn from_handle(handle: Handle) -> Stream {
        let (mut out, mut into) = (0u32, 0u32);
        // SAFETY: an open pipe handle; two u32s to fill, the other outputs not asked for.
        let known =
            unsafe { GetNamedPipeInfo(handle.0, null_mut(), &mut out, &mut into, null_mut()) } != 0;
        // Zero (or unknown) is a buffer that grows as needed, so any write fits.
        let buffer = Some(out.min(into)).filter(|b| known && *b > 0);
        let chunk = buffer.map_or(CHUNK, |b| (b as usize).saturating_sub(4).clamp(1, CHUNK));
        Stream(Arc::new(Pipe {
            handle,
            chunk,
            reading: Mutex::default(),
            writing: Mutex::default(),
            read_timeout: Mutex::new(None),
            write_timeout: Mutex::new(None),
        }))
    }

    pub(crate) fn connect(path: &Path) -> io::Result<Stream> {
        Stream::connect_name(&endpoint(path))
    }

    fn connect_name(name: &str) -> io::Result<Stream> {
        let name = wide(name);
        let give_up = Instant::now() + BUSY_WAIT;
        loop {
            // SAFETY: a NUL-terminated name; SECURITY_IDENTIFICATION stops the server impersonating this client.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                let h = Handle(h);
                check_owner(&h)?;
                return Ok(Stream::from_handle(h));
            }
            // SAFETY: no arguments.
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY && Instant::now() < give_up {
                // SAFETY: a NUL-terminated name.
                unsafe { WaitNamedPipeW(name.as_ptr(), 250) };
                continue;
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }

    pub(crate) fn pair() -> io::Result<(Stream, Stream)> {
        let name = format!(
            r"\\.\pipe\umx-pair-{}-{}",
            std::process::id(),
            PAIRS.fetch_add(1, Ordering::SeqCst)
        );
        let listener = Listener::bind_name(&name)?;
        let client = Stream::connect_name(&name)?;
        Ok((listener.accept()?, client))
    }

    pub(crate) fn set_read_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        *lock(&self.0.read_timeout) = timeout(wait)?;
        Ok(())
    }

    pub(crate) fn set_write_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        *lock(&self.0.write_timeout) = timeout(wait)?;
        Ok(())
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        if nonblocking {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "a pipe stream is never nonblocking; use timeouts",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            lock(&self.0.reading).ended = true;
        }
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            self.0.end_writes()?;
        }
        Ok(())
    }

    pub(crate) fn try_clone(&self) -> io::Result<Stream> {
        Ok(Stream(Arc::clone(&self.0)))
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pipe = &self.0;
        let mut r = lock(&pipe.reading);
        if r.ended || buf.is_empty() {
            return Ok(0);
        }
        let by = deadline(&pipe.read_timeout);
        while r.left == 0 {
            let got = r.got;
            let mut header = r.header;
            let n = pipe.raw_read(&mut header[got..], by)?;
            r.header = header;
            if n == 0 {
                r.ended = true;
                return Ok(0);
            }
            r.got += n;
            if r.got == 4 {
                r.got = 0;
                r.left = u32::from_le_bytes(r.header);
                if r.left == 0 {
                    r.ended = true;
                    return Ok(0);
                }
            }
        }
        let want = buf.len().min(r.left as usize);
        let n = pipe.raw_read(&mut buf[..want], by)?;
        if n == 0 {
            r.ended = true;
            return Ok(0);
        }
        r.left -= n as u32;
        Ok(n)
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let pipe = &self.0;
        let mut w = lock(&pipe.writing);
        if w.ended {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let by = deadline(&pipe.write_timeout);
        // The open chunk's header first; a timeout here takes none of `buf`.
        if !w.pending.is_empty() {
            pipe.drain(&mut w, by).1?;
        }
        if buf.is_empty() {
            return Ok(0);
        }
        // A new chunk goes out with its header in one write; an open one takes the next bytes it owes.
        let (out, head): (std::borrow::Cow<'_, [u8]>, usize) = if w.open == 0 {
            let n = buf.len().min(pipe.chunk);
            let mut framed = Vec::with_capacity(4 + n);
            framed.extend_from_slice(&(n as u32).to_le_bytes());
            framed.extend_from_slice(&buf[..n]);
            w.open = n as u32;
            (framed.into(), 4)
        } else {
            (buf[..buf.len().min(w.open as usize)].into(), 0)
        };
        let h = pipe.handle.0;
        let len = out.len() as u32;
        let ptr = out.as_ptr();
        // SAFETY: `out` outlives the operation, which `overlapped` waits for.
        match overlapped(h, by, |ov| unsafe {
            WriteFile(h, ptr, len, null_mut(), ov)
        }) {
            Ok(k) if k > head => {
                w.open -= (k - head) as u32;
                Ok(k - head)
            }
            // Only part of the header went (a cancelled write): the rest goes first next time; none of `buf` did.
            Ok(k) if k > 0 => {
                w.pending = out[k..head].to_vec();
                Err(ErrorKind::TimedOut.into())
            }
            Ok(_) => {
                if head > 0 {
                    w.open = 0;
                }
                Err(ErrorKind::WriteZero.into())
            }
            // Nothing went out: a new chunk was never started.
            Err(e) => {
                if head > 0 {
                    w.open = 0;
                }
                Err(e)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let pipe = &self.0;
        let mut w = lock(&pipe.writing);
        let by = deadline(&pipe.write_timeout);
        pipe.drain(&mut w, by).1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review (PR 101): a reply of many chunks, written as the daemon's write_reply does (each write at most 250 ms,
    /// the whole by a long deadline), to a reader that stalls and then reads slowly, arrives whole, in order and in
    /// time once shut and dropped. The pipe's buffer is small, so a write bigger than it would wait while the reader
    /// drains it and be cancelled part way at each slice, sent again and never finish.
    #[test]
    fn a_big_reply_to_a_slow_reader_on_a_small_pipe_arrives_whole() {
        let name = format!(r"\\.\pipe\umx-test-small-{}", std::process::id());
        let listener = Listener::bind_sized(&name, 4096).unwrap();
        let client = Stream::connect_name(&name).unwrap();
        let server = listener.accept().unwrap();
        let reply: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
        let sent = reply.clone();
        let writer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut at = 0;
            while at < sent.len() {
                assert!(Instant::now() < deadline, "not all written by the deadline");
                server
                    .set_write_timeout(Some(Duration::from_millis(250)))
                    .unwrap();
                match (&server).write(&sent[at..]) {
                    Ok(0) => panic!("write zero"),
                    Ok(n) => at += n,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(e) => panic!("{e:?}"),
                }
            }
            let _ = server.shutdown(Shutdown::Both);
        });
        std::thread::sleep(Duration::from_millis(300));
        // About 80 KiB/s: slower than the writer, so writes wait on the reader and time out.
        let mut got = Vec::new();
        let mut piece = [0u8; 4096];
        loop {
            let n = (&client).read(&mut piece).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&piece[..n]);
            std::thread::sleep(Duration::from_millis(50));
        }
        writer.join().unwrap();
        assert_eq!(got.len(), reply.len(), "the reply lost or repeated bytes");
        assert!(got == reply, "the reply's bytes changed");
    }
}
