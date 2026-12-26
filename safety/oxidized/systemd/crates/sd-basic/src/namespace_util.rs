use crate::capability_util::{CAP_SYS_ADMIN, have_effective_cap};
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fd_util::fd_get_path;
use crate::fileio::{WriteStringFileFlags, write_string_file};
use crate::filesystems::NSFS_MAGIC;
use crate::log::LOG_DEBUG;
use crate::missing_syscall::{
    MOUNT_ATTR_IDMAP, MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC, MOUNT_ATTR_NOSUID, MOUNT_ATTR_RDONLY,
    MountAttr, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE, mount_setattr, open_tree,
};
use crate::mountpoint_util::mount_new_api_supported;
use crate::parse_util::safe_atou;
use crate::path_util::path_is_absolute;
use crate::pidfd_util::{PidfdNamespace, pidfd_get_namespace};
use crate::pidref::{
    KillOnDrop, PidRef, pidref_equal, pidref_is_set, pidref_set_pid, pidref_set_self, pidref_verify,
};
use crate::process_util::{
    ForkFlags, ForkResult, freeze, pidref_get_ppid_as_pidref, pidref_get_uid, pidref_safe_fork,
    pidref_safe_fork_full, procfs_file,
};
use crate::stat_util::{
    dir_fd_is_root, fd_inode_same, fd_is_fs_type, proc_mounted, stat_inode_same,
};
use crate::uid_range::{
    UidRangeUsernsMode, uid_map_search_root, uid_range_contains, uid_range_is_empty,
    uid_range_load_userns,
};
use crate::user_util::{
    UID_INVALID, gid_is_valid, maybe_setgroups, parse_uid, reset_uid_gid, uid_is_valid,
};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, open};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::stat::{Mode, fstat, stat};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NamespaceType {
    Cgroup,
    Ipc,
    Net,
    Mount,
    Pid,
    User,
    Uts,
    Time,
}

pub struct NamespaceInfo {
    pub kind: NamespaceType,
    pub proc_name: &'static str,
    pub proc_path: &'static str,
    pub clone_flag: i32,
    pub pidfd_namespace: PidfdNamespace,
    /// The inode number of the initial namespace, if that is constant.
    pub root_inode: Option<libc::ino_t>,
}

/// Indexed by [`NamespaceType`].
pub static NAMESPACE_INFO: [NamespaceInfo; 8] = {
    use NamespaceType as N;
    use PidfdNamespace as P;
    const fn info(
        kind: NamespaceType,
        proc_name: &'static str,
        proc_path: &'static str,
        clone_flag: i32,
        pidfd_namespace: PidfdNamespace,
        root_inode: Option<libc::ino_t>,
    ) -> NamespaceInfo {
        NamespaceInfo {
            kind,
            proc_name,
            proc_path,
            clone_flag,
            pidfd_namespace,
            root_inode,
        }
    }
    [
        info(
            N::Cgroup,
            "cgroup",
            "ns/cgroup",
            libc::CLONE_NEWCGROUP,
            P::Cgroup,
            Some(0xefff_fffb),
        ),
        info(
            N::Ipc,
            "ipc",
            "ns/ipc",
            libc::CLONE_NEWIPC,
            P::Ipc,
            Some(0xefff_ffff),
        ),
        info(N::Net, "net", "ns/net", libc::CLONE_NEWNET, P::Net, None),
        info(N::Mount, "mnt", "ns/mnt", libc::CLONE_NEWNS, P::Mnt, None),
        info(
            N::Pid,
            "pid",
            "ns/pid",
            libc::CLONE_NEWPID,
            P::Pid,
            Some(0xefff_fffc),
        ),
        info(
            N::User,
            "user",
            "ns/user",
            libc::CLONE_NEWUSER,
            P::User,
            Some(0xefff_fffd),
        ),
        info(
            N::Uts,
            "uts",
            "ns/uts",
            libc::CLONE_NEWUTS,
            P::Uts,
            Some(0xefff_fffe),
        ),
        info(
            N::Time,
            "time",
            "ns/time",
            libc::CLONE_NEWTIME,
            P::Time,
            Some(0xefff_fffa),
        ),
    ]
};

impl NamespaceType {
    pub fn info(self) -> &'static NamespaceInfo {
        &NAMESPACE_INFO[self as usize]
    }

    fn clone_flags(self) -> CloneFlags {
        CloneFlags::from_bits_retain(self.info().clone_flag)
    }
}

/// `None` unless exactly one of the flags for namespaces is set.
pub fn clone_flag_to_namespace_type(clone_flag: u64) -> Option<NamespaceType> {
    let mask = NAMESPACE_INFO
        .iter()
        .fold(0, |m, i| m | i.clone_flag as u64);
    NAMESPACE_INFO
        .iter()
        .find(|i| i.clone_flag as u64 == clone_flag & mask)
        .map(|i| i.kind)
}

/// PID 0 is us.
fn pid_namespace_path(pid: libc::pid_t, kind: NamespaceType) -> String {
    procfs_file(pid, kind.info().proc_path)
}

pub fn namespace_type_supported(kind: NamespaceType) -> bool {
    std::path::Path::new(&pid_namespace_path(0, kind)).exists()
}

/// Whether /proc/ was used, after which the reference has to be verified, is stored in
/// `need_verify`; without that this happens here.
fn pidref_namespace_open_by_type_internal(
    pidref: &PidRef,
    kind: NamespaceType,
    need_verify: Option<&mut bool>,
) -> Result<OwnedFd> {
    pidref.check_local()?;
    let info = kind.info();
    if let Some(fd) = pidref.pidfd() {
        match pidfd_get_namespace(fd, info.pidfd_namespace) {
            Err(e @ Errno::ENOPKG) => {
                return Err(log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Cannot open {} namespace for PID {} as the namespace type is not supported by the kernel",
                    info.proc_name,
                    pidref.pid
                ));
            }
            Err(e) if errno_is_not_supported(e) => {}
            r => return r,
        }
    }

    let verify_here = need_verify.is_none();
    if let Some(need_verify) = need_verify {
        *need_verify = true;
    }
    let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let nsfd = match open(
        pid_namespace_path(pidref.pid, kind).as_str(),
        flags,
        Mode::empty(),
    ) {
        Err(Errno::ENOENT) => match proc_mounted() {
            // Most likely some chroot environment.
            Ok(false) => {
                log_debug!(
                    "Cannot open {} namespace for PID {} as /proc is not mounted",
                    info.proc_name,
                    pidref.pid
                );
                return Err(Errno::ENOSYS);
            }
            Ok(true) => {
                log_debug!(
                    "Cannot open {} namespace for PID {} via /proc as the namespace type is not supported by the kernel",
                    info.proc_name,
                    pidref.pid
                );
                return Err(Errno::ENOPKG);
            }
            Err(_) => return Err(Errno::ENOENT),
        },
        r => r?,
    };
    if verify_here {
        pidref_verify(pidref)?;
    }
    Ok(nsfd)
}

/// `ENOPKG` if the kernel does not support the type of namespace.
pub fn pidref_namespace_open_by_type(pidref: &PidRef, kind: NamespaceType) -> Result<OwnedFd> {
    pidref_namespace_open_by_type_internal(pidref, kind, None)
}

/// Our own one.
pub fn namespace_open_by_type(kind: NamespaceType) -> Result<OwnedFd> {
    pidref_namespace_open_by_type(&pidref_set_self()?, kind)
}

bitflags::bitflags! {
    /// What [`pidref_namespace_open`] is to open.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct NamespaceSelection: u32 {
        const PIDNS = 1 << 0;
        const MNTNS = 1 << 1;
        const NETNS = 1 << 2;
        const USERNS = 1 << 3;
        const ROOT = 1 << 4;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct NamespaceEnterFlags: u32 {
        /// Keep our UID and GID if root is not mapped in the user namespace, instead of failing.
        /// Without any mapping it is `ENODATA` anyway, since root might still get mapped.
        const KEEP_UID_GID_IF_ROOT_UNMAPPED = 1 << 0;
    }
}

/// The namespaces of a process, and its root directory.
#[derive(Debug, Default)]
pub struct Namespaces {
    pub pidns: Option<OwnedFd>,
    pub mntns: Option<OwnedFd>,
    pub netns: Option<OwnedFd>,
    /// Also `None` if the kernel does not support user namespaces.
    pub userns: Option<OwnedFd>,
    pub root: Option<OwnedFd>,
}

impl Namespaces {
    pub fn borrow(&self) -> NamespaceFds<'_> {
        fn fd(fd: &Option<OwnedFd>) -> Option<BorrowedFd<'_>> {
            fd.as_ref().map(|fd| fd.as_fd())
        }
        NamespaceFds {
            pidns: fd(&self.pidns),
            mntns: fd(&self.mntns),
            netns: fd(&self.netns),
            userns: fd(&self.userns),
            root: fd(&self.root),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NamespaceFds<'a> {
    pub pidns: Option<BorrowedFd<'a>>,
    pub mntns: Option<BorrowedFd<'a>>,
    pub netns: Option<BorrowedFd<'a>>,
    pub userns: Option<BorrowedFd<'a>>,
    pub root: Option<BorrowedFd<'a>>,
}

impl<'a> NamespaceFds<'a> {
    fn namespaces(&mut self) -> [(&mut Option<BorrowedFd<'a>>, NamespaceType); 4] {
        [
            (&mut self.pidns, NamespaceType::Pid),
            (&mut self.mntns, NamespaceType::Mount),
            (&mut self.netns, NamespaceType::Net),
            (&mut self.userns, NamespaceType::User),
        ]
    }
}

pub fn pidref_namespace_open(pidref: &PidRef, which: NamespaceSelection) -> Result<Namespaces> {
    use NamespaceSelection as S;
    use NamespaceType as N;

    pidref.check_local()?;
    let mut need_verify = false;
    let mut open_one = |selected, kind| -> Result<Option<OwnedFd>> {
        if !which.contains(selected) {
            return Ok(None);
        }
        pidref_namespace_open_by_type_internal(pidref, kind, Some(&mut need_verify)).map(Some)
    };
    let mut ns = Namespaces {
        pidns: open_one(S::PIDNS, N::Pid)?,
        mntns: open_one(S::MNTNS, N::Mount)?,
        netns: open_one(S::NETNS, N::Net)?,
        userns: match open_one(S::USERNS, N::User) {
            Err(Errno::ENOPKG) => None,
            r => r?,
        },
        root: None,
    };
    if which.contains(S::ROOT) {
        let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        ns.root = Some(
            match open(
                procfs_file(pidref.pid, "root").as_str(),
                flags,
                Mode::empty(),
            ) {
                Err(Errno::ENOENT) if proc_mounted() == Ok(false) => return Err(Errno::ENOSYS),
                r => r?,
            },
        );
        need_verify = true;
    }
    if need_verify {
        pidref_verify(pidref)?;
    }
    Ok(ns)
}

pub fn namespace_open(pid: libc::pid_t, which: NamespaceSelection) -> Result<Namespaces> {
    pidref_namespace_open(&pidref_set_pid(pid)?, which)
}

fn setns_type(fd: BorrowedFd, kind: NamespaceType) -> Result {
    setns(fd, kind.clone_flags())
}

/// Joins the namespaces we are not in already. In a user namespace we become root, and fail if that
/// is not possible.
pub fn namespace_enter_full(mut ns: NamespaceFds, flags: NamespaceEnterFlags) -> Result {
    // For a namespace that is not ours to begin with, joining it again is EPERM. Joining our own
    // user namespace is refused, as it would give us privileges.
    for (fd, kind) in ns.namespaces() {
        if let Some(f) = *fd
            && is_our_namespace(f, kind)?
        {
            *fd = None;
        }
    }

    // Before joining anything, as /proc/ might not be available afterwards.
    let mut keep_uid_gid = false;
    if let Some(userns) = ns.userns
        && flags.contains(NamespaceEnterFlags::KEEP_UID_GID_IF_ROOT_UNMAPPED)
    {
        keep_uid_gid = !userns_has_root_mapping(userns)?;
    }

    let have_cap_sys_admin = have_effective_cap(CAP_SYS_ADMIN)?;
    if !have_cap_sys_admin {
        // The user namespace first, then we may have the privileges to join the others, if they
        // are owned by it.
        if let Some(userns) = ns.userns {
            setns_type(userns, NamespaceType::User)?;
        } else if ns.pidns.is_some()
            || ns.mntns.is_some()
            || ns.netns.is_some()
            || ns.root.is_some()
        {
            log_debug!("Need CAP_SYS_ADMIN or a child user namespace to enter namespaces.");
            return Err(Errno::EPERM);
        }
    }
    for (fd, kind) in ns.namespaces() {
        if let Some(fd) = *fd
            && (kind != NamespaceType::User || have_cap_sys_admin)
        {
            setns_type(fd, kind)?;
        }
    }
    if let Some(root) = ns.root {
        nix::unistd::fchdir(root)?;
        nix::unistd::chroot(".")?;
    }
    if ns.userns.is_none() {
        return Ok(());
    }

    // Not possible if /proc/self/setgroups or some policy forbids it.
    if let Err(e) = maybe_setgroups(&[]) {
        log_debug_errno!(e, "Unable to drop supplementary groups, ignoring");
    }
    if keep_uid_gid {
        return Ok(());
    }
    // Joining preserves the identity, with which we must not go on in the namespace.
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::setresgid(0, 0, 0) })
        .map_err(|e| log_debug_errno!(e, "Failed to become root group in user namespace"))?;
    // SAFETY: as above.
    Errno::result(unsafe { libc::setresuid(0, 0, 0) })
        .map_err(|e| log_debug_errno!(e, "Failed to become root in user namespace"))?;
    Ok(())
}

pub fn namespace_enter(ns: NamespaceFds) -> Result {
    namespace_enter_full(ns, NamespaceEnterFlags::empty())
}

/// `ENOTTY` if it is a namespace, but of an unknown type.
pub fn fd_is_namespace(fd: BorrowedFd, kind: Option<NamespaceType>) -> Result<bool> {
    if !fd_is_fs_type(fd, NSFS_MAGIC)? {
        return Ok(false);
    }
    let Some(kind) = kind else { return Ok(true) };
    // SAFETY: takes no argument.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), libc::NS_GET_NSTYPE) }) {
        Ok(flag) => Ok(clone_flag_to_namespace_type(flag as u64).ok_or(Errno::EBADF)? == kind),
        Err(Errno::ENOTTY) => {
            // Before Linux 6.3 there was no 32 bit version of the ioctl. The name of the link says
            // it, too, e.g. "mnt:[4026531841]", but not for bind mounts, where it is a path.
            let path = fd_get_path(fd)?;
            if path_is_absolute(&path) {
                return Err(Errno::ENOTTY);
            }
            Ok(path
                .strip_prefix(kind.info().proc_name)
                .is_some_and(|p| p.starts_with(":[")))
        }
        Err(e) => Err(e),
    }
}

/// `EUCLEAN` if it is not a namespace of that type.
pub fn is_our_namespace(fd: BorrowedFd, kind: NamespaceType) -> Result<bool> {
    let type_verified = match fd_is_namespace(fd, Some(kind)) {
        Ok(true) => true,
        Ok(false) => return Err(Errno::EUCLEAN),
        // The inode may still tell us.
        Err(Errno::ENOTTY) => false,
        Err(e) => return Err(e),
    };
    let same = fd_inode_same(fd, namespace_open_by_type(kind)?.as_fd())?;
    if !same && !type_verified {
        return Err(Errno::ENOTTY);
    }
    Ok(same)
}

/// Whether we are in all of them.
pub fn are_our_namespaces(mut ns: NamespaceFds) -> Result<bool> {
    for (fd, kind) in ns.namespaces() {
        if let Some(fd) = *fd
            && !is_our_namespace(fd, kind)?
        {
            return Ok(false);
        }
    }
    ns.root.map_or(Ok(true), dir_fd_is_root)
}

/// If /proc/ns/ lacks a type, that is off in the kernel, and we are in the initial namespace.
fn missing_namespace_is_init() -> Result<bool> {
    match proc_mounted() {
        Ok(true) => Ok(true),
        Ok(false) => Err(Errno::ENOSYS),
        Err(_) => Err(Errno::ENOENT),
    }
}

/// Of the socket, or our own one. Only works with privileges.
pub fn network_namespace_is_init(socket_fd: Option<BorrowedFd>) -> Result<bool> {
    const SIOCGSKNS: libc::Ioctl = 0x894c;
    let a = match stat(pid_namespace_path(1, NamespaceType::Net).as_str()) {
        Err(Errno::ENOENT) => return missing_namespace_is_init(),
        r => r?,
    };
    let b = match socket_fd {
        Some(fd) => {
            // SAFETY: the ioctl takes no argument.
            let netns = Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), SIOCGSKNS) })?;
            // SAFETY: the kernel just returned it, nobody else owns it.
            fstat(unsafe { OwnedFd::from_raw_fd(netns) })?
        }
        None => stat(pid_namespace_path(0, NamespaceType::Net).as_str())?,
    };
    Ok(stat_inode_same(&a, &b))
}

/// Whether we are in the initial namespace. `EBADR` for mount namespaces, for which there is no
/// answer.
pub fn namespace_is_init(kind: NamespaceType) -> Result<bool> {
    if kind == NamespaceType::Net {
        return network_namespace_is_init(None);
    }
    let root_inode = kind.info().root_inode.ok_or(Errno::EBADR)?;
    match stat(pid_namespace_path(0, kind).as_str()) {
        Err(Errno::ENOENT) => missing_namespace_is_init(),
        r => Ok(r?.st_ino == root_inode),
    }
}

/// `None` stands for ourselves.
pub fn pidref_in_same_namespace(
    pid1: Option<&PidRef>,
    pid2: Option<&PidRef>,
    kind: NamespaceType,
) -> Result<bool> {
    match (pid1, pid2) {
        (None, None) => return Ok(true),
        (Some(a), Some(b)) if pidref_equal(a, b) => return Ok(true),
        _ => {}
    }
    let open = |pid: Option<&PidRef>| match pid {
        None => namespace_open_by_type(kind),
        Some(pid) => pidref_namespace_open_by_type(pid, kind),
    };
    fd_inode_same(open(pid1)?.as_fd(), open(pid2)?.as_fd())
}

/// PID 0 is us.
pub fn in_same_namespace(
    pid1: libc::pid_t,
    pid2: libc::pid_t,
    kind: NamespaceType,
) -> Result<bool> {
    let refs = [pid1, pid2].map(|pid| (pid != 0).then(|| PidRef::from_pid(pid)));
    pidref_in_same_namespace(refs[0].as_ref(), refs[1].as_ref(), kind)
}

/// The topmost ancestor in the same namespace.
pub fn namespace_get_leader(pidref: &PidRef, kind: NamespaceType) -> Result<PidRef> {
    let mut current = PidRef::NULL;
    loop {
        let c = if pidref_is_set(&current) {
            &current
        } else {
            pidref
        };
        let parent = pidref_get_ppid_as_pidref(c)?;
        if !pidref_in_same_namespace(Some(c), Some(&parent), kind)? {
            return Ok(if pidref_is_set(&current) {
                current
            } else {
                pidref.clone()
            });
        }
        current = parent;
    }
}

fn set_propagation(flag: MsFlags) -> Result {
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        flag | MsFlags::MS_REC,
        None::<&str>,
    )
}

/// Nothing propagates to the host afterwards, but there is a new peer group.
pub fn detach_mount_namespace() -> Result {
    unshare(CloneFlags::CLONE_NEWNS)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire mount namespace"))?;
    set_propagation(MsFlags::MS_SLAVE).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to set mount propagation to MS_SLAVE for all mounts"
        )
    })?;
    set_propagation(MsFlags::MS_SHARED).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to set mount propagation back to MS_SHARED for all mounts"
        )
    })
}

/// Without privileges, goes through a new user namespace, in which our files belong to the UID and
/// GID given, and everything else to nobody.
pub fn detach_mount_namespace_harder(target_uid: libc::uid_t, target_gid: libc::gid_t) -> Result {
    if !uid_is_valid(target_uid) || !gid_is_valid(target_gid) {
        return Err(Errno::EINVAL);
    }
    match detach_mount_namespace() {
        Err(Errno::EPERM) => {}
        r => return r,
    }
    let (from_uid, from_gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    unshare(CloneFlags::CLONE_NEWUSER)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire user namespace"))?;
    let write = |file: &str, what, contents: String| {
        write_string_file(
            &format!("/proc/self/{file}"),
            &contents,
            WriteStringFileFlags::empty(),
        )
        .map_err(|e| log_debug_errno!(e, "Failed to write {what}"))
    };
    write("uid_map", "uid map", format!("{target_uid} {from_uid} 1\n"))?;
    write("setgroups", "setgroups file", "deny".into())?;
    write("gid_map", "gid map", format!("{target_gid} {from_gid} 1\n"))?;
    detach_mount_namespace()
}

pub fn detach_mount_namespace_userns(userns_fd: BorrowedFd) -> Result {
    setns_type(userns_fd, NamespaceType::User)
        .map_err(|e| log_debug_errno!(e, "Failed to join user namespace"))?;
    reset_uid_gid().map_err(|e| log_debug_errno!(e, "Failed to become root in user namespace"))?;
    detach_mount_namespace()
}

/// Whether the range has at least one UID and ends within the valid ones.
pub fn userns_shift_range_valid(shift: libc::uid_t, range: libc::uid_t) -> bool {
    range > 0 && shift <= libc::uid_t::MAX - range
}

/// Parses `shift[:range]`, where the range is 65536 by default.
pub fn parse_userns_uid_range(s: &str) -> Result<(libc::uid_t, libc::uid_t)> {
    let mut uid_range = 65536;
    let mut shift = s;
    if let Some((a, range)) = s.split_once(':') {
        shift = a;
        uid_range = safe_atou(range)
            .map_err(|e| log_error_errno!(e, "Failed to parse UID range \"{range}\""))?;
    }
    let uid_shift =
        parse_uid(shift).map_err(|e| log_error_errno!(e, "Failed to parse UID \"{s}\""))?;
    if !userns_shift_range_valid(uid_shift, uid_range) {
        log_error!("UID range cannot be empty or go beyond {UID_INVALID}.");
        return Err(Errno::EINVAL);
    }
    Ok((uid_shift, uid_range))
}

const HOLDER_FLAGS: ForkFlags = ForkFlags::CLOSE_ALL_FDS
    .union(ForkFlags::DEATHSIG_SIGKILL)
    .union(ForkFlags::FREEZE);

/// A process that does nothing but keep new namespaces alive.
fn fork_holder(name: &str, flags: ForkFlags) -> Result<KillOnDrop> {
    match pidref_safe_fork(name, HOLDER_FLAGS | flags)? {
        ForkResult::Parent(pidref) => Ok(KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        }),
        ForkResult::Child(_) => freeze(),
    }
}

/// A new user namespace without any mapping.
pub fn userns_acquire_empty() -> Result<OwnedFd> {
    let pid = fork_holder("(sd-mkuserns)", ForkFlags::NEW_USERNS)?;
    pidref_namespace_open_by_type(&pid.pidref, NamespaceType::User)
}

/// A new user namespace that is not bound to a process.
pub fn userns_acquire(uid_map: &str, gid_map: &str, setgroups_deny: bool) -> Result<OwnedFd> {
    let pid = fork_holder("(sd-mkuserns)", ForkFlags::NEW_USERNS)?;
    let write = |file, what, contents| {
        write_string_file(
            &procfs_file(pid.pidref.pid, file),
            contents,
            WriteStringFileFlags::DISABLE_BUFFER,
        )
        .map_err(|e| log_debug_errno!(e, "Failed to write {what}"))
    };
    write("uid_map", "UID map", uid_map)?;
    if setgroups_deny {
        write("setgroups", "setgroups file", "deny")?;
    }
    write("gid_map", "GID map", gid_map)?;
    pidref_namespace_open_by_type(&pid.pidref, NamespaceType::User)
}

/// A new user namespace in which we are root and everybody else is not mapped. Needs no privileges.
pub fn userns_acquire_self_root() -> Result<OwnedFd> {
    let uid_map = format!("0 {} 1", nix::unistd::getuid());
    let gid_map = format!("0 {} 1", nix::unistd::getgid());
    userns_acquire(&uid_map, &gid_map, true)
}

/// Returns a process in the user namespace, through which its mappings can be read.
pub fn userns_enter_and_pin(userns_fd: BorrowedFd) -> Result<KillOnDrop> {
    let (receiver, sender) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
    let flags = ForkFlags::CLOSE_ALL_FDS | ForkFlags::REOPEN_LOG | ForkFlags::DEATHSIG_SIGKILL;
    let mut except = [sender.as_raw_fd(), userns_fd.as_raw_fd()];
    let pidref = match pidref_safe_fork_full("(sd-pinuserns)", None, &mut except, flags)? {
        ForkResult::Child(_) => {
            let r = setns_type(userns_fd, NamespaceType::User)
                .map_err(|e| log_debug_errno!(e, "Failed to join userns"))
                .and_then(|()| {
                    nix::unistd::write(&sender, b"x")
                        .map_err(|e| log_debug_errno!(e, "Failed to write to pipe"))
                });
            if r.is_err() {
                // SAFETY: a forked child must not run the exit handlers of its parent.
                unsafe { libc::_exit(libc::EXIT_FAILURE) }
            }
            freeze()
        }
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
    };
    drop(sender);
    match nix::unistd::read(&receiver, &mut [0])? {
        0 => Err(Errno::EPROTO),
        _ => Ok(pidref),
    }
}

pub fn userns_supported() -> bool {
    std::path::Path::new("/proc/self/uid_map").exists()
}

/// The UID and GID outside that root of the user namespace has, `EUCLEAN` if they are different.
pub fn userns_get_base_uid(userns_fd: BorrowedFd) -> Result<libc::uid_t> {
    let (uid, gid) = userns_get_base_uid_gid(userns_fd)?;
    if uid == gid {
        Ok(uid)
    } else {
        Err(Errno::EUCLEAN)
    }
}

pub fn userns_get_base_uid_gid(userns_fd: BorrowedFd) -> Result<(libc::uid_t, libc::gid_t)> {
    let pin = userns_enter_and_pin(userns_fd)?;
    let pid = pin.pidref.pid;
    Ok((
        uid_map_search_root(pid, UidRangeUsernsMode::UidOutside)?,
        uid_map_search_root(pid, UidRangeUsernsMode::GidOutside)?,
    ))
}

/// Whether root exists there, as user and as group. `ENODATA` as long as there are no mappings, which
/// can be written only once, so that root might still get mapped.
pub fn userns_has_root_mapping(userns_fd: BorrowedFd) -> Result<bool> {
    let pin = userns_enter_and_pin(userns_fd)?;
    let load = |file, mode| uid_range_load_userns(Some(&procfs_file(pin.pidref.pid, file)), mode);
    let uid_range = load("uid_map", UidRangeUsernsMode::UidInside)?;
    let gid_range = load("gid_map", UidRangeUsernsMode::GidInside)?;
    if uid_range_is_empty(&uid_range) || uid_range_is_empty(&gid_range) {
        log_debug!("User namespace has no UID/GID mapping yet.");
        return Err(Errno::ENODATA);
    }
    Ok(uid_range_contains(&uid_range, 0) && uid_range_contains(&gid_range, 0))
}

/// Whether the process belongs to the user, or is in a user namespace that does.
pub fn process_is_owned_by_uid(pidref: &PidRef, uid: libc::uid_t) -> Result<bool> {
    let pid = pidref.pid;
    let process_uid = pidref_get_uid(pidref)
        .map_err(|e| log_debug_errno!(e, "Failed to get UID of process {pid}"))?;
    if process_uid == uid {
        return Ok(true);
    }
    log_debug!(
        "Process {pid} has UID {process_uid}, which doesn't match expected UID {uid}, checking user namespace ownership."
    );

    let mut userns_fd = match pidref_namespace_open_by_type(pidref, NamespaceType::User) {
        Err(Errno::ENOPKG) => return Ok(false),
        r => {
            r.map_err(|e| log_debug_errno!(e, "Failed to open user namespace of process {pid}"))?
        }
    };
    let mut iteration = 0;
    loop {
        // In our own user namespace only the UIDs themselves count.
        let ours = is_our_namespace(userns_fd.as_fd(), NamespaceType::User).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to check if user namespace of process {pid} is our own (iteration {iteration})"
            )
        })?;
        if ours {
            log_debug!(
                "User namespace of process {pid} is our own namespace (iteration {iteration}), not owned by expected UID."
            );
            return Ok(false);
        }
        let mut ns_uid: libc::uid_t = 0;
        // SAFETY: the ioctl stores one UID.
        Errno::result(unsafe {
            libc::ioctl(
                userns_fd.as_raw_fd(),
                libc::NS_GET_OWNER_UID,
                &raw mut ns_uid,
            )
        })
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to get owner UID of user namespace of process {pid} (iteration {iteration})"
            )
        })?;
        if ns_uid == uid {
            log_debug!(
                "User namespace of process {pid} is owned by UID {uid} (iteration {iteration}), ownership check passed."
            );
            return Ok(true);
        }
        log_debug!(
            "User namespace of process {pid} is owned by UID {ns_uid}, expected UID {uid} (iteration {iteration}), going up the tree."
        );
        if iteration > 16 {
            log_debug!(
                "Giving up while tracing parents of user namespaces after {iteration} steps."
            );
            return Err(Errno::ELOOP);
        }

        // SAFETY: returns a new descriptor.
        match Errno::result(unsafe { libc::ioctl(userns_fd.as_raw_fd(), libc::NS_GET_USERNS) }) {
            // SAFETY: as above.
            Ok(fd) => userns_fd = unsafe { OwnedFd::from_raw_fd(fd) },
            // The parent is above our own.
            Err(Errno::EPERM) => {
                log_debug!(
                    "NS_GET_USERNS ioctl returned EPERM for process {pid} (iteration {iteration}), left our own userns."
                );
                return Ok(false);
            }
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "NS_GET_USERNS ioctl failed for process {pid} (iteration {iteration})"
                ));
            }
        }
        iteration += 1;
    }
}

/// Opens a namespace by the ID that is unique until the next boot, with `O_PATH`. `ESTALE` if it is
/// gone. The kernel says the same if we may not know, so that case is checked first: `EPERM`.
/// Needs Linux 6.13.
pub fn namespace_open_by_id(ns_id: u64) -> Result<OwnedFd> {
    const FD_NSFS_ROOT: libc::c_int = -10003;
    const FILEID_NSFS: u32 = 0xf1;
    if ns_id == 0 {
        return Err(Errno::EINVAL);
    }
    if !namespace_is_init(NamespaceType::User)?
        || !namespace_is_init(NamespaceType::Pid)?
        || !have_effective_cap(CAP_SYS_ADMIN)?
    {
        return Err(Errno::EPERM);
    }
    // struct file_handle with a struct nsfs_file_handle: ns_id, and ns_type and ns_inum, which are
    // zero, so that the lookup only is about the ID.
    let id = ns_id.to_ne_bytes();
    let half = |i| u32::from_ne_bytes([id[i], id[i + 1], id[i + 2], id[i + 3]]);
    let mut handle = [16, FILEID_NSFS, half(0), half(4), 0, 0];
    // SAFETY: the handle is as large as it says.
    let r = unsafe {
        libc::syscall(
            libc::SYS_open_by_handle_at,
            FD_NSFS_ROOT,
            handle.as_mut_ptr(),
            libc::O_PATH | libc::O_CLOEXEC,
        )
    };
    let fd = Errno::result(r)? as i32;
    // SAFETY: the kernel just returned it, nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn is_idmapping_supported(path: &str) -> Result<bool> {
    if !mount_new_api_supported() {
        return Ok(false);
    }
    let unsupported = |e| errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EINVAL;

    let userns_fd = match userns_acquire_self_root() {
        Err(e) if unsupported(e) => return Ok(false),
        Err(e @ Errno::ENOSPC) => {
            log_debug_errno!(
                e,
                "Failed to acquire new user namespace, user.max_user_namespaces seems to be exhausted or maybe even zero, assuming ID-mapping is not supported"
            );
            return Ok(false);
        }
        r => r.map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to acquire new user namespace for checking if '{path}' supports ID-mapping"
            )
        })?,
    };
    let dir_fd = match open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    ) {
        Err(e) if errno_is_not_supported(e) => return Ok(false),
        r => r.map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to open '{path}', cannot determine if ID-mapping is supported"
            )
        })?,
    };
    let empty_path = libc::AT_EMPTY_PATH as u32;
    let mount_fd = match open_tree(
        dir_fd.as_fd(),
        "",
        empty_path | OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC,
    ) {
        Err(e) if unsupported(e) => return Ok(false),
        r => r.map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to open mount tree '{path}', cannot determine if ID-mapping is supported"
            )
        })?,
    };
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP
            | MOUNT_ATTR_NOSUID
            | MOUNT_ATTR_NOEXEC
            | MOUNT_ATTR_RDONLY
            | MOUNT_ATTR_NODEV,
        userns_fd: userns_fd.as_raw_fd() as u64,
        ..Default::default()
    };
    match mount_setattr(mount_fd.as_fd(), "", empty_path, &attr) {
        Err(e) if unsupported(e) => Ok(false),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to set mount attribute to '{path}', cannot determine if ID-mapping is supported"
        )),
        Ok(()) => Ok(true),
    }
}

/// A new network namespace that is not bound to a process.
pub fn netns_acquire() -> Result<OwnedFd> {
    let pid = fork_holder("(sd-mknetns)", ForkFlags::NEW_NETNS)
        .map_err(|e| log_debug_errno!(e, "Failed to fork process into new netns"))?;
    pidref_namespace_open_by_type(&pid.pidref, NamespaceType::Net)
}

#[cfg(test)]
#[path = "tests/namespace_util.rs"]
mod tests;
