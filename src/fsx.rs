//! Filesystem checks shared by the launcher, including Windows junctions.
use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
};

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub(crate) fn linked_location(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(is_link(&meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Resolve links in an absolute path, preserving components that do not exist yet.
pub(crate) fn resolve_path(path: &Path) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, ensure};

    ensure!(path.is_absolute(), "Choose an absolute folder path.");
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(fs::canonicalize(path)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().context("Invalid folder.")?;
            Ok(resolve_path(parent)?.join(path.file_name().context("Invalid folder name.")?))
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn direct(path: &Path) -> bool {
    path.is_absolute()
        && path
            .ancestors()
            .all(|p| fs::symlink_metadata(p).is_ok_and(|m| !is_link(&m)))
}

/// The path an open file was reached at, spelled as fs::canonicalize spells it (which asks
/// Windows the same way): every link on the way resolved.
#[cfg(windows)]
pub(crate) fn final_path(handle: &File) -> io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };
    let mut buffer = vec![0u16; 512];
    loop {
        let size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // Windows writes at most size characters into the buffer.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                handle.as_raw_handle(),
                buffer.as_mut_ptr(),
                size,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        match written {
            0 => return Err(io::Error::last_os_error()),
            // (too small: the size needed, its terminating zero included)
            needed if needed >= buffer.len() => buffer.resize(needed, 0),
            length => return Ok(std::ffi::OsString::from_wide(&buffer[..length]).into()),
        }
    }
}

/// The path an open file was reached at, every link on the way resolved (Linux's /proc names it).
#[cfg(not(windows))]
pub(crate) fn final_path(handle: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd()))
}

/// Opens the regular file at `path` to read, only when that is where it really is: a link at its
/// name is not followed, and a folder on the way swapped for a link after `path` was checked
/// leads elsewhere, which refuses it. `path` is spelled with every link resolved
/// (`fs::canonicalize`), as the opened file's own path is.
pub(crate) fn open_in_place(path: &Path) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = open.open(path)?;
    let meta = file.metadata()?;
    if meta.is_file() && !is_link(&meta) && same_place(&plain(&final_path(&file)?), &plain(path)) {
        Ok(file)
    } else {
        Err(io::Error::other(
            "it is no longer a regular file in its folder",
        ))
    }
}

/// Whether two resolved paths name the same place. Windows names are not case-sensitive, so
/// `Logs` there is `logs`.
fn same_place(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.components().count() == b.components().count()
            && a.components()
                .zip(b.components())
                .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// The plain spelling of a Windows path: `X:\...` for the verbatim `\\?\X:\...` that
/// `fs::canonicalize` and a junction's target give, `\\server\share\...` for `\\?\UNC\server\share\...`;
/// paths that require verbatim semantics are kept. Folders are saved and passed on in this spelling: clang, run by
/// longshot-builder in the build files folder, finds no header from a verbatim path (#297).
pub(crate) fn plain(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::{os::windows::ffi::OsStrExt as _, path::PathBuf};
        let Some(text) = path.to_str() else {
            return Cow::Borrowed(path);
        };
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let candidate = if let Some(unc) = rest.strip_prefix(r"UNC\") {
                ordinary_components(unc).then(|| PathBuf::from(format!(r"\\{unc}")))
            } else if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && rest.get(1..3) == Some(r":\")
                && ordinary_components(&rest[3..])
            {
                Some(PathBuf::from(rest))
            } else {
                None
            };
            if let Some(candidate) = candidate
                && candidate.as_os_str().encode_wide().count() < 260
            {
                return Cow::Owned(candidate);
            }
        }
    }
    Cow::Borrowed(path)
}

#[cfg(windows)]
fn ordinary_components(tail: &str) -> bool {
    tail.trim_end_matches('\\').split('\\').all(|part| {
        if part.ends_with(['.', ' ']) || part.chars().any(|c| c < ' ' || "<>:\"/|?*".contains(c)) {
            return false;
        }
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ');
        let stem = stem.to_ascii_uppercase();
        let device_port = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n));
        !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) && !device_port
    })
}

/// Compare already-resolved paths in both directions.
pub(crate) fn overlaps(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(crate) enum LockMode {
    Exclusive,
    Shared,
}

/// Release the OS lock explicitly, even when a child briefly inherits the
/// descriptor between fork and exec.
pub(crate) struct FileLease(pub(crate) File);

impl FileLease {
    pub(crate) fn try_acquire(file: File, mode: LockMode) -> Result<Self, TryLockError> {
        match mode {
            LockMode::Exclusive => file.try_lock()?,
            LockMode::Shared => file.try_lock_shared()?,
        }
        Ok(Self(file))
    }

    pub(crate) fn try_open(path: &Path, options: &OpenOptions, mode: LockMode) -> io::Result<Self> {
        Ok(Self::try_acquire(options.open(path)?, mode)?)
    }
}

impl Drop for FileLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A small text file read through one handle: a regular file, never a pipe or a
/// device, read at most `limit` bytes, optionally refusing a last-component symlink.
#[cfg(not(windows))]
pub(crate) fn read_text(path: &Path, follow: bool, limit: usize) -> Option<String> {
    let file = open_small(path, follow)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
        return None;
    }
    let mut text = String::new();
    use std::io::Read;
    (&file)
        .take(limit as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= limit).then_some(text)
}

/// The handle [`read_text`] reads through, for a caller that must act on the very
/// file it checked.
pub(crate) fn open_small(path: &Path, follow: bool) -> Option<File> {
    // On Linux the name is opened with O_PATH first: that neither blocks nor runs a
    // device's open handler, and the object it names is checked as a regular file
    // before anything reads it. Only then is that same object reopened for reading,
    // through the descriptor the check was made on.
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut flags = libc::O_PATH | libc::O_CLOEXEC;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        let fd = unsafe { libc::open(name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // SAFETY: the descriptor is this call's and is closed when `held` drops.
        let held = unsafe { File::from_raw_fd(fd) };
        if !held.metadata().ok()?.is_file() {
            return None;
        }
        let file = File::open(format!("/proc/self/fd/{}", held.as_raw_fd())).ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_NONBLOCK;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .ok()
    }
    #[cfg(not(unix))]
    {
        let _ = follow;
        File::open(path).ok()
    }
}

pub(crate) fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Compare streams directly, allowing the caller to interrupt a large copy check.
pub(crate) fn same_file_contents(
    left: &Path,
    right: &Path,
    mut checkpoint: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    use io::{BufRead, BufReader};
    let mut left = BufReader::new(File::open(left)?);
    let mut right = BufReader::new(File::open(right)?);
    loop {
        checkpoint()?;
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.len() == b.len());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

pub(crate) fn atomic_write(
    path: &Path,
    mode: Option<u32>,
    sync_directory: bool,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    stage(path, mode, sync_directory, false, write)
}

/// The same write, refusing to replace a file that appeared at `path`: the error
/// keeps `AlreadyExists` as its root cause, so a caller can tell the cases apart.
/// (Only the Linux desktop shortcut publishes this way; Windows has its own.)
#[cfg(not(windows))]
pub(crate) fn atomic_write_new(
    path: &Path,
    mode: Option<u32>,
    sync_directory: bool,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    stage(path, mode, sync_directory, true, write)
}

fn stage(
    path: &Path,
    _mode: Option<u32>,
    _sync_directory: bool,
    no_clobber: bool,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let dir = path.parent().context("No parent directory")?;
    fs::create_dir_all(dir)?;
    let mut stage = tempfile::NamedTempFile::new_in(dir)?;
    write(stage.as_file_mut())?;
    #[cfg(unix)]
    if let Some(mode) = _mode {
        use std::os::unix::fs::PermissionsExt;
        stage
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    stage.as_file().sync_all()?;
    if no_clobber {
        stage
            .persist_noclobber(path)
            .map_err(|error| anyhow::Error::new(error.error))
            .with_context(|| format!("Cannot save {}", crate::home::display(path)))?;
    } else {
        stage
            .persist(path)
            .with_context(|| format!("Cannot save {}", crate::home::display(path)))?;
    }
    #[cfg(unix)]
    if _sync_directory {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let src = CString::new(from.as_os_str().as_bytes())?;
    let dst = CString::new(to.as_os_str().as_bytes())?;
    // Call Linux directly because the glibc wrapper postdates our AppImage baseline.
    // Both paths remain valid and NUL-terminated throughout the syscall.
    if unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, windows))]
mod plain_tests {
    use super::*;

    #[test]
    fn converts_only_paths_valid_in_the_ordinary_namespace() {
        assert_eq!(
            plain(Path::new(r"\\?\X:\Build Files")).as_ref(),
            Path::new(r"X:\Build Files")
        );
        assert_eq!(
            plain(Path::new(r"\\?\UNC\server\share\cache")).as_ref(),
            Path::new(r"\\server\share\cache")
        );
        for name in [
            r"\\?\X:\Cache.",
            r"\\?\X:\Cache ",
            r"\\?\X:\NUL.txt.log\cache",
            r"\\?\UNC\server\share\Cache.\build",
        ] {
            let path = Path::new(name);
            assert_eq!(plain(path).as_ref(), path);
        }
        let long = format!(r"\\?\X:\{}\{}", "c".repeat(150), "d".repeat(150));
        assert_eq!(plain(Path::new(&long)).as_ref(), Path::new(&long));
    }
}
