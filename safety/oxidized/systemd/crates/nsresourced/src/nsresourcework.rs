//! systemd-nsresourcework: `src/nsresourced/nsresourcework.c`. Serves the clients of systemd-nsresourced, which starts it.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{AtFlags, OFlag, open};
use nix::sched::{CloneFlags, setns};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::stat::{FchmodatFlags, Mode, fchmod, fchmodat, fstat};
use nix::unistd::{Gid, Uid, fchown, fchownat};
use sd_basic::env_util::getenv_bool;
use sd_basic::ether_addr_util::{EtherAddr, ether_addr_mark_random};
use sd_basic::fd_util::{fd_verify_safe_flags, fd_verify_safe_flags_full};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::filesystems::CGROUP2_SUPER_MAGIC;
use sd_basic::mountpoint_util::{fd_to_handle_u64, path_get_mnt_id_at};
use sd_basic::namespace_util::{
    NamespaceType, fd_is_namespace, is_our_namespace, userns_get_base_uid,
};
use sd_basic::pidref::{KillOnDrop, PidRef};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::random_util::random_u32;
use sd_basic::sd_daemon::sd_pid_notify_with_fds;
use sd_basic::siphash24::{Siphash, siphash24_string};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid, ifname_valid_full, socket_get_cookie};
use sd_basic::stat_util::{fd_is_fs_type, fd_verify_directory, inode_same_at};
use sd_basic::string_table;
use sd_basic::uid_classification::{
    CONTAINER_UID_BASE_MAX, CONTAINER_UID_BASE_MIN, DYNAMIC_UID_MAX, DYNAMIC_UID_MIN,
    FOREIGN_UID_MIN, uid_is_container, uid_is_dynamic, uid_is_transient,
};
use sd_basic::uid_range::{
    UidRange, UidRangeUsernsMode, uid_range_clip, uid_range_entries, uid_range_equal,
    uid_range_is_empty, uid_range_load_userns_by_fd, uid_range_load_userns_by_fd_full,
    uid_range_partition, uid_range_remove, uid_range_size, uid_range_translate,
    uid_range_translate_userns_fd,
};
use sd_basic::user_util::{GID_NOBODY, NOLOGIN, UID_INVALID, parse_uid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_warning_errno,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async_full;
use sd_daemon_shared::worker::worker_run;
use sd_daemon_shared::{Daemon, VarlinkLink, application};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_1, NSRESOURCE_UIDS_64K};
use sd_netlink::netlink_types_rtnl::{
    IFLA_ADDRESS, IFLA_IFNAME, IFLA_INFO_DATA, IFLA_LINKINFO, IFLA_NET_NS_FD, RTM_NEWLINK,
    VETH_INFO_PEER,
};
use sd_netlink::netlink_util::rtnl_set_link_alternative_names_by_ifname;
use sd_netlink::{Message, Netlink};
use sd_shared::main_func::{log_setup, main_function};
use sd_userdb::{
    UserDBFlags, UserDisposition, groupdb_by_gid, groupdb_by_name, userdb_by_name, userdb_by_uid,
};
use sd_varlink::interfaces::varlink_io_systemd_namespace_resource::VL_INTERFACE_IO_SYSTEMD_NAMESPACE_RESOURCE;
use sd_varlink::interfaces::varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE;
use sd_varlink::json::{
    Builder, DispatchFlags, MANDATORY, RELAX, Value, VariantType, dispatch_bool, dispatch_enum,
    dispatch_string, dispatch_uid_gid, dispatch_uint32, dispatch_user_group_name,
};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_server_new};
use sd_varlink::{ERROR_PERMISSION_DENIED, MethodFlags, MethodFn, ServerFlags, dispatch_table};

use nsresourced::userns_registry::*;
use nsresourced::userns_restrict::{UsernsRestrictBpf, userns_restrict_install};

const USERNS_PER_UID: usize = 256;

struct Context {
    daemon: Daemon<Self>,
    bpf: Option<UsernsRestrictBpf>,
}

application!(Context, daemon);

type Link = VarlinkLink<Context>;

const SERVICE: &str = "io.systemd.NamespaceResource";

const UIDS_64K: u32 = NSRESOURCE_UIDS_64K as u32;
const UIDS_1: u32 = NSRESOURCE_UIDS_1 as u32;

string_table! {
    pub enum AllocateUserRangeType {
        Managed = "managed",
        Self_ = "self",
    }
}

struct LookupParameters {
    name: Option<String>,
    group_name: Option<String>,
    id: u32,
    service: Option<String>,
}

impl Default for LookupParameters {
    fn default() -> Self {
        Self {
            name: None,
            group_name: None,
            id: UID_INVALID,
            service: None,
        }
    }
}

fn build_user_json(info: &UserNamespaceInfo, offset: u32) -> Value {
    let name = info.name.as_deref().unwrap_or_default();
    let (disposition, realname) = if info.size > 1 {
        (
            UserDisposition::Container,
            format!("User {offset} of Allocated Namespace {name}"),
        )
    } else {
        (
            UserDisposition::Dynamic,
            format!("Allocated Namespace {name}"),
        )
    };
    Builder::new()
        .string("userName", format!("ns-{name}-{offset}").as_str())
        .unsigned("uid", info.start_uid + offset)
        .unsigned("gid", GID_NOBODY)
        .string("realName", realname.as_str())
        .string("homeDirectory", "/")
        .string("shell", NOLOGIN)
        .boolean("locked", true)
        .string("service", SERVICE)
        .string("disposition", disposition.as_str())
        .build()
}

fn build_group_json(info: &UserNamespaceInfo, offset: u32) -> Value {
    let name = info.name.as_deref().unwrap_or_default();
    let (disposition, description) = if info.size > 1 {
        (
            UserDisposition::Container,
            format!("Group {offset} of Allocated Namespace {name}"),
        )
    } else {
        (
            UserDisposition::Dynamic,
            format!("Allocated Namespace {name}"),
        )
    };
    Builder::new()
        .string("groupName", format!("ns-{name}-{offset}").as_str())
        .unsigned("gid", info.start_gid + offset)
        .string("description", description.as_str())
        .string("service", SERVICE)
        .string("disposition", disposition.as_str())
        .build()
}

/// Tells the client, and returns the errno that the method has to end with.
fn error(link: &Link, id: &str) -> Errno {
    link.error(id, Value::NULL)
        .err()
        .unwrap_or(Errno::ENOTRECOVERABLE)
}

/// Finds the user namespace that a user or group is of, by name (`ns-NAME-OFFSET`) or ID, and the number in it.
fn lookup(
    link: &Link,
    p: &LookupParameters,
    load_by_id: fn(BorrowedFd<'_>, u32) -> Result<UserNamespaceInfo>,
    start: fn(&UserNamespaceInfo) -> u32,
) -> Result<(UserNamespaceInfo, u32)> {
    if p.service.as_deref() != Some(SERVICE) {
        link.error("io.systemd.UserDatabase.BadService", Value::NULL)?;
    }
    let not_found = || error(link, "io.systemd.UserDatabase.NoRecordFound");
    let load = |r: Result<UserNamespaceInfo>| {
        r.map_err(|e| if e == Errno::ENOENT { not_found() } else { e })
    };

    let (info, offset) = if let Some(name) = &p.name {
        let (n, offset) = name
            .strip_prefix("ns-")
            .and_then(|e| e.rsplit_once('-'))
            .ok_or_else(not_found)?;
        let Ok(offset) = parse_uid(offset) else {
            return Err(not_found());
        };
        let info = load(userns_registry_load_by_name(
            userns_registry_open_fd()?.as_fd(),
            n,
        ))?;
        (info, offset)
    } else if uid_is_valid(p.id) {
        let mask = if uid_is_container(p.id) {
            0xffff_0000
        } else if uid_is_dynamic(p.id) {
            0xffff_ffff
        } else {
            return Err(not_found());
        };
        let first = p.id & mask;
        (
            load(load_by_id(userns_registry_open_fd()?.as_fd(), first))?,
            p.id - first,
        )
    } else {
        link.error(
            "io.systemd.UserDatabase.EnumerationNotSupported",
            Value::NULL,
        )?;
        return Err(Errno::EOPNOTSUPP);
    };
    if offset >= info.size {
        return Err(not_found());
    }
    if p.name.is_some() && uid_is_valid(p.id) && p.id != start(&info) + offset {
        link.error(
            "io.systemd.UserDatabase.ConflictingRecordFound",
            Value::NULL,
        )?;
    }
    Ok((info, offset))
}

fn vl_method_get_user_record(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParameters::default();
    link.dispatch(
        parameters,
        dispatch_table! { LookupParameters;
            "uid",      _,                   dispatch_uid_gid,         id,      0;
            "userName", VariantType::String, dispatch_user_group_name, name,    RELAX;
            "service",  VariantType::String, dispatch_string,          service, 0;
        },
        &mut p,
    )?;
    let (info, offset) = lookup(link, &p, userns_registry_load_by_start_uid, |i| i.start_uid)?;
    link.reply(Builder::new().pair("record", build_user_json(&info, offset)))
}

fn vl_method_get_group_record(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParameters::default();
    link.dispatch(
        parameters,
        dispatch_table! { LookupParameters;
            "gid",       _,                   dispatch_uid_gid,         id,      0;
            "groupName", VariantType::String, dispatch_user_group_name, name,    RELAX;
            "service",   VariantType::String, dispatch_string,          service, 0;
        },
        &mut p,
    )?;
    let (info, offset) = lookup(link, &p, userns_registry_load_by_start_gid, |i| i.start_gid)?;
    link.reply(Builder::new().pair("record", build_group_json(&info, offset)))
}

fn vl_method_get_memberships(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParameters::default();
    link.dispatch(
        parameters,
        dispatch_table! { LookupParameters;
            "userName",  VariantType::String, dispatch_user_group_name, name,       RELAX;
            "groupName", VariantType::String, dispatch_user_group_name, group_name, RELAX;
            "service",   VariantType::String, dispatch_string,          service,    0;
        },
        &mut p,
    )?;
    if p.service.as_deref() != Some(SERVICE) {
        return link.error("io.systemd.UserDatabase.BadService", Value::NULL);
    }
    // There are no auxiliary groups for namespaces.
    link.error("io.systemd.UserDatabase.NoRecordFound", Value::NULL)
}

/// UIDs or GIDs, which are looked for in the same way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ids {
    Uid,
    Gid,
}

impl Ids {
    fn as_str(self) -> &'static str {
        if self == Self::Gid { "GID" } else { "UID" }
    }

    fn inside(self) -> UidRangeUsernsMode {
        if self == Self::Gid {
            UidRangeUsernsMode::GidInside
        } else {
            UidRangeUsernsMode::UidInside
        }
    }

    fn outside(self) -> UidRangeUsernsMode {
        if self == Self::Gid {
            UidRangeUsernsMode::GidOutside
        } else {
            UidRangeUsernsMode::UidOutside
        }
    }
}

/// Whether nobody has the range as a transient one. If the owner died without that we were told it is released here.
fn registry_range_is_available(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    candidate: u32,
    ids: Ids,
) -> Result<bool> {
    let (exists, owner) = match ids {
        Ids::Uid => (
            userns_registry_uid_exists(dir_fd, candidate)?,
            userns_registry_load_by_start_uid
                as fn(BorrowedFd<'_>, u32) -> Result<UserNamespaceInfo>,
        ),
        Ids::Gid => (
            userns_registry_gid_exists(dir_fd, candidate)?,
            userns_registry_load_by_start_gid as _,
        ),
    };
    if !exists {
        return Ok(true);
    }
    let owner = match owner(dir_fd, candidate) {
        // Gone since.
        Err(Errno::ENOENT) => return Ok(true),
        r => r?,
    };
    if userns_registry_reap_if_dead(bpf, dir_fd, owner.userns_inode)?
        == UserNamespaceReapStatus::Released
    {
        return Ok(true);
    }
    log_debug!(
        "{} {candidate} unavailable: already registered in userns registry.",
        ids.as_str()
    );
    Ok(false)
}

/// Whether the range is not delegated to another user namespace than the one that asks, which may give away parts of its
/// own. If the owner is dead the range goes back to the previous one, which may be dead as well.
fn delegation_range_is_available(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    candidate: u32,
    parent_userns_inode: u64,
    ids: Ids,
) -> Result<bool> {
    let exists = match ids {
        Ids::Uid => userns_registry_delegation_uid_exists(dir_fd, candidate)?,
        Ids::Gid => userns_registry_delegation_gid_exists(dir_fd, candidate)?,
    };
    if !exists {
        return Ok(true);
    }
    loop {
        let delegation = match ids {
            Ids::Uid => userns_registry_load_delegation_by_uid(dir_fd, candidate),
            Ids::Gid => userns_registry_load_delegation_by_gid(dir_fd, candidate),
        };
        let delegation = match delegation {
            // The last owner was just released.
            Err(Errno::ENOENT) => return Ok(true),
            r => r?,
        };
        if delegation.userns_inode == parent_userns_inode {
            log_debug!(
                "{} {candidate} is delegated by parent userns inode {parent_userns_inode}, available for nested allocation.",
                ids.as_str()
            );
            return Ok(true);
        }
        if userns_registry_reap_if_dead(bpf, dir_fd, delegation.userns_inode)?
            == UserNamespaceReapStatus::Released
        {
            continue;
        }
        // Not only if it is alive: a dead ancestor that became the owner has no entry that could be released, and to try
        // that again would never end.
        log_debug!(
            "{} {candidate} unavailable: delegated to userns inode {} that can't be reclaimed (parent is {parent_userns_inode}).",
            ids.as_str(),
            delegation.userns_inode
        );
        return Ok(false);
    }
}

fn uid_is_available(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    candidate: u32,
    parent_userns_fd: BorrowedFd<'_>,
) -> Result<bool> {
    log_debug!("Checking if UID {candidate} is available.");
    let parent_userns_inode = fstat(parent_userns_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to fstat parent user namespace"))?
        .st_ino;
    for ids in [Ids::Uid, Ids::Gid] {
        if !registry_range_is_available(bpf, dir_fd, candidate, ids)? {
            return Ok(false);
        }
    }
    for ids in [Ids::Uid, Ids::Gid] {
        if !delegation_range_is_available(bpf, dir_fd, candidate, parent_userns_inode, ids)? {
            return Ok(false);
        }
    }

    // The user database knows nothing about other user namespaces. And for a container that is registered with machined it
    // would say that the ranges delegated to it are in use, which is not true inside of it.
    let is_ours = is_our_namespace(parent_userns_fd, NamespaceType::User).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if parent user namespace is our user namespace"
        )
    })?;
    if is_ours {
        match userdb_by_uid(candidate, None, UserDBFlags::AVOID_MULTIPLEXER) {
            Ok(_) => {
                log_debug!("UID {candidate} unavailable: known to userdb.");
                return Ok(false);
            }
            Err(Errno::ESRCH) => (),
            Err(e) => return Err(e),
        }
        match groupdb_by_gid(candidate, None, UserDBFlags::AVOID_MULTIPLEXER) {
            Ok(_) => {
                log_debug!("UID {candidate} unavailable: GID known to groupdb.");
                return Ok(false);
            }
            Err(Errno::ESRCH) => (),
            Err(e) => return Err(e),
        }
    }
    log_debug!("UID {candidate} is available.");
    Ok(true)
}

fn name_is_available(dir_fd: BorrowedFd<'_>, name: &str) -> Result<bool> {
    if userns_registry_name_exists(dir_fd, name)? {
        return Ok(false);
    }
    let user_name = format!("ns-{name}-0");
    match userdb_by_name(&user_name, None, UserDBFlags::AVOID_MULTIPLEXER) {
        Ok(_) => return Ok(false),
        Err(Errno::ESRCH) => (),
        Err(e) => return Err(e),
    }
    match groupdb_by_name(&user_name, None, UserDBFlags::AVOID_MULTIPLEXER) {
        Ok(_) => return Ok(false),
        Err(Errno::ESRCH) => (),
        Err(e) => return Err(e),
    }
    log_debug!("Namespace name '{name}' is available.");
    Ok(true)
}

/// Whether the user namespace is not registered yet. An entry of a dead one with the same inode number is removed.
fn inode_slot_is_available(
    dir_fd: BorrowedFd<'_>,
    userns_fd: BorrowedFd<'_>,
    bpf: Option<&UsernsRestrictBpf>,
    inode: u64,
) -> Result<bool> {
    let mut existing = match userns_registry_load_by_userns_inode(dir_fd, inode) {
        Ok(info) => info,
        Err(Errno::ENOENT) => return Ok(true),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to load existing registry entry"
            ));
        }
    };
    match userns_info_verify_fd(userns_fd, &existing) {
        Ok(()) => return Ok(false),
        Err(Errno::ESTALE) => (),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to verify user namespace identity"
            ));
        }
    }
    log_debug!(
        "Inode {inode} was reused by the kernel; cleaning up stale registry entry for namespace id {}.",
        existing.userns_id
    );
    userns_registry_release_by_info(bpf, dir_fd, &mut existing);
    Ok(true)
}

/// Picks a range of `size`, and takes it out of the candidates.
fn allocate_one(
    bpf: Option<&UsernsRestrictBpf>,
    dir_fd: BorrowedFd<'_>,
    name: Option<&str>,
    size: u32,
    parent_userns_fd: BorrowedFd<'_>,
    candidates: &mut UidRange,
) -> Result<u32> {
    const HASH_KEY: [u8; 16] = [
        0xd4, 0xd7, 0x33, 0xa7, 0x4d, 0xd3, 0x42, 0xcd, 0xaa, 0xe9, 0x45, 0xd0, 0xfb, 0xec, 0x79,
        0xee,
    ];
    let (uidmin, uidmax) = match size {
        UIDS_64K => (CONTAINER_UID_BASE_MIN, CONTAINER_UID_BASE_MAX),
        UIDS_1 => (DYNAMIC_UID_MIN, DYNAMIC_UID_MAX),
        // validate_target_and_size() lets no others through.
        _ => return Err(Errno::EINVAL),
    };
    let mut copy = candidates.clone();
    uid_range_clip(&mut copy, uidmin, uidmax)
        .map_err(|e| log_debug_errno!(e, "Failed to intersect UID range"))?;
    uid_range_partition(&mut copy, size);
    if uid_range_is_empty(&copy) {
        log_debug!("Relevant UID range not delegated, can't allocate.");
        return Err(Errno::EHOSTDOWN);
    }
    log_debug!(
        "Partitioned UID range into {} entries of size {size}",
        copy.entries.len()
    );

    // The same name gets the same range if possible.
    let mut idx = name.map_or_else(
        || u64::from(random_u32()),
        |name| siphash24_string(name, &HASH_KEY),
    );
    let mut n_tries = 100;
    let candidate = loop {
        if uid_range_is_empty(&copy) {
            log_debug!("All candidate UIDs already taken.");
            return Err(Errno::EBUSY);
        }
        n_tries -= 1;
        if n_tries == 0 {
            log_debug!("Try limit hit, no UIDs available.");
            return Err(Errno::EBUSY);
        }
        let candidate = copy.entries[(idx % copy.entries.len() as u64) as usize].start;
        // Only the first UID of each range is checked.
        let available =
            uid_is_available(bpf, dir_fd, candidate, parent_userns_fd).map_err(|e| {
                log_debug_errno!(e, "Can't determine if UID range {candidate} is available")
            })?;
        if available {
            break candidate;
        }
        log_debug!("UID range {candidate} already taken.");
        uid_range_remove(&mut copy, candidate, size);
        idx = u64::from(random_u32());
    };
    uid_range_remove(candidates, candidate, size);
    log_debug!("Allocating UID range {candidate}…{}", candidate + size - 1);
    Ok(candidate)
}

/// Finds ranges for the user namespace, and returns the lock of the registry, so that nobody else gets the same before the
/// entry is written.
///
/// `EBUSY` if all ranges we looked at are in use, `EEXIST` if the name is, `EDEADLK` if the user namespace is registered
/// already.
fn allocate_now(
    dir_fd: BorrowedFd<'_>,
    userns_fd: BorrowedFd<'_>,
    parent_userns_fd: BorrowedFd<'_>,
    bpf: Option<&UsernsRestrictBpf>,
    info: &mut UserNamespaceInfo,
) -> Result<OwnedFd> {
    let mut candidates =
        uid_range_load_userns_by_fd(parent_userns_fd, UidRangeUsernsMode::UidInside)
            .map_err(|e| log_debug_errno!(e, "Failed to read userns UID range"))?;
    log_debug!(
        "Parent user namespace exposes {} UID range(s) inside:",
        uid_range_entries(&candidates)
    );
    for e in &candidates.entries {
        log_debug!("  {}…{} (size {})", e.start, e.start + (e.nr - 1), e.nr);
    }

    let lock_fd = userns_registry_lock(dir_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to open nsresource registry lock file"))?;

    let n = userns_registry_per_uid(dir_fd, info.owner).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to determine number of currently registered user namespaces per UID {}",
            info.owner
        )
    })?;
    if n >= USERNS_PER_UID {
        log_debug!("User already registered {n} user namespaces, refusing.");
        return Err(Errno::EUSERS);
    }
    if !inode_slot_is_available(dir_fd, userns_fd, bpf, info.userns_inode)? {
        return Err(Errno::EDEADLK);
    }
    if !name_is_available(dir_fd, info.name.as_deref().unwrap_or_default())? {
        return Err(Errno::EEXIST);
    }

    // They are set already if the client maps its own user.
    if !uid_is_valid(info.start_uid) && !uid_is_valid(info.start_gid) {
        let candidate = allocate_one(
            bpf,
            dir_fd,
            info.name.as_deref(),
            info.size,
            parent_userns_fd,
            &mut candidates,
        )?;
        (info.start_uid, info.start_gid) = (candidate, candidate);
    }
    for delegate in &mut info.delegates {
        let candidate = allocate_one(
            bpf,
            dir_fd,
            None,
            delegate.size,
            parent_userns_fd,
            &mut candidates,
        )?;
        delegate.userns_inode = info.userns_inode;
        (delegate.start_uid, delegate.start_gid) = (candidate, candidate);
    }
    Ok(lock_fd)
}

fn write_userns_mappings(pidref: &PidRef, uidmap: &str, gidmap: &str) -> Result {
    for (file, map) in [("uid_map", uidmap), ("gid_map", gidmap)] {
        write_string_file(
            &format!("/proc/{}/{file}", pidref.pid),
            map,
            WriteStringFileFlags::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to write '{file}' file of user namespace"))?;
    }
    Ok(())
}

/// The content of uid_map or gid_map: the range itself, those delegated to the user namespace, and the foreign range.
/// Transient ranges have to be mapped 1:1 in the parent, or this would become confusing.
fn build_map(
    parent_userns_fd: BorrowedFd<'_>,
    ids: Ids,
    info: &UserNamespaceInfo,
    map_foreign: bool,
) -> Result<String> {
    let what = ids.as_str();
    let (start, target) = match ids {
        Ids::Uid => (info.start_uid, info.target_uid),
        Ids::Gid => (info.start_gid, info.target_gid),
    };
    let load = |mode| {
        uid_range_load_userns_by_fd_full(parent_userns_fd, mode, false)
            .map_err(|e| log_debug_errno!(e, "Failed to read userns {what} range"))
    };
    let (outside_range, inside_range) = (load(ids.outside())?, load(ids.inside())?);
    let translate = |id: u32| {
        uid_range_translate(&outside_range, &inside_range, id)
            .map_err(|e| log_debug_errno!(e, "Failed to translate {what} {id} to parent userns"))
    };
    let refuse = |kind: &str, id: u32, translated: u32| {
        log_debug!("{kind} {what} range not mapped 1:1 in parent userns ({id} -> {translated})");
        Err(Errno::ERANGE)
    };

    let first = translate(start)?;
    if uid_is_transient(start) && first != start {
        return refuse("Transient", start, first);
    }
    let mut map = format!("{target} {first} {}\n", info.size);
    log_debug!("{what} mapping: {target} {start} {}", info.size);

    for delegate in &info.delegates {
        let start = if ids == Ids::Gid {
            delegate.start_gid
        } else {
            delegate.start_uid
        };
        let first = translate(start)?;
        if first != start {
            return refuse("Delegated transient", start, first);
        }
        map += &format!("{start} {first} {}\n", delegate.size);
        log_debug!("{what} mapping: {start} {first} {}", delegate.size);
    }
    if map_foreign {
        let first = translate(FOREIGN_UID_MIN)?;
        if first != FOREIGN_UID_MIN {
            return refuse("Foreign", FOREIGN_UID_MIN, first);
        }
        map += &format!("{FOREIGN_UID_MIN} {first} {UIDS_64K}\n");
    }
    Ok(map)
}

fn exit_child(code: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(code) }
}

fn write_userns(
    userns_fd: BorrowedFd<'_>,
    parent_userns_fd: BorrowedFd<'_>,
    info: &UserNamespaceInfo,
    map_foreign: bool,
) -> Result {
    let efd = EventFd::from_flags(EfdFlags::EFD_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to allocate eventfd()"))?;

    // The files are in the directory of a process, so there has to be one in the user namespace.
    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL | ForkFlags::LOG;
    let pidref = match pidref_safe_fork("(sd-userns)", flags)? {
        ForkResult::Child(_) => {
            if let Err(e) = setns(userns_fd, CloneFlags::CLONE_NEWUSER) {
                log_error_errno!(e, "Failed to join user namespace");
                exit_child(libc::EXIT_FAILURE);
            }
            if let Err(e) = efd.write(1) {
                log_error_errno!(e, "Failed to ping event fd");
                exit_child(libc::EXIT_FAILURE);
            }
            loop {
                nix::unistd::pause();
            }
        }
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
    };
    efd.read()
        .map_err(|e| log_error_errno!(e, "Failed to wait for event fd"))?;

    let uidmap = build_map(parent_userns_fd, Ids::Uid, info, map_foreign)?;
    let gidmap = build_map(parent_userns_fd, Ids::Gid, info, map_foreign)?;

    let is_ours = is_our_namespace(parent_userns_fd, NamespaceType::User).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if parent user namespace refers to our own user namespace"
        )
    })?;
    if is_ours {
        return write_userns_mappings(&pidref.pidref, &uidmap, &gidmap);
    }

    // The kernel insists that the files are written from the user namespace or its parent.
    if let ForkResult::Child(_) = pidref_safe_fork("(sd-userns)", flags | ForkFlags::WAIT)? {
        if let Err(e) = setns(parent_userns_fd, CloneFlags::CLONE_NEWUSER) {
            log_error_errno!(e, "Failed to join parent user namespace");
            exit_child(libc::EXIT_FAILURE);
        }
        let r = write_userns_mappings(&pidref.pidref, &uidmap, &gidmap);
        exit_child(if r.is_ok() {
            libc::EXIT_SUCCESS
        } else {
            libc::EXIT_FAILURE
        });
    }
    log_debug!("Successfully configured user namespace.");
    Ok(())
}

/// The manager tells us whether it could set up the BPF programs. Without them nobody gets a user namespace from us.
fn test_userns_api_support(link: &Link) -> Result {
    let supported = getenv_bool("NSRESOURCE_API")
        .map_err(|e| log_error_errno!(e, "Failed to parse $NSRESOURCE_API"))?;
    if !supported {
        link.error(
            "io.systemd.NamespaceResource.UserNamespaceInterfaceNotSupported",
            Value::NULL,
        )?;
    }
    Ok(())
}

/// Makes up a name. It has to be the same when we are called again after polkit was asked, hence the cookie of the
/// connection and not a random number.
fn hash_name(link: &Link, name: &str) -> String {
    let cookie = link
        .fds()
        // SAFETY: the link keeps its descriptors open while we use it.
        .and_then(|(fd, _)| socket_get_cookie(unsafe { BorrowedFd::borrow_raw(fd) }))
        .unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to determine connection cookie, ignoring");
            0
        });
    let mut h = Siphash::new(&[
        0xed, 0x3a, 0xbb, 0x01, 0x3a, 0x14, 0x4b, 0xb3, 0x8a, 0x63, 0xa4, 0xad, 0xba, 0x2d, 0xc9,
        0x0a,
    ]);
    h.compress(cookie.to_ne_bytes());
    h.compress_string(name);
    format!("{:016x}", h.finalize())
}

/// Such that it fits into utmpx even with the prefix `ns-` and a suffix like `-65535`.
fn shorten_name(name: &str) -> String {
    const MAX: usize = libc::__UT_NAMESIZE - "ns-".len() - "-65536".len() - 1;
    name[..name.floor_char_boundary(MAX)].to_owned()
}

/// The name under which the user namespace will be known. That of others than root begins with their UID, so that they
/// cannot take the names of each other.
fn validate_name(link: &Link, name: &str, mangle: bool) -> Result<String> {
    let peer_uid = link.peer_uid()?;
    let full = if peer_uid == 0 {
        name.to_owned()
    } else {
        format!("{peer_uid}-{name}")
    };
    if userns_name_is_valid(&full) {
        return Ok(full);
    }
    if !mangle {
        link.error_invalid_parameter_name("name")?;
    }
    let short = shorten_name(&full);
    if userns_name_is_valid(&short) {
        return Ok(short);
    }
    // Shorter was not enough, it may be empty for example.
    if peer_uid == 0 {
        return Ok(hash_name(link, name));
    }
    let hashed = format!("{peer_uid}-{}", hash_name(link, name));
    if !userns_name_is_valid(&hashed) {
        link.error_invalid_parameter_name("name")?;
    }
    Ok(hashed)
}

fn validate_target_and_size(
    link: &Link,
    target: u32,
    size: u32,
    kind: AllocateUserRangeType,
) -> Result {
    if kind == AllocateUserRangeType::Self_ {
        if size != 1 {
            return link.error_invalid_parameter_name("size");
        }
        if !matches!(target, UID_INVALID | 0) {
            return link.error_invalid_parameter_name("target");
        }
    } else {
        if !matches!(size, 1 | 0x10000) {
            return link.error_invalid_parameter_name("size");
        }
        if !uid_is_valid(target) || target > u32::MAX - size {
            return link.error_invalid_parameter_name("target");
        }
    }
    Ok(())
}

fn owner_uid(ns_fd: BorrowedFd<'_>) -> Result<libc::uid_t> {
    let mut uid = UID_INVALID;
    // SAFETY: the kernel writes a uid_t.
    Errno::result(unsafe { libc::ioctl(ns_fd.as_raw_fd(), libc::NS_GET_OWNER_UID, &raw mut uid) })?;
    Ok(uid)
}

#[derive(Clone, Copy)]
enum Related {
    Parent,
    /// The user namespace that it belongs to.
    Owner,
}

fn related_namespace(ns_fd: BorrowedFd<'_>, which: Related) -> Result<OwnedFd> {
    let request = match which {
        Related::Parent => libc::NS_GET_PARENT,
        Related::Owner => libc::NS_GET_USERNS,
    };
    // SAFETY: neither of the two requests reads or writes memory of ours.
    let fd = Errno::result(unsafe { libc::ioctl(ns_fd.as_raw_fd(), request) })?;
    // SAFETY: the kernel made this descriptor for us, nobody else knows it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn validate_userns(link: &Link, userns_fd: BorrowedFd<'_>) -> Result {
    const PARAMETER: &str = "userNamespaceFileDescriptor";
    fd_verify_safe_flags(userns_fd)
        .map_err(|e| log_debug_errno!(e, "User namespace file descriptor has unsafe flags set"))?;
    let is_userns = fd_is_namespace(userns_fd, Some(NamespaceType::User)).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if user namespace fd is actually a user namespace"
        )
    })?;
    if !is_userns {
        return link.error_invalid_parameter_name(PARAMETER);
    }
    let is_ours = is_our_namespace(userns_fd, NamespaceType::User).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if user namespace fd refers to our own user namespace"
        )
    })?;
    if is_ours {
        return link.error_invalid_parameter_name(PARAMETER);
    }
    let peer_uid = link
        .peer_uid()
        .map_err(|e| log_debug_errno!(e, "Failed to acquire peer UID"))?;
    if peer_uid != 0 {
        let owner_uid = owner_uid(userns_fd)
            .map_err(|e| log_debug_errno!(e, "Failed to get owner UID of user namespace"))?;
        if owner_uid != peer_uid {
            return link.error_invalid_parameter_name(PARAMETER);
        }
    }
    Ok(())
}

fn validate_userns_is_empty(link: &Link, userns_fd: BorrowedFd<'_>) -> Result {
    for ids in [Ids::Uid, Ids::Gid] {
        let range = uid_range_load_userns_by_fd(userns_fd, ids.outside())
            .map_err(|e| log_debug_errno!(e, "Failed to read userns {} range", ids.as_str()))?;
        if !uid_range_is_empty(&range) {
            return link.error_invalid_parameter_name("userNamespaceFileDescriptor");
        }
    }
    Ok(())
}

/// Asks polkit. Without it unprivileged clients may do this. False if the method will be called again.
fn verify_polkit(
    c: &mut Context,
    link: &Link,
    action: &str,
    details: &[(&str, &str)],
) -> Result<bool> {
    let action = format!("io.systemd.namespace-resource.{action}");
    let flags = PolkitFlags::DEFAULT_ALLOW;
    Ok(varlink_verify_polkit_async_full(c, link, None, &action, details, None, flags)?.is_some())
}

fn install_bpf(c: &mut Context) -> Result {
    if c.bpf.is_none() {
        c.bpf = Some(userns_restrict_install(true)?);
    }
    Ok(())
}

/// Has the service manager keep the descriptor for our manager.
fn fdstore_push(userns_inode: u64, fd: BorrowedFd<'_>) -> Result {
    sd_pid_notify_with_fds(
        0,
        false,
        format!("FDSTORE=1\nFDNAME=userns-{userns_inode}\n"),
        &[fd],
    )
    .map(drop)
}

fn query_userns_id(userns_fd: BorrowedFd<'_>) -> u64 {
    userns_get_id(userns_fd).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to query userns ID, ignoring");
        0
    })
}

fn dispatch_allocate_user_range_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<AllocateUserRangeType>,
) -> Result {
    dispatch_enum(name, v, flags, target, AllocateUserRangeType::from_string)
}

struct AllocateParameters {
    name: Option<String>,
    kind: Option<AllocateUserRangeType>,
    size: u32,
    target: u32,
    userns_fd_idx: u32,
    mangle_name: bool,
    delegate_container_ranges: u32,
    map_foreign: bool,
}

fn allocate_parameters(link: &Link, parameters: &Value) -> Result<AllocateParameters> {
    let mut p = AllocateParameters {
        name: None,
        kind: None,
        size: u32::MAX,
        target: UID_INVALID,
        userns_fd_idx: u32::MAX,
        mangle_name: false,
        delegate_container_ranges: 0,
        map_foreign: false,
    };
    link.dispatch(
        parameters,
        dispatch_table! { AllocateParameters;
            "name",                        VariantType::String,  dispatch_string,                   name,                      MANDATORY;
            "size",                        _,                    dispatch_uint32,                   size,                      MANDATORY;
            "target",                      _,                    dispatch_uid_gid,                  target,                    0;
            "userNamespaceFileDescriptor", _,                    dispatch_uint32,                   userns_fd_idx,             MANDATORY;
            "mangleName",                  VariantType::Boolean, dispatch_bool,                     mangle_name,               0;
            "type",                        VariantType::String,  dispatch_allocate_user_range_type, kind,                      0;
            "delegateContainerRanges",     _,                    dispatch_uint32,                   delegate_container_ranges, 0;
            "mapForeign",                  _,                    dispatch_bool,                     map_foreign,               0;
        },
        &mut p,
    )?;
    Ok(p)
}

fn vl_method_allocate_user_range(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    test_userns_api_support(link)?;
    let mut p = allocate_parameters(link, parameters)?;
    let kind = p.kind.unwrap_or(AllocateUserRangeType::Managed);
    let is_self = kind == AllocateUserRangeType::Self_;
    if !is_self && p.target == UID_INVALID {
        p.target = 0;
    }

    let userns_name = validate_name(link, p.name.as_deref().unwrap_or_default(), p.mangle_name)?;
    validate_target_and_size(link, p.target, p.size, kind)?;
    if p.delegate_container_ranges as usize > USER_NAMESPACE_DELEGATIONS_MAX {
        return link.error(
            "io.systemd.NamespaceResource.TooManyDelegations",
            Value::NULL,
        );
    }

    let userns_fd = link.peek_dup_fd(p.userns_fd_idx as usize).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to take user namespace fd from Varlink connection"
        )
    })?;
    let userns_fd = userns_fd.as_fd();
    validate_userns(link, userns_fd)?;
    validate_userns_is_empty(link, userns_fd)?;
    let userns_inode = fstat(userns_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to fstat() user namespace fd"))?
        .st_ino;
    let parent_userns_fd = related_namespace(userns_fd, Related::Parent)
        .map_err(|e| log_debug_errno!(e, "Failed to get parent user namespace"))?;
    let parent_userns_fd = parent_userns_fd.as_fd();
    let (peer_uid, peer_gid) = (link.peer_uid()?, link.peer_gid()?);

    log_debug!(
        "Processing AllocateUserRange request: name='{userns_name}' type={} peer={peer_uid}:{peer_gid} userns={userns_inode} parent_userns={} size={} delegates={} mapForeign={}",
        kind.to_string(),
        fstat(parent_userns_fd).map_or(0, |st| st.st_ino),
        p.size,
        p.delegate_container_ranges,
        if p.map_foreign { "yes" } else { "no" }
    );

    if !verify_polkit(
        c,
        link,
        "allocate-user-namespace",
        &[("name", &userns_name)],
    )? {
        return Ok(());
    }
    install_bpf(c)?;
    let registry_dir_fd = userns_registry_open_fd()?;

    let mut info = UserNamespaceInfo {
        name: Some(userns_name),
        owner: peer_uid,
        userns_inode,
        userns_id: query_userns_id(userns_fd),
        size: p.size,
        target_uid: p.target,
        target_gid: p.target,
        // So that the manager can set this up again after the BPF maps were replaced.
        setgroups_deny: Some(is_self),
        ..Default::default()
    };
    if is_self {
        (info.start_uid, info.start_gid) = (peer_uid, peer_gid);
        // write_userns() translates these for the parent, but not where they are to be mapped to.
        if p.target == UID_INVALID {
            let translate = |mode, id, what: &str| {
                uid_range_translate_userns_fd(parent_userns_fd, mode, id).map_err(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to translate {what} {id} to parent user namespace"
                    )
                })
            };
            info.target_uid = translate(UidRangeUsernsMode::UidOutside, peer_uid, "UID")?;
            info.target_gid = translate(UidRangeUsernsMode::GidOutside, peer_gid, "GID")?;
        }
    }
    let delegate = DelegatedUserNamespaceInfo {
        size: UIDS_64K,
        ..Default::default()
    };
    info.delegates = vec![delegate; p.delegate_container_ranges as usize];

    let dir_fd = registry_dir_fd.as_fd();
    let lock_fd = match allocate_now(
        dir_fd,
        userns_fd,
        parent_userns_fd,
        c.bpf.as_ref(),
        &mut info,
    ) {
        Ok(lock_fd) => lock_fd,
        Err(e) => {
            let id = match e {
                Errno::EHOSTDOWN => "DynamicRangeUnavailable",
                Errno::EBUSY => "NoDynamicRange",
                Errno::EDEADLK => "UserNamespaceExists",
                Errno::EEXIST => "NameExists",
                e => return Err(e),
            };
            return link.error(&format!("io.systemd.NamespaceResource.{id}"), Value::NULL);
        }
    };
    userns_registry_store(dir_fd, &info)?;

    let set_up = |lock_fd: OwnedFd| {
        let bpf = c.bpf.as_ref().ok_or(Errno::ENOTRECOVERABLE)?;
        bpf.register_by_fd(userns_fd)?;
        // /proc/PID/setgroups would concern user namespaces below this one as well.
        if is_self {
            bpf.setgroups_deny_by_fd(userns_fd)?;
        }
        write_userns(userns_fd, parent_userns_fd, &info, p.map_foreign)?;
        drop(lock_fd);
        fdstore_push(userns_inode, userns_fd)
    };
    finish_registration(link, dir_fd, &info, set_up(lock_fd))
}

/// Replies with the name of the user namespace, which may not be the one that was asked for. If something failed the entry
/// is removed again. What is in the BPF maps stays until the kernel says that the inode is gone.
fn finish_registration(
    link: &Link,
    dir_fd: BorrowedFd<'_>,
    info: &UserNamespaceInfo,
    r: Result,
) -> Result {
    if let Err(e) = r {
        let _ = userns_registry_remove(dir_fd, info);
        return Err(e);
    }
    link.reply(Builder::new().string("name", info.name.as_deref()))
}

/// For user namespaces that the client has set up itself: they must not map anybody but the client.
fn validate_userns_is_safe(link: &Link, userns_fd: BorrowedFd<'_>) -> Result {
    let refuse = || link.error_invalid_parameter_name("userNamespaceFileDescriptor");
    let load = |mode, what: &str| {
        uid_range_load_userns_by_fd(userns_fd, mode)
            .map_err(|e| log_debug_errno!(e, "Failed to read userns {what}"))
    };
    let outside_range = load(UidRangeUsernsMode::UidOutside, "UID range")?;
    if uid_range_is_empty(&outside_range) {
        return refuse();
    }
    let outside_range_gid = load(UidRangeUsernsMode::GidOutside, "GID range")?;
    if !uid_range_equal(&outside_range, &outside_range_gid) {
        return refuse();
    }
    let inside_range = load(UidRangeUsernsMode::UidInside, "contents")?;
    if uid_range_size(&outside_range) != uid_range_size(&inside_range) {
        log_debug!("Uh, inside and outside UID range sizes don't match.");
        return Err(Errno::ENOTRECOVERABLE);
    }
    let inside_range_gid = load(UidRangeUsernsMode::GidInside, "contents")?;
    if !uid_range_equal(&inside_range, &inside_range_gid) {
        return refuse();
    }
    let (peer_uid, peer_gid) = (link.peer_uid()?, link.peer_gid()?);
    if outside_range.entries[0].start != peer_uid || outside_range_gid.entries[0].start != peer_gid
    {
        return refuse();
    }
    // With more than one user the first one has to be root.
    if uid_range_size(&outside_range) > 1 && inside_range.entries[0].start != 0 {
        return refuse();
    }
    Ok(())
}

struct RegisterParameters {
    name: Option<String>,
    userns_fd_idx: u32,
    mangle_name: bool,
}

fn vl_method_register_user_namespace(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    test_userns_api_support(link)?;
    let mut p = RegisterParameters {
        name: None,
        userns_fd_idx: u32::MAX,
        mangle_name: false,
    };
    link.dispatch(
        parameters,
        dispatch_table! { RegisterParameters;
            "name",                        VariantType::String,  dispatch_string, name,          MANDATORY;
            "userNamespaceFileDescriptor", _,                    dispatch_uint32, userns_fd_idx, MANDATORY;
            "mangleName",                  VariantType::Boolean, dispatch_bool,   mangle_name,   0;
        },
        &mut p,
    )?;
    let userns_name = validate_name(link, p.name.as_deref().unwrap_or_default(), p.mangle_name)?;
    let userns_fd = link.peek_dup_fd(p.userns_fd_idx as usize)?;
    let userns_fd = userns_fd.as_fd();
    validate_userns(link, userns_fd)?;
    validate_userns_is_safe(link, userns_fd)?;
    let userns_inode = fstat(userns_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to fstat() user namespace fd"))?
        .st_ino;
    let peer_uid = link.peer_uid()?;
    if !verify_polkit(
        c,
        link,
        "register-user-namespace",
        &[("name", &userns_name)],
    )? {
        return Ok(());
    }
    install_bpf(c)?;

    let registry_dir_fd = userns_registry_open_fd()?;
    let dir_fd = registry_dir_fd.as_fd();
    let _lock_fd = lock_registry(dir_fd)?;
    if !inode_slot_is_available(dir_fd, userns_fd, c.bpf.as_ref(), userns_inode)? {
        return link.error(
            "io.systemd.NamespaceResource.UserNamespaceExists",
            Value::NULL,
        );
    }
    if !name_is_available(dir_fd, &userns_name)? {
        return link.error("io.systemd.NamespaceResource.NameExists", Value::NULL);
    }
    let info = UserNamespaceInfo {
        name: Some(userns_name),
        owner: peer_uid,
        userns_inode,
        userns_id: query_userns_id(userns_fd),
        ..Default::default()
    };
    userns_registry_store(dir_fd, &info)
        .map_err(|e| log_debug_errno!(e, "Failed to update userns registry"))?;

    let bpf = c.bpf.as_ref().ok_or(Errno::ENOTRECOVERABLE)?;
    let r = bpf
        .register_by_fd(userns_fd)
        .and_then(|()| fdstore_push(userns_inode, userns_fd));
    finish_registration(link, dir_fd, &info, r)
}

fn lock_registry(dir_fd: BorrowedFd<'_>) -> Result<OwnedFd> {
    userns_registry_lock(dir_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to open nsresource registry lock file"))
}

/// The entry of a user namespace that has to be registered already.
fn load_registered(
    link: &Link,
    dir_fd: BorrowedFd<'_>,
    userns_fd: BorrowedFd<'_>,
    userns_inode: u64,
) -> Result<UserNamespaceInfo> {
    let not_registered = || {
        error(
            link,
            "io.systemd.NamespaceResource.UserNamespaceNotRegistered",
        )
    };
    let info = userns_registry_load_by_userns_inode(dir_fd, userns_inode).map_err(|e| {
        if e == Errno::ENOENT {
            not_registered()
        } else {
            e
        }
    })?;
    userns_info_verify_fd(userns_fd, &info).map_err(|e| {
        if e == Errno::ESTALE {
            not_registered()
        } else {
            log_debug_errno!(e, "Failed to verify user namespace identity")
        }
    })?;
    Ok(info)
}

struct AddFdParameters {
    userns_fd_idx: u32,
    fd_idx: u32,
}

impl Default for AddFdParameters {
    fn default() -> Self {
        Self {
            userns_fd_idx: u32::MAX,
            fd_idx: u32::MAX,
        }
    }
}

/// There is no list of allowed mounts any more: the BPF programs decide by the ID that would be recorded on disk. For
/// older clients the call is still accepted and checked, and the mount kept open as before.
fn vl_method_add_mount_to_user_namespace(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    test_userns_api_support(link)?;
    varlink_check_privileged_peer(link)?;
    let mut p = AddFdParameters::default();
    link.dispatch(
        parameters,
        dispatch_table! { AddFdParameters;
            "userNamespaceFileDescriptor", _, dispatch_uint32, userns_fd_idx, MANDATORY;
            "mountFileDescriptor",         _, dispatch_uint32, fd_idx,        MANDATORY;
        },
        &mut p,
    )?;
    let userns_fd = link.peek_dup_fd(p.userns_fd_idx as usize)?;
    let userns_fd = userns_fd.as_fd();
    validate_userns(link, userns_fd)?;
    let userns_inode = fstat(userns_fd)?.st_ino;
    let mount_fd = link.peek_dup_fd(p.fd_idx as usize)?;
    fd_verify_safe_flags_full(mount_fd.as_fd(), OFlag::O_PATH | OFlag::O_DIRECTORY)
        .map_err(|e| log_debug_errno!(e, "Mount file descriptor has unsafe flags set"))?;
    fd_verify_directory(mount_fd.as_fd())?;
    let mnt_id = path_get_mnt_id_at(mount_fd.as_fd(), "")?;
    if !verify_polkit(c, link, "delegate-mount", &[])? {
        return Ok(());
    }

    let registry_dir_fd = userns_registry_open_fd()?;
    let _lock_fd = lock_registry(registry_dir_fd.as_fd())?;
    let info = load_registered(link, registry_dir_fd.as_fd(), userns_fd, userns_inode)?;
    install_bpf(c)?;
    fdstore_push(userns_inode, mount_fd.as_fd())?;

    let name = info.name.as_deref().unwrap_or_default();
    if info.size > 0 {
        log_debug!(
            "Delegated mount {mnt_id} to user namespace {userns_inode} ('{name}' @ UID {})",
            info.start_uid
        );
    } else {
        log_debug!("Delegated mount {mnt_id} to user namespace {userns_inode} ('{name}')");
    }
    link.reply(Builder::new())
}

fn validate_cgroup(link: &Link, fd: BorrowedFd<'_>) -> Result<u64> {
    fd_verify_safe_flags_full(fd, OFlag::O_DIRECTORY)
        .map_err(|e| log_debug_errno!(e, "Control group file descriptor has unsafe flags set"))?;
    fd_verify_directory(fd).map_err(|e| {
        log_debug_errno!(e, "Verification that cgroup fd refers to directory failed")
    })?;
    let is_cgroup = fd_is_fs_type(fd, CGROUP2_SUPER_MAGIC).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to check if cgroup fd actually refers to cgroupfs"
        )
    })?;
    if !is_cgroup {
        link.error_invalid_parameter_name("controlGroupFileDescriptor")?;
    }
    fd_to_handle_u64(fd).map_err(|e| log_debug_errno!(e, "Failed to read cgroup ID from cgroupfs"))
}

fn vl_method_add_cgroup_to_user_namespace(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    test_userns_api_support(link)?;
    let mut p = AddFdParameters::default();
    link.dispatch(
        parameters,
        dispatch_table! { AddFdParameters;
            "userNamespaceFileDescriptor", _, dispatch_uint32, userns_fd_idx, MANDATORY;
            "controlGroupFileDescriptor",  _, dispatch_uint32, fd_idx,        MANDATORY;
        },
        &mut p,
    )?;
    let userns_fd = link.peek_dup_fd(p.userns_fd_idx as usize).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to take user namespace fd from Varlink connection"
        )
    })?;
    let userns_fd = userns_fd.as_fd();
    validate_userns(link, userns_fd)?;
    let userns_inode = fstat(userns_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to fstat() user namespace fd"))?
        .st_ino;
    let cgroup_fd = link
        .peek_dup_fd(p.fd_idx as usize)
        .map_err(|e| log_debug_errno!(e, "Failed to take cgroup fd from Varlink connection"))?;
    let cgroup_id = validate_cgroup(link, cgroup_fd.as_fd())?;
    let cgroup_st =
        fstat(&cgroup_fd).map_err(|e| log_debug_errno!(e, "Failed to fstat() cgroup fd"))?;
    if !verify_polkit(c, link, "delegate-cgroup", &[])? {
        return Ok(());
    }

    let registry_dir_fd = userns_registry_open_fd()?;
    let _lock_fd = userns_registry_lock(registry_dir_fd.as_fd())?;
    let mut info = load_registered(link, registry_dir_fd.as_fd(), userns_fd, userns_inode)?;
    if info.size == 0 {
        return link.error(
            "io.systemd.NamespaceResource.UserNamespaceWithoutUserRange",
            Value::NULL,
        );
    }
    if info.cgroups.contains(&cgroup_id) {
        return link.error(
            "io.systemd.NamespaceResource.ControlGroupAlreadyAdded",
            Value::NULL,
        );
    }
    if info.cgroups.len() > USER_NAMESPACE_CGROUPS_DELEGATE_MAX {
        return link.error(
            "io.systemd.NamespaceResource.TooManyControlGroups",
            Value::NULL,
        );
    }
    // Both the user namespace and the cgroup have to be the client's, unless that is root.
    let peer_uid = link
        .peer_uid()
        .map_err(|e| log_debug_errno!(e, "Failed to get connection peer"))?;
    if peer_uid != 0 && (peer_uid != info.owner || cgroup_st.st_uid != info.owner) {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }

    info.add_cgroup(cgroup_id);
    userns_registry_store(registry_dir_fd.as_fd(), &info)?;
    let (uid, gid) = (
        Some(Uid::from_raw(info.start_uid)),
        Some(Gid::from_raw(info.start_gid)),
    );
    fchown(&cgroup_fd, uid, gid)
        .map_err(|e| log_debug_errno!(e, "Failed to change ownership of cgroup"))?;
    fchmod(&cgroup_fd, Mode::from_bits_truncate(0o755))
        .map_err(|e| log_debug_errno!(e, "Failed to change access mode of cgroup"))?;
    for attr in ["cgroup.procs", "cgroup.subtree_control", "cgroup.threads"] {
        let _ = fchmodat(
            &cgroup_fd,
            attr,
            Mode::from_bits_truncate(0o644),
            FchmodatFlags::NoFollowSymlink,
        );
        let _ = fchownat(&cgroup_fd, attr, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW);
    }
    log_debug!(
        "Granting ownership to cgroup {cgroup_id} to userns {userns_inode} ('{}' @ UID {})",
        info.name.as_deref().unwrap_or_default(),
        info.start_uid
    );
    link.reply(Builder::new())
}

fn hash_ifname_id(info: &UserNamespaceInfo, ifname: Option<&str>) -> u64 {
    let mut state = Siphash::new(&[
        0xc4, 0x6c, 0x96, 0xe8, 0xad, 0x37, 0x4d, 0x5f, 0xa1, 0xae, 0xfe, 0x70, 0x40, 0xed, 0x41,
        0x5f,
    ]);
    state.compress_string(info.name.as_deref().unwrap_or_default());
    state.compress_byte(0);
    state.compress_string(ifname.unwrap_or_default());
    state.finalize()
}

fn hash_ether_addr(info: &UserNamespaceInfo, ifname: Option<&str>, n: u64) -> EtherAddr {
    let mut state = Siphash::new(&[
        0x36, 0xaa, 0xd1, 0x69, 0xc7, 0xe5, 0x4c, 0xaa, 0x1e, 0xb2, 0x9e, 0xb3, 0x3a, 0x6b, 0xd4,
        0x71,
    ]);
    state.compress_string(info.name.as_deref().unwrap_or_default());
    state.compress_byte(0);
    state.compress_string(ifname.unwrap_or_default());
    state.compress_byte(0);
    state.compress_u64(n);
    let mut addr = EtherAddr::default();
    let len = addr.len();
    addr.copy_from_slice(&state.finalize().to_le_bytes()[..len]);
    ether_addr_mark_random(&mut addr);
    addr
}

fn create_veth(
    netns_fd: BorrowedFd<'_>,
    ifname_host: &str,
    altifname_host: &str,
    mac_host: &EtherAddr,
    ifname_namespace: &str,
    mac_namespace: &EtherAddr,
) -> Result {
    log_debug!(
        "Creating veth link on host {ifname_host} ({altifname_host}) with address {} to container as {ifname_namespace} with address {}",
        ether_addr_to_string(mac_host),
        ether_addr_to_string(mac_namespace)
    );
    let rtnl = Netlink::open()
        .map_err(|e| log_error_errno!(e, "Failed to allocation netlink connection"))?;
    let message = || {
        let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 0)?;
        m.append_string(IFLA_IFNAME, ifname_host)?;
        m.append_ether_addr(IFLA_ADDRESS, mac_host)?;
        m.open_container(IFLA_LINKINFO)?;
        m.open_container_union(IFLA_INFO_DATA, "veth")?;
        m.open_container(VETH_INFO_PEER)?;
        m.append_string(IFLA_IFNAME, ifname_namespace)?;
        m.append_ether_addr(IFLA_ADDRESS, mac_namespace)?;
        m.append_u32(IFLA_NET_NS_FD, netns_fd.as_raw_fd() as u32)?;
        m.close_container()?;
        m.close_container()?;
        m.close_container()?;
        Ok(m)
    };
    let mut m =
        message().map_err(|e: Errno| log_error_errno!(e, "Failed to allocate netlink message"))?;
    rtnl.call(&mut m, 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to add new veth interfaces ({ifname_host}:{ifname_namespace})"
        )
    })?;
    set_alternative_name(rtnl, ifname_host, altifname_host);
    Ok(())
}

fn set_alternative_name(rtnl: Netlink, ifname_host: &str, altifname_host: &str) {
    if let Err(e) =
        rtnl_set_link_alternative_names_by_ifname(&mut Some(rtnl), ifname_host, &[altifname_host])
    {
        log_warning_errno!(
            e,
            "Failed to set alternative interface name to '{altifname_host}', ignoring"
        );
    }
}

fn ether_addr_to_string(addr: &EtherAddr) -> String {
    addr.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn create_tap(
    userns_fd: BorrowedFd<'_>,
    ifname_host: &str,
    altifname_host: &str,
    mac_host: &EtherAddr,
) -> Result<OwnedFd> {
    const TUN: &str = "/dev/net/tun";
    if !ifname_valid(ifname_host) {
        log_error!("Invalid interface name: {ifname_host}");
        return Err(Errno::EINVAL);
    }
    log_debug!(
        "Creating tap link on host {ifname_host} ({altifname_host}) with address {}",
        ether_addr_to_string(mac_host)
    );
    let rtnl = Netlink::open()
        .map_err(|e| log_error_errno!(e, "Failed to allocate netlink connection"))?;
    let uid = userns_get_base_uid(userns_fd)
        .map_err(|e| log_error_errno!(e, "Failed to get namespace base UID/GID"))?;
    let fd = open(TUN, OFlag::O_RDWR | OFlag::O_CLOEXEC, Mode::empty()).map_err(|e| {
        if e == Errno::ENOENT {
            log_error!("Network tap device node {TUN} not found, cannot create network interface.");
            Errno::EOPNOTSUPP
        } else {
            log_error_errno!(e, "Failed to open {TUN}")
        }
    })?;

    // SAFETY: a structure of numbers and arrays of them, for which all zero is valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    ifr.ifr_ifru.ifru_flags =
        (libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR) as libc::c_short;
    // A valid name is shorter than the field, so a NUL byte remains after it.
    for (d, s) in ifr.ifr_name.iter_mut().zip(ifname_host.bytes()) {
        *d = s as libc::c_char;
    }
    // SAFETY: the kernel copies an ifreq from the address and writes one back, which is why it is mutable.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TUNSETIFF as _, &raw mut ifr) };
    Errno::result(r).map_err(|e| log_error_errno!(e, "TUNSETIFF failed"))?;
    // SAFETY: the argument is a number, not an address.
    let r = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            libc::TUNSETOWNER as _,
            libc::c_ulong::from(uid),
        )
    };
    Errno::result(r).map_err(|e| log_error_errno!(e, "TUNSETOWNER failed"))?;
    set_alternative_name(rtnl, ifname_host, altifname_host);
    Ok(fd)
}

fn validate_netns(link: &Link, userns_fd: BorrowedFd<'_>, netns_fd: BorrowedFd<'_>) -> Result {
    let refuse = || link.error_invalid_parameter_name("networkNamespaceFileDescriptor");
    fd_verify_safe_flags(netns_fd).map_err(|e| {
        log_debug_errno!(e, "Network namespace file descriptor has unsafe flags set")
    })?;
    if !fd_is_namespace(netns_fd, Some(NamespaceType::Net))? {
        return refuse();
    }
    if is_our_namespace(netns_fd, NamespaceType::Net)? {
        return refuse();
    }
    // It has to belong to the user namespace.
    let owner_userns_fd = related_namespace(netns_fd, Related::Owner)?;
    if !inode_same_at(
        owner_userns_fd.as_fd(),
        "",
        userns_fd,
        "",
        libc::AT_EMPTY_PATH,
    )? {
        return refuse();
    }
    let peer_uid = link.peer_uid()?;
    if peer_uid != 0 && owner_uid(owner_userns_fd.as_fd())? != peer_uid {
        return refuse();
    }
    Ok(())
}

struct AddNetworkParameters {
    userns_fd_idx: u32,
    netns_fd_idx: u32,
    ifname: Option<String>,
    mode: Option<String>,
}

/// An interface in a network namespace needs one, and a tap device has neither that nor a name in it.
fn validate_mode(link: &Link, mode: &str, ifname: Option<&str>, has_netns: bool) -> Result {
    match mode {
        "veth" if !has_netns => {
            return link.error_invalid_parameter_name("networkNamespaceFileDescriptor");
        }
        "veth" => (),
        "tap" if ifname.is_some() => {
            return link.error_invalid_parameter_name("namespaceInterfaceName");
        }
        "tap" if has_netns => {
            return link.error_invalid_parameter_name("networkNamespaceFileDescriptor");
        }
        "tap" => (),
        _ => return link.error_invalid_parameter_name("mode"),
    }
    Ok(())
}

fn vl_method_add_netif_to_user_namespace(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    test_userns_api_support(link)?;
    let mut p = AddNetworkParameters {
        userns_fd_idx: u32::MAX,
        netns_fd_idx: u32::MAX,
        ifname: None,
        mode: None,
    };
    link.dispatch(
        parameters,
        dispatch_table! { AddNetworkParameters;
            "userNamespaceFileDescriptor",    _,                   dispatch_uint32, userns_fd_idx, MANDATORY;
            "networkNamespaceFileDescriptor", _,                   dispatch_uint32, netns_fd_idx,  0;
            "namespaceInterfaceName",         VariantType::String, dispatch_string, ifname,        0;
            "mode",                           VariantType::String, dispatch_string, mode,          MANDATORY;
        },
        &mut p,
    )?;
    let userns_fd = link.peek_dup_fd(p.userns_fd_idx as usize)?;
    let userns_fd = userns_fd.as_fd();
    validate_userns(link, userns_fd)?;
    let userns_inode = fstat(userns_fd)?.st_ino;
    let netns_fd = if p.netns_fd_idx == u32::MAX {
        None
    } else {
        let netns_fd = link.peek_dup_fd(p.netns_fd_idx as usize)?;
        validate_netns(link, userns_fd, netns_fd.as_fd())?;
        Some(netns_fd)
    };
    let ifname = p.ifname.as_deref();
    if ifname.is_some_and(|n| !ifname_valid(n)) {
        return link.error_invalid_parameter_name("interfaceName");
    }
    let mode = p.mode.as_deref().unwrap_or_default();
    validate_mode(link, mode, ifname, netns_fd.is_some())?;
    if !verify_polkit(c, link, "delegate-network-interface", &[("type", mode)])? {
        return Ok(());
    }

    let registry_dir_fd = userns_registry_open_fd()?;
    let _lock_fd = lock_registry(registry_dir_fd.as_fd())?;
    let mut info = load_registered(link, registry_dir_fd.as_fd(), userns_fd, userns_inode)?;
    if info.netifs.len() > USER_NAMESPACE_NETIFS_DELEGATE_MAX {
        return link.error(
            "io.systemd.NamespaceResource.TooManyNetworkInterfaces",
            Value::NULL,
        );
    }
    let peer_uid = link.peer_uid()?;
    if peer_uid != 0 && peer_uid != info.owner {
        return link.error(ERROR_PERMISSION_DENIED, Value::NULL);
    }

    // There is no space for a readable name that nobody else can take, so it is a hash. The alternative name says more.
    let mut ifname_host = format!("ns-{:08x}", hash_ifname_id(&info, ifname));
    ifname_host.truncate(libc::IFNAMSIZ - 1);

    // First of all it is registered, so that it is removed with the user namespace whatever fails.
    info.add_netif(&ifname_host);
    userns_registry_store(registry_dir_fd.as_fd(), &info)?;

    let name = info.name.clone().unwrap_or_default();
    let mut altifname_host = format!("ns-{}-{name}", info.owner);
    if let Some(ifname) = ifname {
        altifname_host += &format!("-{ifname}");
    }
    if !ifname_valid_full(&altifname_host, IfnameValidFlags::ALTERNATIVE) {
        log_error!("Generated alternative interface name not valid: {altifname_host}");
        return Err(Errno::EINVAL);
    }

    let ether_addr_host = hash_ether_addr(&info, ifname, 0);
    if let Some(netns_fd) = netns_fd {
        let ifname_namespace = ifname.unwrap_or("host0");
        let ether_addr_namespace = hash_ether_addr(&info, ifname, 1);
        create_veth(
            netns_fd.as_fd(),
            &ifname_host,
            &altifname_host,
            &ether_addr_host,
            ifname_namespace,
            &ether_addr_namespace,
        )?;
        log_debug!(
            "Added veth tunnel {ifname_host} from host to userns {userns_inode} ('{name}' @ UID {}, interface {ifname_namespace}).",
            info.start_uid
        );
        link.reply(
            Builder::new()
                .string("hostInterfaceName", ifname_host.as_str())
                .string("namespaceInterfaceName", ifname_namespace),
        )
    } else {
        // No namespace is involved here. The user namespace only says whose device it will be.
        let tap_fd = create_tap(userns_fd, &ifname_host, &altifname_host, &ether_addr_host)?;
        log_debug!(
            "Added tap device {ifname_host} from host to userns {userns_inode} ('{name}' @ UID {}).",
            info.start_uid
        );
        let fd_index = link
            .push_fd(tap_fd)
            .map_err(|e| log_error_errno!(e, "Failed to push tap fd into varlink socket"))?;
        link.reply(
            Builder::new()
                .string("hostInterfaceName", ifname_host.as_str())
                .unsigned("interfaceFileDescriptor", fd_index as u64),
        )
    }
}

const METHODS: &[(&str, MethodFn<Context, sd_daemon_shared::LinkState<()>>)] = &[
    (
        "io.systemd.NamespaceResource.AllocateUserRange",
        vl_method_allocate_user_range,
    ),
    (
        "io.systemd.NamespaceResource.RegisterUserNamespace",
        vl_method_register_user_namespace,
    ),
    (
        "io.systemd.NamespaceResource.AddMountToUserNamespace",
        vl_method_add_mount_to_user_namespace,
    ),
    (
        "io.systemd.NamespaceResource.AddControlGroupToUserNamespace",
        vl_method_add_cgroup_to_user_namespace,
    ),
    (
        "io.systemd.NamespaceResource.AddNetworkToUserNamespace",
        vl_method_add_netif_to_user_namespace,
    ),
    (
        "io.systemd.UserDatabase.GetUserRecord",
        vl_method_get_user_record,
    ),
    (
        "io.systemd.UserDatabase.GetGroupRecord",
        vl_method_get_group_record,
    ),
    (
        "io.systemd.UserDatabase.GetMemberships",
        vl_method_get_memberships,
    ),
];

fn run(_: Vec<OsString>) -> Result<i32> {
    log_setup();
    worker_run(
        "systemd-nsresourcework",
        "NSRESOURCE_FIXED_WORKER",
        |daemon| {
            let server = varlink_server_new(
                ServerFlags::ALLOW_FD_PASSING_INPUT | ServerFlags::ALLOW_FD_PASSING_OUTPUT,
            );
            server
            .add_interface_many(&[
                &VL_INTERFACE_IO_SYSTEMD_NAMESPACE_RESOURCE,
                &VL_INTERFACE_IO_SYSTEMD_USER_DATABASE,
            ])
            .map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to add UserDatabase and NamespaceResource interface to varlink server"
                )
            })?;
            server
                .bind_method_many(METHODS)
                .map_err(|e| log_error_errno!(e, "Failed to bind methods"))?;
            Ok((Context { daemon, bpf: None }, server))
        },
    )
}

fn main() -> ExitCode {
    main_function(run)
}
