//! umx-conn: the one connection seam between umx processes (the CLI, the daemon and the view helper).
//!
//! An endpoint is named by a socket path under the umx run folder (`<home>/run/umx.sock`). On Unix that path is a
//! Unix socket and [`Stream`] is a `UnixStream`, unchanged. On Windows the path names an owner-only named pipe,
//! `\\.\pipe\umx-<hash of the folder>-<file stem>` ([`endpoint`]): its security descriptor grants only the current
//! user, remote clients are refused, the first instance is created with FILE_FLAG_FIRST_PIPE_INSTANCE so nobody can
//! hold the name first, and a client refuses a pipe owned by anyone else. The trust boundary is the user account.
//!
//! The wire ends a request with `shutdown(Write)`. A pipe has no half-close, so on Windows the stream carries its
//! bytes in length-prefixed chunks (u32, little-endian) and a zero-length chunk ends the writes; both ends go through
//! this crate, so callers see the same bytes and the same end of stream as on Unix.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

/// The name the endpoint at `path` is reached by: the path on Unix, the pipe name on Windows. For messages only.
pub fn endpoint(path: &Path) -> String {
    sys::endpoint(path)
}

/// A listening endpoint.
pub struct Listener(sys::Listener);

impl Listener {
    /// Listens at `path`. On Windows, `AddrInUse` when the pipe already exists (another daemon, or a squatter).
    pub fn bind(path: &Path) -> io::Result<Listener> {
        sys::Listener::bind(path).map(Listener)
    }

    /// Waits for the next connection. Nonblocking: `WouldBlock` when none is waiting.
    pub fn accept(&self) -> io::Result<Stream> {
        self.0.accept().map(Stream)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.set_nonblocking(nonblocking)
    }
}

/// One connection, both ways.
pub struct Stream(sys::Stream);

impl Stream {
    /// Connects to the endpoint at `path`. `NotFound` or `ConnectionRefused` when nothing listens there.
    pub fn connect(path: &Path) -> io::Result<Stream> {
        sys::Stream::connect(path).map(Stream)
    }

    /// Two connected ends, for tests and in-process use.
    pub fn pair() -> io::Result<(Stream, Stream)> {
        sys::Stream::pair().map(|(a, b)| (Stream(a), Stream(b)))
    }

    /// Each read blocks at most this long (`TimedOut` or `WouldBlock` after); None waits for ever. Zero is refused.
    pub fn set_read_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(wait)
    }

    /// Each write blocks at most this long; None waits for ever. Zero is refused.
    pub fn set_write_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(wait)
    }

    /// Windows supports only `false` (its streams never block past their timeouts).
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.set_nonblocking(nonblocking)
    }

    /// `Write` or `Both` ends this side's writes: the peer reads the end of stream after the bytes already written.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }

    /// A second handle to the same connection (shared timeouts and, on Windows, shared chunk state).
    pub fn try_clone(&self) -> io::Result<Stream> {
        self.0.try_clone().map(Stream)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.0).flush()
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.0).flush()
    }
}

#[cfg(test)]
mod tests;
