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
/// Unregistered Unix hosts such as a test harness use system Perl or Python 3
/// to verify the descriptor instead of re-executing an arbitrary program. If
/// neither interpreter is available the inspection returns an I/O error.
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
    let dev = CString::new(expected.dev().to_string())?;
    let ino = CString::new(expected.ino().to_string())?;
    let fallback_args;
    let (program, args): (_, &[&CStr]) = if EMBEDDED.load(std::sync::atomic::Ordering::Acquire) {
        (std::env::current_exe()?, &[READER, &count, &dev, &ino])
    } else {
        let (prog, argv) = fallback_reader(&count, &dev, &ino)?;
        fallback_args = argv;
        (prog, &fallback_args)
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

// The scripts receive only three decimal numbers. Keep reads bounded and
// validate the opened file before writing any part of it to the parent.
#[cfg(unix)]
const PERL_FALLBACK: &std::ffi::CStr = cr#"
my ($remaining, $dev, $ino) = @ARGV;
my @file = stat(STDIN) or exit 1;
exit 1 unless -f _ && "$file[0]" eq $dev && "$file[1]" eq $ino;
binmode STDIN;
binmode STDOUT;
while ($remaining > 0) {
    my $size = $remaining < 65536 ? $remaining : 65536;
    my $read = read STDIN, my $buffer, $size;
    defined $read or exit 1;
    last if $read == 0;
    print STDOUT $buffer or exit 1;
    $remaining -= $read;
}
close STDOUT or exit 1;
"#;

#[cfg(unix)]
const PYTHON_FALLBACK: &std::ffi::CStr = cr#"
import os
import stat
import sys

remaining, dev, ino = map(int, sys.argv[1:])
file = os.fstat(0)
if not stat.S_ISREG(file.st_mode) or (file.st_dev, file.st_ino) != (dev, ino):
    sys.exit(1)
while remaining > 0:
    block = os.read(0, min(remaining, 65536))
    if not block:
        break
    sys.stdout.buffer.write(block)
    remaining -= len(block)
sys.stdout.buffer.flush()
"#;

#[cfg(unix)]
fn fallback_reader<'a>(
    count: &'a std::ffi::CStr,
    dev: &'a std::ffi::CStr,
    ino: &'a std::ffi::CStr,
) -> io::Result<(std::path::PathBuf, [&'a std::ffi::CStr; 7])> {
    if let Some(perl) = ["/usr/bin/perl", "/bin/perl"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
    {
        return Ok((
            perl.into(),
            [c"perl", c"-e", PERL_FALLBACK, c"--", count, dev, ino],
        ));
    }
    if let Some(python) = ["/usr/bin/python3", "/bin/python3"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
    {
        return Ok((
            python.into(),
            [c"python3", c"-I", c"-c", PYTHON_FALLBACK, count, dev, ino],
        ));
    }
    Err(io::Error::other(
        "SQLite preflight requires init_preflight_reader or a verifying prefix reader",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command, Stdio};

    fn run_fallback_script(
        program: &Path,
        args: &[&CStr],
        stdin: Stdio,
    ) -> io::Result<std::process::Output> {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for arg in &args[1..] {
            cmd.arg(std::ffi::OsStr::from_bytes(arg.to_bytes()));
        }
        cmd.output()
    }

    #[test]
    fn fallback_readers_verify_descriptor_identity_and_type() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let original = tmp.path().join("db");
        let other = tmp.path().join("other");
        // Cross the 64 KiB read boundary and leave a trailing suffix.
        let data = b"SQLite format 3\0extra-bytes".repeat(4096);
        std::fs::write(&original, &data)?;
        std::fs::write(&other, b"different-content")?;

        let meta = original.metadata()?;
        let count = CString::new("65537")?;
        let dev = CString::new(meta.dev().to_string())?;
        let ino = CString::new(meta.ino().to_string())?;

        let selected = fallback_reader(&count, &dev, &ino)?;
        let mut candidates: Vec<(std::path::PathBuf, [&CStr; 7])> = vec![selected];
        if let Some(python) = ["/usr/bin/python3", "/bin/python3"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
            && candidates[0].0 != Path::new(python)
            && Command::new(python)
                .env_clear()
                .args(["-I", "-c", ""])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        {
            candidates.push((
                python.into(),
                [
                    c"python3",
                    c"-I",
                    c"-c",
                    PYTHON_FALLBACK,
                    &count,
                    &dev,
                    &ino,
                ],
            ));
        }

        for (program, args) in candidates {
            // Matching regular file copies only the requested prefix.
            let ok = run_fallback_script(
                &program,
                &args,
                Stdio::from(std::fs::File::open(&original)?),
            )?;
            assert!(ok.status.success(), "{program:?}: {ok:?}");
            assert!(ok.stdout == data[..65_537], "{program:?} prefix mismatch");

            // Different regular file (mismatched inode) fails with no bytes copied.
            let changed =
                run_fallback_script(&program, &args, Stdio::from(std::fs::File::open(&other)?))?;
            assert!(!changed.status.success(), "{program:?}: {changed:?}");
            assert!(changed.stdout.is_empty(), "{program:?}");

            // Non-regular descriptor (pipe) fails with no bytes copied.
            let (pipe_read, pipe_write) = io::pipe()?;
            drop(pipe_write);
            let non_regular = run_fallback_script(&program, &args, Stdio::from(pipe_read))?;
            assert!(
                !non_regular.status.success(),
                "{program:?}: {non_regular:?}"
            );
            assert!(non_regular.stdout.is_empty(), "{program:?}");
        }
        Ok(())
    }
}
