//! `src/journal/journald-manager.c`

use std::collections::VecDeque;
use std::fmt;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use indexmap::IndexMap;
use libc::{pid_t, uid_t};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, SFlag, fstatat, stat};
use nix::sys::statvfs::fstatvfs;
use sd_basic::acl_util::{AclPerm, fd_add_uid_acl_permission};
use sd_basic::audit_util::audit_session_is_valid;
use sd_basic::cgroup_util::cg_get_root_path;
use sd_basic::common_signal::{MEMORY_PRESSURE, SignalInfo, sigrtmin18_handler, trim_memory};
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_is_transient, errno_of};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::write_timestamp_file_atomic;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{posix_fallocate_loop, touch};
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::id128::{Id128, sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::*;
use sd_basic::mkdir::{mkdir_p, mkdir_parents};
use sd_basic::process_util::{pid_get_comm, pid_is_valid};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::sd_daemon::*;
use sd_basic::sd_messages::{SD_MESSAGE_JOURNAL_DROPPED, SD_MESSAGE_JOURNAL_USAGE};
use sd_basic::selinux_util::mac_selinux_use;
use sd_basic::signal_util::{si_code_from_process, signal_to_string, sigprocmask, sigset_new};
use sd_basic::socket_address::{
    bind, connect, setsockopt_int, sockaddr_un_set_path, sockaddr_un_unlink,
};
use sd_basic::socket_util::{SOMAXCONN_DELUXE, cmsg_space, fd_inc_sndbuf, socket};
use sd_basic::syslog_util::log_namespace_name_valid;
use sd_basic::time::*;
use sd_basic::uid_classification::uid_for_system_journal;
use sd_basic::user_util::{gid_is_valid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_full, log_full_errno, log_full_errno_field, log_info, log_warning, log_warning_errno,
};
use sd_event::pressure::PressureWatch;
use sd_event::{
    Enabled, EventLoop, Fired, HasEventLoop, PRIORITY_IDLE, PRIORITY_IMPORTANT, PRIORITY_NORMAL,
    SourceId,
};
use sd_journal::journal_authenticate_internal::{
    journal_file_auth_append_tag, journal_file_auth_append_tag_maybe,
};
use sd_journal::journal_def::ObjectType;
use sd_journal::journal_file::*;
use sd_journal::journal_file_util::*;
use sd_journal::journal_vacuum::journal_directory_vacuum;
use sd_journal::mmap_cache::{MMapCache, mmap_cache_new};
use sd_journal::sd_journal::*;
use sd_journal::sigbus::page_size;
use sd_journal::{log_ratelimit_full, log_ratelimit_full_errno, log_ratelimit_full_errno_field};

use crate::audit::{manager_open_audit, manager_process_audit_message};
use crate::config::*;
use crate::context::*;
use crate::kmsg::{manager_open_dev_kmsg, manager_open_kernel_seqnum};
use crate::native::{
    manager_open_native_socket, manager_process_native_file, manager_process_native_message,
};
use crate::rate_limit::{JournalRateLimitGroups, journal_ratelimit_test};
use crate::socket::manager_forward_socket;
use crate::stream::*;
use crate::sync::{SyncReqs, sync_req_revalidate_by_timestamp};
use crate::syslog::{manager_open_syslog_socket, manager_process_syslog_message};
use crate::varlink::{JournalServer, manager_close_varlink, manager_open_varlink};

const USER_JOURNALS_MAX: usize = 1024;

const DEFAULT_KMSG_OWN_INTERVAL: Usec = 5 * USEC_PER_SEC;
const DEFAULT_KMSG_OWN_BURST: u32 = 50;

const RECHECK_SPACE_USEC: Usec = 30 * USEC_PER_SEC;

const NOTIFY_SNDBUF_SIZE: usize = 8 * 1024 * 1024;

/// Changes within this time are posted together.
const POST_CHANGE_TIMER_INTERVAL_USEC: Usec = 250 * USEC_PER_MSEC;

const DEFERRED_CLOSES_MAX: usize = 4096;

const IDLE_TIMEOUT_USEC: Usec = 30 * USEC_PER_SEC;

/// The size of a packet of audit, `MAX_AUDIT_MESSAGE_LENGTH`
const MAX_AUDIT_MESSAGE_LENGTH: usize = 8970;
const LINE_MAX: usize = 2048;
const NAME_MAX: usize = 255;

const SO_PASSRIGHTS: i32 = 83;
const SCM_SECURITY: i32 = 3;

#[derive(Clone, Copy, Debug, Default)]
pub struct JournalStorageSpace {
    timestamp: Usec,

    available: u64,
    limit: u64,

    /// taken by journal files
    vfs_used: u64,
    vfs_available: u64,
}

#[derive(Debug)]
pub struct JournalStorage {
    name: &'static str,
    pub path: String,

    pub metrics: JournalMetrics,
    space: JournalStorageSpace,
}

impl JournalStorage {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            path: String::new(),
            metrics: Default::default(),
            space: Default::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageKind {
    System,
    Runtime,
}

/// One of the open files
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalRef {
    Runtime,
    System,
    User(uid_t),
}

/// Numbers in a mapped file, so that they are still there when we are started again
pub struct SeqnumFile {
    p: NonNull<AtomicU64>,
    n: usize,
}

impl SeqnumFile {
    fn at(&self, i: usize) -> &AtomicU64 {
        assert!(i < self.n, "there is no number {i} in the file");
        // SAFETY: within the mapping, as was just checked.
        let p = unsafe { self.p.add(i) };
        // SAFETY: the mapping is there as long as we are.
        unsafe { p.as_ref() }
    }

    pub fn get(&self, i: usize) -> u64 {
        self.at(i).load(Relaxed)
    }

    pub fn set(&self, i: usize, v: u64) {
        self.at(i).store(v, Relaxed);
    }
}

impl Drop for SeqnumFile {
    fn drop(&mut self) {
        // SAFETY: nobody refers to the mapping any more.
        unsafe { libc::munmap(self.p.as_ptr().cast(), self.n * 8) };
    }
}

/// `SeqnumData`: the ID of the counter, 16 bytes, and the counter
const SEQNUM_WORDS: usize = 3;

fn read_seqnum(s: &SeqnumFile) -> (u64, Id128) {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&s.get(0).to_ne_bytes());
    id[8..].copy_from_slice(&s.get(1).to_ne_bytes());
    (s.get(2), Id128::from_bytes(id))
}

fn write_seqnum(s: &SeqnumFile, seqnum: u64, id: Id128) {
    let word = |i: usize| u64::from_ne_bytes(std::array::from_fn(|n| id.bytes[i + n]));
    s.set(0, word(0));
    s.set(1, word(8));
    s.set(2, seqnum);
}

pub struct Manager {
    pub event: EventLoop<Manager>,
    exit_requested: bool,
    /// `SD_EVENT_FINISHED`
    finished: bool,

    pub namespace: Option<String>,

    pub syslog_fd: Option<OwnedFd>,
    pub native_fd: Option<OwnedFd>,
    pub stdout_fd: Option<OwnedFd>,
    pub dev_kmsg_fd: Option<OwnedFd>,
    pub audit_fd: Option<OwnedFd>,
    hostname_fd: Option<OwnedFd>,
    pub notify_fd: Option<OwnedFd>,
    pub forward_socket_fd: Option<OwnedFd>,

    pub syslog_event_source: Option<SourceId>,
    pub native_event_source: Option<SourceId>,
    pub stdout_event_source: Option<SourceId>,
    pub dev_kmsg_event_source: Option<SourceId>,
    pub audit_event_source: Option<SourceId>,
    sync_event_source: Option<SourceId>,
    pub notify_event_source: Option<SourceId>,
    watchdog_event_source: Option<SourceId>,
    idle_event_source: Option<SourceId>,
    /// One timer for all files, with the point in time it is set to
    post_change_timer: Option<(SourceId, Usec)>,

    runtime_journal: Option<JournalFile>,
    pub system_journal: Option<JournalFile>,
    /// In the order in which they were opened
    user_journals: IndexMap<uid_t, JournalFile>,

    seqnum: Option<SeqnumFile>,

    buffer: Vec<u8>,

    ratelimit_groups_by_id: JournalRateLimitGroups,

    pub runtime_storage: JournalStorage,
    pub system_storage: JournalStorage,

    send_watchdog: bool,
    sent_notify_ready: bool,
    sync_scheduled: bool,

    pub n_forward_syslog_missed: u32,
    pub last_warn_forward_syslog_missed: Usec,

    pub oldest_file_usec: Usec,

    pub stdout_streams: StdoutStreams,
    pub next_stream_id: StreamId,
    pub stdout_streams_notify_queue: VecDeque<StreamId>,

    mmap: MMapCache,

    /// Files that are being taken offline
    deferred_closes: DeferredCloses,

    pub kernel_seqnum: Option<SeqnumFile>,
    pub kmsg_own_ratelimit: RateLimit,

    machine_id_field: String,
    boot_id_field: String,
    hostname_field: String,
    namespace_field: String,
    pub runtime_directory: String,

    /// Cached, to not query it all the time
    pub cgroup_root: Option<String>,

    watchdog_usec: Usec,

    last_realtime_clock: Usec,

    pub client_contexts: ClientContexts,
    /// The context of ourselves
    pub my_context: Option<pid_t>,
    pub pid1_context: Option<pid_t>,

    pub varlink_server: Option<JournalServer>,

    /// Time stamps of the last message of each source: the first two are CLOCK_REALTIME, the other CLOCK_BOOTTIME
    pub native_timestamp: Usec,
    pub syslog_timestamp: Usec,
    pub dev_kmsg_timestamp: Usec,

    pub sync_reqs: SyncReqs,

    pub config: MergedConfig,
    pub config_by_cred: JournalConfig,
    pub config_by_conf: JournalConfig,
    pub config_by_cmdline: JournalConfig,
}

impl HasEventLoop for Manager {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

/// The fields of an entry that we make up, in one buffer
#[derive(Default)]
pub struct Fields {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl Fields {
    pub fn new() -> Self {
        Self {
            data: Vec::with_capacity(1024),
            ends: Vec::with_capacity(32),
        }
    }

    /// `FIELD=value`
    pub fn push(&mut self, field: &[u8]) {
        self.data.extend_from_slice(field);
        self.ends.push(self.data.len());
    }

    pub fn push_field(&mut self, name: &str, value: &[u8]) {
        self.data.extend_from_slice(name.as_bytes());
        self.data.push(b'=');
        self.push(value);
    }

    pub fn push_fmt(&mut self, args: fmt::Arguments<'_>) {
        let _ = self.data.write_fmt(args);
        self.push(b"");
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            let s = start;
            start = *end;
            &self.data[s..*end]
        })
    }

    pub fn slices(&self) -> Vec<&[u8]> {
        self.iter().collect()
    }
}

pub const fn log_fac(priority: i32) -> i32 {
    (priority & libc::LOG_FACMASK) >> 3
}

/// Up to the first NUL, where C takes something for a string
pub fn cstring(s: &[u8]) -> &[u8] {
    &s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())]
}

/// # Safety
/// Nobody else owns the descriptor, such as one that a system call just returned.
pub unsafe fn own_fd(fd: RawFd) -> OwnedFd {
    // SAFETY: passed on to the caller.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// `log_received_signal()`
fn log_received_signal(level: i32, si: &SignalInfo) {
    let name = signal_to_string(si.signo);
    if si_code_from_process(si.code) && pid_is_valid(si.pid) {
        let comm = pid_get_comm(si.pid);
        log_full!(
            level,
            "Received SIG{name} from PID {} ({}).",
            si.pid,
            comm.as_deref().unwrap_or("n/a")
        );
    } else {
        log_full!(level, "Received SIG{name}.");
    }
}

pub fn set_passcred(fd: BorrowedFd<'_>) -> Result {
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
}

pub fn set_timestamp(fd: BorrowedFd<'_>) -> Result {
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)
}

/// Has the kernel refuse descriptors for a socket where they make no sense.
pub fn refuse_fds(fd: BorrowedFd<'_>) {
    if let Err(e) = setsockopt_int(fd, libc::SOL_SOCKET, SO_PASSRIGHTS, 0) {
        log_debug_errno!(e, "Failed to turn off SO_PASSRIGHTS, ignoring");
    }
}

pub fn set_passsec(fd: BorrowedFd<'_>, text: &str) {
    if mac_selinux_use()
        && let Err(e) = setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_PASSSEC, 1)
    {
        log_full_errno!(
            if errno_is_not_supported(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            },
            e,
            "{text}"
        );
    }
}

/// The socket that was passed in, or a new one at that path, which everybody can write to.
pub fn manager_open_socket(fd: Option<OwnedFd>, path: &str, socket_type: i32) -> Result<OwnedFd> {
    if let Some(fd) = fd {
        let _ = fd_nonblock(fd.as_fd(), true);
        return Ok(fd);
    }

    let sa = sockaddr_un_set_path(path).map_err(|e| {
        log_error_errno!(e, "Unable to use namespace path {path} for AF_UNIX socket")
    })?;
    let fd = socket(
        libc::AF_UNIX,
        socket_type | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_error_errno!(e, "socket() failed"))?;

    let _ = sockaddr_un_unlink(&sa);
    bind(fd.as_fd(), &sa).map_err(|e| log_error_errno!(e, "bind({path}) failed"))?;
    let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666));

    if socket_type == libc::SOCK_STREAM {
        // SAFETY: on a descriptor of our own.
        Errno::result(unsafe { libc::listen(fd.as_raw_fd(), SOMAXCONN_DELUXE) })
            .map_err(|e| log_error_errno!(e, "listen({path}) failed"))?;
    }
    Ok(fd)
}

/// What [`receive`] got.
#[derive(Default)]
pub struct Received {
    pub size: usize,
    msg_flags: i32,
    pub ucred: Option<libc::ucred>,
    timestamp: Option<Usec>,
    label: Option<String>,
    fds: Vec<OwnedFd>,
    /// The port of the sender, for netlink sockets
    netlink_port: Option<u32>,
}

/// `recvmsg()` without waiting, with everything that senders of messages may attach.
pub fn receive(fd: BorrowedFd<'_>, buffer: &mut [u8]) -> Result<Received> {
    const CONTROL: usize = cmsg_space(size_of::<libc::ucred>())
        + cmsg_space(size_of::<libc::timeval>())
        + cmsg_space(size_of::<libc::c_int>())
        + cmsg_space(NAME_MAX);
    let mut control = [0u64; CONTROL.div_ceil(8)];
    let mut received = Received::default();
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };

    // SAFETY: plain structures, for which all zeroes means that there is nothing.
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_name = (&raw mut sa).cast();
    mh.msg_namelen = size_of_val(&sa) as u32;
    mh.msg_iov = &raw mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = control.as_mut_ptr().cast();
    mh.msg_controllen = CONTROL as _;

    // SAFETY: the header refers to buffers that outlive the call, with their sizes.
    let n = unsafe {
        libc::recvmsg(
            fd.as_raw_fd(),
            &raw mut mh,
            libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
        )
    };
    received.size = Errno::result(n)? as usize;
    received.msg_flags = mh.msg_flags;
    if mh.msg_namelen as usize == size_of::<libc::sockaddr_nl>()
        && i32::from(sa.ss_family) == libc::AF_NETLINK
    {
        // SAFETY: the address is of this type, as was just checked, and there is room for any type.
        let nl = unsafe { (&raw const sa).cast::<libc::sockaddr_nl>().read() };
        received.netlink_port = Some(nl.nl_pid);
    }

    // SAFETY: the kernel filled in the header.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const mh) };
    // SAFETY: what CMSG_FIRSTHDR() and CMSG_NXTHDR() return is a complete header in `control`, or NULL.
    while let Some(c) = unsafe { cmsg.as_ref() } {
        // SAFETY: only calculates.
        let len = c.cmsg_len - unsafe { libc::CMSG_LEN(0) } as usize;
        // SAFETY: the header is complete, so the data follow it.
        let data = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: as many bytes as the kernel says that it wrote.
        let data = unsafe { std::slice::from_raw_parts(data, len) };

        match (c.cmsg_level, c.cmsg_type) {
            (libc::SOL_SOCKET, libc::SCM_CREDENTIALS) if len == size_of::<libc::ucred>() => {
                let (n, _) = data.as_chunks::<4>();
                received.ucred = Some(libc::ucred {
                    pid: pid_t::from_ne_bytes(n[0]),
                    uid: uid_t::from_ne_bytes(n[1]),
                    gid: libc::gid_t::from_ne_bytes(n[2]),
                });
            }
            (libc::SOL_SOCKET, libc::SCM_TIMESTAMP) if len == size_of::<libc::timeval>() => {
                let (n, _) = data.as_chunks();
                received.timestamp = Some(timeval_load(&libc::timeval {
                    tv_sec: libc::time_t::from_ne_bytes(n[0]),
                    tv_usec: libc::suseconds_t::from_ne_bytes(n[1]),
                }));
            }
            (libc::SOL_SOCKET, SCM_SECURITY) if mac_selinux_use() => {
                received.label = String::from_utf8(cstring(data).to_vec())
                    .ok()
                    .filter(|l| !l.is_empty());
            }
            (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                let (fds, _) = data.as_chunks();
                for n in fds {
                    // SAFETY: the kernel made it for this message.
                    let fd = unsafe { own_fd(RawFd::from_ne_bytes(*n)) };
                    received.fds.push(fd);
                }
            }
            _ => {}
        }
        // SAFETY: `cmsg` is a header of `mh`.
        cmsg = unsafe { libc::CMSG_NXTHDR(&raw const mh, cmsg) };
    }
    Ok(received)
}

fn storage(m: &mut Manager, which: StorageKind) -> &mut JournalStorage {
    match which {
        StorageKind::System => &mut m.system_storage,
        StorageKind::Runtime => &mut m.runtime_storage,
    }
}

/// What journal files in the directory take, and what is free
fn manager_determine_path_usage(path: &str) -> Result<(u64, u64)> {
    let d = open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        let level = if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_ERR
        };
        log_ratelimit_full_errno!(level, e, "Failed to open {path}")
    })?;
    let ss = fstatvfs(&d)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Failed to fstatvfs({path})"))?;

    let mut used = 0;
    let names = nix::dir::Dir::from_fd(d.try_clone().map_err(|e| errno_of(&e))?)?;
    for de in names.into_iter().map_while(|de| de.ok()) {
        let name = de.file_name();
        if !name.to_bytes().ends_with(b".journal") && !name.to_bytes().ends_with(b".journal~") {
            continue;
        }
        match fstatat(&d, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(st) if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG => {
                used += st.st_blocks as u64 * 512;
            }
            Ok(_) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to stat {path}/{}, ignoring",
                    name.to_string_lossy()
                );
            }
        }
    }
    Ok((used, ss.block_size() as u64 * ss.blocks_available() as u64))
}

fn cache_space_refresh(storage: &mut JournalStorage) -> Result {
    let ts = now(libc::CLOCK_MONOTONIC);
    let space = &storage.space;
    if space.timestamp != 0 && usec_add(space.timestamp, RECHECK_SPACE_USEC) > ts {
        return Ok(());
    }

    let (vfs_used, vfs_available) = manager_determine_path_usage(&storage.path)?;
    let metrics = &storage.metrics;
    let avail = vfs_available.saturating_sub(metrics.keep_free);
    // Not clamp(): the minimum may well be above the maximum, which wins then.
    let limit = vfs_used
        .wrapping_add(avail)
        .max(metrics.min_use)
        .min(metrics.max_use);
    storage.space = JournalStorageSpace {
        timestamp: ts,
        available: limit.saturating_sub(vfs_used),
        limit,
        vfs_used,
        vfs_available,
    };
    Ok(())
}

/// Raises the minimum to the current usage when the files are opened for the first time, so that sudden spikes in disk
/// usage do not cause us to vacuum without bounds. Only a restart resets this.
fn patch_min_use(storage: &mut JournalStorage) {
    storage.metrics.min_use = storage.metrics.min_use.max(storage.space.vfs_used);
}

fn manager_current_storage(m: &Manager) -> StorageKind {
    if m.system_journal.is_some() {
        StorageKind::System
    } else {
        StorageKind::Runtime
    }
}

/// How much is available, 0 if that is not known
fn manager_determine_space(m: &mut Manager) -> u64 {
    let which = manager_current_storage(m);
    let js = storage(m, which);
    if cache_space_refresh(js).is_ok() {
        js.space.available
    } else {
        0
    }
}

/// Without a `which` about the storage in use
pub fn manager_space_usage_message(m: &mut Manager, which: Option<StorageKind>) {
    let which = which.unwrap_or_else(|| manager_current_storage(m));
    let s = storage(m, which);
    if cache_space_refresh(s).is_err() {
        return;
    }

    let (name, path, space, metrics) = (s.name, s.path.clone(), s.space, s.metrics);
    let message = format!(
        "{name} ({path}) is {}, max {}, {} free.",
        format_bytes(space.vfs_used),
        format_bytes(space.limit),
        format_bytes(space.available)
    );
    let mut items = vec![("JOURNAL_NAME", name.to_owned()), ("JOURNAL_PATH", path)];
    for (field, pretty, v) in [
        ("CURRENT_USE", "CURRENT_USE_PRETTY", space.vfs_used),
        ("MAX_USE", "MAX_USE_PRETTY", metrics.max_use),
        ("DISK_KEEP_FREE", "DISK_KEEP_FREE_PRETTY", metrics.keep_free),
        (
            "DISK_AVAILABLE",
            "DISK_AVAILABLE_PRETTY",
            space.vfs_available,
        ),
        ("LIMIT", "LIMIT_PRETTY", space.limit),
        ("AVAILABLE", "AVAILABLE_PRETTY", space.available),
    ] {
        items.push((field, v.to_string()));
        items.push((pretty, format_bytes(v)));
    }
    manager_driver_message(m, 0, Some(SD_MESSAGE_JOURNAL_USAGE), &message, &items);
}

fn manager_add_acls(f: &JournalFile, uid: uid_t) {
    if uid_for_system_journal(uid) {
        return;
    }
    if let Err(e) = fd_add_uid_acl_permission(f.fd.as_fd(), uid, AclPerm::READ) {
        log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to set ACL on {}, ignoring", f.path);
    }
}

fn manager_get_file_flags(m: &Manager, seal: bool) -> JournalFileFlags {
    let mut flags = JournalFileFlags::STRICT_ORDER;
    flags.set(JournalFileFlags::COMPRESS, m.config.compress);
    flags.set(JournalFileFlags::SEAL, seal);
    flags
}

fn clear_deferred_closes(m: &mut Manager) {
    m.deferred_closes
        .drain(..)
        .for_each(journal_file_offline_close);
}

fn clear_user_journals(m: &mut Manager) {
    m.user_journals
        .drain(..)
        .for_each(|(_, f)| journal_file_offline_close(f));
}

fn manager_open_journal(
    m: &mut Manager,
    reliably: bool,
    fname: &str,
    open_flags: i32,
    seal: bool,
    which: StorageKind,
) -> Result<JournalFile> {
    let file_flags = manager_get_file_flags(m, seal);
    clear_deferred_closes(m);

    let (threshold, mmap) = (m.config.compress_threshold_bytes, m.mmap.clone());
    let metrics = Some(&mut storage(m, which).metrics);
    let mut f = if reliably {
        journal_file_open_reliably(
            fname, open_flags, file_flags, 0o640, threshold, metrics, &mmap,
        )?
    } else {
        journal_file_open(
            None,
            Some(fname),
            open_flags,
            file_flags,
            0o640,
            threshold,
            metrics,
            &mmap,
            None,
        )?
    };
    journal_file_enable_post_change_timer(&mut f, POST_CHANGE_TIMER_INTERVAL_USEC);
    Ok(f)
}

/// Namespaces are assumed to always have access to /var, there is no flushing for them.
fn manager_flushed_flag_is_set(m: &Manager) -> bool {
    m.namespace.is_some() || stat(format!("{}/flushed", m.runtime_directory).as_str()).is_ok()
}

fn manager_drop_flushed_flag(m: &Manager) {
    if m.namespace.is_some() {
        return;
    }
    let f = format!("{}/flushed", m.runtime_directory);
    if let Err(e) = nix::unistd::unlink(f.as_str())
        && e != Errno::ENOENT
    {
        log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to unlink {f}, ignoring");
    }
}

fn mkdir(path: &str, mode: u32) {
    let _ = nix::unistd::mkdir(path, Mode::from_bits_truncate(mode));
}

fn manager_system_journal_open(
    m: &mut Manager,
    flush_requested: bool,
    relinquish_requested: bool,
) -> Result {
    if m.system_journal.is_none()
        && matches!(m.config.storage, Storage::Persistent | Storage::Auto)
        && (flush_requested || manager_flushed_flag_is_set(m))
        && !relinquish_requested
    {
        // In auto mode the directory of the machine is made, but not the one it is in.
        if m.config.storage == Storage::Persistent {
            let _ = mkdir_parents(&m.system_storage.path, 0o755);
        }
        mkdir(&m.system_storage.path, 0o755);

        let f = format!("{}/system.journal", m.system_storage.path);
        match manager_open_journal(
            m,
            true,
            &f,
            libc::O_RDWR | libc::O_CREAT,
            m.config.seal,
            StorageKind::System,
        ) {
            Ok(f) => {
                manager_add_acls(&f, 0);
                m.system_journal = Some(f);
                let _ = cache_space_refresh(&mut m.system_storage);
                patch_min_use(&mut m.system_storage);
            }
            Err(Errno::ENOENT | Errno::EROFS) => {}
            Err(e) => {
                log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to open system journal");
            }
        }

        // If the runtime journal is open after a flush, rotating the system journal had failed for lack of space. Now
        // that it is back, flush once more, which closes the runtime journal.
        if !flush_requested {
            let _ = manager_flush_to_var(m, true);
        }
    }

    if m.runtime_journal.is_some() || m.config.storage == Storage::None {
        return Ok(());
    }

    let f = format!("{}/system.journal", m.runtime_storage.path);
    if m.system_journal.is_none() || relinquish_requested {
        let _ = mkdir_parents(&m.runtime_storage.path, 0o755);
        mkdir(&m.runtime_storage.path, 0o750);

        let f = manager_open_journal(
            m,
            true,
            &f,
            libc::O_RDWR | libc::O_CREAT,
            false,
            StorageKind::Runtime,
        )
        .map_err(|e| log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to open runtime journal"))?;
        m.runtime_journal = Some(f);
    } else if !manager_flushed_flag_is_set(m) {
        // Only if it is there already, to flush it into the system journal
        match manager_open_journal(m, false, &f, libc::O_RDWR, false, StorageKind::Runtime) {
            Ok(f) => m.runtime_journal = Some(f),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to open runtime journal");
            }
        }
    }

    if let Some(f) = &m.runtime_journal {
        manager_add_acls(f, 0);
        let _ = cache_space_refresh(&mut m.runtime_storage);
        patch_min_use(&mut m.runtime_storage);
        manager_drop_flushed_flag(m);
    }
    Ok(())
}

/// Opens the journal of the user unless it is open already.
fn manager_find_user_journal(m: &mut Manager, uid: uid_t) -> Result {
    if m.user_journals.contains_key(&uid) {
        return Ok(());
    }

    let p = format!("{}/user-{uid}.journal", m.system_storage.path);

    while m.user_journals.len() >= USER_JOURNALS_MAX {
        if let Some((_, first)) = m.user_journals.shift_remove_index(0) {
            journal_file_offline_close(first);
        }
    }

    let f = manager_open_journal(
        m,
        true,
        &p,
        libc::O_RDWR | libc::O_CREAT,
        m.config.seal,
        StorageKind::System,
    )?;
    manager_add_acls(&f, uid);
    m.user_journals.insert(uid, f);
    Ok(())
}

fn manager_find_journal(m: &mut Manager, uid: uid_t) -> Option<JournalRef> {
    // A rotation that could not create the new file, for lack of space, leaves us without one. This does nothing if the
    // files are open, and recovers if not. See https://github.com/systemd/systemd/issues/3968
    let _ = manager_system_journal_open(m, false, false);

    // The logs of users are separate in /var only. As long as the runtime file is open everything goes there, to have the
    // right order when it is flushed.
    if m.runtime_journal.is_some() {
        return Some(JournalRef::Runtime);
    }

    // See https://github.com/systemd/systemd/issues/20390
    if !matches!(m.config.storage, Storage::Auto | Storage::Persistent) {
        return None;
    }

    if !uid_for_system_journal(uid) {
        match manager_find_user_journal(m, uid) {
            Ok(()) => return Some(JournalRef::User(uid)),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to open user journal file, falling back to system journal"
                );
            }
        }
    }

    m.system_journal.is_some().then_some(JournalRef::System)
}

fn journal(m: &mut Manager, which: JournalRef) -> Option<&mut JournalFile> {
    match which {
        JournalRef::Runtime => m.runtime_journal.as_mut(),
        JournalRef::System => m.system_journal.as_mut(),
        JournalRef::User(uid) => m.user_journals.get_mut(&uid),
    }
}

/// Replaces the file by its successor. If only archiving it worked, it is closed afterwards.
fn manager_rotate_journal_ref(m: &mut Manager, which: JournalRef) -> Result {
    let (name, uid) = match which {
        JournalRef::Runtime => ("runtime", 0),
        JournalRef::System => ("system", 0),
        JournalRef::User(uid) => ("user", uid),
    };
    let flags = manager_get_file_flags(m, which != JournalRef::Runtime && m.config.seal);

    let mut index = 0;
    let mut f = match which {
        JournalRef::Runtime => m.runtime_journal.take(),
        JournalRef::System => m.system_journal.take(),
        JournalRef::User(uid) => m.user_journals.shift_remove_full(&uid).map(|(i, _, f)| {
            index = i;
            f
        }),
    };
    match &f {
        Some(f) => log_debug!("Rotating journal file {}.", f.path),
        None => return Err(Errno::EINVAL),
    }

    let threshold = m.config.compress_threshold_bytes;
    let r = match journal_file_rotate(
        &mut f,
        &m.mmap,
        flags,
        threshold,
        Some(&mut m.deferred_closes),
    ) {
        Ok(new) => {
            manager_add_acls(&new, uid);
            f = Some(new);
            Ok(())
        }
        Err(e) => Err(match &f {
            Some(f) => log_ratelimit_full_errno!(LOG_ERR, e, "Failed to rotate {}", f.path),
            None => log_ratelimit_full_errno!(LOG_ERR, e, "Failed to create new {name} journal"),
        }),
    };
    match (which, f) {
        (JournalRef::Runtime, f) => m.runtime_journal = f,
        (JournalRef::System, f) => m.system_journal = f,
        (JournalRef::User(uid), Some(f)) => {
            m.user_journals.shift_insert(index, uid, f);
        }
        (JournalRef::User(_), None) => {}
    }
    r
}

/// Closes those that are offline by now.
fn manager_process_deferred_closes(m: &mut Manager) {
    m.deferred_closes
        .extract_if(.., |f| !journal_file_is_offlining(f))
        .for_each(journal_file_offline_close);
}

/// Keeps the list from growing without bounds.
fn manager_vacuum_deferred_closes(m: &mut Manager) {
    if m.deferred_closes.len() < DEFERRED_CLOSES_MAX {
        return;
    }
    manager_process_deferred_closes(m);
    let n = (m.deferred_closes.len() + 1).saturating_sub(DEFERRED_CLOSES_MAX);
    m.deferred_closes
        .drain(..n)
        .for_each(journal_file_offline_close);
}

fn manager_archive_offline_user_journals(m: &mut Manager) {
    let path = m.system_storage.path.clone();
    let d = match open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(d) => d,
        Err(Errno::ENOENT) => return,
        Err(e) => {
            log_ratelimit_full_errno!(LOG_ERR, e, "Failed to open {path}");
            return;
        }
    };
    let Ok(names) = std::fs::read_dir(&path) else {
        return;
    };

    for de in names {
        let name = match de {
            Ok(de) => de.file_name(),
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    errno_of(&e),
                    "Failed to enumerate {path}, ignoring"
                );
                break;
            }
        };
        let Some(name) = name.to_str() else { continue };

        let uid = match journal_file_parse_uid_from_filename(name) {
            Ok(uid) => uid,
            // Not a journal of a user
            Err(Errno::EREMOTE) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to parse UID from file name '{name}', ignoring");
                continue;
            }
        };
        // Those that are open are rotated already.
        if m.user_journals.contains_key(&uid) {
            continue;
        }

        let full = format!("{path}/{name}");
        let flags = OFlag::O_RDWR
            | OFlag::O_CLOEXEC
            | OFlag::O_NOCTTY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK;
        let fd = match openat(&d, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                let level = if matches!(e, Errno::ELOOP | Errno::ENOENT) {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_ratelimit_full_errno!(
                    level,
                    e,
                    "Failed to open journal file '{full}' for rotation"
                );
                continue;
            }
        };

        manager_vacuum_deferred_closes(m);

        // The strict order does not matter for archiving it.
        let file_flags = manager_get_file_flags(m, m.config.seal) - JournalFileFlags::STRICT_ORDER;
        let r = journal_file_open(
            Some(fd),
            Some(&full),
            libc::O_RDWR,
            file_flags,
            0o640,
            m.config.compress_threshold_bytes,
            Some(&mut m.system_storage.metrics),
            &m.mmap,
            None,
        );
        let mut f = match r {
            Ok(f) => f,
            Err(e) => {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    e,
                    "Failed to read journal file {full} for rotation, trying to move it out of the way"
                );
                match journal_file_dispose(d.as_fd(), name) {
                    Ok(()) => log_debug!("Successfully moved {full} out of the way."),
                    Err(e) => {
                        log_ratelimit_full_errno!(
                            LOG_WARNING,
                            e,
                            "Failed to move {full} out of the way, ignoring"
                        );
                    }
                }
                continue;
            }
        };

        if let Err(e) = journal_file_auth_append_tag(&mut f) {
            log_debug_errno!(e, "Failed to append tag when closing journal, ignoring");
        }
        if let Err(e) = journal_file_archive(&mut f) {
            log_debug_errno!(e, "Failed to archive journal file '{full}', ignoring");
        }
        journal_file_initiate_close(f, Some(&mut m.deferred_closes));
    }
}

fn manager_rotate(m: &mut Manager) {
    log_debug!("Rotating...");

    let _ = manager_rotate_journal_ref(m, JournalRef::Runtime);
    let _ = manager_rotate_journal_ref(m, JournalRef::System);
    let uids: Vec<uid_t> = m.user_journals.keys().copied().collect();
    for uid in uids {
        let _ = manager_rotate_journal_ref(m, JournalRef::User(uid));
    }

    // Also those of users that are not open, but only if we have access to /var, i.e. do not log to the runtime journal.
    if m.runtime_journal.is_none() {
        manager_archive_offline_user_journals(m);
    }

    manager_process_deferred_closes(m);
}

fn manager_rotate_journal(m: &mut Manager, which: JournalRef) {
    let _ = manager_rotate_journal_ref(m, which);
    manager_process_deferred_closes(m);
}

fn manager_sync(m: &mut Manager, wait: bool) {
    if let Some(f) = &mut m.system_journal
        && let Err(e) = journal_file_set_offline(f, wait)
    {
        log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to sync system journal, ignoring");
    }
    for f in m.user_journals.values_mut() {
        if let Err(e) = journal_file_set_offline(f, wait) {
            log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to sync user journal, ignoring");
        }
    }

    if let Some(source) = m.sync_event_source
        && let Err(e) = m.event.set_enabled(source, Enabled::Off)
    {
        log_ratelimit_full_errno!(
            LOG_WARNING,
            e,
            "Failed to disable sync timer source, ignoring"
        );
    }
    m.sync_scheduled = false;
}

fn manager_do_vacuum(m: &mut Manager, which: StorageKind, verbose: bool) {
    let _ = cache_space_refresh(storage(m, which));
    if verbose {
        manager_space_usage_message(m, Some(which));
    }

    let max_retention_usec = m.config.max_retention_usec;
    let s = storage(m, which);
    let r = journal_directory_vacuum(
        &s.path,
        s.space.limit,
        s.metrics.n_max_files,
        max_retention_usec,
        verbose,
    );
    s.space = JournalStorageSpace::default();
    match r {
        Ok(Some(oldest)) if m.oldest_file_usec == 0 || oldest < m.oldest_file_usec => {
            m.oldest_file_usec = oldest
        }
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => {
            let path = &storage(m, which).path;
            log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to vacuum {path}, ignoring");
        }
    }
}

pub fn manager_vacuum(m: &mut Manager, verbose: bool) {
    log_debug!("Vacuuming...");

    m.oldest_file_usec = 0;

    if m.system_journal.is_some() {
        manager_do_vacuum(m, StorageKind::System, verbose);
    }
    if m.runtime_journal.is_some() {
        manager_do_vacuum(m, StorageKind::Runtime, verbose);
    }
}

fn manager_cache_hostname(m: &mut Manager) {
    m.hostname_field = format!("_HOSTNAME={}", gethostname_malloc());
}

/// Whether rotating the file might help against the error.
fn shall_try_append_again(path: &str, e: Errno) -> bool {
    let (level, what) = match e {
        // A configured limit, one of the file system, the quota, and a full disk
        Errno::E2BIG | Errno::EFBIG | Errno::EDQUOT | Errno::ENOSPC => {
            log_full_errno_field!(LOG_DEBUG, e, "{path}: Allocation limit reached, rotating.");
            return true;
        }
        // Rotating fails then, which leaves us without a system journal. Hence the runtime journal is opened when
        // manager_find_journal() looks for one.
        Errno::EROFS => (LOG_WARNING, "Read-only file system, rotating."),
        Errno::EIO => (LOG_WARNING, "IO error, rotating."),
        Errno::EHOSTDOWN => (LOG_INFO, "Journal file from other machine, rotating."),
        Errno::EBUSY => (LOG_INFO, "Unclean shutdown, rotating."),
        Errno::EPROTONOSUPPORT => (LOG_INFO, "Unsupported feature, rotating."),
        // Corrupted, truncated, archived already, and a reference that is out of bounds
        Errno::EBADMSG | Errno::ENODATA | Errno::ESHUTDOWN | Errno::EADDRNOTAVAIL => {
            (LOG_INFO, "Journal file corrupted, rotating.")
        }
        Errno::EIDRM => (LOG_INFO, "Journal file has been deleted, rotating."),
        Errno::EREMCHG => (
            LOG_INFO,
            "Realtime clock jumped backwards relative to last journal entry, rotating.",
        ),
        Errno::ENOTNAM => (
            LOG_INFO,
            "Monotonic clock jumped backwards relative to last journal entry with the same boot ID, rotating.",
        ),
        Errno::EILSEQ => (
            LOG_INFO,
            "Journal file uses a different sequence number ID, rotating.",
        ),
        Errno::EAFNOSUPPORT => {
            log_ratelimit_full_errno_field!(
                LOG_ERR,
                Errno::EAFNOSUPPORT,
                "{path}: Underlying file system does not support memory mapping or another required file system feature."
            );
            return false;
        }
        e => {
            log_ratelimit_full_errno!(
                LOG_ERR,
                e,
                "{path}: Unexpected error while writing to journal file"
            );
            return false;
        }
    };
    log_ratelimit_full_errno_field!(level, e, "{path}: {what}");
    true
}

/// Sees to it that the changes of a file are posted in time.
fn manager_schedule_post_change(m: &mut Manager, deadline: Option<Usec>) {
    let Some(deadline) = deadline else { return };
    let r = match m.post_change_timer {
        Some((_, armed)) if armed <= deadline => return,
        Some((source, _)) => m
            .event
            .set_time(source, deadline)
            .and_then(|()| m.event.set_enabled(source, Enabled::OneShot))
            .map(|()| source),
        None => m.event.add_time(
            libc::CLOCK_MONOTONIC,
            deadline,
            0,
            Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
                manager_post_changes(m);
                Ok(())
            }),
        ),
    };
    match r {
        Ok(source) => m.post_change_timer = Some((source, deadline)),
        Err(e) => {
            log_debug_errno!(e, "Failed to schedule post-change");
            manager_post_changes(m);
        }
    }
}

/// Posts the changes of all files whose time has come, or of all if there is no timer.
fn manager_post_changes(m: &mut Manager) {
    let n = if m.post_change_timer.is_some() {
        now(libc::CLOCK_MONOTONIC)
    } else {
        USEC_INFINITY
    };
    let files = m
        .runtime_journal
        .iter_mut()
        .chain(&mut m.system_journal)
        .chain(m.user_journals.values_mut());
    let mut next = None;
    for f in files {
        match f.post_change_deadline {
            Some(d) if d <= n => {
                journal_file_post_change(f);
                f.post_change_deadline = None;
            }
            Some(d) => next = Some(next.map_or(d, |n: Usec| n.min(d))),
            None => {}
        }
    }
    if let Some((_, armed)) = &mut m.post_change_timer {
        *armed = USEC_INFINITY;
    }
    manager_schedule_post_change(m, next);
}

fn manager_append_entry(
    m: &mut Manager,
    which: JournalRef,
    ts: &DualTimestamp,
    iovec: &[&[u8]],
) -> Result {
    let (mut seqnum, mut id) = m.seqnum.as_ref().map(read_seqnum).unwrap_or_default();
    let f = journal(m, which).ok_or(Errno::EINVAL)?;
    let r = journal_file_append_entry(f, Some(ts), None, iovec, Some(&mut seqnum), Some(&mut id))
        .map(drop);
    let deadline = f.post_change_deadline;
    if let Some(s) = &m.seqnum {
        write_seqnum(s, seqnum, id);
    }
    manager_schedule_post_change(m, deadline);
    r
}

fn manager_write_to_journal(
    m: &mut Manager,
    uid: uid_t,
    iovec: &[&[u8]],
    ts: &DualTimestamp,
    priority: i32,
) {
    let mut vacuumed = false;

    if ts.realtime < m.last_realtime_clock {
        // This should not happen in regular operation. The entries of a file have to be ordered by time, or bisection does
        // not work.
        log_ratelimit_full!(LOG_INFO, "Time jumped backwards, rotating.");
        manager_rotate(m);
        manager_vacuum(m, false);
        vacuumed = true;
    }

    let Some(mut which) = manager_find_journal(m, uid) else {
        return;
    };

    let max_file_usec = m.config.max_file_usec;
    let Some(f) = journal(m, which) else { return };
    if journal_file_rotate_suggested(f, max_file_usec, LOG_DEBUG) {
        if vacuumed {
            log_ratelimit_full!(
                LOG_WARNING,
                "Suppressing rotation, as we already rotated immediately before write attempt. Giving up."
            );
            return;
        }
        log_debug!(
            "{}: Journal header limits reached or header out-of-date, rotating.",
            f.path
        );
        manager_rotate_journal(m, which);
        manager_vacuum(m, false);
        vacuumed = true;

        match manager_find_journal(m, uid) {
            Some(w) => which = w,
            None => return,
        }
    }

    m.last_realtime_clock = ts.realtime;

    let Err(e) = manager_append_entry(m, which, ts, iovec) else {
        let _ = manager_schedule_sync(m, priority);
        return;
    };

    let size: usize = iovec.iter().map(|i| i.len()).sum();
    let path = journal(m, which)
        .map(|f| f.path.clone())
        .unwrap_or_default();
    log_debug_errno!(
        e,
        "Failed to write entry to {path} ({} items, {size} bytes)",
        iovec.len()
    );

    if !shall_try_append_again(&path, e) {
        return;
    }
    if vacuumed {
        log_ratelimit_full_errno_field!(
            LOG_WARNING,
            e,
            "Suppressing rotation, as we already rotated immediately before write attempt. Giving up."
        );
        return;
    }

    manager_rotate_journal(m, which);
    manager_vacuum(m, false);

    let Some(which) = manager_find_journal(m, uid) else {
        return;
    };

    log_debug_errno_field!(e, "Retrying write.");
    match manager_append_entry(m, which, ts, iovec) {
        Err(e) => {
            let path = journal(m, which)
                .map(|f| f.path.as_str())
                .unwrap_or_default()
                .to_owned();
            // FAILED_TO_WRITE_ENTRY_RATELIMIT: once per second
            static RATELIMIT: std::sync::Mutex<RateLimit> =
                std::sync::Mutex::new(RateLimit::new(USEC_PER_SEC, 1));
            if RATELIMIT.lock().unwrap_or_else(|e| e.into_inner()).below() {
                log_error_errno!(
                    e,
                    "Failed to write entry to {path} ({} items, {size} bytes) despite vacuuming, ignoring",
                    iovec.len()
                );
            }
        }
        Ok(()) => {
            let _ = manager_schedule_sync(m, priority);
        }
    }
}

/// What is known about the sender with `_` as prefix, or about a process that the message is about with `OBJECT_`
fn add_context_fields(iovec: &mut Fields, c: &ClientContext, prefix: &str) {
    macro_rules! number {
        ($isset:expr, $name:literal, $value:expr) => {
            if $isset {
                iovec.push_fmt(format_args!(concat!("{}", $name, "={}"), prefix, $value));
            }
        };
    }
    macro_rules! string {
        ($value:expr, $name:literal) => {
            if let Some(v) = $value.as_ref().filter(|v| !v.is_empty()) {
                iovec.data.extend_from_slice(prefix.as_bytes());
                iovec.push_field($name, v.as_ref());
            }
        };
    }

    number!(pid_is_valid(c.pid), "PID", c.pid);
    number!(uid_is_valid(c.uid), "UID", c.uid);
    number!(gid_is_valid(c.gid), "GID", c.gid);

    string!(c.comm, "COMM");
    string!(c.exe, "EXE");
    if let Some(cmdline) = &c.cmdline {
        iovec.push_fmt(format_args!("{prefix}CMDLINE={cmdline}"));
    }

    let caps = c.capability_quintet.effective;
    number!(
        caps != sd_basic::capability_util::CAP_MASK_UNSET,
        "CAP_EFFECTIVE",
        format_args!("{caps:x}")
    );
    string!(c.label, "SELINUX_CONTEXT");
    number!(
        audit_session_is_valid(c.auditid),
        "AUDIT_SESSION",
        c.auditid
    );
    number!(uid_is_valid(c.loginuid), "AUDIT_LOGINUID", c.loginuid);

    string!(c.cgroup, "SYSTEMD_CGROUP");
    string!(c.session, "SYSTEMD_SESSION");
    number!(uid_is_valid(c.owner_uid), "SYSTEMD_OWNER_UID", c.owner_uid);
    string!(c.unit, "SYSTEMD_UNIT");
    string!(c.user_unit, "SYSTEMD_USER_UNIT");
    string!(c.slice, "SYSTEMD_SLICE");
    string!(c.user_slice, "SYSTEMD_USER_SLICE");

    number!(
        !c.invocation_id.is_null(),
        "SYSTEMD_INVOCATION_ID",
        c.invocation_id
    );
}

fn manager_dispatch_message_real(
    m: &mut Manager,
    iovec: &[&[u8]],
    context: Option<pid_t>,
    tv: Option<Usec>,
    priority: i32,
    object_pid: pid_t,
) {
    let mut meta = Fields::new();
    let mut journal_uid = 0;

    if let Some(c) = context.and_then(|c| m.client_contexts.get(c)) {
        add_context_fields(&mut meta, c, "_");
        c.extra_fields.iter().for_each(|f| meta.push(f));

        match m.config.split_mode {
            SplitMode::Uid if uid_is_valid(c.uid) => journal_uid = c.uid,
            // Not for processes of root in the session of a user, whose messages are not for that user.
            SplitMode::Login if c.uid > 0 && uid_is_valid(c.owner_uid) => journal_uid = c.owner_uid,
            _ => {}
        }
    }

    if pid_is_valid(object_pid)
        && let Ok(o) = client_context_get(m, object_pid, None, None, None)
        && let Some(o) = m.client_contexts.get(o)
    {
        add_context_fields(&mut meta, o, "OBJECT_");
    }

    if let Some(tv) = tv {
        meta.push_fmt(format_args!("_SOURCE_REALTIME_TIMESTAMP={tv}"));
    }
    // The boot ID is in the entry anyway, but this one is indexed.
    for field in [
        &m.boot_id_field,
        &m.machine_id_field,
        &m.hostname_field,
        &m.namespace_field,
    ] {
        if !field.is_empty() {
            meta.push(field.as_bytes());
        }
    }
    meta.push(if in_initrd() {
        b"_RUNTIME_SCOPE=initrd"
    } else {
        b"_RUNTIME_SCOPE=system"
    });

    let mut all = Vec::with_capacity(iovec.len() + meta.ends.len());
    all.extend_from_slice(iovec);
    all.extend(meta.iter());

    // Neither the time that the sender says, nor the one when the message arrived, but the one when we started to process
    // it: what we write has to be in strictly linear order.
    let ts = DualTimestamp {
        realtime: m.event.now(libc::CLOCK_REALTIME),
        monotonic: m.event.now(libc::CLOCK_MONOTONIC),
    };

    let _ = manager_forward_socket(m, &all, &ts, priority);
    manager_write_to_journal(m, journal_uid, &all, &ts, priority);
}

/// A message of our own that goes right into the journal
pub fn manager_driver_message(
    m: &mut Manager,
    object_pid: pid_t,
    message_id: Option<&str>,
    message: &str,
    items: &[(&str, String)],
) {
    let mut iovec = Fields::new();
    iovec.push(b"SYSLOG_FACILITY=3");
    iovec.push(b"SYSLOG_IDENTIFIER=systemd-journald");
    iovec.push(b"_TRANSPORT=driver");
    iovec.push(b"PRIORITY=6");
    if let Some(id) = message_id {
        iovec.push_field("MESSAGE_ID", id.as_bytes());
    }
    iovec.push_field("MESSAGE", message.as_bytes());
    for (name, value) in items {
        iovec.push_field(name, value.as_bytes());
    }
    manager_dispatch_message_real(m, &iovec.slices(), m.my_context, None, LOG_INFO, object_pid);
}

pub fn manager_dispatch_message(
    m: &mut Manager,
    iovec: &[&[u8]],
    context: Option<pid_t>,
    tv: Option<Usec>,
    priority: i32,
    object_pid: pid_t,
) {
    // Nothing to do if it is not going to be stored.
    if iovec.is_empty()
        || log_pri(priority) > m.config.max_level_store
        || m.config.storage == Storage::None
    {
        return;
    }

    if context
        .and_then(|c| m.client_contexts.get(c))
        .is_some_and(|c| c.unit.is_some())
    {
        let available = manager_determine_space(m);
        let Some(c) = context.and_then(|c| m.client_contexts.get(c)) else {
            return;
        };
        let Some(unit) = &c.unit else { return };
        let Some(dropped) = journal_ratelimit_test(
            &mut m.ratelimit_groups_by_id,
            unit,
            c.log_ratelimit_interval,
            c.log_ratelimit_burst,
            log_pri(priority),
            available,
        ) else {
            return;
        };
        if dropped > 0 {
            let (pid, message) = (c.pid, format!("Suppressed {dropped} messages from {unit}"));
            let items = [("N_DROPPED", dropped.to_string())];
            manager_driver_message(m, pid, Some(SD_MESSAGE_JOURNAL_DROPPED), &message, &items);
        }
    }

    manager_dispatch_message_real(m, iovec, context, tv, priority, object_pid);
}

/// Copies one entry of the reader into the system journal.
fn copy_entry(m: &mut Manager, j: &mut Journal) -> Result {
    let from = j.current_file_mut().ok_or(Errno::EINVAL)?;
    let offset = from.current_offset;
    let o = journal_file_move_to_object(from, ObjectType::Entry, offset)
        .map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Can't read entry"))?;

    let mut copy = |m: &mut Manager| -> Result {
        let (mut seqnum, mut id) = m.seqnum.as_ref().map(read_seqnum).unwrap_or_default();
        let to = m.system_journal.as_mut().ok_or(Errno::EIO)?;
        let r = journal_file_copy_entry(from, to, &o, Some(&mut seqnum), Some(&mut id));
        let deadline = to.post_change_deadline;
        if let Some(s) = &m.seqnum {
            write_seqnum(s, seqnum, id);
        }
        manager_schedule_post_change(m, deadline);
        r
    };

    let Err(e) = copy(m) else { return Ok(()) };
    let path = m
        .system_journal
        .as_ref()
        .map(|f| f.path.clone())
        .unwrap_or_default();
    if !shall_try_append_again(&path, e) {
        return Err(log_ratelimit_full_errno!(LOG_ERR, e, "Can't write entry"));
    }

    log_ratelimit_full!(LOG_INFO, "Rotating system journal.");
    manager_rotate_journal(m, JournalRef::System);
    manager_vacuum(m, false);

    if m.system_journal.is_none() {
        log_ratelimit_full!(
            LOG_NOTICE,
            "Didn't flush runtime journal since rotation of system journal wasn't successful."
        );
        return Err(Errno::EIO);
    }

    log_debug!("Retrying write.");
    copy(m).map_err(|e| log_ratelimit_full_errno!(LOG_ERR, e, "Can't write entry"))
}

pub fn manager_flush_to_var(m: &mut Manager, require_flag_file: bool) -> Result {
    if !matches!(m.config.storage, Storage::Auto | Storage::Persistent)
        || m.namespace.is_some()
        || m.runtime_journal.is_none()
        || (require_flag_file && !manager_flushed_flag_is_set(m))
    {
        return Ok(());
    }

    let _ = manager_system_journal_open(m, true, false);
    if m.system_journal.is_none() {
        return Ok(());
    }

    // Offline and closed, so that it can be read as one that does not change.
    if let Some(f) = m.runtime_journal.take() {
        journal_file_offline_close(f);
    }

    // Otherwise the numbers would not fit the system journal, which would cause a rotation. See issue #30092.
    if let Some(s) = &m.seqnum {
        write_seqnum(s, 0, Id128::NULL);
    }

    log_debug!("Flushing to {}...", m.system_storage.path);
    let start = now(libc::CLOCK_MONOTONIC);
    let mut n = 0u32;

    let mut j = sd_journal_open(JournalFlags::RUNTIME_ONLY | JournalFlags::ASSUME_IMMUTABLE)
        .inspect_err(|e| {
            log_ratelimit_full_errno!(LOG_ERR, *e, "Failed to read runtime journal");
        });
    let mut r = Ok(());
    match &mut j {
        Err(e) => r = Err(*e),
        Ok(j) => {
            sd_journal_set_data_threshold(j, 0);
            if sd_journal_seek_head(j).is_ok() {
                while r.is_ok() && sd_journal_next(j) == Ok(true) {
                    n += 1;
                    r = copy_entry(m, j);
                }
            }
        }
    }

    if let Some(f) = &m.system_journal {
        journal_file_post_change(f);
    }

    let dirs = j.as_ref().map(journal_get_directories).unwrap_or_default();
    drop(j);

    // If everything was flushed the directory goes.
    if r.is_ok() {
        let path = &m.runtime_storage.path;
        r = rm_rf(path, RemoveFlags::ROOT);
        match r {
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to remove runtime journal directory {path}, ignoring"
                );
            }
            Ok(()) => log_debug!("Removed runtime journal directory {path}."),
        }

        // The initrd may have had another machine ID, typically in a VM that is booted with the initrd of its host. Its
        // journal was flushed as well, and must not be a second time.
        for p in &dirs {
            r = rm_rf(p, RemoveFlags::ROOT);
            match r {
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to remove additional runtime journal directory {p}, ignoring"
                    );
                }
                Ok(()) => log_debug!("Removed additional runtime journal directory {p}."),
            }
        }
    }

    let message = format!(
        "Time spent on flushing to {} is {} for {n} entries.",
        m.system_storage.path,
        format_timespan(usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), start), 0)
    );
    manager_driver_message(m, 0, None, &message, &[]);

    let f = format!("{}/flushed", m.runtime_directory);
    if let Err(e) = touch(&f) {
        log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to touch {f}, ignoring");
    }

    manager_refresh_idle_timer(m);
    r
}

pub fn manager_relinquish_var(m: &mut Manager) -> Result {
    if m.config.storage == Storage::None {
        return Ok(());
    }
    if m.namespace.is_some() {
        return Err(Errno::EOPNOTSUPP);
    }
    if m.runtime_journal.is_some() && m.system_journal.is_none() {
        return Ok(());
    }

    log_debug!("Relinquishing {}...", m.system_storage.path);

    let _ = manager_system_journal_open(m, false, true);

    if let Some(f) = m.system_journal.take() {
        journal_file_offline_close(f);
    }
    clear_user_journals(m);
    clear_deferred_closes(m);

    manager_refresh_idle_timer(m);
    Ok(())
}

/// Which socket a datagram arrived on
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Datagram {
    Syslog,
    Native,
    Audit,
}

pub fn manager_process_datagram(m: &mut Manager, source: Datagram, revents: u32) -> Result {
    if revents != libc::EPOLLIN as u32 {
        log_error!("Got invalid event from epoll for datagram fd: {revents:x}");
        return Err(Errno::EIO);
    }

    let fd = match source {
        Datagram::Syslog => &m.syslog_fd,
        Datagram::Native => &m.native_fd,
        Datagram::Audit => &m.audit_fd,
    };
    let Some(fd) = fd else { return Ok(()) };

    // The size, if the socket supports to ask for it. The minimum is what auditd uses.
    let mut v: libc::c_int = 0;
    // SAFETY: SIOCINQ, which is FIONREAD, stores an int.
    unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &raw mut v) };
    let mm = (v.max(0) as usize + 1)
        .max(LINE_MAX)
        .max(16 + MAX_AUDIT_MESSAGE_LENGTH.next_multiple_of(8))
        + 1;
    let mm = mm.next_multiple_of(page_size());

    // Not a part of the state while it is in use
    let mut buffer = std::mem::take(&mut m.buffer);
    if buffer.len() < mm {
        buffer.resize(mm * 2, 0);
    }

    let r = match receive(fd.as_fd(), &mut buffer) {
        Err(e) if errno_is_transient(e) => Ok(None),
        Err(e) => Err(log_ratelimit_full_errno!(
            LOG_ERR,
            e,
            "Failed to receive message"
        )),
        Ok(r) if r.msg_flags & libc::MSG_CTRUNC != 0 => {
            log_ratelimit_full_errno_field!(
                LOG_WARNING,
                Errno::ECHRNG,
                "Got message with truncated control data (too many fds sent?), ignoring."
            );
            Ok(None)
        }
        Ok(r) if r.msg_flags & libc::MSG_TRUNC != 0 => {
            log_ratelimit_full_errno_field!(
                LOG_WARNING,
                Errno::EXFULL,
                "Got message with truncated payload data, ignoring."
            );
            Ok(None)
        }
        Ok(r) => Ok(Some(r)),
    };
    if let Ok(Some(r)) = &r {
        manager_process_received(m, source, &buffer[..r.size], r);
    }
    m.buffer = buffer;
    r.map(drop)
}

fn manager_process_received(m: &mut Manager, source: Datagram, data: &[u8], r: &Received) {
    let (ucred, tv, label) = (r.ucred.as_ref(), r.timestamp, r.label.as_deref());

    match source {
        Datagram::Syslog => {
            if !r.fds.is_empty() {
                log_ratelimit_full!(
                    LOG_WARNING,
                    "Got file descriptors via syslog socket. Ignoring."
                );
            } else if !data.is_empty() {
                manager_process_syslog_message(m, data, ucred, tv, label);
            }
            if let Some(tv) = tv {
                m.syslog_timestamp = tv;
            }
        }
        Datagram::Native => {
            match (data, &r.fds[..]) {
                ([], []) => {}
                (data, []) => manager_process_native_message(m, data, ucred, tv, label),
                ([], [fd]) => {
                    let _ = manager_process_native_file(m, fd.as_fd(), ucred, tv, label);
                }
                _ => log_ratelimit_full!(
                    LOG_WARNING,
                    "Got too many file descriptors via native socket. Ignoring."
                ),
            }
            if let Some(tv) = tv {
                m.native_timestamp = tv;
            }
        }
        Datagram::Audit => {
            if !r.fds.is_empty() {
                log_ratelimit_full!(
                    LOG_WARNING,
                    "Got file descriptors via audit socket. Ignoring."
                );
            } else if !data.is_empty() {
                manager_process_audit_message(m, data, ucred, r.netlink_port);
            }
        }
    }

    if tv.is_some() {
        sync_req_revalidate_by_timestamp(m);
    }
    manager_refresh_idle_timer(m);
}

pub fn manager_full_flush(m: &mut Manager) {
    let _ = manager_flush_to_var(m, false);
    manager_sync(m, false);
    manager_vacuum(m, false);

    manager_space_usage_message(m, None);

    manager_refresh_idle_timer(m);
}

/// Whether the signal is from a process, a warning if not.
fn check_si_code(si: &SignalInfo, name: &str) -> bool {
    let b = si_code_from_process(si.code);
    if !b {
        log_warning!(
            "Received {name} with unexpected .si_code {}, ignoring.",
            si.code
        );
    }
    b
}

fn dispatch_sigusr1(m: &mut Manager, si: &SignalInfo) {
    if !check_si_code(si, "SIGUSR1") {
        return;
    }
    if m.namespace.is_some() {
        log_warning!(
            "Received SIGUSR1 signal from PID {}, but flushing runtime journals not supported for namespaced instances, ignoring.",
            si.pid
        );
        return;
    }
    log_info!(
        "Received SIGUSR1 signal from PID {}, as request to flush runtime journal.",
        si.pid
    );
    manager_full_flush(m);
}

fn write_timestamp(m: &Manager, name: &str) {
    let f = format!("{}/{name}", m.runtime_directory);
    if let Err(e) = write_timestamp_file_atomic(&f, now(libc::CLOCK_MONOTONIC)) {
        log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to write {f}, ignoring");
    }
}

pub fn manager_full_rotate(m: &mut Manager) {
    manager_rotate(m);
    manager_vacuum(m, true);

    if m.system_journal.is_some() {
        patch_min_use(&mut m.system_storage);
    }
    if m.runtime_journal.is_some() {
        patch_min_use(&mut m.runtime_storage);
    }

    // Clients can see from this file when that happened.
    write_timestamp(m, "rotated");
}

fn dispatch_sigusr2(m: &mut Manager, si: &SignalInfo) {
    if check_si_code(si, "SIGUSR2") {
        log_info!(
            "Received SIGUSR2 signal from PID {}, as request to rotate journal, rotating.",
            si.pid
        );
        manager_full_rotate(m);
    }
}

/// `sd_event_exit()`
fn manager_exit(m: &mut Manager) {
    m.exit_requested = true;
}

/// Exits once everything that is pending was processed, but after 10 s at the latest. What is left in the sockets then
/// is there when we are started again, unless the system goes down.
fn dispatch_sigterm(m: &mut Manager, si: &SignalInfo) {
    log_received_signal(LOG_INFO, si);

    let exit = Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
        manager_exit(m);
        Ok(())
    });

    let r = m
        .event
        .add_defer(exit.clone())
        .map_err(|e| log_error_errno!(e, "Failed to allocate exit idle event handler"))
        .and_then(|news| {
            m.event.set_description(news, "exit-idle");
            // Everything that matters is before this.
            m.event
                .set_priority(news, PRIORITY_NORMAL + 20)
                .map_err(|e| {
                    log_error_errno!(e, "Failed to adjust priority of exit idle event handler")
                })
        })
        .and_then(|()| {
            m.event
                .add_time_relative(libc::CLOCK_MONOTONIC, 10 * USEC_PER_SEC, 0, exit)
                .map_err(|e| log_error_errno!(e, "Failed to allocate exit timeout event handler"))
        })
        .and_then(|news| {
            m.event.set_description(news, "exit-timeout");
            m.event
                .set_priority(news, PRIORITY_IMPORTANT - 20)
                .map_err(|e| {
                    log_error_errno!(e, "Failed to adjust priority of exit timeout event handler")
                })
        });
    match r {
        Ok(()) => log_debug!("Exit event sources are now pending."),
        Err(_) => manager_exit(m),
    }
}

pub fn manager_full_sync(m: &mut Manager, wait: bool) {
    manager_sync(m, wait);
    // Clients can see from this file when that happened.
    write_timestamp(m, "synced");
}

fn dispatch_sigrtmin1(m: &mut Manager, si: &SignalInfo) {
    if check_si_code(si, "SIGRTMIN1") {
        log_debug!(
            "Received SIGRTMIN1 signal from PID {}, as request to sync.",
            si.pid
        );
        manager_full_sync(m, false);
    }
}

fn dispatch_sigrtmin18(m: &mut Manager, si: &SignalInfo) {
    if si.code == libc::SI_QUEUE && si.value == MEMORY_PRESSURE {
        let comm = pid_get_comm(si.pid);
        log_debug!(
            "Received control signal {} from process {} ({}) with command {:#010x}.",
            signal_to_string(si.signo),
            si.pid,
            comm.as_deref().unwrap_or("n/a"),
            si.value
        );
        manager_memory_pressure(m);
    } else {
        sigrtmin18_handler(si);
    }
}

/// `sd_event_add_signal()`: blocks the signal, and calls the handler from the loop. `once` for those that are not
/// looked at a second time.
fn add_signal(
    m: &mut Manager,
    signo: i32,
    priority: i64,
    once: bool,
    handler: fn(&mut Manager, &SignalInfo),
) -> Result {
    // Real-time signals have no name in nix.
    let set = sigset_new(&[signo])?;
    sigprocmask(libc::SIG_BLOCK, Some(&set))?;
    // SAFETY: the set is initialized.
    let fd = unsafe { libc::signalfd(-1, &raw const set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
    let fd = Errno::result(fd)?;
    // SAFETY: it is new.
    let fd = unsafe { own_fd(fd) };

    let dispatch = Rc::new(move |m: &mut Manager, source: SourceId, fired: Fired| {
        let Fired::Io { fd, .. } = fired else {
            return Ok(());
        };
        // SAFETY: the source owns the descriptor and exists as long as it fires.
        let Some(si) = SignalInfo::try_read(unsafe { BorrowedFd::borrow_raw(fd) })? else {
            return Ok(());
        };
        if once {
            m.event.set_enabled(source, Enabled::Off)?;
        }
        handler(m, &si);
        Ok(())
    });
    let source = m.event.add_io_owned(fd, libc::EPOLLIN as u32, dispatch)?;
    m.event.set_priority(source, priority)
}

fn manager_setup_signals(m: &mut Manager) -> Result {
    let rtmin = libc::SIGRTMIN();
    add_signal(m, libc::SIGUSR1, PRIORITY_NORMAL, false, dispatch_sigusr1)?;
    add_signal(m, libc::SIGUSR2, PRIORITY_NORMAL, false, dispatch_sigusr2)?;
    // Early, so that we definitely react to it. SIGINT is for debugging on a terminal.
    add_signal(
        m,
        libc::SIGTERM,
        PRIORITY_IMPORTANT - 10,
        true,
        dispatch_sigterm,
    )?;
    add_signal(
        m,
        libc::SIGINT,
        PRIORITY_IMPORTANT - 10,
        true,
        dispatch_sigterm,
    )?;
    // Very late, so that everything that is queued by now gets written. Clients can watch the file "synced" to see when
    // that happened.
    add_signal(
        m,
        rtmin + 1,
        PRIORITY_NORMAL + 15,
        false,
        dispatch_sigrtmin1,
    )?;
    add_signal(m, rtmin + 18, PRIORITY_NORMAL, false, dispatch_sigrtmin18)?;
    add_signal(
        m,
        libc::SIGHUP,
        PRIORITY_NORMAL,
        false,
        manager_dispatch_reload_signal,
    )
}

fn manager_schedule_sync(m: &mut Manager, priority: i32) -> Result {
    // At once for critical messages, and when we are going down
    if priority <= LOG_CRIT || m.finished {
        manager_sync(m, false);
        return Ok(());
    }

    if m.sync_scheduled || m.config.sync_interval_usec == 0 {
        return Ok(());
    }

    let interval = m.config.sync_interval_usec;
    match m.sync_event_source {
        None => {
            let handler = Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
                manager_sync(m, false);
                Ok(())
            });
            let source = m
                .event
                .add_time_relative(libc::CLOCK_MONOTONIC, interval, 0, handler)?;
            m.sync_event_source = Some(source);
            m.event.set_priority(source, PRIORITY_IMPORTANT)?;
        }
        Some(source) => {
            m.event.set_time_relative(source, interval)?;
            m.event.set_enabled(source, Enabled::OneShot)?;
        }
    }
    m.sync_scheduled = true;
    Ok(())
}

fn manager_open_hostname(m: &mut Manager) -> Result {
    const PATH: &str = "/proc/sys/kernel/hostname";
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = open(PATH, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open {PATH}"))?;

    // The kernel reports changes as an error, which is always waited for.
    let handler = Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
        manager_cache_hostname(m);
        Ok(())
    });
    let source = m
        .event
        .add_io(fd.as_raw_fd(), 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to register hostname fd in event loop"))?;
    m.hostname_fd = Some(fd);
    m.event
        .set_priority(source, PRIORITY_IMPORTANT - 10)
        .map_err(|e| log_error_errno!(e, "Failed to adjust priority of hostname event source"))
}

/// Sends exactly one message to the service manager, now that there is room for it. If there is nothing left to be sent
/// the source is turned off until there is.
fn dispatch_notify_event(m: &mut Manager, source: SourceId) -> Result {
    let send = |m: &Manager, message: &str| -> Result<bool> {
        let fd = m.notify_fd.as_ref().ok_or(Errno::EBADF)?;
        // SAFETY: the buffer has the length given.
        let r = unsafe {
            libc::send(
                fd.as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                libc::MSG_DONTWAIT,
            )
        };
        match Errno::result(r) {
            Ok(_) => Ok(true),
            Err(Errno::EAGAIN) => Ok(false),
            Err(e) => {
                let what = message.lines().next().unwrap_or_default();
                Err(log_error_errno!(
                    e,
                    "Failed to send {what} notification message"
                ))
            }
        }
    };

    if !m.sent_notify_ready {
        if !send(m, NOTIFY_READY_MESSAGE)? {
            return Ok(());
        }
        m.sent_notify_ready = true;
        log_debug!("Sent READY=1 notification.");
    } else if m.send_watchdog {
        if !send(m, "WATCHDOG=1")? {
            return Ok(());
        }
        m.send_watchdog = false;
        log_debug!("Sent WATCHDOG=1 notification.");
    } else {
        stdout_stream_send_notify(m);
    }

    if m.send_watchdog || !m.stdout_streams_notify_queue.is_empty() {
        return Ok(());
    }
    m.event
        .set_enabled(source, Enabled::Off)
        .map_err(|e| log_error_errno!(e, "Failed to turn off notify event source"))
}

fn dispatch_watchdog(m: &mut Manager, source: SourceId, usec: Usec) -> Result {
    m.send_watchdog = true;

    if let Some(notify) = m.notify_event_source
        && let Err(e) = m.event.set_enabled(notify, Enabled::On)
    {
        log_warning_errno!(e, "Failed to turn on notify event source");
    }
    m.event
        .set_time(source, usec + m.watchdog_usec / 2)
        .map_err(|e| log_error_errno!(e, "Failed to restart watchdog event source"))?;
    m.event
        .set_enabled(source, Enabled::On)
        .map_err(|e| log_error_errno!(e, "Failed to enable watchdog event source"))
}

/// sd_notify() could block: PID 1 may wait for the D-Bus broker, which may wait for us to take its log messages. So we
/// have a socket of our own, and send only when that does not block. See
/// https://github.com/systemd/systemd/issues/1505
fn manager_connect_notify(m: &mut Manager) -> Result {
    let Ok(e) = std::env::var("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let sa = sockaddr_un_set_path(&e)
        .map_err(|r| log_error_errno!(r, "NOTIFY_SOCKET set to invalid value '{e}'"))?;

    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create notify socket"))?;
    let _ = fd_inc_sndbuf(fd.as_fd(), NOTIFY_SNDBUF_SIZE);
    connect(fd.as_fd(), &sa)
        .map_err(|e| log_error_errno!(e, "Failed to connect to notify socket"))?;

    // This fires soon, which is when READY=1 is sent.
    let handler =
        Rc::new(|m: &mut Manager, source: SourceId, _: Fired| dispatch_notify_event(m, source));
    let source = m
        .event
        .add_io(fd.as_raw_fd(), libc::EPOLLOUT as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to watch notification socket"))?;
    m.notify_fd = Some(fd);
    m.notify_event_source = Some(source);

    if let Ok(Some(watchdog_usec)) = sd_watchdog_enabled(false) {
        m.watchdog_usec = watchdog_usec;
        m.send_watchdog = true;

        let handler = Rc::new(
            |m: &mut Manager, source: SourceId, fired: Fired| match fired {
                Fired::Time(usec) => dispatch_watchdog(m, source, usec),
                _ => Ok(()),
            },
        );
        let source = m
            .event
            .add_time_relative(
                libc::CLOCK_MONOTONIC,
                watchdog_usec / 2,
                watchdog_usec / 4,
                handler,
            )
            .map_err(|e| log_error_errno!(e, "Failed to add watchdog time event"))?;
        m.watchdog_event_source = Some(source);
    }
    Ok(())
}

/// Maps a file of `n` numbers in the runtime directory.
pub fn manager_map_seqnum_file(m: &Manager, fname: &str, n: usize) -> Result<SeqnumFile> {
    let path = format!("{}/{fname}", m.runtime_directory);
    let flags =
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
    let fd = open(path.as_str(), flags, Mode::from_bits_truncate(0o644))?;
    posix_fallocate_loop(fd.as_fd(), 0, n as u64 * 8)?;
    // SAFETY: a new mapping, which is as long as the file at least.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            n * 8,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(Errno::last());
    }
    Ok(SeqnumFile {
        p: NonNull::new(p.cast()).ok_or(Errno::ENOMEM)?,
        n,
    })
}

pub fn manager_unlink_seqnum_file(m: &Manager, fname: &str) -> Result {
    match nix::unistd::unlink(format!("{}/{fname}", m.runtime_directory).as_str()) {
        Err(e) if e != Errno::ENOENT => Err(log_warning_errno!(e, "Failed to remove '{fname}'")),
        _ => Ok(()),
    }
}

fn manager_is_idle(m: &Manager) -> bool {
    // The main instance never is, and neither is one that has to look after the retention time.
    m.namespace.is_some()
        && m.config.max_retention_usec <= IDLE_TIMEOUT_USEC
        && m.varlink_server
            .as_ref()
            .is_none_or(|s| s.current_connections() == 0)
        && m.stdout_streams.is_empty()
}

pub fn manager_start_or_stop_idle_timer(m: &mut Manager) -> Result {
    if m.finished || !manager_is_idle(m) {
        m.event.drop_source(&mut m.idle_event_source);
        return Ok(());
    }
    if m.idle_event_source.is_some() {
        return Ok(());
    }

    let handler = Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
        log_debug!("Manager is idle, exiting.");
        manager_exit(m);
        Ok(())
    });
    let source = m
        .event
        .add_time_relative(libc::CLOCK_MONOTONIC, IDLE_TIMEOUT_USEC, 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to allocate idle timer"))?;
    if let Err(e) = m.event.set_priority(source, PRIORITY_IDLE) {
        m.event.remove(source);
        return Err(log_error_errno!(e, "Failed to set idle timer priority"));
    }
    m.event.set_description(source, "idle-timer");
    m.idle_event_source = Some(source);
    Ok(())
}

fn manager_refresh_idle_timer(m: &mut Manager) {
    if let Some(source) = m.idle_event_source
        && let Err(e) = m.event.set_time_relative(source, IDLE_TIMEOUT_USEC)
    {
        log_error_errno!(e, "Failed to refresh idle timer");
    }
}

pub fn manager_set_namespace(m: &mut Manager, namespace: Option<&str>) -> Result {
    let Some(namespace) = namespace else {
        return Ok(());
    };
    if !log_namespace_name_valid(namespace) {
        log_error!("Specified namespace name not valid, refusing: {namespace}");
        return Err(Errno::EINVAL);
    }
    m.namespace = Some(namespace.to_owned());
    m.namespace_field = format!("_NAMESPACE={namespace}");
    Ok(())
}

fn manager_memory_pressure(m: &mut Manager) {
    log_info!("Under memory pressure, flushing caches.");

    client_context_flush_regular(m);
    // The system and runtime files stay open.
    clear_user_journals(m);
    trim_memory();
}

fn manager_setup_memory_pressure(m: &mut Manager) {
    let handler = Rc::new(|m: &mut Manager, _: SourceId, _: Fired| {
        manager_memory_pressure(m);
        Ok(())
    });
    let r = PressureWatch::new("memory").and_then(|w| m.event.add_pressure(w, Some(handler)));
    if let Err(e) = r {
        let expected = errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
        log_full_errno!(
            if expected { LOG_DEBUG } else { LOG_NOTICE },
            e,
            "Failed to install memory pressure event source, ignoring"
        );
    }
}

/// After a change of the settings
pub fn manager_reopen_journals(m: &mut Manager, old: &MergedConfig) {
    let c = &m.config;
    if c.storage == old.storage
        && c.compress == old.compress
        && c.compress_threshold_bytes == old.compress_threshold_bytes
        && c.seal == old.seal
        && c.sync_interval_usec == old.sync_interval_usec
        && c.system_storage_metrics == old.system_storage_metrics
        && c.runtime_storage_metrics == old.runtime_storage_metrics
    {
        return;
    }

    // If there is persistent storage now, manager_system_journal_open() may have to flush the runtime journal there. So it
    // only is closed otherwise, to be opened again with the new settings.
    if matches!(m.config.storage, Storage::Volatile | Storage::None)
        && let Some(f) = m.runtime_journal.take()
    {
        journal_file_offline_close(f);
    }
    if let Some(f) = m.system_journal.take() {
        journal_file_offline_close(f);
    }
    clear_user_journals(m);
    clear_deferred_closes(m);

    let _ = manager_system_journal_open(m, false, false);

    m.system_storage.space = JournalStorageSpace::default();
    m.runtime_storage.space = JournalStorageSpace::default();
    manager_vacuum(m, false);
}

/// The descriptors that socket activation and the service manager's store passed in
#[derive(Default)]
struct PassedFds {
    varlink: Option<OwnedFd>,
    others: FdSet,
}

fn manager_take_listen_fds(m: &mut Manager, sockets: &Sockets) -> Result<PassedFds> {
    let n = sd_listen_fds(true).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to read listening file descriptors from environment"
        )
    })?;
    let mut passed = PassedFds::default();

    let set = |slot: &mut Option<OwnedFd>, fd: OwnedFd, what: &str| -> Result {
        if slot.is_some() {
            log_error!("Too many {what} sockets passed.");
            return Err(Errno::EINVAL);
        }
        *slot = Some(fd);
        Ok(())
    };
    for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n {
        // SAFETY: they were passed to us, and nobody looks at them a second time.
        let fd = unsafe { own_fd(fd) };
        let is_unix = |socket_type, listening, path: &str| {
            sd_is_socket_unix(fd.as_fd(), socket_type, listening, Some(path)) == Ok(true)
        };
        if is_unix(libc::SOCK_DGRAM, None, &sockets.native) {
            set(&mut m.native_fd, fd, "native")?;
        } else if is_unix(libc::SOCK_STREAM, Some(true), &sockets.stdout) {
            set(&mut m.stdout_fd, fd, "stdout")?;
        } else if is_unix(libc::SOCK_DGRAM, None, &sockets.syslog) {
            set(&mut m.syslog_fd, fd, "/dev/log")?;
        } else if is_unix(libc::SOCK_STREAM, Some(true), &sockets.varlink) {
            set(&mut passed.varlink, fd, "varlink")?;
        } else if sd_is_socket(fd.as_fd(), libc::AF_NETLINK, libc::SOCK_RAW, None) == Ok(true) {
            set(&mut m.audit_fd, fd, "audit")?;
        } else {
            passed.others.put(fd);
        }
    }
    Ok(passed)
}

struct Sockets {
    native: String,
    stdout: String,
    syslog: String,
    varlink: String,
}

impl Manager {
    pub fn new() -> Result<Self> {
        let none = JournalConfig::default();
        Ok(Self {
            event: EventLoop::new()?,
            exit_requested: false,
            finished: false,
            namespace: None,
            syslog_fd: None,
            native_fd: None,
            stdout_fd: None,
            dev_kmsg_fd: None,
            audit_fd: None,
            hostname_fd: None,
            notify_fd: None,
            forward_socket_fd: None,
            syslog_event_source: None,
            native_event_source: None,
            stdout_event_source: None,
            dev_kmsg_event_source: None,
            audit_event_source: None,
            sync_event_source: None,
            notify_event_source: None,
            watchdog_event_source: None,
            idle_event_source: None,
            post_change_timer: None,
            runtime_journal: None,
            system_journal: None,
            user_journals: IndexMap::new(),
            seqnum: None,
            buffer: Vec::new(),
            ratelimit_groups_by_id: JournalRateLimitGroups::new(),
            runtime_storage: JournalStorage::new("Runtime Journal"),
            system_storage: JournalStorage::new("System Journal"),
            send_watchdog: false,
            sent_notify_ready: false,
            sync_scheduled: false,
            n_forward_syslog_missed: 0,
            last_warn_forward_syslog_missed: 0,
            oldest_file_usec: 0,
            stdout_streams: StdoutStreams::new(),
            next_stream_id: 0,
            stdout_streams_notify_queue: VecDeque::new(),
            mmap: mmap_cache_new(),
            deferred_closes: Vec::new(),
            kernel_seqnum: None,
            kmsg_own_ratelimit: RateLimit::new(DEFAULT_KMSG_OWN_INTERVAL, DEFAULT_KMSG_OWN_BURST),
            machine_id_field: String::new(),
            boot_id_field: String::new(),
            hostname_field: String::new(),
            namespace_field: String::new(),
            runtime_directory: String::new(),
            cgroup_root: None,
            watchdog_usec: USEC_INFINITY,
            last_realtime_clock: 0,
            client_contexts: ClientContexts::default(),
            my_context: None,
            pid1_context: None,
            varlink_server: None,
            native_timestamp: 0,
            syslog_timestamp: 0,
            dev_kmsg_timestamp: 0,
            sync_reqs: SyncReqs::default(),
            config: merge_configs(&none, &none, &none, false),
            config_by_cred: none.clone(),
            config_by_conf: none.clone(),
            config_by_cmdline: none,
        })
    }

    /// Runs one iteration of the event loop, `false` if it has finished instead.
    pub fn run(&mut self, timeout: Usec) -> Result<bool> {
        if self.exit_requested {
            self.finished = true;
            manager_close_varlink(self);
            return Ok(false);
        }
        sd_event::run(self, timeout).map(|_| true)
    }
}

pub fn manager_init(m: &mut Manager) -> Result {
    m.runtime_directory =
        std::env::var("RUNTIME_DIRECTORY").unwrap_or_else(|_| match &m.namespace {
            Some(namespace) => format!("/run/systemd/journal.{namespace}"),
            None => "/run/systemd/journal".to_owned(),
        });
    let _ = mkdir_p(&m.runtime_directory, 0o755);

    let in_runtime_directory = |name: &str| format!("{}/{name}", m.runtime_directory);
    let sockets = Sockets {
        native: in_runtime_directory("socket"),
        stdout: in_runtime_directory("stdout"),
        syslog: in_runtime_directory("dev-log"),
        varlink: in_runtime_directory("io.systemd.journal"),
    };
    let PassedFds {
        varlink: varlink_fd,
        mut others,
    } = manager_take_listen_fds(m, &sockets)?;

    let _ = manager_restore_streams(m, &mut others);
    if !others.is_empty() {
        log_warning!("{} unknown file descriptors passed, closing.", others.len());
        others.close(false);
    }

    let no_sockets = m.native_fd.is_none()
        && m.stdout_fd.is_none()
        && m.syslog_fd.is_none()
        && m.audit_fd.is_none()
        && varlink_fd.is_none();

    manager_open_stdout_socket(m, &sockets.stdout)?;
    manager_open_syslog_socket(m, &sockets.syslog)?;
    manager_open_native_socket(m, &sockets.native)?;
    manager_open_dev_kmsg(m)?;

    // If there are some sockets but none of audit, that one is not wanted.
    if m.audit_fd.is_some() || no_sockets {
        log_info!("Collecting audit messages is enabled.");
        manager_open_audit(m)?;
    } else {
        log_info!("Collecting audit messages is disabled.");
    }

    manager_open_varlink(m, &sockets.varlink, varlink_fd)?;

    let seqnum = manager_map_seqnum_file(m, "seqnum", SEQNUM_WORDS)
        .map_err(|e| log_error_errno!(e, "Failed to map main seqnum file"))?;
    m.seqnum = Some(seqnum);
    manager_open_kernel_seqnum(m)?;

    manager_open_hostname(m)?;
    manager_setup_signals(m)?;
    manager_setup_memory_pressure(m);

    let root = cg_get_root_path()
        .map_err(|e| log_error_errno!(e, "Failed to acquire cgroup root path"))?;
    m.cgroup_root = Some(root);

    manager_cache_hostname(m);
    if let Ok(id) = sd_id128_get_boot() {
        m.boot_id_field = format!("_BOOT_ID={id}");
    }
    let mut machine_id = String::new();
    if let Ok(id) = sd_id128_get_machine() {
        machine_id = id.to_string();
        m.machine_id_field = format!("_MACHINE_ID={id}");
    }

    let directory = match &m.namespace {
        Some(namespace) => format!("{machine_id}.{namespace}"),
        None => machine_id,
    };
    m.runtime_storage.path = format!("/run/log/journal/{directory}");
    m.system_storage.path =
        std::env::var("LOGS_DIRECTORY").unwrap_or_else(|_| format!("/var/log/journal/{directory}"));

    let _ = manager_connect_notify(m);

    client_context_acquire_default(m);

    manager_system_journal_open(m, false, false)?;

    let _ = manager_start_or_stop_idle_timer(m);
    Ok(())
}

pub fn manager_maybe_append_tags(m: &mut Manager) {
    let n = now(libc::CLOCK_REALTIME);
    for f in m
        .system_journal
        .iter_mut()
        .chain(m.user_journals.values_mut())
    {
        let _ = journal_file_auth_append_tag_maybe(f, n);
    }
}

/// `manager_free()`: takes the files offline before they are closed.
impl Drop for Manager {
    fn drop(&mut self) {
        let m = self;
        m.finished = true;
        clear_deferred_closes(m);

        while let Some(id) = m.stdout_streams.keys().next_back().copied() {
            stdout_stream_free(m, id);
        }
        client_context_flush_all(m);

        for f in [m.system_journal.take(), m.runtime_journal.take()]
            .into_iter()
            .flatten()
        {
            journal_file_offline_close(f);
        }
        clear_user_journals(m);
    }
}
