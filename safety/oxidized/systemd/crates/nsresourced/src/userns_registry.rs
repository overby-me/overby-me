//! `src/nsresourced/userns-registry.c`: a file in /run/systemd/nsresource/registry for each user namespace, with names to
//! find it by inode, name, UID, GID and owner, and files for the ranges that were delegated to it.

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlinkat};
use sd_basic::cgroup_util::cg_cgroupid_open;
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::errno::{
    errno_is_device_absent, errno_is_ioctl_not_supported, errno_is_not_supported,
    errno_is_privilege,
};
use sd_basic::fd_util::fd_get_path;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file_at};
use sd_basic::filesystems::CGROUP2_SUPER_MAGIC;
use sd_basic::fs_util::{XOpenFlags, linkat_replace, xopenat_lock_full};
use sd_basic::lock_util::LockType;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::namespace_util::namespace_open_by_id;
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all_at};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_child};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::stat_util::fd_is_fs_type;
use sd_basic::uid_classification::{gid_is_transient, uid_is_transient};
use sd_basic::user_util::{
    GID_INVALID, UID_INVALID, ValidUserFlags, gid_is_valid, uid_is_valid, valid_user_group_name,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_full_errno, log_full_errno_field,
    log_warning_errno,
};
use sd_netlink::netlink_types_rtnl::{IFLA_IFNAME, RTM_DELLINK};
use sd_netlink::{Message, Netlink};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, Builder, DispatchFlags, FormatFlags, Kind, MANDATORY, ParseFlags, Value, VariantType,
    dispatch_string, dispatch_strv, dispatch_tristate, dispatch_uid_gid, dispatch_uint32,
    dispatch_uint64, json_log,
};

use crate::userns_restrict::UsernsRestrictBpf;

pub const USER_NAMESPACE_CGROUPS_DELEGATE_MAX: usize = 16;
pub const USER_NAMESPACE_NETIFS_DELEGATE_MAX: usize = 16;
pub const USER_NAMESPACE_DELEGATIONS_MAX: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegatedUserNamespaceInfo {
    pub userns_inode: u64,
    pub start_uid: libc::uid_t,
    pub start_gid: libc::gid_t,
    pub size: u32,
    /// The previous owners, the last one of which gets the range back when the user namespace is gone.
    pub ancestor_userns: Vec<u64>,
}

impl Default for DelegatedUserNamespaceInfo {
    fn default() -> Self {
        Self {
            userns_inode: 0,
            start_uid: UID_INVALID,
            start_gid: GID_INVALID,
            size: 0,
            ancestor_userns: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserNamespaceInfo {
    pub owner: libc::uid_t,
    pub name: Option<String>,
    pub userns_inode: u64,
    /// From `NS_GET_ID`, never used again until the next boot. 0 if the kernel does not have it.
    pub userns_id: u64,
    pub size: u32,
    pub start_uid: libc::uid_t,
    pub target_uid: libc::uid_t,
    pub start_gid: libc::gid_t,
    pub target_gid: libc::gid_t,
    /// `None` in entries from before we recorded this, and it stays that way when they are updated.
    pub setgroups_deny: Option<bool>,
    pub cgroups: Vec<u64>,
    pub netifs: Vec<String>,
    pub delegates: Vec<DelegatedUserNamespaceInfo>,
}

impl Default for UserNamespaceInfo {
    fn default() -> Self {
        Self {
            owner: UID_INVALID,
            name: None,
            userns_inode: 0,
            userns_id: 0,
            size: 0,
            start_uid: UID_INVALID,
            target_uid: UID_INVALID,
            start_gid: GID_INVALID,
            target_gid: GID_INVALID,
            setgroups_deny: None,
            cgroups: Vec::new(),
            netifs: Vec::new(),
            delegates: Vec::new(),
        }
    }
}

pub fn userns_registry_open_fd() -> Result<OwnedFd> {
    chase_and_open(
        "/run/systemd/nsresource/registry",
        None,
        ChaseFlags::MKDIR_0755,
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_CREAT,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open registry dir"))
}

/// Holds the lock as long as the descriptor is open.
pub fn userns_registry_lock(dir_fd: BorrowedFd<'_>) -> Result<OwnedFd> {
    xopenat_lock_full(
        dir_fd,
        "lock",
        OFlag::O_CREAT | OFlag::O_RDWR | OFlag::O_CLOEXEC,
        XOpenFlags::empty(),
        0o600,
        LockType::Bsd,
        libc::LOCK_EX,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open nsresource registry lock file"))
}

fn elements<'a>(name: &str, v: &'a Value, flags: DispatchFlags) -> Result<&'a [Value]> {
    match v.kind() {
        Kind::Null => Ok(&[]),
        Kind::Array(a) => Ok(a),
        _ => {
            json_log!(v, flags, "JSON field '{name}' is not an array.");
            Err(Errno::EINVAL)
        }
    }
}

fn refuse<T>(v: &Value, flags: DispatchFlags, e: Errno, message: &str) -> Result<T> {
    json_log!(v, flags, "{message}");
    Err(e)
}

fn dispatch_cgroups_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    cgroups: &mut Vec<u64>,
) -> Result {
    let mut found = Vec::new();
    for e in elements(name, v, flags)? {
        let Some(cg) = json::unsigned(e) else {
            return refuse(
                e,
                flags,
                Errno::EINVAL,
                "JSON array element is not a number.",
            );
        };
        if !found.contains(&cg) {
            found.push(cg);
        }
    }
    *cgroups = found;
    Ok(())
}

fn dispatch_delegates_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    delegates: &mut Vec<DelegatedUserNamespaceInfo>,
) -> Result {
    let elements = elements(name, v, flags)?;
    if elements.len() > USER_NAMESPACE_DELEGATIONS_MAX {
        return refuse(v, flags, Errno::E2BIG, "Too many delegations.");
    }
    let mut found = Vec::with_capacity(elements.len());
    for e in elements {
        let mut d = DelegatedUserNamespaceInfo::default();
        json::dispatch(
            e,
            dispatch_table! { DelegatedUserNamespaceInfo;
                "userns",   VariantType::Unsigned, dispatch_uint64,  userns_inode, 0;
                "start",    VariantType::Unsigned, dispatch_uid_gid, start_uid,    MANDATORY;
                "startGid", VariantType::Unsigned, dispatch_uid_gid, start_gid,    MANDATORY;
                "size",     VariantType::Unsigned, dispatch_uint32,  size,         MANDATORY;
            },
            flags,
            &mut d,
        )?;
        if !uid_is_valid(d.start_uid) || !gid_is_valid(d.start_gid) {
            return refuse(e, flags, Errno::EINVAL, "Invalid delegate UID/GID.");
        }
        if d.size == 0 {
            return refuse(e, flags, Errno::EINVAL, "Invalid delegate size.");
        }
        found.push(d);
    }
    *delegates = found;
    Ok(())
}

fn dispatch_ancestor_userns_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    ancestors: &mut Vec<u64>,
) -> Result {
    let mut found = Vec::new();
    for e in elements(name, v, flags)? {
        match json::unsigned(e) {
            None => {
                return refuse(
                    e,
                    flags,
                    Errno::EINVAL,
                    "JSON array element is not an unsigned integer.",
                );
            }
            Some(0) => return refuse(e, flags, Errno::EINVAL, "Invalid ancestor userns inode 0."),
            Some(v) => found.push(v),
        }
    }
    *ancestors = found;
    Ok(())
}

fn parse_file_at(dir_fd: BorrowedFd<'_>, name: &str) -> Result<Value> {
    let fd = openat(
        dir_fd,
        name,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    Ok(json::parse_file(
        &mut File::from(fd),
        Some(name),
        ParseFlags::empty(),
    )?)
}

fn userns_registry_load(dir_fd: BorrowedFd<'_>, name: &str) -> Result<UserNamespaceInfo> {
    let v = parse_file_at(dir_fd, name)?;
    let mut info = UserNamespaceInfo::default();
    json::dispatch(
        &v,
        dispatch_table! { UserNamespaceInfo;
            "owner",         VariantType::Unsigned, dispatch_uid_gid,         owner,          MANDATORY;
            "name",          VariantType::String,   dispatch_string,          name,           MANDATORY;
            "userns",        VariantType::Unsigned, dispatch_uint64,          userns_inode,   MANDATORY;
            "usernsId",      VariantType::Unsigned, dispatch_uint64,          userns_id,      0;
            "size",          VariantType::Unsigned, dispatch_uint32,          size,           0;
            "start",         VariantType::Unsigned, dispatch_uid_gid,         start_uid,      0;
            "target",        VariantType::Unsigned, dispatch_uid_gid,         target_uid,     0;
            "startGid",      VariantType::Unsigned, dispatch_uid_gid,         start_gid,      0;
            "targetGid",     VariantType::Unsigned, dispatch_uid_gid,         target_gid,     0;
            "setgroupsDeny", VariantType::Boolean,  dispatch_tristate,        setgroups_deny, 0;
            "cgroups",       VariantType::Array,    dispatch_cgroups_array,   cgroups,        0;
            "netifs",        VariantType::Array,    dispatch_strv,            netifs,         0;
            "delegates",     VariantType::Array,    dispatch_delegates_array, delegates,      0;
        },
        DispatchFlags::empty(),
        &mut info,
    )?;

    if info.userns_inode == 0 {
        return Err(Errno::EBADMSG);
    }
    if info.size == 0 {
        if uid_is_valid(info.start_uid)
            || uid_is_valid(info.target_uid)
            || gid_is_valid(info.start_gid)
            || gid_is_valid(info.target_gid)
        {
            return Err(Errno::EBADMSG);
        }
        return Ok(info);
    }
    if !uid_is_valid(info.start_uid) || !uid_is_valid(info.target_uid) {
        return Err(Errno::EBADMSG);
    }
    // Older versions did not store UIDs and GIDs separately.
    if !gid_is_valid(info.start_gid) {
        info.start_gid = info.start_uid;
    }
    if !gid_is_valid(info.target_gid) {
        info.target_gid = info.target_uid;
    }
    if [
        info.start_uid,
        info.target_uid,
        info.start_gid,
        info.target_gid,
    ]
    .iter()
    .any(|start| info.size > u32::MAX - start)
    {
        return Err(Errno::EBADMSG);
    }
    Ok(info)
}

fn exists(dir_fd: BorrowedFd<'_>, name: &str) -> Result<bool> {
    match faccessat(
        dir_fd,
        name,
        AccessFlags::F_OK,
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

fn id_exists(dir_fd: BorrowedFd<'_>, prefix: char, start: u32, suffix: &str) -> Result<bool> {
    if start == u32::MAX {
        return Err(Errno::ENOENT);
    }
    if start == 0 {
        return Ok(true);
    }
    exists(dir_fd, &format!("{prefix}{start}.{suffix}"))
}

pub fn userns_registry_uid_exists(dir_fd: BorrowedFd<'_>, start: libc::uid_t) -> Result<bool> {
    id_exists(dir_fd, 'u', start, "userns")
}

pub fn userns_registry_gid_exists(dir_fd: BorrowedFd<'_>, start: libc::gid_t) -> Result<bool> {
    id_exists(dir_fd, 'g', start, "userns")
}

pub fn userns_registry_delegation_uid_exists(
    dir_fd: BorrowedFd<'_>,
    start: libc::uid_t,
) -> Result<bool> {
    id_exists(dir_fd, 'u', start, "delegate")
}

pub fn userns_registry_delegation_gid_exists(
    dir_fd: BorrowedFd<'_>,
    start: libc::gid_t,
) -> Result<bool> {
    id_exists(dir_fd, 'g', start, "delegate")
}

pub fn userns_registry_name_exists(dir_fd: BorrowedFd<'_>, name: &str) -> Result<bool> {
    if !userns_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    exists(dir_fd, &format!("n{name}.userns"))
}

pub fn userns_registry_load_by_start_uid(
    dir_fd: BorrowedFd<'_>,
    start: libc::uid_t,
) -> Result<UserNamespaceInfo> {
    if !uid_is_valid(start) {
        return Err(Errno::ENOENT);
    }
    let info = userns_registry_load(dir_fd, &format!("u{start}.userns"))?;
    if info.start_uid == start {
        Ok(info)
    } else {
        Err(Errno::EBADMSG)
    }
}

pub fn userns_registry_load_by_start_gid(
    dir_fd: BorrowedFd<'_>,
    start: libc::gid_t,
) -> Result<UserNamespaceInfo> {
    if !gid_is_valid(start) {
        return Err(Errno::ENOENT);
    }
    let info = userns_registry_load(dir_fd, &format!("g{start}.userns"))?;
    if info.start_gid == start {
        Ok(info)
    } else {
        Err(Errno::EBADMSG)
    }
}

pub fn userns_registry_load_by_userns_inode(
    dir_fd: BorrowedFd<'_>,
    inode: u64,
) -> Result<UserNamespaceInfo> {
    if inode == 0 {
        return Err(Errno::ENOENT);
    }
    let info = userns_registry_load(dir_fd, &format!("i{inode}.userns"))?;
    if info.userns_inode == inode {
        Ok(info)
    } else {
        Err(Errno::EBADMSG)
    }
}

/// Invalid names never exist.
pub fn userns_registry_load_by_name(
    dir_fd: BorrowedFd<'_>,
    name: &str,
) -> Result<UserNamespaceInfo> {
    if !userns_name_is_valid(name) {
        return Err(Errno::ENOENT);
    }
    let info = userns_registry_load(dir_fd, &format!("n{name}.userns"))?;
    if info.name.as_deref() == Some(name) {
        Ok(info)
    } else {
        Err(Errno::EBADMSG)
    }
}

fn release_userns_inode_resources(bpf: Option<&UsernsRestrictBpf>, inode: u64) {
    if let Some(bpf) = bpf
        && let Err(e) = bpf.reset_by_inode(inode)
    {
        log_warning_errno!(e, "Failed to remove namespace inode from BPF map, ignoring");
    }
    if let Err(e) = sd_notify(false, &format!("FDSTOREREMOVE=1\nFDNAME=userns-{inode}\n")) {
        log_warning_errno!(e, "Failed to send fd store removal message, ignoring");
    }
}

/// Gives up all that belongs to the user namespace: entries in BPF maps, descriptors that the service manager keeps for
/// us, cgroups, network interfaces and the entry in the registry. The caller has the lock.
pub fn userns_registry_release_by_info(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    info: &mut UserNamespaceInfo,
) {
    if uid_is_valid(info.start_uid) {
        log_debug!(
            "Removing user namespace mapping {} for UID {}.",
            info.userns_inode,
            info.start_uid
        );
    } else {
        log_debug!("Removing user namespace mapping {}.", info.userns_inode);
    }
    release_userns_inode_resources(bpf, info.userns_inode);
    if let Err(e) = info.remove_cgroups() {
        log_warning_errno!(e, "Failed to remove cgroups of user namespace, ignoring");
    }
    if let Err(e) = info.remove_netifs() {
        log_warning_errno!(e, "Failed to remove netifs of user namespace, ignoring");
    }
    if let Err(e) = userns_registry_remove(dir_fd, info) {
        log_full_errno_field!(
            LOG_WARNING,
            e,
            "Failed to remove user namespace '{}', ignoring.",
            info.name.as_deref().unwrap_or_default()
        );
    }
}

/// What the kernel and the service manager have for an inode can outlive the entry in the registry, so it is given up
/// even if there is none.
pub fn userns_registry_release_by_userns_inode(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    inode: u64,
) {
    match userns_registry_load_by_userns_inode(dir_fd, inode) {
        Ok(mut info) => userns_registry_release_by_info(bpf, dir_fd, &mut info),
        Err(e) => {
            log_full_errno!(
                if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "Failed to find userns for inode {inode}, ignoring"
            );
            log_debug!("Removing user namespace mapping {inode}.");
            release_userns_inode_resources(bpf, inode);
        }
    }
}

/// What came of [`userns_registry_reap_if_dead`]. The entry it had to load is passed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserNamespaceReapStatus {
    /// It was dead, and its entry is gone.
    Released,
    Alive(UserNamespaceInfo),
    /// The entry is from before we recorded IDs, or there is none (anymore).
    Indeterminate(Option<UserNamespaceInfo>),
    /// Nothing can be found out about any entry: the kernel is too old, or we are not in the initial user namespace.
    Unsupported(UserNamespaceInfo),
}

/// Releases the user namespace if it is certain that it is dead. The caller has the lock, or there are no others yet.
pub fn userns_registry_reap_if_dead(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    inode: u64,
) -> Result<UserNamespaceReapStatus> {
    let mut info = match userns_registry_load_by_userns_inode(dir_fd, inode) {
        Err(Errno::ENOENT) => return Ok(UserNamespaceReapStatus::Indeterminate(None)),
        r => r?,
    };
    if info.userns_id == 0 {
        return Ok(UserNamespaceReapStatus::Indeterminate(Some(info)));
    }
    match namespace_open_by_id(info.userns_id) {
        // Or the inode number is used again already.
        Ok(_) => return Ok(UserNamespaceReapStatus::Alive(info)),
        Err(Errno::ESTALE) => (),
        // EINVAL because the ID is not 0: such handles are not known to the kernel.
        Err(e) if errno_is_privilege(e) || errno_is_not_supported(e) || e == Errno::EINVAL => {
            return Ok(UserNamespaceReapStatus::Unsupported(info));
        }
        Err(e) => return Err(e),
    }
    log_debug!(
        "User namespace {inode} (id {}) refers to a dead namespace, reclaiming its resources.",
        info.userns_id
    );
    userns_registry_release_by_info(bpf, dir_fd, &mut info);
    Ok(UserNamespaceReapStatus::Released)
}

/// `NS_GET_ID`
pub fn userns_get_id(userns_fd: BorrowedFd<'_>) -> Result<u64> {
    use std::os::fd::AsRawFd;
    const NS_GET_ID: libc::c_ulong = 0x8008_b70d;
    let mut id = 0u64;
    // SAFETY: the kernel writes 8 bytes.
    Errno::result(unsafe { libc::ioctl(userns_fd.as_raw_fd(), NS_GET_ID, &raw mut id) })?;
    Ok(id)
}

/// `ESTALE` if the descriptor is of another user namespace, which has got the same inode number since. Success if that
/// cannot be checked.
pub fn userns_info_verify_fd(userns_fd: BorrowedFd<'_>, info: &UserNamespaceInfo) -> Result {
    if info.userns_id == 0 {
        return Ok(());
    }
    match userns_get_id(userns_fd) {
        Ok(id) if id == info.userns_id => Ok(()),
        Ok(_) => Err(Errno::ESTALE),
        Err(e) if errno_is_ioctl_not_supported(e) => Ok(()),
        Err(e) => Err(e),
    }
}

fn delegation_json(d: &DelegatedUserNamespaceInfo) -> Builder {
    Builder::new()
        .unsigned("userns", d.userns_inode)
        .unsigned("start", d.start_uid)
        .unsigned("startGid", d.start_gid)
        .unsigned("size", d.size)
}

/// Writes the file of a delegated range, and makes the one for the GID a link to it.
fn delegation_store(dir_fd: BorrowedFd<'_>, d: &DelegatedUserNamespaceInfo) -> Result {
    let ancestors = Value::from(d.ancestor_userns.clone());
    let def = delegation_json(d)
        .pair_condition(!d.ancestor_userns.is_empty(), "ancestorUserns", ancestors)
        .build();
    let buf = json::format(&def, FormatFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to format delegation JSON object"))?;
    let (uid_fn, gid_fn) = (
        format!("u{}.delegate", d.start_uid),
        format!("g{}.delegate", d.start_gid),
    );
    write_string_file_at(
        dir_fd,
        &uid_fn,
        &buf,
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
    )
    .map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to write delegation data to '{uid_fn}' in registry"
        )
    })?;
    linkat_replace(dir_fd, Some(&uid_fn), dir_fd, &gid_fn).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to link delegation data to '{gid_fn}' in registry"
        )
    })
}

/// The names of the entry besides the first one, which is by inode.
fn link_names(info: &UserNamespaceInfo) -> Vec<String> {
    let mut names = vec![format!(
        "n{}.userns",
        info.name.as_deref().unwrap_or_default()
    )];
    if uid_is_transient(info.start_uid) {
        names.push(format!("u{}.userns", info.start_uid));
    }
    if gid_is_transient(info.start_gid) {
        names.push(format!("g{}.userns", info.start_gid));
    }
    names
}

fn store_links(dir_fd: BorrowedFd<'_>, info: &UserNamespaceInfo, reg_fn: &str) -> Result {
    let link = |name: &str| {
        linkat_replace(dir_fd, Some(reg_fn), dir_fd, name)
            .map_err(|e| log_debug_errno!(e, "Failed to link userns data to '{name}' in registry"))
    };
    for name in link_names(info) {
        link(&name)?;
    }
    let uid_fn = format!("o{}.owns", info.owner);
    match mkdirat(dir_fd, uid_fn.as_str(), Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(Errno::EEXIST) => (),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to create per-UID subdir '{uid_fn}' of registry"
            ));
        }
    }
    link(&format!("{uid_fn}/{reg_fn}"))?;

    for delegate in &info.delegates {
        let mut d = DelegatedUserNamespaceInfo {
            ancestor_userns: Vec::new(),
            ..delegate.clone()
        };
        match userns_registry_load_delegation_by_uid(dir_fd, delegate.start_uid) {
            Ok(existing) => {
                d.ancestor_userns = existing.ancestor_userns;
                // If it is ours already then the entry is only being updated.
                if delegate.userns_inode != existing.userns_inode {
                    d.ancestor_userns.push(existing.userns_inode);
                }
            }
            Err(Errno::ENOENT) => (),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to load existing delegation for UID {}",
                    delegate.start_uid
                ));
            }
        }
        delegation_store(dir_fd, &d)?;
    }
    Ok(())
}

fn unlink(dir_fd: BorrowedFd<'_>, name: &str) -> Result {
    unlinkat(dir_fd, name, UnlinkatFlags::NoRemoveDir)
}

pub fn userns_registry_store(dir_fd: BorrowedFd<'_>, info: &UserNamespaceInfo) -> Result {
    let Some(name) = info.name.as_deref() else {
        return Err(Errno::EINVAL);
    };
    if !uid_is_valid(info.owner) || info.userns_inode == 0 {
        return Err(Errno::EINVAL);
    }

    let delegates: Vec<Value> = info
        .delegates
        .iter()
        .map(|d| delegation_json(d).build())
        .collect();
    let def = Builder::new()
        .unsigned("owner", info.owner)
        .string("name", name)
        .unsigned("userns", info.userns_inode)
        .unsigned_non_zero("usernsId", info.userns_id)
        .unsigned_non_zero("size", info.size)
        .unsigned_not_equal("start", info.start_uid, UID_INVALID)
        .unsigned_not_equal("target", info.target_uid, UID_INVALID)
        .unsigned_not_equal("startGid", info.start_gid, GID_INVALID)
        .unsigned_not_equal("targetGid", info.target_gid, GID_INVALID)
        .tristate_non_null("setgroupsDeny", info.setgroups_deny)
        .pair_condition(!info.cgroups.is_empty(), "cgroups", info.cgroups.clone())
        .strv_non_empty("netifs", &info.netifs)
        .pair_condition(!delegates.is_empty(), "delegates", delegates)
        .build();
    let buf = json::format(&def, FormatFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to format userns JSON object"))?;

    let reg_fn = format!("i{}.userns", info.userns_inode);
    write_string_file_at(
        dir_fd,
        &reg_fn,
        &buf,
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to write userns data to '{reg_fn}' in registry"))?;

    store_links(dir_fd, info, &reg_fn).inspect_err(|_| {
        let uid_fn = format!("o{}.owns", info.owner);
        let _ = unlink(dir_fd, &reg_fn);
        for name in link_names(info) {
            let _ = unlink(dir_fd, &name);
        }
        let _ = unlink(dir_fd, &format!("{uid_fn}/{reg_fn}"));
        let _ = unlinkat(dir_fd, uid_fn.as_str(), UnlinkatFlags::RemoveDir);
        for d in &info.delegates {
            let _ = unlink(dir_fd, &format!("u{}.delegate", d.start_uid));
            let _ = unlink(dir_fd, &format!("g{}.delegate", d.start_gid));
        }
    })
}

pub fn userns_registry_remove(dir_fd: BorrowedFd<'_>, info: &UserNamespaceInfo) -> Result {
    let mut ret = Ok(());
    let mut remove = |name: &str| {
        if let Err(e) = unlink(dir_fd, name) {
            log_debug_errno!(e, "Failed to remove {name}");
            ret = ret.and(Err(e));
        }
    };
    let reg_fn = format!("i{}.userns", info.userns_inode);
    remove(&reg_fn);
    for name in link_names(info) {
        remove(&name);
    }
    let uid_fn = format!("o{}.owns", info.owner);
    remove(&format!("{uid_fn}/{reg_fn}"));
    match unlinkat(dir_fd, uid_fn.as_str(), UnlinkatFlags::RemoveDir) {
        Ok(()) | Err(Errno::ENOTEMPTY) => (),
        Err(e) => {
            log_debug_errno!(e, "Failed to remove {uid_fn}");
            ret = ret.and(Err(e));
        }
    }

    for delegate in &info.delegates {
        let mut existing = match userns_registry_load_delegation_by_uid(dir_fd, delegate.start_uid)
        {
            Ok(existing) => existing,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to load delegated UID range starting at {}:{} for userns {}",
                    delegate.start_uid,
                    delegate.start_gid,
                    delegate.userns_inode
                );
                ret = ret.and(Err(e));
                continue;
            }
        };
        if let Some(new_owner) = existing.ancestor_userns.pop() {
            log_debug!(
                "Moving ownership of delegated UID range from {} to {new_owner}.",
                delegate.userns_inode
            );
            existing.userns_inode = new_owner;
            // The new file has another inode, so the link for the GID has to be made again.
            ret = ret.and(delegation_store(dir_fd, &existing));
            continue;
        }
        log_debug!(
            "Removing delegated UID range starting at {}:{} for userns {}.",
            delegate.start_uid,
            delegate.start_gid,
            delegate.userns_inode
        );
        for name in [
            format!("u{}.delegate", delegate.start_uid),
            format!("g{}.delegate", delegate.start_gid),
        ] {
            if let Err(e) = unlink(dir_fd, &name) {
                log_debug_errno!(e, "Failed to remove {name}");
                ret = ret.and(Err(e));
            }
        }
    }
    ret
}

fn userns_destroy_cgroup(cgroup_id: u64) -> Result {
    let cgroup_fd = match cg_cgroupid_open(None, cgroup_id) {
        Ok(fd) => fd,
        Err(Errno::ESTALE) => {
            log_full_errno_field!(
                LOG_DEBUG,
                Errno::ESTALE,
                "Control group {cgroup_id} already gone, ignoring."
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to open cgroup {cgroup_id}, ignoring"
            ));
        }
    };
    let path = fd_get_path(cgroup_fd.as_fd())
        .map_err(|e| log_debug_errno!(e, "Failed to get path of cgroup {cgroup_id}, ignoring"))?;
    let Some(rest) = path
        .strip_prefix("/sys/fs/cgroup")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    else {
        log_debug!("Got cgroup path that doesn't start with /sys/fs/cgroup/, refusing: {path}");
        return Err(Errno::EPERM);
    };
    if rest.trim_start_matches('/').is_empty() {
        log_debug!("Got root cgroup path, which can't be right, refusing.");
        return Err(Errno::EPERM);
    }
    log_debug!("Destroying cgroup {cgroup_id} ({path})");
    let fname = path_extract_filename(&path).map_err(|e| {
        log_debug_errno!(e, "Failed to extract name of cgroup {cgroup_id}, ignoring")
    })?;
    let parent_fd = openat(
        &cgroup_fd,
        "..",
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open parent cgroup of {cgroup_id}, ignoring"))?;

    // Never leave the cgroup file system.
    let is_cgroup = fd_is_fs_type(parent_fd.as_fd(), CGROUP2_SUPER_MAGIC).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if parent directory of cgroup {cgroup_id} is still a cgroup, ignoring"
        )
    })?;
    if !is_cgroup {
        log_debug!("Parent directory of cgroup {cgroup_id} is not a cgroup, refusing.");
        return Err(Errno::EPERM);
    }
    drop(cgroup_fd);
    if let Err(e) = rm_rf_child(
        parent_fd.as_fd(),
        &fname,
        RemoveFlags::ONLY_DIRECTORIES | RemoveFlags::CHMOD,
    ) {
        log_debug_errno!(e, "Failed to remove delegated cgroup {cgroup_id}, ignoring");
    }
    Ok(())
}

fn userns_destroy_netif(rtnl: &mut Option<Netlink>, name: &str) -> Result {
    log_debug!("Removing delegated network interface '{name}'");
    let nl = match rtnl {
        Some(nl) => nl,
        None => rtnl.insert(
            Netlink::open().map_err(|e| log_debug_errno!(e, "Failed to connect to netlink"))?,
        ),
    };
    let mut m = Message::new_link(nl, RTM_DELLINK, 0)?;
    m.append_string(IFLA_IFNAME, name)?;
    match nl.call(&mut m, 0) {
        Ok(_) => Ok(()),
        // Already gone?
        Err(e) if errno_is_device_absent(e) => Ok(()),
        Err(e) => Err(log_debug_errno!(e, "Failed to remove interface {name}")),
    }
}

impl UserNamespaceInfo {
    /// False if it is there already.
    pub fn add_cgroup(&mut self, cgroup_id: u64) -> bool {
        let new = !self.cgroups.contains(&cgroup_id);
        if new {
            self.cgroups.push(cgroup_id);
        }
        new
    }

    pub fn remove_cgroups(&mut self) -> Result {
        let mut ret = Ok(());
        for c in std::mem::take(&mut self.cgroups) {
            ret = ret.and(userns_destroy_cgroup(c));
        }
        ret
    }

    /// False if it is there already.
    pub fn add_netif(&mut self, netif: &str) -> bool {
        let new = !self.netifs.iter().any(|n| n == netif);
        if new {
            self.netifs.push(netif.to_owned());
        }
        new
    }

    pub fn remove_netifs(&mut self) -> Result {
        let mut rtnl = None;
        let mut ret = Ok(());
        for name in std::mem::take(&mut self.netifs) {
            ret = ret.and(userns_destroy_netif(&mut rtnl, &name));
        }
        ret
    }
}

/// Whether files in the registry can be named after it, and users in the namespace.
pub fn userns_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= libc::NAME_MAX as usize
        && filename_is_valid(&format!("n{name}.userns"))
        && valid_user_group_name(&format!("ns-{name}-65535"), ValidUserFlags::empty())
}

/// How many user namespaces the user has.
pub fn userns_registry_per_uid(dir_fd: BorrowedFd<'_>, owner: libc::uid_t) -> Result<usize> {
    let uid_fn = format!("o{owner}.owns");
    let flags = RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::MUST_BE_REGULAR;
    match readdir_all_at(dir_fd, &uid_fn, flags) {
        Ok(entries) => Ok(entries
            .iter()
            .filter(|e| {
                e.name.to_bytes().starts_with(b"i") && e.name.to_bytes().ends_with(b".userns")
            })
            .count()),
        Err(Errno::ENOENT) => Ok(0),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to enumerate contents of '{uid_fn}' sub-directory"
        )),
    }
}

fn userns_registry_load_delegation(
    dir_fd: BorrowedFd<'_>,
    name: &str,
) -> Result<DelegatedUserNamespaceInfo> {
    let v = parse_file_at(dir_fd, name)?;
    let mut data = DelegatedUserNamespaceInfo::default();
    json::dispatch(
        &v,
        dispatch_table! { DelegatedUserNamespaceInfo;
            "userns",         VariantType::Unsigned, dispatch_uint64,                userns_inode,    MANDATORY;
            "start",          VariantType::Unsigned, dispatch_uid_gid,               start_uid,       MANDATORY;
            "startGid",       VariantType::Unsigned, dispatch_uid_gid,               start_gid,       0;
            "size",           VariantType::Unsigned, dispatch_uint32,                size,            MANDATORY;
            "ancestorUserns", VariantType::Array,    dispatch_ancestor_userns_array, ancestor_userns, 0;
        },
        DispatchFlags::empty(),
        &mut data,
    )?;
    if data.userns_inode == 0 || data.size == 0 {
        return Err(Errno::EBADMSG);
    }
    Ok(data)
}

pub fn userns_registry_load_delegation_by_uid(
    dir_fd: BorrowedFd<'_>,
    start: libc::uid_t,
) -> Result<DelegatedUserNamespaceInfo> {
    if !uid_is_valid(start) {
        return Err(Errno::ENOENT);
    }
    let data = userns_registry_load_delegation(dir_fd, &format!("u{start}.delegate"))?;
    if data.start_uid == start {
        Ok(data)
    } else {
        Err(Errno::EBADMSG)
    }
}

pub fn userns_registry_load_delegation_by_gid(
    dir_fd: BorrowedFd<'_>,
    start: libc::gid_t,
) -> Result<DelegatedUserNamespaceInfo> {
    if !gid_is_valid(start) {
        return Err(Errno::ENOENT);
    }
    let data = userns_registry_load_delegation(dir_fd, &format!("g{start}.delegate"))?;
    if data.start_gid == start {
        Ok(data)
    } else {
        Err(Errno::EBADMSG)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::fcntl::open;
    use sd_basic::tmpfile_util::mkdtemp_malloc;

    const RANGE: u32 = 0x10_0000;

    struct Registry(String, OwnedFd);

    impl Registry {
        fn new() -> Self {
            let path = mkdtemp_malloc(None).unwrap();
            let fd = open(
                path.as_str(),
                OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .unwrap();
            Self(path, fd)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A user namespace that has a range of its own, and another one delegated to it.
    fn info(inode: u64, start: u32) -> UserNamespaceInfo {
        let delegate = DelegatedUserNamespaceInfo {
            userns_inode: inode,
            start_uid: RANGE,
            start_gid: RANGE,
            size: 0x10000,
            ancestor_userns: Vec::new(),
        };
        UserNamespaceInfo {
            owner: 1000,
            name: Some(format!("test{inode}")),
            userns_inode: inode,
            userns_id: inode << 32,
            size: 0x10000,
            start_uid: start,
            target_uid: 0,
            start_gid: start,
            target_gid: 0,
            setgroups_deny: Some(false),
            cgroups: vec![17, 42],
            netifs: vec!["ns-1".to_owned()],
            delegates: vec![delegate],
        }
    }

    #[test]
    fn entries_are_found_by_all_their_names() {
        let registry = Registry::new();
        let dir = registry.1.as_fd();
        let a = info(1, 0x8_0000);
        userns_registry_store(dir, &a).unwrap();
        assert_eq!(userns_registry_load_by_userns_inode(dir, 1), Ok(a.clone()));
        assert_eq!(userns_registry_load_by_name(dir, "test1"), Ok(a.clone()));
        assert_eq!(
            userns_registry_load_by_start_uid(dir, 0x8_0000),
            Ok(a.clone())
        );
        assert_eq!(
            userns_registry_load_by_start_gid(dir, 0x8_0000),
            Ok(a.clone())
        );
        assert_eq!(
            userns_registry_load_by_start_uid(dir, 0x9_0000),
            Err(Errno::ENOENT)
        );
        assert_eq!(userns_registry_name_exists(dir, "test1"), Ok(true));
        assert_eq!(userns_registry_name_exists(dir, "test2"), Ok(false));
        assert_eq!(
            (
                userns_registry_per_uid(dir, 1000),
                userns_registry_per_uid(dir, 0)
            ),
            (Ok(1), Ok(0))
        );

        userns_registry_remove(dir, &a).unwrap();
        assert_eq!(registry.names(), Vec::<String>::new());
    }

    #[test]
    fn delegated_ranges_go_back_to_the_previous_owner() {
        let registry = Registry::new();
        let dir = registry.1.as_fd();
        let owner = |dir| {
            let by_uid = userns_registry_load_delegation_by_uid(dir, RANGE);
            assert_eq!(by_uid, userns_registry_load_delegation_by_gid(dir, RANGE));
            by_uid.map(|d| (d.userns_inode, d.ancestor_userns))
        };
        let all = [info(1, 0x8_0000), info(2, 0x9_0000), info(3, 0xa_0000)];
        for i in &all {
            userns_registry_store(dir, i).unwrap();
        }
        assert_eq!(owner(dir), Ok((3, vec![1, 2])));
        // To update the entry does not make it an ancestor of itself.
        userns_registry_store(dir, &all[2]).unwrap();
        assert_eq!(owner(dir), Ok((3, vec![1, 2])));

        for (gone, expected) in [
            (2, Ok((2, vec![1]))),
            (1, Ok((1, vec![]))),
            (0, Err(Errno::ENOENT)),
        ] {
            userns_registry_remove(dir, &all[gone]).unwrap();
            assert_eq!(owner(dir), expected);
        }
        assert_eq!(registry.names(), Vec::<String>::new());
    }

    #[test]
    fn files_of_older_versions_and_broken_ones() {
        let registry = Registry::new();
        let load = |text: &str| {
            std::fs::write(format!("{}/i7.userns", registry.0), text).unwrap();
            userns_registry_load_by_userns_inode(registry.1.as_fd(), 7)
        };
        let old =
            load(r#"{"owner":0,"name":"x","userns":7,"size":1,"start":61184,"target":0}"#).unwrap();
        assert_eq!(
            (old.start_gid, old.target_gid, old.setgroups_deny),
            (61184, 0, None)
        );
        // Without users there is no range, and a range has to fit.
        assert_eq!(
            load(r#"{"owner":0,"name":"x","userns":7,"start":61184}"#),
            Err(Errno::EBADMSG)
        );
        assert_eq!(
            load(r#"{"owner":0,"name":"x","userns":7,"size":1}"#),
            Err(Errno::EBADMSG)
        );
        let too_large =
            r#"{"owner":0,"name":"x","userns":7,"size":65536,"start":4294960000,"target":0}"#;
        assert_eq!(load(too_large), Err(Errno::EBADMSG));
        // Another inode than the name of the file says.
        assert_eq!(
            load(r#"{"owner":0,"name":"x","userns":8}"#),
            Err(Errno::EBADMSG)
        );
        assert!(load(r#"{"owner":0,"userns":7}"#).is_err());
    }

    #[test]
    fn names_have_to_be_good_for_users_and_files() {
        for name in ["foo", "1000-foo", "a"] {
            assert!(userns_name_is_valid(name), "{name}");
        }
        for name in ["", "a/b", "a b", "a\n", &"x".repeat(300)] {
            assert!(!userns_name_is_valid(name), "{name}");
        }
    }
}
