use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::{AT_FDCWD, fd_reopen, resolve_xat_fdroot};
use crate::fs_util::{fchmod_umask, openat_report_new};
use crate::hexdecoct::{base64mem_full, unbase64mem, unhexmem};
use crate::io_util::{loop_write, loop_write_full};
use crate::label_util::{label_ops_post, label_ops_pre};
use crate::parse_util::{parse_boolean, safe_atou64};
use crate::path_util::{path_is_absolute, path_join, path_simplify, path_split_prefix_filename};
use crate::selinux_util::LabelContext;
use crate::stat_util::{proc_mounted, stat_verify_regular};
use crate::string_util::{NEWLINE, WHITESPACE, strcspn, streq_skip_trailing_chars, strstrip};
use crate::sync_util::{fsync_directory_of_file, fsync_full};
use crate::time::{USEC_INFINITY, Usec, timestamp_is_set};
use crate::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, fopen_temporary_at, link_tmpfile_at, open_tmpfile_linkable_at,
};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{FileStat, Mode, fstat};
use nix::unistd::{UnlinkatFlags, Whence, lseek, read, unlinkat};
use std::io::BufRead;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

pub const LONG_LINE_MAX: usize = 1024 * 1024;

/// What we read of a regular file at most.
const READ_FULL_BYTES_MAX: usize = 64 * 1024 * 1024 - 1;
/// 4M-1 is the largest buffer /proc/sys/ accepts, and we want room for one byte to detect EOF.
const READ_VIRTUAL_BYTES_MAX: usize = 4 * 1024 * 1024 - 2;
const ENCODED_AMPLIFICATION: usize = 3;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct WriteStringFileFlags: u32 {
        const CREATE = 1 << 0;
        const TRUNCATE = 1 << 1;
        /// Write a temporary file and rename it over the old one.
        const ATOMIC = 1 << 2;
        const AVOID_NEWLINE = 1 << 3;
        /// A failure does not matter if the file has the right contents already.
        const VERIFY_ON_FAILURE = 1 << 4;
        const VERIFY_IGNORE_NEWLINE = 1 << 5;
        const SYNC = 1 << 6;
        /// The write always goes out in one piece here.
        const DISABLE_BUFFER = 1 << 7;
        const NOFOLLOW = 1 << 8;
        const MKDIR_0755 = 1 << 9;
        const MODE_0600 = 1 << 10;
        const MODE_0444 = 1 << 11;
        /// Read the file first and do not write what it already says.
        const SUPPRESS_REDUNDANT_VIRTUAL = 1 << 12;
        /// Label the file for the security module.
        const LABEL = 1 << 13;
        const OPEN_NONBLOCKING = 1 << 14;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ReadFullFileFlags: u32 {
        /// Overwrite buffers after use.
        const SECURE = 1 << 0;
        const UNBASE64 = 1 << 1;
        const UNHEX = 1 << 2;
        const WARN_WORLD_READABLE = 1 << 3;
        /// If this is a socket, connect to it and read from there.
        const CONNECT_SOCKET = 1 << 4;
        /// The size is a limit, beyond which `E2BIG` is returned.
        const FAIL_WHEN_LARGER = 1 << 5;
        const VERIFY_REGULAR = 1 << 6;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ReadLineFlags: u32 {
        const ONLY_NUL = 1 << 0;
        /// Do not wait for more than the first end of line character.
        const IS_A_TTY = 1 << 1;
        const NOT_A_TTY = 1 << 2;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct WriteDataFileFlags: u32 {
        const MKDIR_0755 = 1 << 0;
        const MODE_0400 = 1 << 1;
    }
}

fn open_read(dir_fd: BorrowedFd, filename: &str, flags: OFlag) -> Result<OwnedFd> {
    let flags = flags | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    if filename.is_empty() {
        if std::os::fd::AsRawFd::as_raw_fd(&dir_fd) == libc::AT_FDCWD {
            return Err(Errno::ENOENT);
        }
        return fd_reopen(dir_fd, flags);
    }
    let (dir_fd, filename) = resolve_xat_fdroot(dir_fd, filename);
    openat(dir_fd, filename.as_str(), flags, Mode::empty())
}

/// The text of a file for which a NUL byte would be ambiguous: `EBADMSG`.
fn into_text(b: Vec<u8>) -> Result<String> {
    if b.contains(&0) {
        return Err(Errno::EBADMSG);
    }
    Ok(crate::utf8::into_string(b))
}

/// Writes the line, with a newline unless it has one or that is not wanted. `ts` becomes both the
/// access and modification time.
pub fn write_string_fd_full(
    fd: BorrowedFd,
    line: &str,
    flags: WriteStringFileFlags,
    ts: Option<&libc::timespec>,
) -> Result {
    use WriteStringFileFlags as F;
    if flags.contains(F::SUPPRESS_REDUNDANT_VIRTUAL) {
        // One more byte, to notice if only the beginning is the same.
        if let Ok((t, true)) = read_virtual_file_at(fd, "", Some(line.len() + 1))
            && into_text(t).is_ok_and(|t| streq_skip_trailing_chars(line, &t, NEWLINE))
        {
            log_debug!("No change in value '{line}', suppressing write");
            return Ok(());
        }
        lseek(fd, 0, Whence::SeekSet)?;
    }
    if flags.contains(F::AVOID_NEWLINE) || line.ends_with('\n') {
        if !line.is_empty() {
            loop_write_full(fd, line.as_bytes(), USEC_INFINITY)?;
        }
    } else {
        loop_write_full(fd, format!("{line}\n").as_bytes(), USEC_INFINITY)?;
    }
    if flags.contains(F::SYNC) {
        fsync_full(fd)?;
    }
    if let Some(ts) = ts {
        let ts = nix::sys::time::TimeSpec::from_timespec(*ts);
        nix::sys::stat::futimens(fd, &ts, &ts)?;
    }
    Ok(())
}

fn file_mode(flags: WriteStringFileFlags) -> libc::mode_t {
    if flags.contains(WriteStringFileFlags::MODE_0600) {
        0o600
    } else if flags.contains(WriteStringFileFlags::MODE_0444) {
        0o444
    } else {
        0o644
    }
}

fn write_string_file_atomic_at(
    dir_fd: BorrowedFd,
    path: &str,
    line: &str,
    flags: WriteStringFileFlags,
    ts: Option<&libc::timespec>,
    label_context: Option<&LabelContext>,
) -> Result {
    let label = flags.contains(WriteStringFileFlags::LABEL);
    if label {
        label_ops_pre(dir_fd, path, file_mode(flags), label_context)?;
    }
    // O_TMPFILE is no use: linkat() does not replace files, unlike rename().
    let r = fopen_temporary_at(dir_fd, path);
    let labelled = match &r {
        _ if !label => Ok(()),
        Ok((f, _)) => label_ops_post(f.as_fd(), "", true, label_context),
        Err(_) => label_ops_post(dir_fd, path, false, label_context),
    };
    let (f, p) = r?;
    let mut cleanup = TmpfileCleanup::new(dir_fd, Some(p.clone()));
    labelled?;
    write_string_fd_full(f.as_fd(), line, flags, ts)?;
    fchmod_umask(f.as_fd(), file_mode(flags))?;
    nix::fcntl::renameat(dir_fd, p.as_str(), dir_fd, path)?;
    cleanup.disarm();
    if flags.contains(WriteStringFileFlags::SYNC) {
        fsync_directory_of_file(f.as_fd())?;
    }
    Ok(())
}

/// An empty path means the descriptor itself. Without `CREATE` the file must exist, and without
/// `TRUNCATE` its old contents are overwritten in place.
pub fn write_string_file_full(
    dir_fd: BorrowedFd,
    path: &str,
    line: &str,
    flags: WriteStringFileFlags,
    ts: Option<&libc::timespec>,
) -> Result {
    write_string_file_full_label(dir_fd, path, line, flags, ts, None, None)
}

/// With `LABEL` the file gets the security label for `label_path`, by default its own path. The context is for files below another
/// root directory.
pub fn write_string_file_full_label(
    dir_fd: BorrowedFd,
    path: &str,
    line: &str,
    flags: WriteStringFileFlags,
    ts: Option<&libc::timespec>,
    label_path: Option<&str>,
    label_context: Option<&LabelContext>,
) -> Result {
    use WriteStringFileFlags as F;
    if flags.contains(F::MKDIR_0755) {
        crate::mkdir::mkdirat_parents(dir_fd, path, 0o755)?;
    }

    let mut made_file = false;
    let mut write = || -> Result {
        if flags.contains(F::ATOMIC) {
            return write_string_file_atomic_at(dir_fd, path, line, flags, ts, label_context);
        }
        let mut oflags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        oflags |= if flags.contains(F::SUPPRESS_REDUNDANT_VIRTUAL) {
            OFlag::O_RDWR
        } else {
            OFlag::O_WRONLY
        };
        oflags.set(OFlag::O_TRUNC, flags.contains(F::TRUNCATE));
        oflags.set(OFlag::O_NONBLOCK, flags.contains(F::OPEN_NONBLOCKING));
        let fd = if path.is_empty() {
            fd_reopen(dir_fd, oflags)?
        } else {
            oflags.set(OFlag::O_NOFOLLOW, flags.contains(F::NOFOLLOW));
            oflags.set(OFlag::O_CREAT, flags.contains(F::CREATE));
            let mode = file_mode(flags);
            let label = flags.contains(F::LABEL | F::CREATE);
            if label {
                label_ops_pre(dir_fd, label_path.unwrap_or(path), mode, label_context)?;
            }
            let r = openat_report_new(dir_fd, path, oflags, mode);
            made_file = r.as_ref().is_ok_and(|(_, new)| *new);
            let labelled = match &r {
                _ if !label => Ok(()),
                Ok((fd, _)) => label_ops_post(fd.as_fd(), "", made_file, label_context),
                Err(_) => label_ops_post(dir_fd, path, false, label_context),
            };
            let (fd, _) = r?;
            labelled?;
            fd
        };
        write_string_fd_full(fd.as_fd(), line, flags, ts)
    };

    let Err(e) = write() else { return Ok(()) };
    if made_file {
        let _ = unlinkat(dir_fd, path, UnlinkatFlags::NoRemoveDir);
    }
    if flags.contains(F::VERIFY_ON_FAILURE) {
        let extra_nl =
            !flags.contains(F::AVOID_NEWLINE) || flags.contains(F::VERIFY_IGNORE_NEWLINE);
        if verify_file_at(dir_fd, path, line, extra_nl) == Ok(true) {
            return Ok(());
        }
    }
    Err(e)
}

pub fn write_string_file_at(
    dir_fd: BorrowedFd,
    path: &str,
    line: &str,
    flags: WriteStringFileFlags,
) -> Result {
    write_string_file_full(dir_fd, path, line, flags, None)
}

pub fn write_string_file(path: &str, line: &str, flags: WriteStringFileFlags) -> Result {
    write_string_file_at(AT_FDCWD, path, line, flags)
}

pub fn write_base64_file_at(
    dir_fd: BorrowedFd,
    path: &str,
    data: &[u8],
    flags: WriteStringFileFlags,
) -> Result {
    write_string_file_at(dir_fd, path, &base64mem_full(data, Some(79)), flags)
}

/// Whether the file consists of `blob`, and optionally one more newline.
pub fn verify_file_at(
    dir_fd: BorrowedFd,
    path: &str,
    blob: &str,
    accept_extra_nl: bool,
) -> Result<bool> {
    let fd = open_read(dir_fd, path, OFlag::empty())?;
    // One byte more than can match, to notice longer files.
    let mut buf = vec![0; blob.len() + 2];
    let n = crate::io_util::loop_read(fd.as_fd(), &mut buf, false)?;
    let contents = &buf[..n];
    Ok(contents == blob.as_bytes()
        || (accept_extra_nl
            && !blob.ends_with('\n')
            && contents.strip_suffix(b"\n") == Some(blob.as_bytes())))
}

/// Reads a file of procfs, sysfs or alike in a single read(), since a second one may see a new
/// value. With a `max_size` the result may be cut, for which the bool is false. Without, too large
/// files are `EFBIG`. Files based on seq_file need [`read_full_file_at`] instead.
pub fn read_virtual_file_at(
    dir_fd: BorrowedFd,
    path: &str,
    max_size: Option<usize>,
) -> Result<(Vec<u8>, bool)> {
    let fd = open_read(dir_fd, path, OFlag::O_NOCTTY)?;
    let limit = max_size.unwrap_or(usize::MAX);
    // SAFETY: plain query.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut n_retries = 3;
    loop {
        let st = fstat(&fd)?;
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Errno::EBADF);
        }
        // Files in /proc/ report a size of 0. The last attempt uses the largest buffer.
        let size = if st.st_size > 0 && n_retries > 1 {
            n_retries -= 1;
            let size = (st.st_size as usize).min(limit);
            if size > READ_VIRTUAL_BYTES_MAX {
                return Err(Errno::EFBIG);
            }
            size
        } else if n_retries > 1 {
            n_retries = 1;
            (page_size - 1).min(READ_VIRTUAL_BYTES_MAX).min(limit)
        } else {
            n_retries = 0;
            READ_VIRTUAL_BYTES_MAX.min(limit)
        };

        let mut buf = vec![0; size + 1];
        let n = loop {
            match read(&fd, &mut buf) {
                Err(Errno::EINTR) => {}
                r => break r?,
            }
        };
        if n <= size {
            buf.truncate(n);
            return Ok((buf, true));
        }
        if n > limit {
            buf.truncate(size);
            return Ok((buf, false));
        }
        if n_retries <= 0 {
            return Err(Errno::EFBIG);
        }
        lseek(&fd, 0, Whence::SeekSet)?;
    }
}

pub fn read_virtual_file(path: &str, max_size: Option<usize>) -> Result<(Vec<u8>, bool)> {
    read_virtual_file_at(AT_FDCWD, path, max_size)
}

pub fn read_full_virtual_file(path: &str) -> Result<Vec<u8>> {
    Ok(read_virtual_file(path, None)?.0)
}

/// As text; embedded NUL bytes are `EBADMSG`.
pub fn read_full_virtual_file_string(path: &str) -> Result<String> {
    into_text(read_full_virtual_file(path)?)
}

/// Reads from `offset` on, `size` bytes at most. Without `FAIL_WHEN_LARGER` the rest is left out
/// silently, and without a size files above 64M are `E2BIG`. With `CONNECT_SOCKET`, `bind_name` is
/// the address our end of the connection gets.
pub fn read_full_file_full(
    dir_fd: BorrowedFd,
    path: &str,
    offset: Option<u64>,
    size: Option<usize>,
    flags: ReadFullFileFlags,
    bind_name: Option<&str>,
) -> Result<Vec<u8>> {
    use ReadFullFileFlags as F;
    let fd = match open_read(dir_fd, path, OFlag::empty()) {
        // What opening a socket returns.
        Err(Errno::ENXIO) if flags.contains(F::CONNECT_SOCKET) && offset.is_none() => {
            match connect_unix(dir_fd, path, bind_name) {
                Err(Errno::ENOTSOCK | Errno::EINVAL) => return Err(Errno::ENXIO),
                r => r?,
            }
        }
        r => r?,
    };

    let st = fstat(&fd)?;
    if flags.contains(F::VERIFY_REGULAR) {
        stat_verify_regular(&st)?;
    }
    if flags.contains(F::WARN_WORLD_READABLE) && st.st_mode & libc::S_IFMT == libc::S_IFREG {
        let _ = warn_file_is_world_accessible(path, Some(&st));
    }
    read_full_fd(fd.as_fd(), offset, size, flags)
}

/// The part of [`read_full_file_full`] after opening the file.
pub fn read_full_fd(
    fd: BorrowedFd,
    offset: Option<u64>,
    size: Option<usize>,
    flags: ReadFullFileFlags,
) -> Result<Vec<u8>> {
    use ReadFullFileFlags as F;
    let encoded = flags.intersects(F::UNBASE64 | F::UNHEX);
    let limit = size.map(|s| {
        if encoded {
            s.saturating_mul(ENCODED_AMPLIFICATION)
        } else {
            s
        }
    });
    let fail_when_larger = flags.contains(F::FAIL_WHEN_LARGER);
    if let Some(offset) = offset {
        lseek(
            fd,
            i64::try_from(offset).map_err(|_e| Errno::ERANGE)?,
            Whence::SeekSet,
        )?;
    }

    let erase = |b: &mut Vec<u8>| {
        if flags.contains(F::SECURE) {
            // SAFETY: the whole allocation belongs to the vector.
            unsafe { libc::explicit_bzero(b.as_mut_ptr().cast(), b.capacity()) };
            b.clear();
        }
    };

    let mut buf: Vec<u8> = Vec::new();
    let mut read_all = || -> Result<()> {
        // One byte beyond what is allowed tells whether there is more.
        let max = match limit {
            Some(l) if !fail_when_larger => l,
            Some(l) => l.min(READ_FULL_BYTES_MAX) + 1,
            None => READ_FULL_BYTES_MAX + 1,
        };
        while buf.len() < max {
            let have = buf.len();
            let want = (max - have).min(have.max(4096));
            if buf.capacity() < have + want {
                let mut bigger = Vec::with_capacity(have + want);
                bigger.extend_from_slice(&buf);
                erase(&mut buf);
                buf = bigger;
            }
            buf.resize(have + want, 0);
            let n = loop {
                match read(fd, &mut buf[have..]) {
                    Err(Errno::EINTR) => {}
                    r => break r,
                }
            };
            buf.truncate(have + n.unwrap_or(0));
            if n? == 0 {
                return Ok(());
            }
        }
        if fail_when_larger || limit.is_none() {
            Err(Errno::E2BIG)
        } else {
            Ok(())
        }
    };
    if let Err(e) = read_all() {
        erase(&mut buf);
        return Err(e);
    }

    if encoded {
        let decoded = if flags.contains(F::UNBASE64) {
            unbase64mem(&buf)
        } else {
            unhexmem(&buf)
        };
        erase(&mut buf);
        buf = decoded?;
        if fail_when_larger && size.is_some_and(|s| buf.len() > s) {
            erase(&mut buf);
            return Err(Errno::E2BIG);
        }
    }
    Ok(buf)
}

fn connect_unix(dir_fd: BorrowedFd, path: &str, bind_name: Option<&str>) -> Result<OwnedFd> {
    use nix::sys::socket::{
        AddressFamily, Shutdown, SockFlag, SockType, UnixAddr, bind, shutdown, socket,
    };
    let sk = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    if let Some(name) = bind_name {
        // Tells the server which piece of information we are after.
        let address = match name.strip_prefix('@') {
            Some(name) => UnixAddr::new_abstract(name.as_bytes())?,
            None => UnixAddr::new(name)?,
        };
        bind(std::os::fd::AsRawFd::as_raw_fd(&sk), &address)?;
    }
    crate::socket_util::connect_unix_path(sk.as_fd(), dir_fd, path)?;
    shutdown(std::os::fd::AsRawFd::as_raw_fd(&sk), Shutdown::Write)?;
    Ok(sk)
}

pub fn read_full_file_at(dir_fd: BorrowedFd, path: &str) -> Result<Vec<u8>> {
    read_full_file_full(dir_fd, path, None, None, ReadFullFileFlags::empty(), None)
}

pub fn read_full_file(path: &str) -> Result<Vec<u8>> {
    read_full_file_at(AT_FDCWD, path)
}

/// As text; embedded NUL bytes are `EBADMSG`, invalid UTF-8 is replaced.
pub fn read_full_file_string_at(dir_fd: BorrowedFd, path: &str) -> Result<String> {
    into_text(read_full_file_at(dir_fd, path)?)
}

pub fn read_full_file_string(path: &str) -> Result<String> {
    read_full_file_string_at(AT_FDCWD, path)
}

fn eol_bit(c: u8, flags: ReadLineFlags) -> u8 {
    match c {
        0 => 1,
        b'\n' if !flags.contains(ReadLineFlags::ONLY_NUL) => 2,
        b'\r' if !flags.contains(ReadLineFlags::ONLY_NUL) => 4,
        _ => 0,
    }
}

/// Reads a line without its end, which may be any of LF, CR, NUL or a combination that has each at
/// most once and NUL last. `None` at the end of the file, `ENOBUFS` if the line has more than
/// `limit` characters. For terminals pass `IS_A_TTY`, or this waits for the next line.
pub fn read_line_full(
    f: &mut dyn BufRead,
    limit: usize,
    flags: ReadLineFlags,
) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut previous_eol = 0;
    let mut anything = false;
    loop {
        if line.len() >= limit {
            return Err(Errno::ENOBUFS);
        }
        let c = match f.fill_buf() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(crate::errno::errno_of(&e)),
            Ok([]) => break,
            Ok(b) => b[0],
        };
        let eol = eol_bit(c, flags);
        if previous_eol & 1 != 0 || (eol == 0 && previous_eol != 0) || eol & previous_eol != 0 {
            break;
        }
        f.consume(1);
        anything = true;
        if eol != 0 {
            if flags.contains(ReadLineFlags::IS_A_TTY) {
                break;
            }
            previous_eol |= eol;
        } else {
            line.push(c);
        }
    }
    Ok(anything.then_some(line))
}

pub fn read_line(f: &mut dyn BufRead, limit: usize) -> Result<Option<String>> {
    Ok(read_line_full(f, limit, ReadLineFlags::empty())?.map(crate::utf8::into_string))
}

pub fn read_nul_string(f: &mut dyn BufRead, limit: usize) -> Result<Option<Vec<u8>>> {
    read_line_full(f, limit, ReadLineFlags::ONLY_NUL)
}

pub fn read_stripped_line(f: &mut dyn BufRead, limit: usize) -> Result<Option<String>> {
    Ok(read_line(f, limit)?.map(|l| strstrip(&l).into()))
}

/// Empty if the file is.
pub fn read_one_line_file_at(dir_fd: BorrowedFd, path: &str) -> Result<String> {
    let mut f = std::io::BufReader::new(std::fs::File::from(open_read(
        dir_fd,
        path,
        OFlag::empty(),
    )?));
    Ok(read_line(&mut f, LONG_LINE_MAX)?.unwrap_or_default())
}

pub fn read_one_line_file(path: &str) -> Result<String> {
    read_one_line_file_at(AT_FDCWD, path)
}

pub fn read_boolean_file_at(dir_fd: BorrowedFd, path: &str) -> Result<bool> {
    parse_boolean(&read_one_line_file_at(dir_fd, path)?)
}

pub fn read_boolean_file(path: &str) -> Result<bool> {
    read_boolean_file_at(AT_FDCWD, path)
}

/// `EMEDIUMTYPE` if the file is not a script, `EBADMSG` if it is too short to tell.
pub fn script_get_shebang_interpreter(path: &str) -> Result<String> {
    let mut f = std::io::BufReader::new(std::fs::File::from(open_read(
        AT_FDCWD,
        path,
        OFlag::empty(),
    )?));
    for want in *b"#!" {
        match f.fill_buf().map_err(|e| crate::errno::errno_of(&e))? {
            [] => return Err(Errno::EBADMSG),
            [c, ..] if *c == want => f.consume(1),
            _ => return Err(Errno::EMEDIUMTYPE),
        }
    }
    let line = read_line(&mut f, LONG_LINE_MAX)?.unwrap_or_default();
    extract_first_word(&mut Some(&line), None, ExtractFlags::empty())?.ok_or(Errno::ENOEXEC)
}

/// The first word after `key:` in files like /proc/self/status, so no unit for /proc/meminfo.
/// `ENODATA` if there is no such line, `ENOSYS` if /proc/ is not mounted.
pub fn get_proc_field(path: &str, key: &str) -> Result<String> {
    let fd = open_read(AT_FDCWD, path, OFlag::empty()).map_err(|e| {
        if e == Errno::ENOENT && proc_mounted() == Ok(false) {
            Errno::ENOSYS
        } else {
            e
        }
    })?;
    let mut f = std::io::BufReader::new(std::fs::File::from(fd));
    while let Some(line) = read_line(&mut f, LONG_LINE_MAX)? {
        if let Some(l) = line.strip_prefix(key).and_then(|l| l.strip_prefix(':')) {
            let l = l.trim_start_matches([' ', '\t']);
            return Ok(l[..strcspn(l, WHITESPACE)].into());
        }
    }
    Err(Errno::ENODATA)
}

/// opendir() relative to a descriptor; an empty path is the descriptor itself.
pub fn xopendirat(dir_fd: BorrowedFd, path: &str, flags: OFlag) -> Result<nix::dir::Dir> {
    let (path, extra) = if path.is_empty() {
        (".", OFlag::O_NOFOLLOW)
    } else {
        (path, OFlag::empty())
    };
    let (dir_fd, path) = resolve_xat_fdroot(dir_fd, path);
    let flags = flags | extra | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    nix::dir::Dir::openat(dir_fd, path.as_str(), flags, Mode::empty())
}

/// Opens an absolute path as is, a relative one in the first directory of `search` below `root`
/// that has it. `O_CREAT` is not supported. Returns the path found, too.
pub fn search_and_open(
    path: &str,
    flags: OFlag,
    root: Option<&str>,
    search: &[String],
) -> Result<(OwnedFd, String)> {
    let open = |p: &str| nix::fcntl::open(p, flags | OFlag::O_CLOEXEC, Mode::empty());
    if path_is_absolute(path) {
        return Ok((open(path)?, path_simplify(path)));
    }
    let mut search = search.to_vec();
    crate::path_util::path_strv_resolve_uniq(&mut search, root);
    for i in &search {
        let p = path_join(&[root.unwrap_or(""), i, path]);
        match open(&p) {
            Ok(fd) => return Ok((fd, path_simplify(&p))),
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Err(Errno::ENOENT)
}

/// For reading.
pub fn search_and_fopen(
    path: &str,
    root: Option<&str>,
    search: &[String],
) -> Result<(std::fs::File, String)> {
    let (fd, path) = search_and_open(path, OFlag::O_RDONLY, root, search)?;
    Ok((fd.into(), path))
}

pub fn write_timestamp_file_atomic(path: &str, n: Usec) -> Result {
    if !timestamp_is_set(n) {
        return Err(Errno::ERANGE);
    }
    write_string_file(
        path,
        &n.to_string(),
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
    )
}

pub fn read_timestamp_file(path: &str) -> Result<Usec> {
    let t = safe_atou64(&read_one_line_file(path)?)?;
    if timestamp_is_set(t) {
        Ok(t)
    } else {
        Err(Errno::ERANGE)
    }
}

/// Logs a warning if others have any access to the file.
pub fn warn_file_is_world_accessible(path: &str, st: Option<&FileStat>) -> Result {
    let mode = match st {
        Some(st) => st.st_mode,
        None => nix::sys::stat::stat(path)?.st_mode,
    };
    if mode & libc::S_IRWXO != 0 {
        log_warning!(
            "{path} has {:04o} mode that is too permissive, please adjust the ownership and access mode.",
            mode & 0o7777
        );
    }
    Ok(())
}

/// Replaces the file by one with these contents. `EISDIR` if the path can only be a directory.
pub fn write_data_file_atomic_at(
    dir_fd: BorrowedFd,
    path: &str,
    data: &[u8],
    flags: WriteDataFileFlags,
) -> Result {
    let (dn, name) = match path_split_prefix_filename(path) {
        Err(Errno::EADDRNOTAVAIL) | Ok((_, _, true)) => return Err(Errno::EISDIR),
        r => {
            let (dn, name, _) = r?;
            (dn, name)
        }
    };
    let parent = match dn {
        None => None,
        Some(dn) => {
            use crate::chase::{ChaseFlags, chaseat};
            let mut chase_flags = ChaseFlags::empty();
            chase_flags.set(
                ChaseFlags::MKDIR_0755,
                flags.contains(WriteDataFileFlags::MKDIR_0755),
            );
            chaseat(crate::fd_util::XAT_FDROOT, dir_fd, &dn, chase_flags)?.fd
        }
    };
    let dir_fd = parent.as_ref().map_or(dir_fd, |fd| fd.as_fd());

    let (fd, t) = open_tmpfile_linkable_at(dir_fd, &name, OFlag::O_WRONLY | OFlag::O_CLOEXEC)?;
    let mut cleanup = TmpfileCleanup::new(dir_fd, t.clone());
    if !data.is_empty() {
        loop_write(fd.as_fd(), data)?;
    }
    fchmod_umask(
        fd.as_fd(),
        if flags.contains(WriteDataFileFlags::MODE_0400) {
            0o400
        } else {
            0o644
        },
    )?;
    link_tmpfile_at(
        fd.as_fd(),
        dir_fd,
        t.as_deref(),
        &name,
        LinkTmpfileFlags::REPLACE,
    )?;
    cleanup.disarm();
    Ok(())
}

pub fn write_data_file_atomic(path: &str, data: &[u8], flags: WriteDataFileFlags) -> Result {
    write_data_file_atomic_at(AT_FDCWD, path, data, flags)
}

#[cfg(test)]
#[path = "tests/fileio.rs"]
mod tests;
