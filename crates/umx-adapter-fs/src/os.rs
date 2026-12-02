//! The per-OS parts of the fs adapters, kept here so the rest of the crate reads the same on every OS.
//!
//! Unix: owner and mode bits, O_NOFOLLOW opens, (device, inode) identity, statvfs, exclusive rename, folder fsync.
//! Windows (ruling 7): umx's files inherit the profile's ACL, so there are no owner or mode bits to check or set:
//! [`uid`] and [`current_uid`] are both 0 and [`mode`] reads as owner-only. A no-follow open is
//! FILE_FLAG_OPEN_REPARSE_POINT with the link refused on the handle; a held folder is opened without delete
//! sharing, so it cannot be renamed or removed while it is listed. NTFS journals renames, so a folder sync is a
//! no-op.

use std::fs;
use std::io;
use std::path::Path;

/// The owner of `meta`'s file, compared with [`current_uid`].
#[cfg(unix)]
pub(crate) fn uid(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::uid(meta)
}

/// The current user's id. With [`available_bytes`] and [`rename_exclusive`], one of this crate's libc wrappers
/// (rules.toml [owned] libc).
#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid takes no arguments, cannot fail and reads no memory of ours.
    unsafe { libc::getuid() }
}

/// The permission bits of `meta`'s file.
#[cfg(unix)]
pub(crate) fn mode(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(meta)
}

#[cfg(windows)]
pub(crate) fn uid(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(windows)]
pub(crate) fn current_uid() -> u32 {
    0
}

/// Owner-only (0700 for a folder, 0600 for anything else): the profile's ACL is the boundary.
#[cfg(windows)]
pub(crate) fn mode(meta: &fs::Metadata) -> u32 {
    if meta.is_dir() { 0o700 } else { 0o600 }
}

/// Sets the mode a new file or folder is created with (before the umask). Nothing on Windows.
pub(crate) fn create_mode(options: &mut fs::OpenOptions, mode: u32) {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, mode);
    #[cfg(windows)]
    let _ = (options, mode);
}

/// As [`create_mode`], for a folder.
pub(crate) fn dir_mode(builder: &mut fs::DirBuilder, mode: u32) {
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, mode);
    #[cfg(windows)]
    let _ = (builder, mode);
}

/// Opens never through a link and never waiting (a FIFO): O_NOFOLLOW and O_NONBLOCK, plus O_DIRECTORY for a folder.
/// On Windows a link is opened as itself (FILE_FLAG_OPEN_REPARSE_POINT), so the caller must refuse a handle whose
/// metadata is a symlink ([`fs::FileType::is_symlink`]); a folder is held without delete sharing.
pub(crate) fn no_follow(options: &mut fs::OpenOptions, folder: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = if folder { libc::O_DIRECTORY } else { 0 };
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
        if folder {
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
    }
}

/// True if a [`no_follow`] open failed because the path is a link (ELOOP). Never on Windows, where the link opens.
pub(crate) fn is_link_refusal(e: &io::Error) -> bool {
    #[cfg(unix)]
    let link = e.raw_os_error() == Some(libc::ELOOP);
    #[cfg(windows)]
    let link = {
        let _ = e;
        false
    };
    link
}

/// A folder opened to be listed, never through a link, with its metadata from the handle: Err when `dir` is a link
/// (ELOOP on Unix) or not a folder (NotADirectory). On Windows the handle keeps the folder from being renamed or
/// removed until it is dropped.
pub(crate) fn hold_folder(dir: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    no_follow(&mut options, true);
    let handle = options.open(dir)?;
    let held = handle.metadata()?;
    #[cfg(windows)]
    if held.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a link"));
    } else if !held.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok((handle, held))
}

/// A file's identity, to see a folder swapped while it was listed: (device, inode) on Unix. On Windows a held
/// folder cannot be swapped ([`no_follow`]), so every folder has the one identity.
pub(crate) fn file_id(meta: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        (0, 0)
    }
}

/// The F144 stamp parts of a file's metadata. Unix: (device, inode, size, mtime ns, ctime ns); a rename or a touch
/// moves ctime. Windows: (0, 0, size, last write, creation), in 100 ns ticks; a rewrite moves the last write time.
pub(crate) fn stamp_parts(meta: &fs::Metadata) -> [u64; 5] {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ns = |secs: i64, nsec: i64| {
            (secs as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(nsec as u64)
        };
        [
            meta.dev(),
            meta.ino(),
            meta.size(),
            ns(meta.mtime(), meta.mtime_nsec()),
            ns(meta.ctime(), meta.ctime_nsec()),
        ]
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        [
            0,
            0,
            meta.file_size(),
            meta.last_write_time(),
            meta.creation_time(),
        ]
    }
}

/// Makes renames and new names in `folder` durable: fsync on the folder. A no-op on Windows (NTFS journals them,
/// and a folder cannot be opened for a flush without write access).
pub(crate) fn sync_folder(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(folder)?.sync_all()?;
    #[cfg(windows)]
    let _ = folder;
    Ok(())
}

/// rename over what is at `to`. Windows refuses it while another process holds `to` open without delete sharing
/// (a virus scanner or the search indexer, for a moment), so there it tries again for up to a second.
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        let busy = |e: &io::Error| matches!(e.raw_os_error(), Some(5 | 32 | 33));
        for _ in 0..20 {
            match fs::rename(from, to) {
                Err(e) if busy(&e) => std::thread::sleep(std::time::Duration::from_millis(50)),
                other => return other,
            }
        }
    }
    fs::rename(from, to)
}

/// Bytes free for this user on the file system holding `path`: statvfs's available blocks times the fragment
/// size on Unix, GetDiskFreeSpaceExW's caller-available bytes on Windows.
pub(crate) fn available_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path with a NUL byte"))?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `c` is a valid NUL-terminated path and `stat` is written by statvfs before it is read.
        let rc = unsafe { libc::statvfs(c.as_ptr(), stat.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: statvfs returned 0, so it filled `stat`.
        let stat = unsafe { stat.assume_init() };
        // The field types differ by platform (f_bavail is u32 on macOS, u64 on Linux), so a cast is a no-op on some.
        #[allow(clippy::unnecessary_cast)]
        let (blocks, size) = (stat.f_bavail as u64, stat.f_frsize as u64);
        Ok(blocks.saturating_mul(size))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide = wide(path)?;
        let mut free = 0u64;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that lives past the call; `free` is a valid u64 to write;
        // the two other outputs may be null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }
}

/// rename that never replaces what is at `to`, in one call, so a folder made there after the checks is refused,
/// never replaced (review R24): `renamex_np(RENAME_EXCL)` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux,
/// MoveFileExW without MOVEFILE_REPLACE_EXISTING on Windows. Ok(false) when this system or file system has no such
/// rename.
pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        #[cfg(target_os = "macos")]
        // SAFETY: both are NUL-terminated paths that live past the call.
        let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        // SAFETY: as above; AT_FDCWD makes both paths relative to the working folder, as rename(2) does.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let rc: i32 = {
            let _ = (&from, &to);
            return Ok(false);
        };
        if rc == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINVAL | libc::ENOTSUP | libc::ENOSYS) => Ok(false),
            _ => Err(e),
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: both are NUL-terminated UTF-16 paths that live past the call. Flags 0: never replace, same volume
        // only (a cross-volume move fails with ERROR_NOT_SAME_DEVICE, which std reads as CrossesDevices).
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
            Ok(true)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// A path as a NUL-terminated UTF-16 string for a Windows call; Err if it holds a NUL.
#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut out: Vec<u16> = path.as_os_str().encode_wide().collect();
    if out.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path with a NUL byte",
        ));
    }
    out.push(0);
    Ok(out)
}
