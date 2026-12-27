//! `src/journal/journald-native.c`: the protocol of `sd_journal_send()`.

use std::borrow::Cow;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::rc::Rc;
use std::sync::OnceLock;

use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use nix::sys::stat::fstat;
use nix::sys::statvfs::{FsFlags, fstatvfs};
use nix::sys::uio::pread;
use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::{fd_get_path, fd_nonblock, fd_verify_safe_flags};
use sd_basic::log::{LOG_ERR, LOG_INFO, LOG_WARNING, log_pri};
use sd_basic::memfd_util::memfd_get_sealed;
use sd_basic::parse_util::{parse_pid, parse_size};
use sd_basic::path_util::{filename_is_valid, path_startswith};
use sd_basic::process_util::pid_is_valid;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_event::{Fired, PRIORITY_NORMAL, SourceId};
use sd_journal::journal_def;
use sd_journal::journal_file::journal_field_valid;
use sd_journal::{log_ratelimit_full, log_ratelimit_full_errno};

use crate::client::client_context_check_keep_log;
use crate::console::manager_forward_console;
use crate::context::{
    client_context_acquire, client_context_get, client_context_release,
    client_context_test_priority,
};
use crate::kmsg::manager_forward_kmsg;
use crate::manager::*;
use crate::syslog::{manager_forward_syslog, syslog_fixup_facility};
use crate::wall::manager_forward_wall;

const DATA_SIZE_MAX: usize = journal_def::DATA_SIZE_MAX as usize;
const ENTRY_SIZE_MAX: usize = journal_def::ENTRY_SIZE_MAX as usize;
const ENTRY_SIZE_UNPRIV_MAX: usize = journal_def::ENTRY_SIZE_UNPRIV_MAX as usize;
const ENTRY_FIELD_COUNT_MAX: usize = journal_def::ENTRY_FIELD_COUNT_MAX;

/// What the fields of an entry say that we want to know ourselves. Strings are where they are in the fields.
#[derive(Debug, Default)]
struct EntryMeta {
    priority: i32,
    /// Index of the field, and offset of the value
    identifier: Option<(usize, usize)>,
    message: Option<(usize, usize)>,
    object_pid: libc::pid_t,
}

/// Looks at the field with the given index.
fn manager_process_entry_meta(
    p: &[u8],
    index: usize,
    allow_object_pid: bool,
    meta: &mut EntryMeta,
) {
    let digit = |i: usize| i32::from(p[i]) - i32::from(b'0');

    if p.len() == 10 && p.starts_with(b"PRIORITY=") && p[9].is_ascii_digit() {
        meta.priority = (meta.priority & libc::LOG_FACMASK) | digit(9);
    } else if p.len() == 17 && p.starts_with(b"SYSLOG_FACILITY=") && p[16].is_ascii_digit() {
        meta.priority = log_pri(meta.priority) | digit(16) << 3;
    } else if p.len() == 18
        && p.starts_with(b"SYSLOG_FACILITY=")
        && p[16].is_ascii_digit()
        && p[17].is_ascii_digit()
    {
        meta.priority = log_pri(meta.priority) | (digit(16) * 10 + digit(17)) << 3;
    } else if p.len() >= 19 && p.starts_with(b"SYSLOG_IDENTIFIER=") {
        meta.identifier = Some((index, 18));
    } else if p.starts_with(b"MESSAGE=") {
        meta.message = Some((index, 8));
    } else if allow_object_pid
        && let Some(pid) = p.strip_prefix(b"OBJECT_PID=")
        && let Some(pid) = std::str::from_utf8(pid)
            .ok()
            .and_then(|p| parse_pid(p).ok())
    {
        meta.object_pid = pid;
    }
}

/// What became of an entry
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    /// It has at least one field.
    Entry,
    /// There is nothing to store, and what follows is not looked at either.
    Stop,
}

fn parse_entry<'a>(
    buffer: &'a [u8],
    at: &mut usize,
    allow_object_pid: bool,
    iovec: &mut Vec<Cow<'a, [u8]>>,
    meta: &mut EntryMeta,
) -> Parsed {
    // The limits are about the data plus separators and trailer.
    let too_big = |entry_size: usize, l: usize, n: usize| entry_size + l + n + 1 > ENTRY_SIZE_MAX;
    let mut entry_size = 0;

    while *at < buffer.len() {
        let rest = &buffer[*at..];
        let n = iovec.len();

        let Some(e) = rest.iter().position(|c| *c == b'\n') else {
            log_debug!("Received message with trailing noise, ignoring.");
            break;
        };
        if e == 0 {
            // The separator of entries
            *at += 1;
            break;
        }
        if matches!(rest[0], b'.' | b'#') {
            // Control commands and comments
            *at += e + 1;
            continue;
        }
        if n >= ENTRY_FIELD_COUNT_MAX {
            log_debug!(
                "Received an entry that has more than {ENTRY_FIELD_COUNT_MAX} fields, ignoring entry."
            );
            return Parsed::Stop;
        }

        let line = &rest[..e];
        if let Some(q) = line.iter().position(|c| *c == b'=') {
            // Fields with an underscore in front are trusted ones, which only we may set.
            if journal_field_valid(&line[..q], false) {
                if line.len() > DATA_SIZE_MAX {
                    log_debug!(
                        "Received text block of {} bytes is too large, ignoring entry.",
                        line.len()
                    );
                    return Parsed::Stop;
                }
                if too_big(entry_size, line.len(), n) {
                    log_debug!(
                        "Entry is too big ({} bytes after processing {} entries), ignoring entry.",
                        entry_size + line.len(),
                        n + 1
                    );
                    return Parsed::Stop;
                }
                manager_process_entry_meta(line, n, allow_object_pid, meta);
                iovec.push(Cow::Borrowed(line));
                entry_size += line.len();
            }
            *at += e + 1;
            continue;
        }

        // The name alone in a line: the length of the value follows, in 64 bit little endian, then the value.
        let Some((l, value)) = rest[e + 1..]
            .split_first_chunk::<8>()
            .filter(|(_, v)| !v.is_empty())
        else {
            log_debug!("Failed to parse message, ignoring.");
            break;
        };
        let l = u64::from_le_bytes(*l);
        if l > DATA_SIZE_MAX as u64 {
            log_debug!("Received binary data block of {l} bytes is too large, ignoring entry.");
            return Parsed::Stop;
        }
        let l = l as usize;
        let total = e + 1 + l;
        if too_big(entry_size, total, n) {
            log_debug!(
                "Entry is too big ({}bytes after processing {} fields), ignoring.",
                entry_size + total,
                n + 1
            );
            return Parsed::Stop;
        }
        if value.get(l) != Some(&b'\n') {
            log_debug!("Failed to parse message, ignoring.");
            break;
        }

        if journal_field_valid(line, false) {
            let mut k = Vec::with_capacity(total);
            k.extend_from_slice(line);
            k.push(b'=');
            k.extend_from_slice(&value[..l]);
            manager_process_entry_meta(&k, n, allow_object_pid, meta);
            entry_size += k.len();
            iovec.push(Cow::Owned(k));
        }
        *at += e + 1 + 8 + l + 1;
    }

    if iovec.is_empty() {
        return Parsed::Stop;
    }

    const TRANSPORT: &[u8] = b"_TRANSPORT=journal";
    iovec.push(Cow::Borrowed(TRANSPORT));
    entry_size += TRANSPORT.len();
    if too_big(entry_size, 0, iovec.len()) {
        log_debug!(
            "Entry is too big with {} properties and {entry_size} bytes, ignoring.",
            iovec.len()
        );
        return Parsed::Stop;
    }
    Parsed::Entry
}

/// Processes one entry, and returns whether there may be more of them.
fn manager_process_entry(
    m: &mut Manager,
    buffer: &[u8],
    at: &mut usize,
    context: Option<libc::pid_t>,
    ucred: Option<&libc::ucred>,
    tv: Option<Usec>,
) -> bool {
    let mut meta = EntryMeta {
        priority: LOG_INFO,
        ..Default::default()
    };
    let mut iovec = Vec::with_capacity(16);
    let allow_object_pid = ucred.is_some_and(|u| u.uid == 0);
    if parse_entry(buffer, at, allow_object_pid, &mut iovec, &mut meta) == Parsed::Stop {
        return false;
    }

    let priority = meta.priority;
    let c = context.and_then(|c| m.client_contexts.get(c));
    if !client_context_test_priority(c, priority) {
        return true;
    }

    let value = |f: Option<(usize, usize)>| f.map(|(index, offset)| &iovec[index][offset..]);
    if let Some(message) = value(meta.message) {
        if !client_context_check_keep_log(c, message) {
            return true;
        }

        let identifier = value(meta.identifier);
        if m.config.forward_to_syslog {
            manager_forward_syslog(
                m,
                syslog_fixup_facility(priority),
                identifier,
                message,
                ucred,
                tv,
            );
        }
        if m.config.forward_to_kmsg {
            manager_forward_kmsg(m, priority, identifier, message, ucred);
        }
        if m.config.forward_to_console {
            manager_forward_console(m, priority, identifier, message, ucred);
        }
        if m.config.forward_to_wall {
            manager_forward_wall(m, priority, identifier, message, ucred);
        }
    }

    let slices: Vec<&[u8]> = iovec.iter().map(|i| &**i).collect();
    manager_dispatch_message(m, &slices, context, tv, priority, meta.object_pid);
    // With a message that was let through, upstream's loop over the entries ends here: r is 1 then.
    meta.message.is_none()
}

pub fn manager_process_native_message(
    m: &mut Manager,
    buffer: &[u8],
    ucred: Option<&libc::ucred>,
    tv: Option<Usec>,
    label: Option<&str>,
) {
    let mut context = None;
    if let Some(u) = ucred.filter(|u| pid_is_valid(u.pid)) {
        // Hold on to the entry of the sender: looking up another one, for OBJECT_PID=, can flush it.
        match client_context_acquire(m, u.pid, ucred, label, None) {
            Ok(c) => context = Some(c),
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to retrieve credentials for PID {}, ignoring",
                    u.pid
                );
            }
        }
    }

    let mut at = 0;
    while manager_process_entry(m, buffer, &mut at, context, ucred, tv) {}

    if let Some(c) = context {
        client_context_release(m, c);
    }
}

fn entry_size_max_by_ucred(
    m: &mut Manager,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
) -> usize {
    static ENTRY_SIZE_MAX_ENV: OnceLock<Option<u64>> = OnceLock::new();
    let from_env = ENTRY_SIZE_MAX_ENV.get_or_init(|| {
        let p = secure_getenv("SYSTEMD_JOURNAL_FD_SIZE_MAX")?;
        parse_size(&p, 1024)
            .inspect_err(|e| {
                log_warning_errno!(e, "Failed to parse $SYSTEMD_JOURNAL_FD_SIZE_MAX, ignoring");
            })
            .ok()
    });
    if let Some(max) = from_env {
        return *max as usize;
    }

    // The default limit is quite high, and everybody can use the socket.
    let Some(u) = ucred else {
        return ENTRY_SIZE_UNPRIV_MAX;
    };
    if u.uid == 0 {
        return ENTRY_SIZE_MAX;
    }

    // Coredumps may have the old size, for compatibility.
    if pid_is_valid(u.pid) {
        match client_context_get(m, u.pid, ucred, label, None) {
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to retrieve credentials for PID {}, ignoring",
                    u.pid
                );
            }
            Ok(c) => {
                let unit = m.client_contexts.get(c).and_then(|c| c.unit.as_deref());
                if unit.is_some_and(|u| {
                    u.starts_with("systemd-coredump@") || u == "systemd-coredumpd.service"
                }) {
                    return ENTRY_SIZE_MAX;
                }
            }
        }
    }
    ENTRY_SIZE_UNPRIV_MAX
}

/// A file in memory that is sealed, and hence cannot change below us
struct Mapping(std::ptr::NonNull<libc::c_void>, usize);

impl Mapping {
    fn new(fd: BorrowedFd<'_>, size: usize) -> Result<Self> {
        let length = std::num::NonZeroUsize::new(size).ok_or(Errno::EINVAL)?;
        // SAFETY: a new mapping, which this structure owns.
        let p = unsafe {
            mmap(
                None,
                length,
                ProtFlags::PROT_READ,
                MapFlags::MAP_PRIVATE,
                fd,
                0,
            )
        }?;
        Ok(Self(p, size))
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: mapped until this is dropped, and the seals keep the file as it is.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: nobody refers to the mapping any more.
        let _ = unsafe { munmap(self.0, self.1) };
    }
}

/// Data that did not fit into a datagram, in a file.
pub fn manager_process_native_file(
    m: &mut Manager,
    fd: BorrowedFd<'_>,
    ucred: Option<&libc::ucred>,
    tv: Option<Usec>,
    label: Option<&str>,
) -> Result {
    let refuse = |e: Errno, text: &str| -> Result {
        log_ratelimit_full!(LOG_ERR, "{text}");
        Err(e)
    };

    let st = fstat(fd)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to stat passed file"))?;
    stat_verify_regular(&st).map_err(|e| {
        log_ratelimit_full_errno!(LOG_ERR, e, "File passed is not regular, ignoring message")
    })?;
    if st.st_size <= 0 {
        return Ok(());
    }

    match fd_verify_safe_flags(fd) {
        Ok(_) => {}
        Err(e @ Errno::EREMOTEIO) => {
            return refuse(e, "Unexpected flags of passed memory fd, ignoring message.");
        }
        Err(e) => {
            return Err(log_ratelimit_full_errno!(
                LOG_ERR,
                e,
                "Failed to get flags of passed file"
            ));
        }
    }

    // A sealed memfd can be mapped and used as it is, there is no need to copy the data.
    let sealed = memfd_get_sealed(fd) == Ok(true);

    if !sealed && ucred.is_none_or(|u| u.uid != 0) {
        let k = fd_get_path(fd).map_err(|e| {
            log_ratelimit_full_errno!(LOG_ERR, e, "Failed to get path of passed fd")
        })?;
        let Some(e) = ["/dev/shm/", "/tmp/", "/var/tmp/"]
            .iter()
            .find_map(|p| path_startswith(&k, p))
        else {
            return refuse(
                Errno::EPERM,
                "Received file outside of allowed directories, refusing.",
            );
        };
        if !filename_is_valid(e) {
            return refuse(
                Errno::EPERM,
                "Received file in subdirectory of allowed directories, refusing.",
            );
        }
    }

    // Reading the file doubles the use of memory.
    let size = st.st_size as usize;
    if size > entry_size_max_by_ucred(m, ucred, label) / if sealed { 1 } else { 2 } {
        return refuse(
            Errno::EFBIG,
            &format!("File passed too large ({size} bytes), refusing."),
        );
    }

    if sealed {
        let p = Mapping::new(fd, size)
            .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to map memfd"))?;
        manager_process_native_message(m, p.bytes(), ucred, tv, label);
        return Ok(());
    }

    // See https://github.com/systemd/systemd/issues/1822
    let vfs = fstatvfs(fd).map_err(|e| {
        log_ratelimit_full_errno!(LOG_ERR, e, "Failed to stat file system of passed file")
    })?;
    if vfs.flags().contains(FsFlags::ST_MANDLOCK) {
        return refuse(
            Errno::EPERM,
            "Received file descriptor from file system with mandatory locking enabled, not processing it.",
        );
    }
    // On regular files this bypasses mandatory locks. The check above should do, but the flags of network file systems
    // are not to be trusted.
    fd_nonblock(fd, true)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to make fd non-blocking"))?;

    // The client could truncate the file while it is mapped, hence it is read.
    let mut p = vec![0; size];
    let n = pread(fd, &mut p, 0)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to read file"))?;
    if n > 0 {
        manager_process_native_message(m, &p[..n], ucred, tv, label);
    }
    Ok(())
}

pub fn manager_open_native_socket(m: &mut Manager, native_socket: &str) -> Result {
    let fd = manager_open_socket(m.native_fd.take(), native_socket, libc::SOCK_DGRAM)?;

    set_passcred(fd.as_fd()).map_err(|e| log_error_errno!(e, "SO_PASSCRED failed"))?;
    set_passsec(fd.as_fd(), "SO_PASSSEC failed, ignoring");
    set_timestamp(fd.as_fd()).map_err(|e| log_error_errno!(e, "SO_TIMESTAMP failed"))?;

    let handler = Rc::new(|m: &mut Manager, _: SourceId, fired: Fired| match fired {
        Fired::Io { revents, .. } => manager_process_datagram(m, Datagram::Native, revents),
        _ => Ok(()),
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add native manager fd to event loop"))?;
    m.native_event_source = Some(source);
    m.native_fd = Some(fd);
    m.event
        .set_priority(source, PRIORITY_NORMAL + 5)
        .map_err(|e| log_error_errno!(e, "Failed to adjust native event source priority"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(buffer: &[u8]) -> (Vec<Vec<Vec<u8>>>, usize) {
        let (mut at, mut all) = (0, Vec::new());
        loop {
            let (mut iovec, mut meta) = (Vec::new(), EntryMeta::default());
            if parse_entry(buffer, &mut at, true, &mut iovec, &mut meta) == Parsed::Stop {
                return (all, at);
            }
            all.push(iovec.into_iter().map(Cow::into_owned).collect());
        }
    }

    #[test]
    fn entries_are_separated_by_empty_lines() {
        let (entries, _) = parse(b"A=1\n_B=2\n#C=3\nD\n\x03\0\0\0\0\0\0\0x\ny\n\nE=4\nnoise");
        let transport = b"_TRANSPORT=journal".to_vec();
        assert_eq!(
            entries,
            [
                vec![b"A=1".to_vec(), b"D=x\ny".to_vec(), transport.clone()],
                vec![b"E=4".to_vec(), transport]
            ]
        );
    }

    #[test]
    fn broken_binary_fields_end_the_entry() {
        assert_eq!(parse(b"A=1\nB\n\x05\0\0\0\0\0\0\0xy\n").0.len(), 1);
        assert_eq!(parse(b"B\n\x05\0\0\0").0.len(), 0);
        assert_eq!(parse(b"B\n\xff\xff\xff\xff\xff\xff\xff\xffx\n").0.len(), 0);
        assert_eq!(parse(b"\n\nA=1\n").0.len(), 0);
    }

    #[test]
    fn metadata_is_taken_from_fields() {
        let mut meta = EntryMeta {
            priority: LOG_INFO,
            ..Default::default()
        };
        for (i, f) in [
            "PRIORITY=3",
            "SYSLOG_FACILITY=16",
            "OBJECT_PID=42",
            "MESSAGE=",
            "SYSLOG_IDENTIFIER=",
        ]
        .iter()
        .enumerate()
        {
            manager_process_entry_meta(f.as_bytes(), i, true, &mut meta);
        }
        assert_eq!((meta.priority, meta.object_pid), (16 << 3 | 3, 42));
        assert_eq!((meta.message, meta.identifier), (Some((3, 8)), None));
    }
}
