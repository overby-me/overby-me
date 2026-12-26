//! `src/basic/cgroup-util.c` and `src/shared/cgroup-setup.c`: the unified cgroup hierarchy.
//!
//! Cgroup paths are absolute as seen in `/sys/fs/cgroup`, where empty means the root. Returned
//! ones have no repeated slashes.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, ReadDir};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::sys::statfs::{CGROUP2_SUPER_MAGIC, SYSFS_MAGIC, TMPFS_MAGIC, statfs};
use nix::unistd::{AccessFlags, access};

use crate::capsule_util::capsule_name_is_valid;
use crate::errno::{errno_is_not_supported, errno_of};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::{AT_FDCWD, fd_get_path};
use crate::fileio::{
    WriteStringFileFlags, read_full_file_string, read_full_virtual_file_string, read_one_line_file,
    write_string_file, write_string_file_at,
};
use crate::fs_util::{chmod_and_chown, readlink_malloc};
use crate::login_util::session_id_valid;
use crate::mkdir::mkdir_parents;
use crate::parse_util::{parse_boolean, safe_atou64};
use crate::path_util::{
    PathStartsWithFlags, empty_or_root, filename_is_valid, path_find_first_component,
    path_is_absolute, path_is_safe, path_join, path_simplify, path_startswith,
    path_startswith_full, skip_leading_slash,
};
use crate::pidref::{
    PidRef, pidref_is_remote, pidref_is_self, pidref_is_set, pidref_kill, pidref_set_pid,
    pidref_verify,
};
use crate::process_util::{pid_is_kernel_thread, pidref_is_kernel_thread};
use crate::special::{SPECIAL_INIT_SCOPE, SPECIAL_ROOT_SLICE};
use crate::string_util::first_word;
use crate::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_to_instance, unit_name_to_prefix,
};
use crate::user_util::{gid_is_valid, parse_uid, uid_is_valid};
use crate::xattr_util::{getxattr_at_bool, lgetxattr_malloc};
use crate::{Errno, Result};

/// Upstream's name for the hierarchy that only tracks processes, v1 only.
pub const SYSTEMD_CGROUP_CONTROLLER: &str = "_systemd";

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

crate::string_table! {
    pub enum CGroupController {
        Cpu = "cpu",
        /// v1 only
        Cpuacct = "cpuacct",
        /// v2 only
        Cpuset = "cpuset",
        /// v2 only
        Io = "io",
        /// v1 only
        Blkio = "blkio",
        Memory = "memory",
        /// v1 only
        Devices = "devices",
        Pids = "pids",
        // Pseudo-controllers implemented with BPF.
        BpfFirewall = "bpf-firewall",
        BpfDevices = "bpf-devices",
        BpfForeign = "bpf-foreign",
        BpfSocketBind = "bpf-socket-bind",
        BpfRestrictNetworkInterfaces = "bpf-restrict-network-interfaces",
        BpfBindNetworkInterface = "bpf-bind-network-interface",
    }
}

impl CGroupController {
    /// Upstream's `CGROUP_CONTROLLER_TO_MASK()`.
    pub const fn mask(self) -> CGroupMask {
        CGroupMask::from_bits_retain(1 << self as u32)
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
    pub struct CGroupMask: u32 {
        const CPU = 1 << 0;
        const CPUACCT = 1 << 1;
        const CPUSET = 1 << 2;
        const IO = 1 << 3;
        const BLKIO = 1 << 4;
        const MEMORY = 1 << 5;
        const DEVICES = 1 << 6;
        const PIDS = 1 << 7;
        const BPF_FIREWALL = 1 << 8;
        const BPF_DEVICES = 1 << 9;
        const BPF_FOREIGN = 1 << 10;
        const BPF_SOCKET_BIND = 1 << 11;
        const BPF_RESTRICT_NETWORK_INTERFACES = 1 << 12;
        const BPF_BIND_NETWORK_INTERFACE = 1 << 13;

        /// All real v1 controllers.
        const V1 = Self::CPU.bits() | Self::CPUACCT.bits() | Self::BLKIO.bits() | Self::MEMORY.bits()
            | Self::DEVICES.bits() | Self::PIDS.bits();
        /// All real v2 controllers.
        const V2 = Self::CPU.bits() | Self::CPUSET.bits() | Self::IO.bits() | Self::MEMORY.bits()
            | Self::PIDS.bits();
        /// What `Delegate=yes` stands for: delegation is not safe on v1, and BPF is not real.
        const DELEGATE = Self::V2.bits();
        const BPF = Self::BPF_FIREWALL.bits() | Self::BPF_DEVICES.bits() | Self::BPF_FOREIGN.bits()
            | Self::BPF_SOCKET_BIND.bits() | Self::BPF_RESTRICT_NETWORK_INTERFACES.bits()
            | Self::BPF_BIND_NETWORK_INTERFACE.bits();
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CGroupFlags: u32 {
        const SIGCONT = 1 << 0;
        const IGNORE_SELF = 1 << 1;
        const DONT_SKIP_UNMAPPED = 1 << 2;
    }
}

impl CGroupMask {
    /// The controllers in the mask, in upstream's order.
    pub fn controllers(self) -> impl Iterator<Item = CGroupController> {
        CGroupController::ALL
            .iter()
            .copied()
            .filter(move |c| self.contains(c.mask()))
    }
}

pub const CGROUP_WEIGHT_INVALID: u64 = u64::MAX;
pub const CGROUP_WEIGHT_IDLE: u64 = 0;
pub const CGROUP_WEIGHT_MIN: u64 = 1;
pub const CGROUP_WEIGHT_MAX: u64 = 10000;
pub const CGROUP_WEIGHT_DEFAULT: u64 = 100;

pub const CGROUP_LIMIT_MIN: u64 = 0;
pub const CGROUP_LIMIT_MAX: u64 = u64::MAX;

/// Upstream's `CGROUP_WEIGHT_IS_OK()`.
pub fn cgroup_weight_is_ok(x: u64) -> bool {
    x == CGROUP_WEIGHT_INVALID || (CGROUP_WEIGHT_MIN..=CGROUP_WEIGHT_MAX).contains(&x)
}

crate::string_table! {
    pub enum CGroupIOLimitType {
        RbpsMax = "IOReadBandwidthMax",
        WbpsMax = "IOWriteBandwidthMax",
        RiopsMax = "IOReadIOPSMax",
        WiopsMax = "IOWriteIOPSMax",
    }
}

pub const CGROUP_IO_LIMIT_DEFAULTS: [u64; CGroupIOLimitType::COUNT] =
    [CGROUP_LIMIT_MAX; CGroupIOLimitType::COUNT];

pub const CGROUP_BFQ_WEIGHT_INVALID: u64 = u64::MAX;
pub const CGROUP_BFQ_WEIGHT_MIN: u64 = 1;
pub const CGROUP_BFQ_WEIGHT_MAX: u64 = 1000;
pub const CGROUP_BFQ_WEIGHT_DEFAULT: u64 = 100;

/// Converts a value of `io.weight` to one of `io.bfq.weight`; upstream's `BFQ_WEIGHT()`.
pub fn bfq_weight(io_weight: u64) -> u64 {
    if io_weight <= CGROUP_WEIGHT_DEFAULT {
        CGROUP_BFQ_WEIGHT_DEFAULT
            - (CGROUP_WEIGHT_DEFAULT - io_weight)
                * (CGROUP_BFQ_WEIGHT_DEFAULT - CGROUP_BFQ_WEIGHT_MIN)
                / (CGROUP_WEIGHT_DEFAULT - CGROUP_WEIGHT_MIN)
    } else {
        CGROUP_BFQ_WEIGHT_DEFAULT
            + (io_weight - CGROUP_WEIGHT_DEFAULT)
                * (CGROUP_BFQ_WEIGHT_MAX - CGROUP_BFQ_WEIGHT_DEFAULT)
                / (CGROUP_WEIGHT_MAX - CGROUP_WEIGHT_DEFAULT)
    }
}

crate::string_table! {
    #[derive(Default)]
    pub enum ManagedOOMMode {
        #[default]
        Auto = "auto",
        Kill = "kill",
    }
}

crate::string_table! {
    #[derive(Default)]
    pub enum ManagedOOMPreference {
        #[default]
        None = "none",
        Avoid = "avoid",
        Omit = "omit",
    }
}

#[expect(clippy::needless_pass_by_value, reason = "what map_err() passes")]
fn errno(e: std::io::Error) -> Errno {
    errno_of(&e)
}

/// The first failure, if there is one.
fn gather(ret: &mut Result<bool>, e: Errno) {
    if ret.is_ok() {
        *ret = Err(e);
    }
}

/// Whether the unified hierarchy is mounted.
pub fn cg_is_available() -> Result<bool> {
    match statfs("/sys/fs/cgroup/") {
        Ok(fs) => Ok(fs.filesystem_type() == CGROUP2_SUPER_MAGIC),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(crate::log_debug_errno!(
            e,
            "Failed to statfs /sys/fs/cgroup/"
        )),
    }
}

/// Whether a v1 hierarchy is mounted.
pub fn cg_has_legacy() -> Result<bool> {
    let fs = match statfs("/sys/fs/cgroup/") {
        Ok(fs) => fs.filesystem_type(),
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to statfs /sys/fs/cgroup/"
            ));
        }
    };
    // The latter while nothing is mounted yet.
    if fs == CGROUP2_SUPER_MAGIC || fs == SYSFS_MAGIC {
        return Ok(false);
    }
    if fs == TMPFS_MAGIC {
        crate::log_info!("Found tmpfs on /sys/fs/cgroup/, assuming legacy hierarchy.");
        return Ok(true);
    }
    crate::log_error!(
        "Unknown filesystem type {:x} mounted on /sys/fs/cgroup/.",
        fs.0
    );
    Err(Errno::ENOMEDIUM)
}

/// The path in the file system of a cgroup, or of the attribute `suffix` of it.
pub fn cg_get_path(path: &str, suffix: Option<&str>) -> String {
    path_simplify(&path_join(&[CGROUP_ROOT, path, suffix.unwrap_or_default()]))
}

fn open_directory(path: &str) -> Result<OwnedFd> {
    nix::fcntl::open(path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())
}

pub fn cg_path_open(path: &str) -> Result<OwnedFd> {
    open_directory(&cg_get_path(path, None))
}

/// `cgroupfs_fd` is any descriptor of the hierarchy, by default its root is opened.
pub fn cg_cgroupid_open(cgroupfs_fd: Option<BorrowedFd<'_>>, id: u64) -> Result<OwnedFd> {
    const FILEID_KERNFS: i32 = 0xfe;
    #[repr(C)]
    struct FileHandle {
        handle_bytes: u32,
        handle_type: i32,
        f_handle: [u8; 8],
    }

    let root;
    let fd = match cgroupfs_fd {
        Some(fd) => fd.as_raw_fd(),
        None => {
            root = open_directory(CGROUP_ROOT)?;
            root.as_raw_fd()
        }
    };
    let mut fh = FileHandle {
        handle_bytes: 8,
        handle_type: FILEID_KERNFS,
        f_handle: id.to_ne_bytes(),
    };
    let flags = libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: the handle is laid out like the kernel's and carries its size.
    let new = Errno::result(unsafe { libc::open_by_handle_at(fd, (&raw mut fh).cast(), flags) })?;
    // SAFETY: the kernel just returned it, nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// The path in the file system. `EXDEV` for one outside of `/sys/fs/cgroup`.
pub fn cg_path_from_cgroupid(cgroupfs_fd: Option<BorrowedFd<'_>>, id: u64) -> Result<String> {
    use std::os::fd::AsFd;

    let cgfd = cg_cgroupid_open(cgroupfs_fd, id)?;
    let path = fd_get_path(cgfd.as_fd())?;
    if path_startswith(&path, "/sys/fs/cgroup/").is_none() {
        return Err(Errno::EXDEV);
    }
    Ok(path)
}

/// The numbers in a `cgroup.procs` or `cgroup.threads` file, which is read piece by piece.
pub struct CGroupPids {
    file: File,
    buf: Vec<u8>,
    pos: usize,
}

impl CGroupPids {
    fn byte(&mut self) -> Result<Option<u8>> {
        if self.pos >= self.buf.len() {
            self.buf.resize(4096, 0);
            self.pos = 0;
            let n = loop {
                match self.file.read(&mut self.buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    r => break r,
                }
            };
            self.buf.truncate(*n.as_ref().unwrap_or(&0));
            if n.map_err(errno)? == 0 {
                return Ok(None);
            }
        }
        self.pos += 1;
        Ok(Some(self.buf[self.pos - 1]))
    }

    fn number(&mut self) -> Result<Option<u64>> {
        let mut v: Option<u64> = None;
        loop {
            match self.byte()? {
                Some(b) if b.is_ascii_digit() => {
                    let digit = u64::from(b - b'0');
                    v = Some(
                        v.unwrap_or(0)
                            .checked_mul(10)
                            .and_then(|v| v.checked_add(digit))
                            .ok_or(Errno::EIO)?,
                    );
                }
                Some(b) if b.is_ascii_whitespace() => {
                    if v.is_some() {
                        return Ok(v);
                    }
                }
                Some(_) => return Err(Errno::EIO),
                None => return Ok(v),
            }
        }
    }
}

pub fn cg_enumerate_processes(path: &str) -> Result<CGroupPids> {
    let file = File::open(cg_get_path(path, Some("cgroup.procs"))).map_err(errno)?;
    Ok(CGroupPids {
        file,
        buf: Vec::new(),
        pos: 0,
    })
}

/// `None` at the end. The kernel may list a process twice, and fails with `ENODEV` once the
/// cgroup was removed. Processes that our PID namespace does not know are 0, and skipped unless
/// the flags say otherwise.
pub fn cg_read_pid(f: &mut CGroupPids, flags: CGroupFlags) -> Result<Option<libc::pid_t>> {
    while let Some(v) = f.number()? {
        let pid = libc::pid_t::try_from(v).map_err(|_e| Errno::EIO)?;
        if pid != 0 || flags.contains(CGroupFlags::DONT_SKIP_UNMAPPED) {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Like [`cg_read_pid`], leaving out processes that are gone by now. `EREMOTE` for one from
/// outside of our PID namespace, if those are not skipped.
pub fn cg_read_pidref(f: &mut CGroupPids, flags: CGroupFlags) -> Result<Option<PidRef>> {
    loop {
        let pid = cg_read_pid(f, flags)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to read pid from cgroup item"))?;
        match pid {
            None => return Ok(None),
            Some(0) => return Err(Errno::EREMOTE),
            Some(pid) => match pidref_set_pid(pid) {
                Ok(p) => return Ok(Some(p)),
                Err(Errno::ESRCH) => {}
                Err(e) => return Err(e),
            },
        }
    }
}

/// Whether `cgroup.kill` exists. The answer is remembered.
pub fn cg_kill_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        cg_is_available() == Ok(true)
            && match access("/sys/fs/cgroup/init.scope/cgroup.kill", AccessFlags::F_OK) {
                Ok(()) => true,
                Err(Errno::ENOENT) => false,
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "Failed to check whether cgroup.kill is available, assuming not"
                    );
                    false
                }
            }
    })
}

/// Not recursive.
pub fn cg_enumerate_subgroups(path: &str) -> Result<ReadDir> {
    std::fs::read_dir(cg_get_path(path, None)).map_err(errno)
}

/// `None` at the end.
pub fn cg_read_subgroup(d: &mut ReadDir) -> Result<Option<String>> {
    for de in d {
        let de = de.map_err(errno)?;
        if de.file_type().map_err(errno)?.is_dir() {
            return de
                .file_name()
                .into_string()
                .map(Some)
                .map_err(|_e| Errno::EILSEQ);
        }
    }
    Ok(None)
}

/// Is told about every process before it gets the signal; what it returns for the first one that
/// got it becomes the result of [`cg_kill`].
pub type CGroupKillLog<'a> = &'a mut dyn FnMut(&PidRef, i32) -> bool;

/// Signals all processes in the cgroup until no new ones show up, except for those in
/// `killed_pids`, to which it adds the others. True if any got the signal. For `SIGKILL`
/// [`cg_kill_kernel_sigkill`] is better, since it is atomic.
#[expect(
    clippy::implicit_hasher,
    reason = "callers that pass None would have to name a hasher"
)]
pub fn cg_kill(
    path: &str,
    sig: i32,
    mut flags: CGroupFlags,
    killed_pids: Option<&mut HashSet<libc::pid_t>>,
    mut log_kill: Option<CGroupKillLog<'_>>,
) -> Result<bool> {
    let mut allocated = HashSet::new();
    let killed_pids = killed_pids.unwrap_or(&mut allocated);
    let mut ret = Ok(false);

    // The former would come twice, and the latter also works on a suspended process.
    if matches!(sig, libc::SIGCONT | libc::SIGKILL) {
        flags.remove(CGroupFlags::SIGCONT);
    }

    loop {
        let mut done = true;
        let mut f = match cg_enumerate_processes(path) {
            Ok(f) => f,
            Err(Errno::ENOENT) => break,
            Err(e) => {
                gather(
                    &mut ret,
                    crate::log_debug_errno!(e, "Failed to enumerate cgroup items"),
                );
                return ret;
            }
        };
        loop {
            let pidref = match cg_read_pidref(&mut f, flags) {
                Ok(Some(p)) => p,
                Ok(None) => break,
                // A removed cgroup has no processes anymore.
                Err(Errno::ENODEV) => {
                    done = true;
                    break;
                }
                Err(e) => {
                    gather(
                        &mut ret,
                        crate::log_debug_errno!(e, "Failed to read pidref from cgroup '{path}'"),
                    );
                    return ret;
                }
            };
            if flags.contains(CGroupFlags::IGNORE_SELF) && pidref_is_self(&pidref) {
                continue;
            }
            if killed_pids.contains(&pidref.pid) {
                continue;
            }
            // cgroup.kill leaves kernel threads alone too.
            if pidref_is_kernel_thread(&pidref) == Ok(true) {
                crate::log_debug!(
                    "Ignoring kernel thread with pid {} in cgroup '{path}'",
                    pidref.pid
                );
                continue;
            }
            let logged = log_kill.as_mut().is_none_or(|log| log(&pidref, sig));
            match pidref_kill(&pidref, sig) {
                Ok(()) => {
                    if flags.contains(CGroupFlags::SIGCONT) {
                        let _ = pidref_kill(&pidref, libc::SIGCONT);
                    }
                    if ret == Ok(false) {
                        ret = Ok(logged);
                    }
                }
                Err(Errno::ESRCH) => {}
                Err(e) => gather(
                    &mut ret,
                    crate::log_debug_errno!(
                        e,
                        "Failed to kill process with pid {} from cgroup '{path}'",
                        pidref.pid
                    ),
                ),
            }
            done = false;
            killed_pids.insert(pidref.pid);
        }
        if done {
            break;
        }
    }
    ret
}

fn reborrow<'a>(log: &'a mut Option<CGroupKillLog<'_>>) -> Option<CGroupKillLog<'a>> {
    match log {
        Some(log) => Some(&mut **log),
        None => None,
    }
}

#[expect(
    clippy::implicit_hasher,
    reason = "callers that pass None would have to name a hasher"
)]
pub fn cg_kill_recursive(
    path: &str,
    sig: i32,
    flags: CGroupFlags,
    killed_pids: Option<&mut HashSet<libc::pid_t>>,
    mut log_kill: Option<CGroupKillLog<'_>>,
) -> Result<bool> {
    let mut allocated = HashSet::new();
    let killed_pids = killed_pids.unwrap_or(&mut allocated);

    let mut ret = cg_kill(path, sig, flags, Some(killed_pids), reborrow(&mut log_kill));
    let mut d = match cg_enumerate_subgroups(path) {
        Ok(d) => d,
        Err(e) => {
            if e != Errno::ENOENT {
                gather(
                    &mut ret,
                    crate::log_debug_errno!(e, "Failed to enumerate cgroup '{path}' subgroups"),
                );
            }
            return ret;
        }
    };
    loop {
        let name = match cg_read_subgroup(&mut d) {
            Ok(Some(name)) => name,
            Ok(None) => break,
            Err(e) => {
                gather(
                    &mut ret,
                    crate::log_debug_errno!(e, "Failed to read subgroup from cgroup '{path}'"),
                );
                break;
            }
        };
        let p = path_join(&[if path.is_empty() { "/" } else { path }, &name]);
        let r = cg_kill_recursive(&p, sig, flags, Some(killed_pids), reborrow(&mut log_kill));
        if let Err(e) = r {
            crate::log_debug_errno!(e, "Failed to recursively kill processes in cgroup '{p}'");
        }
        if r != Ok(false) && ret.is_ok() {
            ret = r;
        }
    }
    ret
}

/// Kills all processes in the cgroup and below it atomically. `EOPNOTSUPP` on old kernels.
pub fn cg_kill_kernel_sigkill(path: &str) -> Result {
    if !cg_kill_supported() {
        return Err(Errno::EOPNOTSUPP);
    }
    write_string_file(
        &cg_get_path(path, Some("cgroup.kill")),
        "1",
        WriteStringFileFlags::DISABLE_BUFFER,
    )
    .map_err(|e| crate::log_debug_errno!(e, "Failed to write to cgroup.kill for cgroup '{path}'"))
}

/// Also tells how many processes there were just before, as far as that is known.
pub fn cg_kill_kernel_sigkill_count(path: &str) -> Result<Option<u64>> {
    if !cg_kill_supported() {
        return Err(Errno::EOPNOTSUPP);
    }
    let n_pids = cg_get_attribute_as_uint64(path, "pids.current").map_err(|e| {
        crate::log_debug_errno!(
            e,
            "Failed to read pids.current from cgroup '{path}', ignoring"
        )
    });
    cg_kill_kernel_sigkill(path)?;
    Ok(n_pids.ok())
}

pub fn cg_set_xattr(path: &str, name: &str, value: impl AsRef<[u8]>, flags: i32) -> Result {
    let fs = std::ffi::CString::new(cg_get_path(path, None)).map_err(|_e| Errno::EINVAL)?;
    let name = std::ffi::CString::new(name).map_err(|_e| Errno::EINVAL)?;
    let value = value.as_ref();
    // SAFETY: strings end with NUL, and the value is passed with its size.
    let r = unsafe {
        libc::setxattr(
            fs.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            flags,
        )
    };
    Errno::result(r).map(drop)
}

pub fn cg_get_xattr(path: &str, name: &str) -> Result<Vec<u8>> {
    lgetxattr_malloc(&cg_get_path(path, None), name)
}

pub fn cg_get_xattr_bool(path: &str, name: &str) -> Result<bool> {
    getxattr_at_bool(AT_FDCWD, &cg_get_path(path, None), name, 0)
}

pub fn cg_remove_xattr(path: &str, name: &str) -> Result {
    let fs = std::ffi::CString::new(cg_get_path(path, None)).map_err(|_e| Errno::EINVAL)?;
    let name = std::ffi::CString::new(name).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: both strings end with NUL.
    Errno::result(unsafe { libc::removexattr(fs.as_ptr(), name.as_ptr()) }).map(drop)
}

/// Not shifted, i.e. relative to the root of our cgroup namespace. 0 means ourselves. `EUNATCH`
/// for a process outside of the namespace, `ESRCH` if there is no such process.
pub fn cg_pid_get_path(pid: libc::pid_t) -> Result<String> {
    let file = if pid == 0 {
        "/proc/self/cgroup".to_owned()
    } else {
        format!("/proc/{pid}/cgroup")
    };
    let contents = std::fs::read(file)
        .map_err(errno)
        .map_err(|e| if e == Errno::ENOENT { Errno::ESRCH } else { e })?;
    for line in contents.split(|b| *b == b'\n') {
        let Some(path) = line.strip_prefix(b"0::") else {
            continue;
        };
        let path = std::str::from_utf8(path).map_err(|_e| Errno::EILSEQ)?;
        if path.starts_with("/../") {
            return Err(Errno::EUNATCH);
        }
        // The suffix of a zombie whose cgroup is gone.
        return Ok(path.strip_suffix(" (deleted)").unwrap_or(path).to_owned());
    }
    Err(Errno::ENODATA)
}

/// What `f` finds out about the PID, provided that it is still the same process afterwards.
fn verified<T>(pidref: &PidRef, f: impl FnOnce(libc::pid_t) -> Result<T>) -> Result<T> {
    if !pidref_is_set(pidref) {
        return Err(Errno::ESRCH);
    }
    if pidref_is_remote(pidref) {
        return Err(Errno::EREMOTE);
    }
    let v = f(pidref.pid)?;
    pidref_verify(pidref)?;
    Ok(v)
}

pub fn cg_pidref_get_path(pidref: &PidRef) -> Result<String> {
    verified(pidref, cg_pid_get_path)
}

/// Whether there is no process in the cgroup or below it, which is never so for the root.
pub fn cg_is_empty(path: &str) -> Result<bool> {
    if empty_or_root(Some(path)) {
        return Ok(false);
    }
    match cg_get_keyed_attribute(path, "cgroup.events", &["populated"]) {
        Ok([t]) => Ok(t == "0"),
        Err(Errno::ENOENT) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Splits the deprecated `controller:path`, either part of which may be missing.
pub fn cg_split_spec(spec: &str) -> Result<(Option<String>, Option<String>)> {
    let (controller, path) = if spec.is_empty() || path_is_absolute(spec) {
        (None, spec)
    } else {
        match spec.split_once(':') {
            None => (Some(spec), ""),
            Some((controller, path)) => (Some(controller), path),
        }
    };
    if !path.is_empty() && !(path_is_absolute(path) && path_is_safe(path)) {
        return Err(Errno::EINVAL);
    }
    Ok((
        controller.map(str::to_owned),
        (!path.is_empty()).then(|| path_simplify(path)),
    ))
}

/// The cgroup below which PID 1 manages everything.
pub fn cg_get_root_path() -> Result<String> {
    let p = cg_pid_get_path(1)?;
    match p
        .strip_suffix(SPECIAL_INIT_SCOPE)
        .and_then(|p| p.strip_suffix('/'))
    {
        Some(root) => Ok(root.to_owned()),
        None => Ok(p),
    }
}

/// Makes the path relative to `root`, by default to the one of PID 1.
pub fn cg_shift_path<'a>(cgroup: &'a str, root: Option<&str>) -> Result<&'a str> {
    let rt;
    let root = match root {
        Some(root) => root,
        None => {
            rt = cg_get_root_path()?;
            &rt
        }
    };
    let flags = PathStartsWithFlags::RETURN_LEADING_SLASH | PathStartsWithFlags::REFUSE_DOT_DOT;
    Ok(path_startswith_full(cgroup, root, flags).unwrap_or(cgroup))
}

pub fn cg_pid_get_path_shifted(pid: libc::pid_t, root: Option<&str>) -> Result<String> {
    Ok(cg_shift_path(&cg_pid_get_path(pid)?, root)?.to_owned())
}

pub fn cg_pidref_get_path_shifted(pidref: &PidRef, root: Option<&str>) -> Result<String> {
    Ok(cg_shift_path(&cg_pidref_get_path(pidref)?, root)?.to_owned())
}

/// Up to the next slash, and what follows, with the slash.
fn split_component(p: &str) -> (&str, &str) {
    p.split_at(p.find('/').unwrap_or(p.len()))
}

/// The unit whose name is the first component.
pub fn cg_path_decode_unit(cgroup: &str) -> Result<String> {
    let (c, _) = split_component(cgroup);
    if c.len() < 3 {
        return Err(Errno::ENXIO);
    }
    let c = cg_unescape(c);
    if !unit_name_is_valid(c, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        return Err(Errno::ENXIO);
    }
    Ok(c.to_owned())
}

fn valid_slice_name(c: &str) -> bool {
    c.len() >= "x.slice".len()
        && c.ends_with(".slice")
        && unit_name_is_valid(cg_unescape(c), UnitNameFlags::PLAIN)
}

fn skip_slices(mut p: &str) -> &str {
    loop {
        p = p.trim_start_matches('/');
        let (c, rest) = split_component(p);
        if !valid_slice_name(c) {
            return p;
        }
        p = rest;
    }
}

/// The unit, and the path below its cgroup if there is one. `ENXIO` if the path is not of a unit
/// other than a slice.
pub fn cg_path_get_unit_full(path: &str) -> Result<(String, Option<String>)> {
    let e = skip_slices(path);
    let unit = cg_path_decode_unit(e)?;
    if unit.ends_with(".slice") {
        return Err(Errno::ENXIO);
    }
    let subgroup = split_component(e).1.trim_start_matches('/');
    Ok((
        unit,
        (!subgroup.is_empty()).then(|| path_simplify(subgroup)),
    ))
}

pub fn cg_path_get_unit(path: &str) -> Result<String> {
    Ok(cg_path_get_unit_full(path)?.0)
}

/// The path of the unit's own cgroup.
pub fn cg_path_get_unit_path(path: &str) -> Result<String> {
    let (c, rest) = split_component(skip_slices(path));
    if !unit_name_is_valid(
        cg_unescape(c),
        UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE,
    ) {
        return Err(Errno::ENXIO);
    }
    Ok(path[..path.len() - rest.len()].to_owned())
}

pub fn cg_pid_get_unit_full(pid: libc::pid_t) -> Result<(String, Option<String>)> {
    cg_path_get_unit_full(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_pid_get_unit(pid: libc::pid_t) -> Result<String> {
    Ok(cg_pid_get_unit_full(pid)?.0)
}

pub fn cg_pidref_get_unit_full(pidref: &PidRef) -> Result<(String, Option<String>)> {
    verified(pidref, cg_pid_get_unit_full)
}

pub fn cg_pidref_get_unit(pidref: &PidRef) -> Result<String> {
    verified(pidref, cg_pid_get_unit)
}

// Neither session scopes nor user managers can conflict with names of the kernel, so they are
// never escaped.
fn skip_session(p: &str) -> Option<&str> {
    let (c, rest) = split_component(p.trim_start_matches('/'));
    let id = c.strip_prefix("session-")?.strip_suffix(".scope")?;
    session_id_valid(id).then(|| skip_leading_slash(rest))
}

/// `user@UID.service` or `capsule@NAME.service`
fn skip_user_manager(p: &str) -> Option<&str> {
    let (c, rest) = split_component(p.trim_start_matches('/'));
    let Ok((UnitNameFlags::INSTANCE, Some(i))) = unit_name_to_instance(c) else {
        return None;
    };
    if !(c.starts_with("user@") && parse_uid(&i).is_ok())
        && !(c.starts_with("capsule@") && capsule_name_is_valid(&i))
    {
        return None;
    }
    Some(skip_leading_slash(rest))
}

fn skip_user_prefix(path: &str) -> Option<&str> {
    let e = skip_slices(path);
    skip_user_manager(e).or_else(|| skip_session(e))
}

/// Like [`cg_path_get_unit_full`], for a unit of a user or capsule manager.
pub fn cg_path_get_user_unit_full(path: &str) -> Result<(String, Option<String>)> {
    cg_path_get_unit_full(skip_user_prefix(path).ok_or(Errno::ENXIO)?)
}

pub fn cg_path_get_user_unit(path: &str) -> Result<String> {
    Ok(cg_path_get_user_unit_full(path)?.0)
}

pub fn cg_pid_get_user_unit_full(pid: libc::pid_t) -> Result<(String, Option<String>)> {
    cg_path_get_user_unit_full(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_pid_get_user_unit(pid: libc::pid_t) -> Result<String> {
    Ok(cg_pid_get_user_unit_full(pid)?.0)
}

pub fn cg_pidref_get_user_unit_full(pidref: &PidRef) -> Result<(String, Option<String>)> {
    verified(pidref, cg_pid_get_user_unit_full)
}

pub fn cg_pidref_get_user_unit(pidref: &PidRef) -> Result<String> {
    verified(pidref, cg_pid_get_user_unit)
}

pub fn cg_path_get_machine_name(path: &str) -> Result<String> {
    readlink_malloc(&format!(
        "/run/systemd/machines/unit:{}",
        cg_path_get_unit(path)?
    ))
}

pub fn cg_pid_get_machine_name(pid: libc::pid_t) -> Result<String> {
    cg_path_get_machine_name(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_path_get_session(path: &str) -> Result<String> {
    let unit = cg_path_get_unit(path)?;
    unit.strip_prefix("session-")
        .and_then(|id| id.strip_suffix(".scope"))
        .filter(|id| session_id_valid(id))
        .map(str::to_owned)
        .ok_or(Errno::ENXIO)
}

pub fn cg_pid_get_session(pid: libc::pid_t) -> Result<String> {
    cg_path_get_session(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_pidref_get_session(pidref: &PidRef) -> Result<String> {
    verified(pidref, cg_pid_get_session)
}

pub fn cg_path_get_owner_uid(path: &str) -> Result<libc::uid_t> {
    let slice = cg_path_get_slice(path)?;
    let uid = slice
        .strip_prefix("user-")
        .and_then(|u| u.strip_suffix(".slice"))
        .ok_or(Errno::ENXIO)?;
    parse_uid(uid).map_err(|_e| Errno::ENXIO)
}

pub fn cg_pid_get_owner_uid(pid: libc::pid_t) -> Result<libc::uid_t> {
    cg_path_get_owner_uid(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_pidref_get_owner_uid(pidref: &PidRef) -> Result<libc::uid_t> {
    verified(pidref, cg_pid_get_owner_uid)
}

/// The innermost slice in front of the first unit that is not one.
pub fn cg_path_get_slice(mut p: &str) -> Result<String> {
    let mut e = None;
    while let Some(c) = path_find_first_component(&mut p, false)? {
        if !valid_slice_name(c.name) {
            break;
        }
        e = Some(c.name);
    }
    match e {
        Some(e) => cg_path_decode_unit(e),
        None => Ok(SPECIAL_ROOT_SLICE.to_owned()),
    }
}

pub fn cg_pid_get_slice(pid: libc::pid_t) -> Result<String> {
    cg_path_get_slice(&cg_pid_get_path_shifted(pid, None)?)
}

pub fn cg_path_get_user_slice(p: &str) -> Result<String> {
    cg_path_get_slice(skip_user_prefix(p).ok_or(Errno::ENXIO)?)
}

pub fn cg_pid_get_user_slice(pid: libc::pid_t) -> Result<String> {
    cg_path_get_user_slice(&cg_pid_get_path_shifted(pid, None)?)
}

/// Whether the name cannot be used for a cgroup as it is. Not all such names can be escaped.
pub fn cg_needs_escape(p: &str) -> bool {
    !filename_is_valid(p)
        || p.starts_with(['_', '.'])
        || matches!(p, "notify_on_release" | "release_agent" | "tasks")
        || p.starts_with("cgroup.")
        || CGroupController::ALL.iter().any(|c| {
            p.strip_prefix(c.as_str())
                .is_some_and(|q| q.starts_with('.'))
        })
}

/// Puts a `_` in front of names that might conflict with one of the kernel, or start with a `_`.
pub fn cg_escape(p: &str) -> Result<String> {
    if !cg_needs_escape(p) {
        return Ok(p.to_owned());
    }
    let n = format!("_{p}");
    if filename_is_valid(&n) {
        Ok(n)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn cg_unescape(p: &str) -> &str {
    p.strip_prefix('_').unwrap_or(p)
}

/// `a.slice/a-b.slice` for `a-b.slice`, empty for the root slice.
pub fn cg_slice_to_path(unit: &str) -> Result<String> {
    if unit == SPECIAL_ROOT_SLICE {
        return Ok(String::new());
    }
    if !unit_name_is_valid(unit, UnitNameFlags::PLAIN) || !unit.ends_with(".slice") {
        return Err(Errno::EINVAL);
    }
    let p = unit_name_to_prefix(unit)?;
    if p.split('-').any(str::is_empty) && p.contains('-') {
        return Err(Errno::EINVAL);
    }
    let mut s = String::new();
    for (dash, _) in p.match_indices('-') {
        let n = format!("{}.slice", &p[..dash]);
        if !unit_name_is_valid(&n, UnitNameFlags::PLAIN) {
            return Err(Errno::EINVAL);
        }
        s.push_str(&cg_escape(&n)?);
        s.push('/');
    }
    s.push_str(&cg_escape(unit)?);
    Ok(s)
}

/// Also true if this is only so for a parent or sibling.
pub fn cg_is_threaded(path: &str) -> Result<bool> {
    match read_full_virtual_file_string(&cg_get_path(path, Some("cgroup.type"))) {
        Ok(contents) => Ok(contents
            .split_ascii_whitespace()
            .any(|w| matches!(w, "threaded" | "invalid"))),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn cg_set_attribute(path: &str, attribute: &str, value: &str) -> Result {
    // Without blocking, so that lowering a memory limit does not wait for memory to be reclaimed.
    let flags = WriteStringFileFlags::DISABLE_BUFFER | WriteStringFileFlags::OPEN_NONBLOCKING;
    write_string_file(&cg_get_path(path, Some(attribute)), value, flags)
}

/// The first line.
pub fn cg_get_attribute(path: &str, attribute: &str) -> Result<String> {
    read_one_line_file(&cg_get_path(path, Some(attribute)))
}

fn get_attribute_or_nodata(path: &str, attribute: &str) -> Result<String> {
    cg_get_attribute(path, attribute).map_err(|e| {
        if e == Errno::ENOENT {
            Errno::ENODATA
        } else {
            e
        }
    })
}

/// `max` is `CGROUP_LIMIT_MAX`. `ENODATA` if there is no such attribute.
pub fn cg_get_attribute_as_uint64(path: &str, attribute: &str) -> Result<u64> {
    let value = get_attribute_or_nodata(path, attribute)?;
    if value == "max" {
        Ok(CGROUP_LIMIT_MAX)
    } else {
        safe_atou64(&value)
    }
}

/// `ENODATA` if there is no such attribute.
pub fn cg_get_attribute_as_bool(path: &str, attribute: &str) -> Result<bool> {
    parse_boolean(&get_attribute_or_nodata(path, attribute)?)
}

pub fn cg_get_owner(path: &str) -> Result<libc::uid_t> {
    let st = std::fs::metadata(cg_get_path(path, None)).map_err(errno)?;
    if !st.is_dir() {
        return Err(Errno::ENOTDIR);
    }
    Ok(st.uid())
}

/// The values of the given keys in a file with a key on every line. `ENOENT` if there is no such
/// file, `ENXIO` if a key is missing, `EBADMSG` if one is there twice.
pub fn cg_get_keyed_attribute<const N: usize>(
    path: &str,
    attribute: &str,
    keys: &[&str; N],
) -> Result<[String; N]> {
    let contents = read_full_file_string(&cg_get_path(path, Some(attribute)))?;
    let mut values = [const { None::<String> }; N];
    let mut missing = N;
    for line in contents.split(['\n', '\r']) {
        if missing == 0 {
            break;
        }
        let found = keys
            .iter()
            .enumerate()
            .find_map(|(i, key)| Some((i, first_word(line, key)?)));
        if let Some((i, value)) = found {
            if values[i].replace(value.to_owned()).is_some() {
                return Err(Errno::EBADMSG);
            }
            missing -= 1;
        }
    }
    if missing > 0 {
        return Err(Errno::ENXIO);
    }
    Ok(values.map(Option::unwrap_or_default))
}

pub fn cg_get_keyed_attribute_uint64(path: &str, attribute: &str, key: &str) -> Result<u64> {
    let [val] = cg_get_keyed_attribute(path, attribute, &[key])?;
    safe_atou64(&val).map_err(|e| {
        crate::log_debug_errno!(
            e,
            "Failed to parse value '{val}' of key '{key}' in cgroup attribute '{attribute}'"
        )
    })
}

/// Separated by spaces, `None` for an empty mask.
pub fn cg_mask_to_string(mask: CGroupMask) -> Option<String> {
    let names: Vec<_> = mask.controllers().map(CGroupController::as_str).collect();
    (!names.is_empty()).then(|| names.join(" "))
}

/// Ignores controllers we do not know.
pub fn cg_mask_from_string(s: &str) -> Result<CGroupMask> {
    let mut m = CGroupMask::empty();
    let mut p = Some(s);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        if let Some(c) = CGroupController::from_string(&word) {
            m |= c.mask();
        }
    }
    Ok(m)
}

/// The real controllers that are available in `root`, so not the BPF ones.
pub fn cg_mask_supported_subtree(root: &str) -> Result<CGroupMask> {
    let controllers = read_one_line_file(&cg_get_path(root, Some("cgroup.controllers")))?;
    Ok(cg_mask_from_string(&controllers)? & CGroupMask::V2)
}

pub fn cg_mask_supported() -> Result<CGroupMask> {
    cg_mask_supported_subtree(&cg_get_root_path()?)
}

fn xattr_absent(e: Errno) -> bool {
    matches!(e, Errno::ENODATA | Errno::ENOENT) || errno_is_not_supported(e)
}

fn false_if_absent(r: Result<bool>) -> Result<bool> {
    r.or_else(|e| if xattr_absent(e) { Ok(false) } else { Err(e) })
}

/// The untrusted attribute counts too: who may own the cgroup may also say that it is delegated.
pub fn cg_is_delegated(path: &str) -> Result<bool> {
    match cg_get_xattr_bool(path, "trusted.delegate") {
        Err(e) if xattr_absent(e) => false_if_absent(cg_get_xattr_bool(path, "user.delegate")),
        r => r,
    }
}

pub fn cg_is_delegated_fd(fd: BorrowedFd<'_>) -> Result<bool> {
    match getxattr_at_bool(fd, "", "trusted.delegate", 0) {
        Err(e) if xattr_absent(e) => false_if_absent(getxattr_at_bool(fd, "", "user.delegate", 0)),
        r => r,
    }
}

pub fn cg_has_coredump_receive(path: &str) -> Result<bool> {
    false_if_absent(cg_get_xattr_bool(path, "user.coredump_receive"))
}

/// `CGROUP_WEIGHT_INVALID` if empty, i.e. reset.
pub fn cg_weight_parse(s: &str) -> Result<u64> {
    if s.is_empty() {
        return Ok(CGROUP_WEIGHT_INVALID);
    }
    let u = safe_atou64(s)?;
    if !(CGROUP_WEIGHT_MIN..=CGROUP_WEIGHT_MAX).contains(&u) {
        return Err(Errno::ERANGE);
    }
    Ok(u)
}

pub fn cg_cpu_weight_parse(s: &str) -> Result<u64> {
    if s == "idle" {
        Ok(CGROUP_WEIGHT_IDLE)
    } else {
        cg_weight_parse(s)
    }
}

/// Leaves cgroups alone that are still in use, and does not follow symlinks.
fn trim_inner(dir: &Path) -> Result {
    for de in std::fs::read_dir(dir).map_err(errno)? {
        let de = de.map_err(errno)?;
        if !de.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = de.path();
        match trim_inner(&path) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "Failed to open directory '{}', ignoring",
                    path.display()
                );
            }
        }
        if let Err(e) = std::fs::remove_dir(&path).map_err(errno)
            && !matches!(e, Errno::ENOENT | Errno::ENOTEMPTY | Errno::EBUSY)
        {
            crate::log_debug_errno!(
                e,
                "Failed to trim inner cgroup {}, ignoring",
                path.display()
            );
        }
    }
    Ok(())
}

/// Removes all cgroups below that are not in use, and with `delete_root` the cgroup itself, whose
/// removal is the only one that may fail.
pub fn cg_trim(path: &str, delete_root: bool) -> Result {
    let fs = cg_get_path(path, None);
    let mut r = match trim_inner(Path::new(&fs)) {
        Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(crate::log_debug_errno!(
            e,
            "Failed to trim subcgroups of '{path}'"
        )),
        Ok(()) => Ok(()),
    };
    if delete_root
        && !empty_or_root(Some(path))
        && let Err(e) = std::fs::remove_dir(&fs).map_err(errno)
        && e != Errno::ENOENT
    {
        if !matches!(e, Errno::ENOTEMPTY | Errno::EBUSY) {
            crate::log_debug_errno!(e, "Failed to trim cgroup '{path}'");
        }
        r = r.and(Err(e));
    }
    r
}

/// False if it was there already.
pub fn cg_create(path: &str) -> Result<bool> {
    let fs = cg_get_path(path, None);
    mkdir_parents(&fs, 0o755)?;
    match nix::unistd::mkdir(fs.as_str(), Mode::from_bits_truncate(0o755)) {
        Ok(()) => Ok(true),
        Err(Errno::EEXIST) => Ok(false),
        Err(e) => Err(e),
    }
}

fn pid_line(pid: libc::pid_t) -> String {
    if pid == 0 {
        format!("{}\n", std::process::id())
    } else {
        format!("{pid}\n")
    }
}

/// Moves a process, 0 being ourselves. `EUCLEAN` if the cgroup is in threaded mode.
pub fn cg_attach(path: &str, pid: libc::pid_t) -> Result {
    let fs = cg_get_path(path, Some("cgroup.procs"));
    match write_string_file(&fs, &pid_line(pid), WriteStringFileFlags::DISABLE_BUFFER) {
        Err(Errno::EOPNOTSUPP) if cg_is_threaded(path) == Ok(true) => Err(Errno::EUCLEAN),
        r => r,
    }
}

pub fn cg_fd_attach(fd: BorrowedFd<'_>, pid: libc::pid_t) -> Result {
    write_string_file_at(
        fd,
        "cgroup.procs",
        &pid_line(pid),
        WriteStringFileFlags::DISABLE_BUFFER,
    )
}

/// Does not remove the cgroup on failure. False if it was there already.
pub fn cg_create_and_attach(path: &str, pid: libc::pid_t) -> Result<bool> {
    let created = cg_create(path)?;
    cg_attach(path, pid)?;
    Ok(created)
}

/// Gives the cgroup and those of its attributes away that a delegate has to write to.
pub fn cg_set_access(path: &str, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    const ATTRIBUTES: [(&str, bool); 5] = [
        ("cgroup.procs", true),
        ("cgroup.subtree_control", true),
        ("cgroup.threads", false),
        ("memory.oom.group", false),
        ("memory.reclaim", false),
    ];
    if !uid_is_valid(uid) && !gid_is_valid(gid) {
        return Ok(());
    }
    let fs = cg_get_path(path, None);
    chmod_and_chown(&fs, 0o755, uid, gid)?;
    for (name, fatal) in ATTRIBUTES {
        let a = path_join(&[&fs, name]);
        if let Err(e) = chmod_and_chown(&a, 0o644, uid, gid) {
            if fatal {
                return Err(e);
            }
            crate::log_debug_errno!(e, "Failed to set access on cgroup {a}, ignoring");
        }
    }
    Ok(())
}

/// Unlike [`cg_set_access`] this gives everything away, so it is only for what is below a
/// delegated cgroup. Goes on after a failure and returns the first one.
pub fn cg_set_access_recursive(path: &str, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    fn walk(path: &Path, is_dir: bool, dev: u64, uid: u32, gid: u32, error: &mut Result) -> Result {
        if let Err(e) = std::os::unix::fs::lchown(path, Some(uid), Some(gid)).map_err(errno) {
            crate::log_debug_errno!(
                e,
                "Failed to change ownership of '{}', ignoring",
                path.display()
            );
            *error = error.and(Err(e));
        }
        if !is_dir {
            return Ok(());
        }
        for de in std::fs::read_dir(path).map_err(errno)? {
            let de = de.map_err(errno)?;
            match de.metadata() {
                Ok(st) if st.dev() == dev => {
                    match walk(&de.path(), st.is_dir(), dev, uid, gid, error) {
                        Ok(()) | Err(Errno::ENOENT) => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(errno(e)),
            }
        }
        Ok(())
    }

    if !uid_is_valid(uid) && !gid_is_valid(gid) {
        return Ok(());
    }
    let fs = cg_get_path(path, None);
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(&fs)
        .map_err(errno)?;
    let dev = dir.metadata().map_err(errno)?.dev();
    let mut error = Ok(());
    walk(Path::new(&fs), true, dev, uid, gid, &mut error)?;
    error
}

/// Moves all processes until no new ones show up. True if there were any.
pub fn cg_migrate(from: &str, to: &str, flags: CGroupFlags) -> Result<bool> {
    let own = std::process::id() as libc::pid_t;
    let mut seen = HashSet::new();
    let mut ret = Ok(false);
    loop {
        let mut done = true;
        let mut f = match cg_enumerate_processes(from) {
            Ok(f) => f,
            Err(e) => {
                gather(&mut ret, e);
                return ret;
            }
        };
        loop {
            let pid = match cg_read_pid(&mut f, flags) {
                Ok(Some(pid)) => pid,
                Ok(None) | Err(Errno::ENODEV) => break,
                Err(e) => {
                    gather(&mut ret, e);
                    return ret;
                }
            };
            // A process we cannot name cannot be moved.
            if pid == 0 {
                return Err(Errno::EREMOTE);
            }
            if (flags.contains(CGroupFlags::IGNORE_SELF) && pid == own) || seen.contains(&pid) {
                continue;
            }
            if pid_is_kernel_thread(pid) == Ok(true) {
                continue;
            }
            match cg_attach(to, pid) {
                Ok(()) => {
                    if ret == Ok(false) {
                        ret = Ok(true);
                    }
                }
                Err(Errno::ESRCH) => {}
                Err(e) => gather(&mut ret, e),
            }
            done = false;
            seen.insert(pid);
        }
        if done {
            return ret;
        }
    }
}

/// Turns the controllers in `mask` on for the children of `p` and the other supported ones off.
/// Returns the ones that are on now.
pub fn cg_enable(supported: CGroupMask, mask: CGroupMask, p: &str) -> Result<CGroupMask> {
    let mut ret = CGroupMask::empty();
    let fs = cg_get_path(p, Some("cgroup.subtree_control"));
    let mut f = None;
    for c in (supported & CGroupMask::V2).controllers() {
        let enable = mask.contains(c.mask());
        let file = match &mut f {
            Some(file) => file,
            None => f.insert(File::create(&fs).map_err(|e| {
                crate::log_debug_errno!(e, "Failed to open cgroup.subtree_control file of {p}")
            })?),
        };
        match file
            .write_all(format!("{}{c}\n", if enable { '+' } else { '-' }).as_bytes())
            .map_err(errno)
        {
            Ok(()) => {
                if enable {
                    ret |= c.mask();
                }
            }
            Err(e) => {
                let verb = if enable { "enable" } else { "disable" };
                crate::log_debug_errno!(e, "Failed to {verb} controller {c} for {p} ({fs})");
                // Then something further down still uses the controller, so it stays on. Any other
                // error most likely means that the kernel does not know it.
                if !enable && e == Errno::EBUSY {
                    ret |= c.mask();
                }
            }
        }
    }
    Ok(ret)
}

#[cfg(test)]
#[path = "tests/cgroup_util.rs"]
mod tests;
