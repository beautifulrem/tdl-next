//! Read a bounded prefix of the original SQLite database. On Unix even a
//! read-only open/close in this process would release existing POSIX locks
//! on the same inode. No database descriptor may be opened by the parent.

use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::StorageError;

#[cfg(unix)]
static EMBEDDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(unix)]
const READER: &std::ffi::CStr = c"tdln-sqlite-prefix-reader";

/// Enable the embedded reader in a Unix executable before starting the runtime.
/// When invoked as the reader itself, copy only the requested prefix from the
/// pre-opened standard input and return true so the caller can exit immediately.
/// Other hosts use the system head utility without re-executing arbitrary callers.
#[cfg(unix)]
pub fn init_preflight_reader() -> io::Result<bool> {
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;

    let mut args = std::env::args_os();
    if args
        .next()
        .is_some_and(|a| a.as_bytes() == READER.to_bytes())
        && args.len() == 3
    {
        let mut number = || {
            args.next()
                .and_then(|a| a.to_str()?.parse::<u64>().ok())
                .ok_or_else(|| io::Error::other("invalid preflight reader arguments"))
        };
        let (len, dev, ino) = (number()?, number()?, number()?);
        let input = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let opened = input.metadata()?;
        if !opened.is_file() || (opened.dev(), opened.ino()) != (dev, ino) {
            return Err(io::Error::other("database changed during open"));
        }
        io::copy(&mut input.take(len), &mut io::stdout().lock())?;
        return Ok(true);
    }
    EMBEDDED.store(true, std::sync::atomic::Ordering::Release);
    Ok(false)
}

pub(crate) fn copy_main_file_prefix(
    path: &Path,
    len: u64,
    dest: &mut impl Write,
) -> Result<u64, StorageError> {
    if len == 0 {
        return Ok(0);
    }
    #[cfg(unix)]
    let copied = copy_isolated(path, len, dest)?;
    #[cfg(not(unix))]
    let copied = {
        use std::io::Read;
        let (file, _) = crate::open_regular_file_nofollow(path)?;
        io::copy(&mut file.take(len), dest)?
    };
    Ok(copied)
}

#[cfg(unix)]
fn copy_isolated(path: &Path, len: u64, dest: &mut impl Write) -> io::Result<u64> {
    use std::ffi::{CStr, CString};
    use std::io::Read;
    use std::os::fd::AsRawFd;

    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use nix::spawn::{PosixSpawnAttr, PosixSpawnFileActions, posix_spawn};
    use nix::sys::stat::Mode;
    use nix::sys::wait::{WaitStatus, waitpid};

    // Open only in the child. Neither the database path nor the parent's
    // environment needs to be passed on the reader's command line. Keep
    // no-follow and nonblocking semantics if the path changes before open.
    let expected = crate::fs_sec::symlink_metadata_stable(path)?;
    if !expected.is_file() {
        return Err(io::Error::other("expected a regular database file"));
    }
    let (reader, writer) = io::pipe()?;
    let mut actions = PosixSpawnFileActions::init()?;
    actions.add_dup2(writer.as_raw_fd(), 1)?;
    actions.add_open(
        0,
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )?;
    actions.add_open(2, "/dev/null", OFlag::O_WRONLY, Mode::empty())?;
    let count = CString::new(len.to_string())?;
    let (dev, ino);
    let (program, args): (_, &[&CStr]) = if EMBEDDED.load(std::sync::atomic::Ordering::Acquire) {
        dev = CString::new(expected.dev().to_string())?;
        ino = CString::new(expected.ino().to_string())?;
        (std::env::current_exe()?, &[READER, &count, &dev, &ino])
    } else {
        let head = ["/usr/bin/head", "/bin/head"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .ok_or_else(|| io::Error::other("SQLite preflight requires a prefix reader"))?;
        (head.into(), &[c"head", c"-c", &count])
    };
    let pid = posix_spawn(
        program.as_path(),
        &actions,
        &PosixSpawnAttr::init()?,
        args,
        &[] as &[&CStr],
    )?;
    drop(writer);
    // Drop the read end before waiting, including on a full destination.
    let copied = io::copy(&mut reader.take(len), dest);
    let status = loop {
        match waitpid(pid, None) {
            Err(Errno::EINTR) => continue,
            result => break result?,
        }
    };
    let copied = copied?;
    if !matches!(status, WaitStatus::Exited(_, 0)) {
        return Err(io::Error::other(format!(
            "could not read database '{}' during preflight ({status:?})",
            path.display()
        )));
    }
    Ok(copied)
}
