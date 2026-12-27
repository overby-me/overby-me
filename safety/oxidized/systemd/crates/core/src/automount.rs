//! `src/core/automount.c`

use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::OnceLock;

use indexmap::IndexSet;
use nix::fcntl::{OFlag, open};
use nix::mount::{MntFlags, MsFlags};
use nix::sys::stat::{FileStat, Mode, lstat, stat};
use nix::unistd::{AccessFlags, access, getpgrp, pipe2};
use sd_basic::fd_util::{fd_cloexec, fd_nonblock};
use sd_basic::fdset::FdSet;
use sd_basic::fstab_util::fstab_test_option;
use sd_basic::io_util::loop_read_exact;
use sd_basic::label_util::{LabelFixFlags, label_fix};
use sd_basic::log::LOG_WARNING;
use sd_basic::mkdir::mkdir_p_label;
use sd_basic::mount_util::{mount_nofollow_verbose, repeat_unmount};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::path_util::{PATH_MAX, path_equal, path_extract_directory, path_simplify};
use sd_basic::process_util::{
    ForkFlags, ForkResult, getpid_cached, pid_get_comm, pidref_safe_fork_full,
};
use sd_basic::serialize::{deserialize_fd, serialize_fd, serialize_item, serialize_item_format};
use sd_basic::special::{
    SPECIAL_LOCAL_FS_PRE_TARGET, SPECIAL_LOCAL_FS_TARGET, SPECIAL_UMOUNT_TARGET,
};
use sd_basic::string_util::{strna, strnull};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::unit_def::{
    AutomountState, JobMode, MountState, UnitActiveState, UnitDependency, UnitLoadState, UnitType,
};
use sd_basic::unit_name::{unit_name_from_path, unit_name_to_path};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno, string_table};
use sd_event::{Enabled, Fired, SourceId};

use crate::dbus_automount::bus_automount_set_property;
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::job::{JobResult, JobType};
use crate::manager::{Manager, ManagerObjective, manager_add_job};
use crate::unit::{
    CollectMode, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitStatusMessageFormats, UnitVTable, unit_acquire_invocation_id, unit_add_dependency_by_name,
    unit_add_mounts_for, unit_add_two_dependencies, unit_add_two_dependencies_by_name,
    unit_fail_if_noncanonical_mount_path, unit_load_fragment_and_dropin, unit_load_related_unit,
    unit_log_result, unit_notify, unit_stop_pending, unit_test_start_limit,
    unit_test_trigger_loaded, unit_type_supported, unit_vtable, unit_warn_if_dir_nonempty,
};

string_table! {
    pub enum AutomountResult {
        Success = "success",
        FailureResources = "resources",
        FailureUnmounted = "unmounted",
        FailureStartLimitHit = "start-limit-hit",
        FailureMountStartLimitHit = "mount-start-limit-hit",
    }
}

pub struct Automount {
    pub state: AutomountState,
    pub deserialized_state: AutomountState,

    pub mount_where: Option<String>,
    pub extra_options: Option<String>,
    pub timeout_idle_usec: Usec,

    pub pipe_fd: Option<OwnedFd>,
    pub pipe_event_source: Option<SourceId>,
    pub directory_mode: u32,
    pub dev_id: u64,

    /// Requests of the kernel that wait for an answer.
    pub tokens: IndexSet<u32>,
    pub expire_tokens: IndexSet<u32>,

    pub expire_event_source: Option<SourceId>,

    pub result: AutomountResult,
}

impl Default for Automount {
    fn default() -> Self {
        Self {
            state: AutomountState::Dead,
            deserialized_state: AutomountState::Dead,
            mount_where: None,
            extra_options: None,
            timeout_idle_usec: 0,
            pipe_fd: None,
            pipe_event_source: None,
            directory_mode: 0o755,
            dev_id: 0,
            tokens: IndexSet::new(),
            expire_tokens: IndexSet::new(),
            expire_event_source: None,
            result: AutomountResult::Success,
        }
    }
}

/// `struct autofs_dev_ioctl` of `linux/auto_dev-ioctl.h`, without the path.
#[repr(C)]
#[derive(Clone, Copy)]
struct AutofsDevIoctl {
    ver_major: u32,
    ver_minor: u32,
    size: u32,
    ioctlfd: i32,
    args: AutofsArgs,
}

#[repr(C)]
#[derive(Clone, Copy)]
union AutofsArgs {
    /// Protocol version, device number, or token and status.
    words: [u32; 2],
    timeout: u64,
}

/// The commands, `AUTOFS_DEV_IOCTL_*_CMD`.
#[derive(Clone, Copy)]
enum AutofsCommand {
    Version = 0x71,
    Protover = 0x72,
    Protosubver = 0x73,
    Openmount = 0x74,
    Ready = 0x76,
    Fail = 0x77,
    Catatonic = 0x79,
    Timeout = 0x7a,
    Expire = 0x7c,
}

impl AutofsDevIoctl {
    /// `init_autofs_dev_ioctl()`
    fn new(ioctl_fd: Option<BorrowedFd>) -> Self {
        Self {
            ver_major: 1,
            ver_minor: 1,
            size: size_of::<Self>() as u32,
            ioctlfd: ioctl_fd.map_or(-1, |fd| fd.as_raw_fd()),
            args: AutofsArgs { timeout: 0 },
        }
    }

    fn first_word(&self) -> u32 {
        // SAFETY: both variants are plain integers of the same size.
        unsafe { self.args.words[0] }
    }

    fn call(&mut self, dev_autofs_fd: BorrowedFd, command: AutofsCommand) -> Result {
        // SAFETY: `size` says that there is no path after the struct.
        unsafe { autofs_ioctl(dev_autofs_fd, command, self) }
    }
}

/// # Safety
/// `param` has to point to as many bytes as its `size` says, and be writable.
unsafe fn autofs_ioctl(
    dev_autofs_fd: BorrowedFd,
    command: AutofsCommand,
    param: *mut AutofsDevIoctl,
) -> Result {
    let request = nix::request_code_readwrite!(0x93, command as u8, size_of::<AutofsDevIoctl>());
    // SAFETY: by the contract of this function.
    Errno::result(unsafe { libc::ioctl(dev_autofs_fd.as_raw_fd(), request, param) }).map(drop)
}

/// `struct autofs_v5_packet` of `linux/auto_fs.h`, the largest one of
/// `union autofs_v5_packet_union`. All start with the same two fields.
#[repr(C)]
struct AutofsV5Packet {
    proto_version: i32,
    packet_type: i32,
    wait_queue_token: u32,
    dev: u32,
    ino: u64,
    uid: u32,
    gid: u32,
    pid: u32,
    tgid: u32,
    len: u32,
    name: [u8; 256],
}

const UNMOUNT_FLAGS: MntFlags = MntFlags::MNT_DETACH.union(MntFlags::UMOUNT_NOFOLLOW);

const AUTOFS_PTYPE_MISSING_DIRECT: i32 = 5;
const AUTOFS_PTYPE_EXPIRE_DIRECT: i32 = 6;

fn state_translation(state: AutomountState) -> UnitActiveState {
    match state {
        AutomountState::Dead => UnitActiveState::Inactive,
        AutomountState::Waiting | AutomountState::Running => UnitActiveState::Active,
        AutomountState::Failed => UnitActiveState::Failed,
    }
}

fn automount_init(m: &mut Manager, u: UnitIdx) {
    m[u].ignore_on_isolate = true;
}

/// Where the unit is about, which is known once it was loaded.
fn automount_where(m: &Manager, u: UnitIdx) -> String {
    m[u].automount().mount_where.clone().unwrap_or_default()
}

fn autofs_set_catatonic(dev_autofs_fd: BorrowedFd, ioctl_fd: BorrowedFd) -> Result {
    AutofsDevIoctl::new(Some(ioctl_fd)).call(dev_autofs_fd, AutofsCommand::Catatonic)
}

/// Fails the requests whose tokens we have not read yet. Closing the pipe does
/// that only at the next request, which never comes if something is mounted on
/// top. Known requests have to be answered before, or they are discarded.
fn automount_set_catatonic(m: &Manager, u: UnitIdx) {
    let a = m[u].automount();
    let (Some(dev_autofs_fd), Some(mount_where)) = (&m.dev_autofs_fd, &a.mount_where) else {
        return;
    };

    let ioctl_fd = match open_ioctl_fd(dev_autofs_fd.as_fd(), mount_where, a.dev_id) {
        Ok(fd) => fd,
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to open automount ioctl fd for '{mount_where}', ignoring"
            );
            return;
        }
    };
    if let Err(e) = autofs_set_catatonic(dev_autofs_fd.as_fd(), ioctl_fd.as_fd()) {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to make automount point '{mount_where}' catatonic, ignoring"
        );
    }
}

/// Answers all requests, since nobody else can, and their processes are blocked
/// until then. `status` is for the mount requests, the others can only fail.
fn automount_release_requests(m: &mut Manager, u: UnitIdx, status: Result) {
    if let Err(e) = automount_send_ready(m, u, Requests::Mount, status) {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to release pending automount requests, ignoring"
        );
    }
    if let Err(e) = automount_send_ready(m, u, Requests::Expire, Err(Errno::EHOSTDOWN)) {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to release pending automount expire requests, ignoring"
        );
    }
    automount_set_catatonic(m, u);
}

fn unmount_autofs(m: &mut Manager, u: UnitIdx, keep_mount_point: bool) {
    if m[u].automount().pipe_fd.is_none() {
        return;
    }
    if !keep_mount_point {
        automount_release_requests(m, u, Err(Errno::EHOSTDOWN));
    }

    let mut source = m[u].automount_mut().pipe_event_source.take();
    m.event.drop_source(&mut source);
    m[u].automount_mut().pipe_fd = None;

    if !keep_mount_point
        && let Some(mount_where) = &m[u].automount().mount_where
        && let Err(e) = repeat_unmount(mount_where, UNMOUNT_FLAGS)
    {
        log_unit_error_errno!(m, u, e, "Failed to unmount");
    }
}

/// During a reload the mount point stays, and the reloaded unit picks it up.
fn automount_keep_mount_point(m: &Manager) -> bool {
    matches!(
        m.objective,
        ManagerObjective::Reload | ManagerObjective::Reexecute
    )
}

fn automount_done(m: &mut Manager, u: UnitIdx) {
    unmount_autofs(m, u, automount_keep_mount_point(m));
    let mut source = m[u].automount_mut().expire_event_source.take();
    m.event.drop_source(&mut source);
}

fn automount_add_trigger_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let mount = unit_load_related_unit(m, u, ".mount")?;
    unit_add_two_dependencies(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Triggers,
        mount,
        true,
        UnitDependencyMask::IMPLICIT,
    )?;
    Ok(())
}

fn automount_add_mount_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let parent = path_extract_directory(&automount_where(m, u))?;
    unit_add_mounts_for(
        m,
        u,
        &parent,
        UnitDependencyMask::IMPLICIT,
        UnitMountDependencyType::Requires,
    )
}

fn automount_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies || !m.is_system() {
        return Ok(());
    }

    let mask = UnitDependencyMask::DEFAULT;
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::Before,
        SPECIAL_LOCAL_FS_TARGET,
        true,
        mask,
    )?;
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::After,
        SPECIAL_LOCAL_FS_PRE_TARGET,
        true,
        mask,
    )?;
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_UMOUNT_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn automount_verify(m: &Manager, u: UnitIdx) -> Result {
    const RESERVED_OPTIONS: [&str; 6] =
        ["fd", "pgrp", "minproto", "maxproto", "direct", "indirect"];

    let mount_where = automount_where(m, u);
    if path_equal(&mount_where, "/") {
        log_unit_error!(
            m,
            u,
            "Cannot have an automount unit for the root directory. Refusing."
        );
        return Err(Errno::ENOEXEC);
    }

    let name = unit_name_from_path(&mount_where, ".automount")
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to generate unit name from path"))?;
    if !m[u].has_name(&name) {
        log_unit_error!(m, u, "Where= setting doesn't match unit name. Refusing.");
        return Err(Errno::ENOEXEC);
    }

    let extra_options = m[u].automount().extra_options.as_deref();
    if let Some(option) = RESERVED_OPTIONS
        .iter()
        .find(|o| fstab_test_option(extra_options, &[**o]))
    {
        log_unit_error!(
            m,
            u,
            "ExtraOptions= setting may not contain reserved option {option}."
        );
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

fn automount_set_where(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].automount().mount_where.is_none() {
        let mount_where = path_simplify(&unit_name_to_path(&m[u].id)?);
        m[u].automount_mut().mount_where = Some(mount_where);
    }
    Ok(())
}

fn automount_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the unit is loaded already"
    );

    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }

    automount_set_where(m, u)?;
    automount_add_trigger_dependencies(m, u)?;
    automount_add_mount_dependencies(m, u)?;
    automount_add_default_dependencies(m, u)?;
    automount_verify(m, u)
}

fn automount_set_state(m: &mut Manager, u: UnitIdx, state: AutomountState) {
    let old_state = m[u].automount().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].automount_mut().state = state;

    if state != AutomountState::Running {
        automount_stop_expire(m, u);
    }
    if !matches!(state, AutomountState::Waiting | AutomountState::Running) {
        unmount_autofs(m, u, automount_keep_mount_point(m));
    }

    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );
}

/// Whether what is found at the automount point is the root of the autofs
/// itself, and not something mounted on top of it.
fn is_autofs_root(st: &FileStat, dev_id: u64) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR && st.st_dev == dev_id
}

/// The unit file is gone after a reload, so nobody serves the mount point
/// anymore, while the kernel blocks everybody who accesses it. Hence answer what
/// is queued and give the mount point up.
fn automount_coldplug_vanished(m: &mut Manager, u: UnitIdx) {
    let mount_where = automount_where(m, u);
    let exposed = match lstat(mount_where.as_str()) {
        Ok(st) => is_autofs_root(&st, m[u].automount().dev_id),
        Err(e) => {
            // The safe side is to unmount.
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to stat automount point '{mount_where}', assuming it is exposed"
            );
            true
        }
    };

    log_unit_warning!(
        m,
        u,
        "Unit is not loaded anymore ({}), {} automount point '{mount_where}'.",
        m[u].load_state,
        if exposed {
            "tearing down"
        } else {
            "abandoning"
        },
    );

    if !exposed {
        // The file system on top is what the requests were waiting for, so
        // tell them it is there. The autofs below cannot be unmounted and
        // stays, until somebody unmounts it by hand.
        automount_release_requests(m, u, Ok(()));
    }
    unmount_autofs(m, u, !exposed);

    // Nobody can do anything about a failed unit without a file.
    m[u].collect_mode = CollectMode::InactiveOrFailed;
    automount_enter_dead(m, u, AutomountResult::FailureResources);
}

fn automount_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let a = m[u].automount();
    debug_assert_eq!(a.state, AutomountState::Dead, "coldplugged twice");
    let state = a.deserialized_state;
    if !matches!(state, AutomountState::Waiting | AutomountState::Running) {
        return Ok(());
    }

    automount_set_where(m, u)?;
    open_dev_autofs(m)?;

    if m[u].load_state != UnitLoadState::Loaded {
        automount_coldplug_vanished(m, u);
        return Ok(());
    }

    let fd = m[u]
        .automount()
        .pipe_fd
        .as_ref()
        .ok_or(Errno::EBADF)?
        .as_raw_fd();
    let source = automount_watch_pipe(m, u, fd)?;
    m[u].automount_mut().pipe_event_source = Some(source);

    if state == AutomountState::Running
        && let Err(e) = automount_start_expire(m, u)
    {
        log_unit_warning_errno!(m, u, e, "Failed to start expiration timer, ignoring");
    }
    automount_set_state(m, u, state);
    Ok(())
}

fn automount_watch_pipe(m: &mut Manager, u: UnitIdx, fd: i32) -> Result<SourceId> {
    let source = m.event.add_io(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m: &mut Manager, _, fired| {
            if let Fired::Io { fd, revents } = fired {
                automount_dispatch_io(m, u, fd, revents);
            }
            Ok(())
        }),
    )?;
    m.event.set_description(source, "automount-io");
    Ok(source)
}

fn automount_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let a = m[u].automount();
    let _ = write!(
        f,
        "{prefix}Automount State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Where: {}\n\
         {prefix}ExtraOptions: {}\n\
         {prefix}DirectoryMode: {:04o}\n\
         {prefix}TimeoutIdleUSec: {}\n",
        a.state,
        a.result,
        strnull(a.mount_where.as_deref()),
        strnull(a.extra_options.as_deref()),
        a.directory_mode,
        format_timespan(a.timeout_idle_usec, USEC_PER_SEC),
    );
}

fn automount_enter_dead(m: &mut Manager, u: UnitIdx, f: AutomountResult) {
    let a = m[u].automount_mut();
    if a.result == AutomountResult::Success
        || matches!(
            f,
            AutomountResult::FailureMountStartLimitHit | AutomountResult::FailureStartLimitHit
        )
    {
        a.result = f;
    }
    let result = a.result;
    let success = result == AutomountResult::Success;
    unit_log_result(m, u, success, result.as_str());
    automount_set_state(
        m,
        u,
        if success {
            AutomountState::Dead
        } else {
            AutomountState::Failed
        },
    );
}

/// Afterwards `dev_autofs_fd` is set.
fn open_dev_autofs(m: &mut Manager) -> Result {
    const PATH: &str = "/dev/autofs";

    if m.dev_autofs_fd.is_some() {
        return Ok(());
    }

    let _ = label_fix(PATH, LabelFixFlags::empty());

    let fd = open(PATH, OFlag::O_CLOEXEC | OFlag::O_RDONLY, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open {PATH}"))?;
    let mut param = AutofsDevIoctl::new(None);
    param
        .call(fd.as_fd(), AutofsCommand::Version)
        .map_err(|e| log_error_errno!(e, "Failed to issue AUTOFS_DEV_IOCTL_VERSION ioctl"))?;
    log_debug!(
        "Autofs kernel version {}.{}",
        param.ver_major,
        param.ver_minor
    );

    m.dev_autofs_fd = Some(fd);
    Ok(())
}

/// Works no matter what is mounted on top of the autofs.
fn open_ioctl_fd(dev_autofs_fd: BorrowedFd, mount_where: &str, devid: u64) -> Result<OwnedFd> {
    #[repr(C)]
    struct WithPath {
        param: AutofsDevIoctl,
        path: [u8; PATH_MAX],
    }

    let mut with_path = WithPath {
        param: AutofsDevIoctl::new(None),
        path: [0; PATH_MAX],
    };
    let n = mount_where.len();
    if n >= PATH_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    with_path.path[..n].copy_from_slice(mount_where.as_bytes());
    with_path.param.size += n as u32 + 1;
    // The kernel's own 32 bit form of the device number.
    with_path.param.args.words = [devid as u32, 0];

    // SAFETY: the path and its terminating NUL follow the struct.
    unsafe {
        autofs_ioctl(
            dev_autofs_fd,
            AutofsCommand::Openmount,
            (&raw mut with_path).cast(),
        )?
    };
    if with_path.param.ioctlfd < 0 {
        return Err(Errno::EIO);
    }
    // SAFETY: the kernel opened this for us.
    let fd = unsafe { OwnedFd::from_raw_fd(with_path.param.ioctlfd) };
    let _ = fd_cloexec(fd.as_fd(), true);
    Ok(fd)
}

fn autofs_protocol(dev_autofs_fd: BorrowedFd, ioctl_fd: BorrowedFd) -> Result {
    let mut version = AutofsDevIoctl::new(Some(ioctl_fd));
    version.call(dev_autofs_fd, AutofsCommand::Protover)?;
    let mut sub_version = AutofsDevIoctl::new(Some(ioctl_fd));
    sub_version.call(dev_autofs_fd, AutofsCommand::Protosubver)?;
    log_debug!(
        "Autofs protocol version {}.{}",
        version.first_word(),
        sub_version.first_word()
    );
    Ok(())
}

fn autofs_set_timeout(dev_autofs_fd: BorrowedFd, ioctl_fd: BorrowedFd, usec: Usec) -> Result {
    let mut param = AutofsDevIoctl::new(Some(ioctl_fd));
    param.args.timeout = if usec == USEC_INFINITY {
        0
    } else {
        usec.div_ceil(USEC_PER_SEC)
    };
    param.call(dev_autofs_fd, AutofsCommand::Timeout)
}

fn autofs_send_ready(
    dev_autofs_fd: BorrowedFd,
    ioctl_fd: BorrowedFd,
    token: u32,
    status: Result,
) -> Result {
    let mut param = AutofsDevIoctl::new(Some(ioctl_fd));
    match status {
        Ok(()) => {
            param.args.words = [token, 0];
            param.call(dev_autofs_fd, AutofsCommand::Ready)
        }
        Err(e) => {
            // Has to be negative, kernels before 4.12 freeze otherwise.
            param.args.words = [token, (-(e as i32)).cast_unsigned()];
            param.call(dev_autofs_fd, AutofsCommand::Fail)
        }
    }
}

#[derive(Clone, Copy)]
enum Requests {
    Mount,
    Expire,
}

impl Automount {
    fn requests_mut(&mut self, requests: Requests) -> &mut IndexSet<u32> {
        match requests {
            Requests::Mount => &mut self.tokens,
            Requests::Expire => &mut self.expire_tokens,
        }
    }
}

/// Answers all requests of a kind. Goes on after an error, and returns the
/// first one.
fn automount_send_ready(m: &mut Manager, u: UnitIdx, requests: Requests, status: Result) -> Result {
    if m[u].automount_mut().requests_mut(requests).is_empty() {
        return Ok(());
    }

    let ioctl_fd = {
        // There is nothing to talk to if open_dev_autofs() failed during
        // coldplug, which left us with the deserialized pipe and tokens.
        let a = m[u].automount();
        let (Some(dev_autofs_fd), Some(mount_where)) = (&m.dev_autofs_fd, &a.mount_where) else {
            return Err(Errno::EBADF);
        };
        open_ioctl_fd(dev_autofs_fd.as_fd(), mount_where, a.dev_id)?
    };

    match status {
        Ok(()) => log_unit_debug!(m, u, "Sending success."),
        Err(e) => {
            log_unit_debug_errno!(m, u, e, "Sending failure");
        }
    }

    let tokens = std::mem::take(m[u].automount_mut().requests_mut(requests));
    let dev_autofs_fd = m.dev_autofs_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    let mut ret = Ok(());
    for token in tokens {
        ret = ret.and(autofs_send_ready(
            dev_autofs_fd,
            ioctl_fd.as_fd(),
            token,
            status,
        ));
    }
    ret
}

fn automount_trigger_notify(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    use MountState as S;
    debug_assert!(
        m[other].load_state.is_complete(),
        "the triggered unit is not loaded yet"
    );

    if !matches!(
        m[u].automount().state,
        AutomountState::Waiting | AutomountState::Running
    ) {
        return;
    }
    if m[other].start_limit_hit {
        return automount_enter_dead(m, u, AutomountResult::FailureMountStartLimitHit);
    }
    if m[other].job.is_some() {
        return;
    }

    let state = m[other].mount().state;

    if matches!(state, S::Mounted | S::Remounting) {
        let _ = automount_send_ready(m, u, Requests::Mount, Ok(()));
        if let Err(e) = automount_start_expire(m, u) {
            log_unit_warning_errno!(m, u, e, "Failed to start expiration timer, ignoring");
        }
        automount_set_state(m, u, AutomountState::Running);
    }

    if matches!(
        state,
        S::Mounting
            | S::MountingDone
            | S::Mounted
            | S::Remounting
            | S::RemountingSigterm
            | S::RemountingSigkill
            | S::UnmountingSigterm
            | S::UnmountingSigkill
            | S::Failed
    ) {
        let _ = automount_send_ready(m, u, Requests::Expire, Err(Errno::ENODEV));
    }

    if state == S::Dead {
        let _ = automount_send_ready(m, u, Requests::Expire, Ok(()));
    }

    if matches!(
        state,
        S::Dead
            | S::Unmounting
            | S::RemountingSigterm
            | S::RemountingSigkill
            | S::UnmountingSigterm
            | S::UnmountingSigkill
            | S::Failed
    ) {
        // Do not leave the clients hanging.
        let _ = automount_send_ready(m, u, Requests::Mount, Err(Errno::ENODEV));
        automount_set_state(m, u, AutomountState::Waiting);
    }
}

fn automount_enter_waiting(m: &mut Manager, u: UnitIdx) {
    debug_assert!(
        m[u].automount().pipe_fd.is_none(),
        "the pipe of an earlier autofs is still open"
    );
    m[u].automount_mut().tokens.clear();

    if mount_autofs(m, u).is_ok() {
        automount_set_state(m, u, AutomountState::Waiting);
    } else {
        automount_enter_dead(m, u, AutomountResult::FailureResources);
    }
}

/// Failures are logged here.
fn mount_autofs(m: &mut Manager, u: UnitIdx) -> Result {
    let mount_where = automount_where(m, u);
    unit_fail_if_noncanonical_mount_path(m, u, &mount_where)?;

    let _ = mkdir_p_label(&mount_where, m[u].automount().directory_mode);
    unit_warn_if_dir_nonempty(m, u, &mount_where);

    open_dev_autofs(m)?;

    let (pipe_fd, write_side) = pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to allocate autofs pipe"))?;
    fd_nonblock(pipe_fd.as_fd(), true).map_err(|e| {
        log_unit_warning_errno!(m, u, e, "Failed to make read side of pipe non-blocking")
    })?;

    let mut options = format!(
        "fd={},pgrp={},minproto=5,maxproto=5,direct",
        write_side.as_raw_fd(),
        getpgrp().as_raw()
    );
    if let Some(extra) = m[u]
        .automount()
        .extra_options
        .as_deref()
        .filter(|o| !o.is_empty())
    {
        options.push(',');
        options.push_str(extra);
    }
    mount_nofollow_verbose(
        LOG_WARNING,
        Some(&format!("systemd-{}", getpid_cached())),
        &mount_where,
        Some("autofs"),
        MsFlags::empty(),
        Some(&options),
    )?;
    drop(write_side);

    let (source, dev_id) =
        set_up_autofs(m, u, &mount_where, pipe_fd.as_raw_fd()).inspect_err(|_| {
            if let Err(e) = repeat_unmount(&mount_where, UNMOUNT_FLAGS) {
                log_unit_warning_errno!(m, u, e, "Failed to unmount, ignoring");
            }
        })?;
    let a = m[u].automount_mut();
    a.pipe_event_source = Some(source);
    a.pipe_fd = Some(pipe_fd);
    a.dev_id = dev_id;
    Ok(())
}

fn set_up_autofs(
    m: &mut Manager,
    u: UnitIdx,
    mount_where: &str,
    pipe_fd: i32,
) -> Result<(SourceId, u64)> {
    let st = stat(mount_where).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to stat new automount point '{mount_where}'"
        )
    })?;

    let dev_autofs_fd = m.dev_autofs_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    let ioctl_fd = open_ioctl_fd(dev_autofs_fd, mount_where, st.st_dev).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to open automount ioctl fd for '{mount_where}'"
        )
    })?;
    autofs_protocol(dev_autofs_fd, ioctl_fd.as_fd()).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to validate autofs protocol for '{mount_where}'"
        )
    })?;
    autofs_set_timeout(
        dev_autofs_fd,
        ioctl_fd.as_fd(),
        m[u].automount().timeout_idle_usec,
    )
    .map_err(|e| {
        log_unit_warning_errno!(m, u, e, "Failed to set autofs timeout for '{mount_where}'")
    })?;

    let source = automount_watch_pipe(m, u, pipe_fd).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to allocate IO event source for autofs mount '{mount_where}'"
        )
    })?;
    Ok((source, st.st_dev))
}

/// Asks the kernel to expire the mount from a child process, as that blocks
/// until we have answered. The child is not tracked, but reaped like any other
/// that is reparented to us.
fn asynchronous_expire(dev_autofs_fd: BorrowedFd, ioctl_fd: BorrowedFd) -> Result {
    let child = pidref_safe_fork_full(
        "(sd-expire)",
        None,
        &mut [dev_autofs_fd.as_raw_fd(), ioctl_fd.as_raw_fd()],
        ForkFlags::RESET_SIGNALS | ForkFlags::CLOSE_ALL_FDS | ForkFlags::REOPEN_LOG,
    )?;
    if let ForkResult::Parent(_) = child {
        return Ok(());
    }

    let error = loop {
        if let Err(e) =
            AutofsDevIoctl::new(Some(ioctl_fd)).call(dev_autofs_fd, AutofsCommand::Expire)
        {
            break e;
        }
    };
    if error != Errno::EAGAIN {
        log_warning_errno!(error, "Failed to expire automount, ignoring");
    }
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_SUCCESS) }
}

fn automount_dispatch_expire(m: &mut Manager, u: UnitIdx) -> Result {
    let a = m[u].automount();
    let dev_autofs_fd = m.dev_autofs_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    let ioctl_fd = open_ioctl_fd(
        dev_autofs_fd,
        a.mount_where.as_deref().unwrap_or_default(),
        a.dev_id,
    )
    .map_err(|e| log_unit_error_errno!(m, u, e, "Couldn't open autofs ioctl fd"))?;
    asynchronous_expire(dev_autofs_fd, ioctl_fd.as_fd())
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to start expire job"))?;
    automount_start_expire(m, u)
}

fn automount_start_expire(m: &mut Manager, u: UnitIdx) -> Result {
    let a = m[u].automount();
    if a.timeout_idle_usec == 0 {
        return Ok(());
    }
    let timeout = (a.timeout_idle_usec / 3).max(USEC_PER_SEC);

    if let Some(source) = a.expire_event_source {
        m.event.set_time_relative(source, timeout)?;
        return m.event.set_enabled(source, Enabled::OneShot);
    }

    let source = m.event.add_time_relative(
        libc::CLOCK_MONOTONIC,
        timeout,
        0,
        Rc::new(move |m: &mut Manager, _, _| automount_dispatch_expire(m, u)),
    )?;
    m.event.set_description(source, "automount-expire");
    m[u].automount_mut().expire_event_source = Some(source);
    Ok(())
}

fn automount_stop_expire(m: &mut Manager, u: UnitIdx) {
    if let Some(source) = m[u].automount().expire_event_source {
        let _ = m.event.set_enabled(source, Enabled::Off);
    }
}

fn automount_enter_running(m: &mut Manager, u: UnitIdx) {
    // It may have been masked in the meantime.
    if m[u].load_state != UnitLoadState::Loaded {
        log_unit_error!(
            m,
            u,
            "Suppressing automount event since unit is no longer loaded."
        );
        return automount_enter_dead(m, u, AutomountResult::FailureResources);
    }

    if unit_stop_pending(m, u) {
        log_unit_debug!(
            m,
            u,
            "Suppressing automount request since unit stop is scheduled."
        );
        let _ = automount_send_ready(m, u, Requests::Mount, Err(Errno::EHOSTDOWN));
        let _ = automount_send_ready(m, u, Requests::Expire, Err(Errno::EHOSTDOWN));
        return;
    }

    let mount_where = automount_where(m, u);
    let _ = mkdir_p_label(&mount_where, m[u].automount().directory_mode);

    let st = match lstat(mount_where.as_str()) {
        Ok(st) => st,
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "Failed to stat automount point");
            return automount_enter_dead(m, u, AutomountResult::FailureResources);
        }
    };
    if !is_autofs_root(&st, m[u].automount().dev_id) {
        // The mount unit was started before we got the request.
        log_unit_info!(m, u, "Automount point already active?");
        let _ = automount_send_ready(m, u, Requests::Mount, Ok(()));
        return;
    }

    let Some(trigger) = m[u].trigger() else {
        log_unit_error!(m, u, "Unit to trigger vanished.");
        return automount_enter_dead(m, u, AutomountResult::FailureResources);
    };
    if let Err(e) = manager_add_job(m, JobType::Start, trigger, JobMode::Replace) {
        log_unit_warning!(
            m,
            u,
            "Failed to queue mount startup job: {}",
            e.bus_error_message()
        );
        return automount_enter_dead(m, u, AutomountResult::FailureResources);
    }

    automount_set_state(m, u, AutomountState::Running);
}

fn automount_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(
            m[u].automount().state,
            AutomountState::Dead | AutomountState::Failed
        ),
        "started while active"
    );

    let mount_where = automount_where(m, u);
    if path_is_mount_point(&mount_where) == Ok(true) {
        log_unit_error!(
            m,
            u,
            "Path {mount_where} is already a mount point, refusing start."
        );
        return Err(Errno::EEXIST);
    }

    unit_acquire_invocation_id(m, u)?;
    m[u].automount_mut().result = AutomountResult::Success;
    automount_enter_waiting(m, u);
    Ok(true)
}

fn automount_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(
            m[u].automount().state,
            AutomountState::Waiting | AutomountState::Running
        ),
        "stopped while inactive"
    );
    automount_enter_dead(m, u, AutomountResult::Success);
    Ok(true)
}

fn automount_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, fds: &mut FdSet) -> Result {
    let a = m[u].automount();
    let _ = serialize_item(f, "state", a.state.as_str());
    let _ = serialize_item(f, "result", a.result.as_str());
    let _ = serialize_item_format(f, "dev-id", a.dev_id);
    for token in &a.tokens {
        let _ = serialize_item_format(f, "token", token);
    }
    for token in &a.expire_tokens {
        let _ = serialize_item_format(f, "expire-token", token);
    }
    serialize_fd(f, fds, "pipe-fd", a.pipe_fd.as_ref().map(|fd| fd.as_fd()))?;
    Ok(())
}

fn automount_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match AutomountState::from_string(value) {
            Some(state) => m[u].automount_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "result" => match AutomountResult::from_string(value) {
            None => log_unit_debug!(m, u, "Failed to parse result value: {value}"),
            Some(AutomountResult::Success) => {}
            Some(f) => m[u].automount_mut().result = f,
        },
        "dev-id" => match safe_atou64(value) {
            Ok(d) => m[u].automount_mut().dev_id = d,
            Err(_) => log_unit_debug!(m, u, "Failed to parse dev-id value: {value}"),
        },
        "token" | "expire-token" => match safe_atou(value) {
            Ok(token) => {
                let requests = if key == "token" {
                    Requests::Mount
                } else {
                    Requests::Expire
                };
                m[u].automount_mut().requests_mut(requests).insert(token);
            }
            Err(_) => log_unit_debug!(m, u, "Failed to parse token value: {value}"),
        },
        "pipe-fd" => m[u].automount_mut().pipe_fd = deserialize_fd(fds, value).ok(),
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn automount_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    let Some(trigger) = m[u].trigger() else {
        return true;
    };
    unit_vtable(m, trigger)
        .may_gc
        .is_none_or(|may_gc| may_gc(m, trigger))
}

fn automount_dispatch_io(m: &mut Manager, u: UnitIdx, fd: i32, events: u32) {
    if events & (libc::EPOLLHUP | libc::EPOLLERR) as u32 != 0 {
        log_unit_error!(
            m,
            u,
            "Got hangup/error on autofs pipe from kernel. Likely our automount point has been unmounted by someone or something else?"
        );
        return automount_enter_dead(m, u, AutomountResult::FailureUnmounted);
    }
    if events != libc::EPOLLIN as u32 {
        log_unit_error!(m, u, "Got invalid poll event {events} on pipe (fd={fd})");
        return automount_enter_dead(m, u, AutomountResult::FailureResources);
    }

    if automount_dispatch_packet(m, u).is_err() {
        automount_enter_dead(m, u, AutomountResult::FailureResources);
    }
}

fn read_packet(fd: BorrowedFd) -> Result<AutofsV5Packet> {
    let mut packet = [0; size_of::<AutofsV5Packet>()];
    loop_read_exact(fd, &mut packet, true)?;
    // SAFETY: the buffer has the size of the struct, which is valid with any
    // contents.
    Ok(unsafe { packet.as_ptr().cast::<AutofsV5Packet>().read_unaligned() })
}

/// Handles one request of the kernel. Failures are logged here.
fn automount_dispatch_packet(m: &mut Manager, u: UnitIdx) -> Result {
    let a = m[u].automount();
    let packet = read_packet(a.pipe_fd.as_ref().ok_or(Errno::EBADF)?.as_fd())
        .map_err(|e| log_unit_error_errno!(m, u, e, "Invalid read from pipe"))?;
    let mount_where = automount_where(m, u);

    match packet.packet_type {
        AUTOFS_PTYPE_MISSING_DIRECT => {
            if packet.pid > 0 {
                let comm = pid_get_comm(packet.pid as libc::pid_t).ok();
                log_unit_info!(
                    m,
                    u,
                    "Got automount request for {mount_where}, triggered by {} ({})",
                    packet.pid,
                    strna(comm.as_deref())
                );
            } else {
                log_unit_debug!(m, u, "Got direct mount request on {mount_where}");
            }
            m[u].automount_mut().tokens.insert(packet.wait_queue_token);
            automount_enter_running(m, u);
        }
        AUTOFS_PTYPE_EXPIRE_DIRECT => {
            log_unit_debug!(m, u, "Got direct umount request on {mount_where}");
            automount_stop_expire(m, u);
            m[u].automount_mut()
                .expire_tokens
                .insert(packet.wait_queue_token);

            let Some(trigger) = m[u].trigger() else {
                log_unit_error!(m, u, "Unit to trigger vanished.");
                return Err(Errno::ENOENT);
            };
            manager_add_job(m, JobType::Stop, trigger, JobMode::Replace).map_err(|e| {
                log_unit_warning!(
                    m,
                    u,
                    "Failed to queue unmount job: {}",
                    e.bus_error_message()
                );
                e.errno()
            })?;
        }
        other => log_unit_error!(m, u, "Received unknown automount request {other}"),
    }
    Ok(())
}

fn automount_shutdown(m: &mut Manager) {
    m.dev_autofs_fd = None;
}

fn automount_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].automount().state == AutomountState::Failed {
        automount_set_state(m, u, AutomountState::Dead);
    }
    m[u].automount_mut().result = AutomountResult::Success;
}

fn automount_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    unit_type_supported(UnitType::Mount)
        && *SUPPORTED.get_or_init(|| access("/dev/autofs", AccessFlags::F_OK).is_ok())
}

fn automount_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    unit_test_trigger_loaded(m, u)?;
    unit_test_start_limit(m, u)
        .inspect_err(|_| automount_enter_dead(m, u, AutomountResult::FailureStartLimitHit))?;
    Ok(true)
}

pub static AUTOMOUNT_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Automount"),
    can_transient: true,
    can_fail: true,
    can_trigger: true,
    exclude_from_switch_root_serialization: true,
    init: Some(automount_init),
    done: Some(automount_done),
    coldplug: Some(automount_coldplug),
    dump: Some(automount_dump),
    start: Some(automount_start),
    stop: Some(automount_stop),
    serialize: Some(automount_serialize),
    deserialize_item: Some(automount_deserialize_item),
    may_gc: Some(automount_may_gc),
    trigger_notify: Some(automount_trigger_notify),
    reset_failed: Some(automount_reset_failed),
    bus_set_property: Some(bus_automount_set_property),
    shutdown: Some(automount_shutdown),
    supported: Some(automount_supported),
    status_message_formats: UnitStatusMessageFormats {
        finished_start_job: &[
            (JobResult::Done, "Set up automount {}."),
            (JobResult::Failed, "Failed to set up automount {}."),
        ],
        finished_stop_job: &[
            (JobResult::Done, "Unset automount {}."),
            (JobResult::Failed, "Failed to unset automount {}."),
        ],
        ..UnitStatusMessageFormats::DEFAULT
    },
    test_startable: Some(automount_test_startable),
    ..UnitVTable::base(
        &["Unit", "Automount", "Install"],
        || UnitKind::Automount(Box::default()),
        automount_load,
        |m, u| state_translation(m[u].automount().state),
        |m, u| m[u].automount().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_are_those_of_the_kernel() {
        assert_eq!(size_of::<AutofsDevIoctl>(), 24);
        assert_eq!(std::mem::offset_of!(AutofsDevIoctl, args), 16);
        assert_eq!(size_of::<AutofsV5Packet>(), 304);
        assert_eq!(std::mem::offset_of!(AutofsV5Packet, name), 44);
    }
}
