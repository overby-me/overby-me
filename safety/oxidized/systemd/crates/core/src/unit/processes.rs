//! The processes of a unit, and what is set up for them.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;

use nix::fcntl::OFlag;
use sd_basic::cgroup_util::cg_attach;
use sd_basic::chattr_util::read_fs_xattr_fd;
use sd_basic::constants::{SIGNALS_CRASH_HANDLER, SIGNALS_IGNORE};
use sd_basic::exit_status::EXIT_CGROUP;
use sd_basic::fs_util::{SymlinkFlags, symlink_atomic, symlinkat_atomic_full};
use sd_basic::id128::sd_id128_randomize;
use sd_basic::log::{LOG_DEBUG, log_pri};
use sd_basic::path_util::{empty_to_root, path_join};
use sd_basic::pidref::{pidref_is_self, pidref_is_set};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_is_kernel_thread, pidref_safe_fork};
use sd_basic::quota_util::{QIF_DQBLKSIZE, quota_query_proj_id};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::signal_util::{default_signals, ignore_signals};
use sd_basic::tmpfile_util::mkostemp_safe;
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::{log_debug, log_error_errno, log_warning_errno};
use sd_bus::Error as BusError;
use sd_bus::names::{SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN};
use sd_netlink::Netlink;
use sd_netlink::firewall_util::{nfproto_to_string, nft_set_element_modify_any};

use super::*;
use crate::cgroup::{
    NftSetSource, unit_cgroup_delegate, unit_realize_cgroup, unit_reset_accounting,
};
use crate::dynamic_user::dynamic_creds_make;
use crate::exec_credential::exec_context_destroy_credentials;
use crate::execute::{
    ExecFlags, ExecParameters, ExecPreserveMode, exec_context_destroy_mount_ns_dir,
    exec_context_destroy_runtime_directory, exec_directory_is_private, exec_runtime_make,
    exec_shared_runtime_acquire,
};
use crate::manager::{
    manager_get_confirm_spawn, manager_get_effective_environment, manager_ref_gid, manager_ref_uid,
    manager_unref_gid, manager_unref_uid, manager_unwatch_pidref,
};

/// Has the unit hear of the process. With `exclusive` it is known to belong to
/// no other unit, so whoever else watches this PID means an earlier process.
pub fn unit_watch_pidref(m: &mut Manager, u: UnitIdx, pid: &PidRef, exclusive: bool) -> Result {
    debug_assert!(pidref_is_set(pid), "there is no process to watch");
    if exclusive {
        manager_unwatch_pidref(m, pid);
    }
    if m[u].pids.contains(pid) {
        return Ok(());
    }
    m[u].pids.push(pid.clone());

    // By number only, so the unit can be there for another process already.
    let units = m.watch_pids.entry(pid.pid).or_default();
    if !units.contains(&u) {
        units.push(u);
    }
    Ok(())
}

/// To be called after a reference with this number was removed from the unit.
fn drop_from_watch_pids(m: &mut Manager, u: UnitIdx, pid: i32) {
    if m[u].pids.iter().any(|p| p.pid == pid) {
        return;
    }
    if let Some(units) = m.watch_pids.get_mut(&pid) {
        units.retain(|x| *x != u);
        if units.is_empty() {
            m.watch_pids.remove(&pid);
        }
    }
}

pub fn unit_unwatch_pidref(m: &mut Manager, u: UnitIdx, pid: &PidRef) {
    if let Some(i) = m[u].pids.iter().position(|p| p == pid) {
        let pid = m[u].pids.remove(i).pid;
        drop_from_watch_pids(m, u, pid);
    }
}

/// Ignores an unset reference, e.g. one that was just taken out of its field.
pub fn unit_unwatch_pidref_done(m: &mut Manager, u: UnitIdx, pid: &PidRef) {
    if pidref_is_set(pid) {
        unit_unwatch_pidref(m, u, pid);
    }
}

pub fn unit_unwatch_all_pids(m: &mut Manager, u: UnitIdx) {
    for pid in std::mem::take(&mut m[u].pids) {
        drop_from_watch_pids(m, u, pid.pid);
    }
}

/// Whether a client may put the process into a unit.
pub fn unit_pid_attachable(
    _m: &Manager,
    _u: UnitIdx,
    pid: &PidRef,
) -> std::result::Result<(), BusError> {
    let refuse = |message| Err(BusError::new(SD_BUS_ERROR_INVALID_ARGS, message));
    if !pidref_is_set(pid) {
        return refuse("Process identifier is not valid.".to_owned());
    }
    if pid.pid == 1 || pidref_is_self(pid) {
        return refuse(format!(
            "Process {} is a manager process, refusing.",
            pid.pid
        ));
    }
    match pidref_is_kernel_thread(pid) {
        Ok(false) => Ok(()),
        Ok(true) => refuse(format!("Process {} is a kernel thread, refusing.", pid.pid)),
        Err(Errno::ESRCH) => Err(BusError::new(
            SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN,
            format!("Process with ID {} does not exist.", pid.pid),
        )),
        Err(e) => Err(BusError::from_errno(
            e,
            format!(
                "Failed to determine whether process {} is a kernel thread: {}",
                pid.pid,
                sd_basic::errno::strerror(e)
            ),
        )),
    }
}

/// Everything that has to be there before a process of the unit is forked.
pub fn unit_prepare_exec(m: &mut Manager, u: UnitIdx) -> Result {
    unit_realize_cgroup(m, u)?;

    if m[u]
        .cgroup_runtime
        .as_ref()
        .is_some_and(|rt| rt.reset_accounting)
    {
        let _ = unit_reset_accounting(m, u);
        if let Some(rt) = &mut m[u].cgroup_runtime {
            rt.reset_accounting = false;
        }
    }

    unit_export_state_files(m, u);
    unit_setup_exec_runtime(m, u)
}

pub fn unit_setup_exec_runtime(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].exec_runtime.is_some() {
        return Ok(());
    }

    // Another unit may have the namespaces already.
    let mut shared = None;
    for other in unit_get_transitive_dependency_set(m, u, UnitDependencyAtom::JOINS_NAMESPACE_OF) {
        let id = m[other].id.clone();
        shared = exec_shared_runtime_acquire(m, u, &id, false)?;
        if shared.is_some() {
            break;
        }
    }
    if shared.is_none() {
        let id = m[u].id.clone();
        shared = exec_shared_runtime_acquire(m, u, &id, true)?;
    }

    let c = m[u].exec();
    let creds = if c.dynamic_user {
        let (user, group) = (c.user.clone(), c.group.clone());
        dynamic_creds_make(m, user.as_deref(), group.as_deref())?
    } else {
        None
    };
    m[u].exec_runtime = exec_runtime_make(m, u, shared, creds)?.map(Box::new);
    Ok(())
}

pub fn unit_setup_cgroup_runtime(m: &mut Manager, u: UnitIdx) -> &mut CGroupRuntime {
    debug_assert!(
        m[u].cgroup_context.is_some(),
        "units of this type have no cgroup"
    );
    m[u].cgroup_runtime.get_or_insert_default()
}

pub fn unit_set_exec_params(m: &mut Manager, u: UnitIdx, p: &mut ExecParameters) -> Result {
    let is_system = m.is_system();

    p.environment = manager_get_effective_environment(m);
    p.runtime_scope = Some(m.runtime_scope);
    p.confirm_spawn = manager_get_confirm_spawn(m);
    p.shall_confirm_spawn = m.confirm_spawn.is_some();
    p.prefix = m.prefix.clone();
    p.flags.set(
        ExecFlags::PASS_LOG_UNIT | ExecFlags::CHOWN_DIRECTORIES,
        is_system,
    );
    p.flags
        .set(ExecFlags::CGROUP_DELEGATE, unit_cgroup_delegate(m, u));

    let rt = m[u].cgroup_runtime.as_ref();
    p.cgroup_path = rt.and_then(|rt| rt.cgroup_path.clone());
    p.cgroup_id = rt.map_or(0, |rt| rt.cgroup_id);

    p.received_credentials_directory = m.received_credentials_directory.clone();
    p.received_encrypted_credentials_directory = m.received_encrypted_credentials_directory.clone();
    p.fallback_smack_process_label = m.defaults.smack_process_label.clone();

    // The socket pairs end up with us at the first and the children at the
    // second descriptor.
    let child_end =
        |fds: &Option<[std::os::fd::OwnedFd; 2]>| fds.as_ref().map(|fds| fds[1].as_raw_fd());
    if p.bpf_restrict_fs_map_fd.is_none() {
        p.bpf_restrict_fs_map_fd = m.bpf.restrict_fs_map_fd.as_ref().map(AsRawFd::as_raw_fd);
    }
    p.user_lookup_fd = child_end(&m.user_lookup_fds);
    p.handoff_timestamp_fd = child_end(&m.handoff_timestamp_fds);
    if unit_vtable(m, u).notify_pidref.is_some() {
        p.pidref_transport_fd = child_end(&m.pidref_transport_fds);
    }

    p.invocation_id = m[u].invocation_id;
    p.unit_id = Some(m[u].id.clone());
    p.debug_invocation = m[u].debug_invocation;
    Ok(())
}

/// Forks a process of our own into the unit, and returns in both. The child
/// gets `None`, and has to end with _exit() instead of returning to the event
/// loop.
pub fn unit_fork_helper_process_full(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    into_cgroup: bool,
    flags: ForkFlags,
) -> Result<Option<PidRef>> {
    debug_assert!(
        !flags.intersects(ForkFlags::RESET_SIGNALS | ForkFlags::DETACH | ForkFlags::WAIT),
        "makes no sense in the manager"
    );

    let mut cgroup = None;
    if into_cgroup {
        unit_realize_cgroup(m, u)?;
        cgroup = m[u]
            .cgroup_runtime
            .as_ref()
            .and_then(|rt| rt.cgroup_path.clone());
    }

    match pidref_safe_fork(
        name,
        ForkFlags::REOPEN_LOG | ForkFlags::DEATHSIG_SIGTERM | flags,
    )? {
        ForkResult::Parent(pid) => return Ok(Some(pid)),
        ForkResult::Child(_) => {}
    }

    let _ = default_signals(&SIGNALS_CRASH_HANDLER);
    let _ = default_signals(&SIGNALS_IGNORE);
    let _ = ignore_signals(&[libc::SIGPIPE]);

    if let Some(path) = cgroup
        && let Err(e) = cg_attach(&path, 0)
    {
        log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to join unit cgroup {}",
            empty_to_root(Some(&path))
        );
        exit_now(EXIT_CGROUP);
    }
    Ok(None)
}

pub fn unit_fork_helper_process(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    into_cgroup: bool,
) -> Result<Option<PidRef>> {
    unit_fork_helper_process_full(m, u, name, into_cgroup, ForkFlags::empty())
}

fn exit_now(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of the manager.
    unsafe { libc::_exit(status) }
}

/// Removes the paths in a process that the unit watches.
pub fn unit_fork_and_watch_rm_rf(
    m: &mut Manager,
    u: UnitIdx,
    paths: Vec<String>,
) -> Result<PidRef> {
    let Some(pid) = unit_fork_helper_process(m, u, "(sd-rmrf)", true)? else {
        let mut status = libc::EXIT_SUCCESS;
        for path in paths {
            if let Err(e) = rm_rf(
                &path,
                RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK,
            ) {
                log_error_errno!(e, "Failed to remove '{path}'");
                status = libc::EXIT_FAILURE;
            }
        }
        exit_now(status)
    };
    unit_watch_pidref(m, u, &pid, true)?;
    Ok(pid)
}

/// With RuntimeDirectoryPreserve=restart the directory is removed later, by
/// `unit_release_resources()`.
pub fn unit_destroy_runtime_data(m: &mut Manager, u: UnitIdx, destroy_runtime_dir: bool) {
    let c = m[u].exec();
    let prefix = m.prefix[ExecDirectoryType::Runtime as usize].as_deref();
    if destroy_runtime_dir && c.runtime_directory_preserve_mode == ExecPreserveMode::No {
        let _ = exec_context_destroy_runtime_directory(c, prefix);
    }
    let _ = exec_context_destroy_credentials(c, prefix, &m[u].id);
    let _ = exec_context_destroy_mount_ns_dir(m, u);
}

/// Fails with `EOPNOTSUPP` if units of the type have nothing to clean,
/// `EUNATCH` if this one has nothing of what was asked for, `EBUSY` if it
/// would be in the way.
pub fn unit_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    let clean = unit_vtable(m, u).clean.ok_or(Errno::EOPNOTSUPP)?;
    if mask.is_empty() {
        return Err(Errno::EUNATCH);
    }
    if m[u].load_state != UnitLoadState::Loaded
        || m[u].job.is_some()
        || unit_active_state(m, u) != UnitActiveState::Inactive
    {
        return Err(Errno::EBUSY);
    }
    clean(m, u, mask)
}

/// # Panics
///
/// If the unit type has `clean()` but not `can_clean()`.
pub fn unit_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    let vtable = unit_vtable(m, u);
    if vtable.clean.is_none() || m[u].load_state != UnitLoadState::Loaded {
        return Ok(ExecCleanMask::empty());
    }
    #[expect(clippy::expect_used, reason = "C asserts this as well")]
    let can_clean = vtable
        .can_clean
        .expect("a unit type with clean() needs can_clean()");
    can_clean(m, u)
}

/// Usage and limit, both `u64::MAX` if that is not accounted.
pub fn unit_get_exec_quota_stats(
    m: &Manager,
    u: UnitIdx,
    t: ExecDirectoryType,
) -> Result<(u64, u64)> {
    let c = m[u].exec();
    let Some(item) = c.directories[t as usize].items.first() else {
        return Ok((u64::MAX, u64::MAX));
    };
    let prefix = m.prefix[t as usize].as_deref().unwrap_or("/");
    let target_dir = if exec_directory_is_private(c, t) {
        path_join(&[prefix, "private", &item.path])
    } else {
        path_join(&[prefix, &item.path])
    };

    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let fd = nix::fcntl::open(target_dir.as_str(), flags, nix::sys::stat::Mode::empty())
        .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to get exec quota stats"))?;
    let (_, proj_id) = read_fs_xattr_fd(fd.as_fd()).map_err(|e| {
        log_unit_debug_errno!(m, u, e, "Failed to get project ID for exec quota stats")
    })?;
    let quota = quota_query_proj_id(fd.as_fd(), proj_id).map_err(|e| {
        log_unit_debug_errno!(m, u, e, "Failed to query project ID for exec quota stats")
    })?;
    Ok(quota.map_or((u64::MAX, u64::MAX), |q| {
        (q.dqb_curspace, q.dqb_bhardlimit * QIF_DQBLKSIZE)
    }))
}

/// Adds the ID to the sets that NFTSet= names, or removes it.
fn unit_modify_user_nft_set(
    m: &mut Manager,
    u: UnitIdx,
    add: bool,
    source: NftSetSource,
    element: Option<u32>,
) {
    let Some(element) = element.filter(|_| m.is_system()) else {
        return;
    };
    let Some(c) = &m[u].cgroup_context else {
        return;
    };
    for set in c
        .nft_set_context
        .iter()
        .filter(|set| set.source == source)
        .cloned()
        .collect::<Vec<_>>()
    {
        let nfnl = match &mut m.nfnl {
            Some(nfnl) => nfnl,
            nfnl => match Netlink::open_nfnl() {
                Ok(socket) => nfnl.insert(socket),
                Err(e) => {
                    static LOGGED: std::sync::Once = std::sync::Once::new();
                    LOGGED.call_once(|| {
                        log_warning_errno!(e, "Failed to open NETLINK_NETFILTER socket, ignoring");
                    });
                    return;
                }
            },
        };
        let family = nfproto_to_string(set.nfproto).unwrap_or("n/a");
        let (table, name) = (&set.table, &set.set);
        match nft_set_element_modify_any(
            nfnl,
            add,
            set.nfproto,
            table,
            name,
            &element.to_ne_bytes(),
        ) {
            Ok(()) => log_debug!(
                "{} NFT set entry: family {family}, table {table}, set {name}, ID {element}",
                if add { "Added" } else { "Deleted" }
            ),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to {} NFT set entry: family {family}, table {table}, set {name}, ID {element}, ignoring",
                    if add { "add" } else { "delete" }
                );
            }
        }
    }
}

fn unit_unref_uid(m: &mut Manager, u: UnitIdx, destroy_now: bool) {
    let uid = m[u].ref_uid.take();
    unit_modify_user_nft_set(m, u, false, NftSetSource::User, uid);
    if let Some(uid) = uid {
        manager_unref_uid(m, uid, destroy_now);
    }
}

fn unit_unref_gid(m: &mut Manager, u: UnitIdx, destroy_now: bool) {
    let gid = m[u].ref_gid.take();
    unit_modify_user_nft_set(m, u, false, NftSetSource::Group, gid);
    if let Some(gid) = gid {
        manager_unref_gid(m, gid, destroy_now);
    }
}

pub fn unit_unref_uid_gid(m: &mut Manager, u: UnitIdx, destroy_now: bool) {
    unit_unref_uid(m, u, destroy_now);
    unit_unref_gid(m, u, destroy_now);
}

/// Returns true if the unit did not have a reference to this ID yet.
fn unit_ref_id(
    m: &mut Manager,
    u: UnitIdx,
    field: fn(&mut Unit) -> &mut Option<u32>,
    id: Option<u32>,
    clean_ipc: bool,
    manager_ref: fn(&mut Manager, u32, bool) -> Result,
) -> Result<bool> {
    let Some(id) = id else { return Ok(false) };
    match *field(&mut m[u]) {
        Some(current) if current == id => Ok(false),
        Some(_) => Err(Errno::EBUSY),
        None => {
            manager_ref(m, id, clean_ipc)?;
            *field(&mut m[u]) = Some(id);
            Ok(true)
        }
    }
}

/// Either refers to both IDs or, if it fails, to none.
fn unit_ref_uid_gid_internal(
    m: &mut Manager,
    u: UnitIdx,
    uid: Option<u32>,
    gid: Option<u32>,
    clean_ipc: bool,
) -> Result<bool> {
    let new_uid = unit_ref_id(
        m,
        u,
        |unit| &mut unit.ref_uid,
        uid,
        clean_ipc,
        manager_ref_uid,
    )?;
    let new_gid = unit_ref_id(
        m,
        u,
        |unit| &mut unit.ref_gid,
        gid,
        clean_ipc,
        manager_ref_gid,
    )
    .inspect_err(|_| {
        if new_uid {
            unit_unref_uid(m, u, false);
        }
    })?;
    Ok(new_uid || new_gid)
}

/// Keeps the IDs in use, so that their IPC objects are removed only after the
/// last unit with them stopped. Returns true if that is new.
pub fn unit_ref_uid_gid(
    m: &mut Manager,
    u: UnitIdx,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<bool> {
    let clean_ipc = m[u].exec_context.as_ref().is_some_and(|c| c.remove_ipc);
    let r = unit_ref_uid_gid_internal(m, u, uid, gid, clean_ipc).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Couldn't add UID/GID reference to unit, proceeding without"
        )
    })?;
    unit_modify_user_nft_set(m, u, true, NftSetSource::User, uid);
    unit_modify_user_nft_set(m, u, true, NftSetSource::Group, gid);
    Ok(r)
}

/// A forked process tells us what the names of its user and group resolved to.
pub fn unit_notify_user_lookup(m: &mut Manager, u: UnitIdx, uid: Option<u32>, gid: Option<u32>) {
    if unit_ref_uid_gid(m, u, uid, gid) == Ok(true) {
        unit_add_to_dbus_queue(m, u);
    }
}

/// The unit has no invocation ID if this fails.
pub fn unit_set_invocation_id(m: &mut Manager, u: UnitIdx, id: Id128) -> Result {
    let old = std::mem::replace(&mut m[u].invocation_id, Id128::NULL);
    if old == id {
        m[u].invocation_id = id;
        return Ok(());
    }
    if m.units_by_invocation_id.get(&old) == Some(&u) {
        m.units_by_invocation_id.remove(&old);
    }
    if id.is_null() {
        return Ok(());
    }
    if m.units_by_invocation_id.contains_key(&id) {
        return Err(Errno::EEXIST);
    }
    m.units_by_invocation_id.insert(id, u);
    m[u].invocation_id = id;
    Ok(())
}

pub fn unit_acquire_invocation_id(m: &mut Manager, u: UnitIdx) -> Result {
    unit_set_invocation_id(m, u, sd_id128_randomize())
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to set invocation ID for unit"))?;
    unit_add_to_dbus_queue(m, u);
    Ok(())
}

/// What journald looks up about a unit. It cannot ask us, since we log to it.
const STATE_FILES: &str = "/run/systemd/units";

fn unit_get_invocation_path(m: &Manager, u: UnitIdx) -> Result<String> {
    let id = &m[u].id;
    if m.is_system() {
        return Ok(format!("{STATE_FILES}/invocation:{id}"));
    }
    let runtime_dir = sd_path_lookup(SdPath::UserRuntime, None)?;
    Ok(format!("{runtime_dir}/systemd/units/invocation:{id}"))
}

fn unit_export_invocation_id(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].exported_invocation_id || m[u].invocation_id.is_null() {
        return Ok(());
    }
    let path = unit_get_invocation_path(m, u)
        .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to get invocation path"))?;
    symlinkat_atomic_full(
        &m[u].invocation_id.to_string(),
        nix::fcntl::AT_FDCWD,
        &path,
        SymlinkFlags::LABEL,
    )
    .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to create invocation ID symlink {path}"))?;
    m[u].exported_invocation_id = true;
    Ok(())
}

/// A symlink is written and read faster than a file.
fn export_symlink(m: &Manager, u: UnitIdx, name: &str, value: &str, what: &str) -> Result {
    let path = format!("{STATE_FILES}/{name}:{}", m[u].id);
    symlink_atomic(value, &path)
        .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to create {what} symlink {path}"))
}

fn unit_export_log_level_max(
    m: &mut Manager,
    u: UnitIdx,
    log_level_max: Option<i32>,
    overwrite: bool,
) -> Result {
    if !overwrite && m[u].exported_log_level_max {
        return Ok(());
    }
    if let Some(level) = log_level_max {
        export_symlink(
            m,
            u,
            "log-level-max",
            &level.to_string(),
            "maximum log level",
        )?;
        m[u].exported_log_level_max = true;
    }
    Ok(())
}

/// Each field is preceded by its size, 64 bit in little endian.
fn unit_export_log_extra_fields(m: &mut Manager, u: UnitIdx) -> Result {
    let fields = &m[u].exec().log_extra_fields;
    if m[u].exported_log_extra_fields || fields.is_empty() {
        return Ok(());
    }
    let mut data = Vec::new();
    for field in fields {
        data.extend((field.len() as u64).to_le_bytes());
        data.extend(field);
    }

    let path = format!("{STATE_FILES}/log-extra-fields:{}", m[u].id);
    let (fd, tmp) = mkostemp_safe(&format!("{path}.XXXXXX"))
        .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to create extra fields file {path}"))?;
    let write = || {
        std::fs::File::from(fd)
            .write_all(&data)
            .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to write extra fields"))?;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
        std::fs::rename(&tmp, &path)
            .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to rename extra fields file"))
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    m[u].exported_log_extra_fields = true;
    Ok(())
}

pub fn unit_export_state_files(m: &mut Manager, u: UnitIdx) {
    if m[u].id.is_empty() || m.is_test_run() {
        return;
    }

    let _ = unit_export_invocation_id(m, u);
    if !m.is_system() {
        return;
    }

    let Some(c) = &m[u].exec_context else { return };
    let (log_level_max, ratelimit) = (c.log_level_max, c.log_ratelimit);
    let _ = unit_export_log_level_max(m, u, log_level_max, false);
    let _ = unit_export_log_extra_fields(m, u);
    if !m[u].exported_log_ratelimit_interval && ratelimit.interval != 0 {
        let value = ratelimit.interval.to_string();
        m[u].exported_log_ratelimit_interval = export_symlink(
            m,
            u,
            "log-rate-limit-interval",
            &value,
            "log rate limit interval",
        )
        .is_ok();
    }
    if !m[u].exported_log_ratelimit_burst && ratelimit.burst != 0 {
        let value = ratelimit.burst.to_string();
        m[u].exported_log_ratelimit_burst =
            export_symlink(m, u, "log-rate-limit-burst", &value, "log rate limit burst").is_ok();
    }
}

pub fn unit_unlink_state_files(m: &mut Manager, u: UnitIdx) {
    if m[u].id.is_empty() {
        return;
    }
    if m[u].exported_invocation_id
        && let Ok(path) = unit_get_invocation_path(m, u)
    {
        let _ = std::fs::remove_file(path);
        m[u].exported_invocation_id = false;
    }
    if !m.is_system() {
        return;
    }
    let unit = &mut m[u];
    for (exported, name) in [
        (&mut unit.exported_log_level_max, "log-level-max"),
        (&mut unit.exported_log_extra_fields, "log-extra-fields"),
        (
            &mut unit.exported_log_ratelimit_interval,
            "log-rate-limit-interval",
        ),
        (
            &mut unit.exported_log_ratelimit_burst,
            "log-rate-limit-burst",
        ),
    ] {
        if std::mem::take(exported) {
            let _ = std::fs::remove_file(format!("{STATE_FILES}/{name}:{}", unit.id));
        }
    }
}

/// Returns true if that changed anything.
pub fn unit_set_debug_invocation(m: &mut Manager, u: UnitIdx, enable: bool) -> Result<bool> {
    if m[u].debug_invocation == enable {
        return Ok(false);
    }
    m[u].debug_invocation = enable;

    // journald has to use the new level too.
    if m[u].exported_log_level_max
        && let Some(c) = &m[u].exec_context
    {
        let level = if enable {
            Some(log_pri(LOG_DEBUG))
        } else {
            c.log_level_max
        };
        unit_export_log_level_max(m, u, level, true)?;
    }
    Ok(true)
}

/// For debugging only.
pub fn setenv_unit_path(p: &str) -> Result {
    sd_basic::env_util::set_unset_env("SYSTEMD_UNIT_PATH", Some(p), true)
}
