//! `src/home/homed-home.c`: one home, i.e. a user record and the area it is about, and the operations on it, which
//! systemd-homework carries out.

use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use libc::{mode_t, uid_t};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{FileStat, Mode, stat};
use nix::unistd::{mkdir, mkfifo, unlink};
use sd_basic::btrfs_util::{btrfs_is_subvol_fd, btrfs_subvol_get_subtree_quota_fd};
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::config::{BINDIR, SYSTEMD_HOMEWORK_PATH};
use sd_basic::const_concat;
use sd_basic::env_util::{setenv_systemd_exec_pid, strv_env_get};
use sd_basic::errno::{errno_is_not_supported, errno_to_name};
use sd_basic::fileio::{
    ReadFullFileFlags, WriteStringFileFlags as W, read_full_fd, read_one_line_file,
    write_string_file,
};
use sd_basic::filesystems::{FsType, fs_type_to_string};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING, log_enabled, log_get_max_level};
use sd_basic::memfd_util::{memfd_new, memfd_new_and_seal_string};
use sd_basic::mkdir::{MkdirFlags, mkdir_safe};
use sd_basic::parse_util::{parse_boolean, safe_atoi, safe_atou64};
use sd_basic::path_util::{path_extract_directory, path_join, path_startswith};
use sd_basic::pidref::{
    PidRef, pidref_is_set, pidref_kill, pidref_wait_for_terminate, pidref_wait_for_terminate_full,
};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork, pidref_safe_fork_full};
use sd_basic::quota_util::{QIF_DQBLKSIZE, qcmd, quotactl_fd_with_fallback};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::signal_util::signal_to_string;
use sd_basic::stat_util::xstatfsat;
use sd_basic::strv::strv_equal_ignore_order;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_SEC, format_timespan, now};
use sd_basic::uid_classification::{
    gid_is_dynamic, gid_is_system, uid_is_dynamic, uid_is_greeter, uid_is_system,
};
use sd_basic::user_util::{fully_set_uid_gid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_full_errno_field, log_info, log_warning, log_warning_errno, log_warning_errno_field,
    string_table,
};
use sd_bus::names::*;
use sd_bus::{Error, Message};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_device::Device;
use sd_dissect::resize_fs::{minimal_size_by_fs_magic, minimal_size_by_fs_name};
use sd_event::{Enabled, PRIORITY_IDLE, PRIORITY_NORMAL, SourceId};
use sd_home_shared::{
    BlobFds, HOME_RETRY_DEACTIVATE_USEC, HOMEWORK_BLOB_FDMAP_FIELD, SD_HOMED_UPDATE_OFFLINE,
    SecretRecord, USER_DISK_SIZE_MAX, USER_DISK_SIZE_MIN, UserRecordSignature, UserTest,
    erase_json, erase_string, format_record_for_log, home_record_dir, home_system_blob_dir,
    suitable_realm, suitable_user_name, user_record_bad_authentication,
    user_record_check_password_quality, user_record_good_authentication,
    user_record_make_hashed_password, user_record_merge_secret, user_record_ratelimit,
    user_record_set_disk_size, user_record_set_password_change_now,
    user_record_set_rebalance_weight, user_record_shall_rebalance, user_record_test_home_directory,
    user_record_test_image_path, user_record_update_last_changed,
};
use sd_userdb::user_record::{MODE_INVALID, REBALANCE_WEIGHT_OFF};
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserRecordMask as M, UserStorage};
use sd_varlink::json::{self, Builder, FormatFlags, ParseFlags, Value};

use crate::homed_bus::invalid_args;
use crate::homed_home_bus::{bus_home_emit_change, bus_home_emit_remove};
use crate::homed_manager::{
    HomeId, Manager, manager_enqueue_gc, manager_enqueue_rescan, manager_reschedule_rebalance,
    manager_schedule_rebalance, manager_sign_user_record, manager_verify_user_record,
};
use crate::homed_manager_bus::bus_manager_emit_auto_login_changed;
use crate::homed_operation::{
    Failure, Fallible, Operation, OperationType, operation_new, operation_result,
    operation_result_unref,
};

const HOME_USERS_MAX: usize = 500;
const PENDING_OPERATIONS_MAX: usize = 100;

string_table! {
    pub enum HomeState {
        /// The home exists, but the local record does not.
        Unfixated = "unfixated",
        /// The local record exists, but the home does not.
        Absent = "absent",
        /// Both exist, but the user is not logged in.
        Inactive = "inactive",
        /// The same, but the home directory was not cleanly deactivated.
        Dirty = "dirty",
        /// The local record is being generated from the home.
        Fixating = "fixating",
        FixatingForActivation = "fixating-for-activation",
        FixatingForAcquire = "fixating-for-acquire",
        Activating = "activating",
        ActivatingForAcquire = "activating-for-acquire",
        Deactivating = "deactivating",
        /// The user is logged in.
        Active = "active",
        /// Not logged in anymore, but some process kept us from deactivating it. We keep trying.
        Lingering = "lingering",
        Locking = "locking",
        Locked = "locked",
        Unlocking = "unlocking",
        UnlockingForAcquire = "unlocking-for-acquire",
        Creating = "creating",
        Removing = "removing",
        Updating = "updating",
        UpdatingWhileActive = "updating-while-active",
        Resizing = "resizing",
        ResizingWhileActive = "resizing-while-active",
        Passwd = "passwd",
        PasswdWhileActive = "passwd-while-active",
        Authenticating = "authenticating",
        AuthenticatingWhileActive = "authenticating-while-active",
        AuthenticatingForAcquire = "authenticating-for-acquire",
    }
}

use HomeState as S;

impl HomeState {
    /// `HOME_STATE_IS_ACTIVE()`
    pub fn is_active(self) -> bool {
        self == S::Lingering || self.shall_pin()
    }

    /// `HOME_STATE_SHALL_PIN()`: like `is_active()`, except for lingering homes.
    fn shall_pin(self) -> bool {
        matches!(
            self,
            S::Active
                | S::UpdatingWhileActive
                | S::ResizingWhileActive
                | S::PasswdWhileActive
                | S::AuthenticatingWhileActive
                | S::AuthenticatingForAcquire
        )
    }

    /// `HOME_STATE_IS_EXECUTING_OPERATION()`
    fn is_executing_operation(self) -> bool {
        !matches!(
            self,
            S::Unfixated
                | S::Absent
                | S::Inactive
                | S::Dirty
                | S::Active
                | S::Lingering
                | S::Locked
        )
    }

    /// `HOME_STATE_MAY_RETRY_DEACTIVATE()`: when to leave the timer on.
    fn may_retry_deactivate(self) -> bool {
        self.is_active()
            || matches!(
                self,
                S::Deactivating | S::Locking | S::Unlocking | S::UnlockingForAcquire
            )
    }
}

pub struct Home {
    pub user_name: String,
    pub aliases: Vec<String>,
    pub uid: uid_t,

    /// If it was found as a device that was plugged in, the path of that.
    pub sysfs: Option<String>,

    /// Only set while something is being done, or if the home is unfixated or locked. Otherwise
    /// [`home_get_state`] looks at the mounts and files.
    pub state: Option<HomeState>,
    /// Signed by nobody but us, if that is known.
    pub signed_locally: Option<bool>,

    pub record: UserRecord,

    pub worker_pid: PidRef,
    worker_stdout_fd: Option<OwnedFd>,
    worker_event_source: Option<SourceId>,
    worker_error_code: i32,

    /// Has the message that is to be replied to when it is done.
    pub current_operation: Option<Rc<Operation>>,

    /// The passwords in plain text, only for a short time.
    secret: Option<SecretRecord>,

    /// Whether to forget about the record if creating the home fails.
    pub unregister_on_failure: bool,

    /// The reading ends of FIFOs in /run/systemd/home/ whose writing ends are the references to the home: nobody
    /// has one anymore when we see EOF. There are two of them, for clients that are fine with the home being
    /// locked when the system is suspended, and for the others.
    pub ref_event_source_please_suspend: Option<SourceId>,
    pub ref_event_source_dont_suspend: Option<SourceId>,

    pub pending_operations: VecDeque<Rc<Operation>>,
    pending_event_source: Option<SourceId>,

    /// Whether the bus was told about this object.
    pub announced: bool,
    /// Coalesces PropertiesChanged signals.
    pub deferred_change_event_source: Option<SourceId>,

    /// The home directory while the user is logged in, to keep it busy.
    pin_fd: Option<OwnedFd>,

    /// Tries again and again to unmount the home directory after use.
    retry_deactivate_event_source: Option<SourceId>,

    /// Has a BSD lock on the image.
    luks_lock_fd: Option<OwnedFd>,

    pub rebalance_size: u64,
    pub rebalance_usage: u64,
    pub rebalance_free: u64,
    pub rebalance_min: Option<u64>,
    pub rebalance_weight: u64,
    pub rebalance_goal: u64,
    pub rebalance_pending: bool,
}

/// `pidref_done_sigkill_wait()`
impl Drop for Home {
    fn drop(&mut self) {
        if pidref_is_set(&self.worker_pid) {
            let _ = pidref_kill(&self.worker_pid, libc::SIGKILL);
            let _ = pidref_wait_for_terminate(&self.worker_pid);
        }
    }
}

/// Stricter than what user records in general are allowed to say.
fn suitable_home_record(hr: &UserRecord) -> Result {
    let user_name = hr.user_name.as_deref().ok_or(Errno::EUNATCH)?;
    if !suitable_user_name(user_name) || !uid_is_valid(hr.uid) {
        return Err(Errno::EINVAL);
    }
    let gid = hr.gid();
    if uid_is_system(hr.uid)
        || gid_is_system(gid)
        || uid_is_dynamic(hr.uid)
        || gid_is_dynamic(gid)
        || uid_is_greeter(hr.uid)
    {
        return Err(Errno::EADDRNOTAVAIL);
    }
    if gid != hr.uid {
        return Err(Errno::EBADSLT);
    }
    if let Some(realm) = &hr.realm
        && !suitable_realm(realm)?
    {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

pub fn home_new(m: &mut Manager, hr: &UserRecord, sysfs: Option<&str>) -> Result<HomeId> {
    suitable_home_record(hr)?;
    let user_name = hr.user_name.clone().ok_or(Errno::EUNATCH)?;

    if m.home_by_name(&user_name).is_some()
        || hr.aliases.iter().any(|a| m.home_by_name(a).is_some())
        || m.home_by_uid(hr.uid).is_some()
        || sysfs.is_some_and(|s| m.home_by_sysfs(s).is_some())
    {
        return Err(Errno::EBUSY);
    }
    if m.homes.len() >= HOME_USERS_MAX {
        return Err(Errno::EUSERS);
    }

    let record = hr.clone_with(L::LOAD_MASK_SECRET | L::PERMISSIVE)?;
    let h = m.insert_home(Home {
        user_name: user_name.clone(),
        aliases: hr.aliases.clone(),
        uid: hr.uid,
        sysfs: sysfs.map(str::to_owned),
        state: None,
        signed_locally: None,
        record,
        worker_pid: PidRef::default(),
        worker_stdout_fd: None,
        worker_event_source: None,
        worker_error_code: 0,
        current_operation: None,
        secret: None,
        unregister_on_failure: false,
        ref_event_source_please_suspend: None,
        ref_event_source_dont_suspend: None,
        pending_operations: VecDeque::new(),
        pending_event_source: None,
        announced: false,
        deferred_change_event_source: None,
        pin_fd: None,
        retry_deactivate_event_source: None,
        luks_lock_fd: None,
        rebalance_size: 0,
        rebalance_usage: 0,
        rebalance_free: 0,
        rebalance_min: None,
        rebalance_weight: 0,
        rebalance_goal: 0,
        rebalance_pending: false,
    });

    let blob = path_join(&[&home_system_blob_dir(), &user_name]);
    if let Err(e) = mkdir_safe(&blob, 0o755, 0, 0, MkdirFlags::IGNORE_EXISTING) {
        log_warning_errno!(e, "Failed to create blob dir for user '{user_name}'");
    }

    bus_manager_emit_auto_login_changed(m);
    bus_home_emit_change(m, h);
    let _ = manager_schedule_rebalance(m, false);
    Ok(h)
}

pub fn home_free(m: &mut Manager, h: HomeId) {
    if m.homes.contains_key(&h) {
        bus_home_emit_remove(m, h);
        bus_manager_emit_auto_login_changed(m);
    }
    let Some(home) = m.homes.shift_remove(&h) else {
        return;
    };
    if m.gc_focus == Some(h) {
        m.gc_focus = None;
    }
    let _ = manager_schedule_rebalance(m, false);

    let event = &mut m.daemon.event;
    for source in [
        home.worker_event_source,
        home.ref_event_source_please_suspend,
        home.ref_event_source_dont_suspend,
        home.pending_event_source,
        home.deferred_change_event_source,
        home.retry_deactivate_event_source,
    ]
    .into_iter()
    .flatten()
    {
        event.remove(source);
    }
}

pub fn home_set_record(m: &mut Manager, h: HomeId, hr: &UserRecord) -> Result {
    let home = &m[h];
    if home.record.equal(hr) {
        return Ok(());
    }
    suitable_home_record(hr)?;
    if !home.record.compatible(hr) {
        return Err(Errno::EREMCHG);
    }
    // The list of aliases cannot be changed for now.
    if !strv_equal_ignore_order(&home.aliases, &hr.aliases) {
        return Err(Errno::EREMCHG);
    }
    if !hr.mask.contains(M::REGULAR) || hr.mask.contains(M::SECRET) {
        return Err(Errno::EINVAL);
    }

    let new_hr = if home.record.mask.contains(M::STATUS) {
        let mut v = hr.json.clone();
        let status = home
            .record
            .json
            .get("status")
            .cloned()
            .unwrap_or(Value::NULL);
        json::set_field(&mut v, "status", status)?;
        UserRecord::load(&v, L::LOAD_REFUSE_SECRET | L::PERMISSIVE)?
    } else {
        hr.clone()
    };
    if m.home_by_uid(new_hr.uid).is_some_and(|other| other != h) {
        return Err(Errno::EBUSY);
    }

    let home = &mut m[h];
    home.uid = new_hr.uid;
    home.record = new_hr;

    // The new one might have a different setting for automatic logins.
    bus_manager_emit_auto_login_changed(m);
    bus_home_emit_change(m, h);
    Ok(())
}

fn identity_path(h: &Home) -> String {
    path_join(&[&home_record_dir(), &format!("{}.identity", h.user_name)])
}

pub fn home_save_record(h: &Home) -> Result {
    let mut v = h.record.json.clone();
    if let Err(e) = json::normalize(&mut v) {
        log_warning_errno_field!(e, "User record could not be normalized.");
    }
    let text = json::format(&v, FormatFlags::PRETTY | FormatFlags::NEWLINE)?;

    let _ = mkdir("/var/lib/systemd/", Mode::from_bits_truncate(0o755));
    let _ = mkdir(home_record_dir().as_str(), Mode::from_bits_truncate(0o700));
    write_string_file(
        &identity_path(h),
        &text,
        W::ATOMIC | W::CREATE | W::MODE_0600 | W::SYNC,
    )
}

pub fn home_unlink_record(h: &Home) -> Result {
    for path in [
        identity_path(h),
        format!("/run/systemd/home/{}.ref", h.user_name),
    ] {
        match unlink(path.as_str()) {
            Err(Errno::ENOENT) => {}
            r => r?,
        }
    }
    let blob = path_join(&[&home_system_blob_dir(), &h.user_name]);
    rm_rf(
        &blob,
        RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK,
    )
}

fn home_unpin(h: &mut Home) {
    if h.pin_fd.take().is_some() {
        log_debug!("Successfully closed pin fd on home for {}.", h.user_name);
    }
}

fn home_pin(h: &mut Home) {
    if h.pin_fd.is_some() {
        return;
    }
    let path = h.record.home_directory().to_owned();
    match open(
        path.as_str(),
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => {
            h.pin_fd = Some(fd);
            log_debug!("Successfully pinned home directory '{path}'.");
        }
        Err(e) => drop(log_warning_errno!(
            e,
            "Couldn't open home directory '{path}' for pinning, ignoring"
        )),
    }
}

fn home_update_pin_fd(h: &mut Home, state: Option<HomeState>) {
    if state.unwrap_or_else(|| home_get_state(h)).shall_pin() {
        home_pin(h);
    } else {
        home_unpin(h);
    }
}

fn home_maybe_close_luks_lock_fd(h: &mut Home, state: Option<HomeState>) {
    if h.luks_lock_fd.is_none() {
        return;
    }
    let state = state.unwrap_or_else(|| home_get_state(h));
    if state.is_executing_operation() || state.is_active() || state == S::Locked {
        return;
    }
    h.luks_lock_fd = None;
    log_debug!(
        "Successfully closed LUKS backing file lock for {}.",
        h.user_name
    );
}

/// Stops the timer if the home directory is deactivated, is about to be used again, or is referenced again.
fn home_maybe_stop_retry_deactivate(m: &mut Manager, h: HomeId, state: HomeState) {
    let home = &m[h];
    if state.may_retry_deactivate() && !home_is_referenced(home) {
        return;
    }
    drop_retry_deactivate(m, h);
}

fn drop_retry_deactivate(m: &mut Manager, h: HomeId) {
    let mut source = m[h].retry_deactivate_event_source.take();
    m.daemon.event.drop_source(&mut source);
}

fn home_on_retry_deactivate(m: &mut Manager, h: HomeId) {
    drop_retry_deactivate(m, h);

    let state = home_get_state(&m[h]);
    if !state.may_retry_deactivate() {
        return;
    }
    if matches!(state, S::Active | S::Lingering) {
        log_info!("Again trying to deactivate home directory.");
        // This starts the timer again.
        let _ = home_deactivate_internal(m, h, false);
    } else {
        home_start_retry_deactivate(m, h);
    }
}

fn home_start_retry_deactivate(m: &mut Manager, h: HomeId) {
    let home = &m[h];
    if home.retry_deactivate_event_source.is_some() || home_is_referenced(home) {
        return;
    }
    let r = m.daemon.event.add_time_relative(
        libc::CLOCK_MONOTONIC,
        HOME_RETRY_DEACTIVATE_USEC,
        USEC_PER_MINUTE,
        Rc::new(move |m: &mut Manager, _, _| {
            home_on_retry_deactivate(m, h);
            Ok(())
        }),
    );
    match r {
        Ok(source) => {
            m.daemon.event.set_description(source, "retry-deactivate");
            m[h].retry_deactivate_event_source = Some(source);
        }
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to install retry-deactivate event source, ignoring"
        )),
    }
}

/// `None` leaves the state to what [`home_get_state`] finds out.
fn home_set_state(m: &mut Manager, h: HomeId, state: Option<HomeState>) {
    let home = &mut m[h];
    let old_state = home_get_state(home);
    home.state = state;
    let new_state = home_get_state(home);

    log_info!(
        "{}: changing state {old_state} {} {new_state}",
        home.user_name,
        glyph(Glyph::ArrowRight)
    );

    home_update_pin_fd(home, Some(new_state));
    home_maybe_close_luks_lock_fd(home, Some(new_state));
    home_maybe_stop_retry_deactivate(m, h, new_state);

    if old_state.is_executing_operation() && !new_state.is_executing_operation() {
        // Something was finished, so it is the turn of what is pending.
        let _ = home_schedule_operation(m, h, None);
        let _ = manager_reschedule_rebalance(m);
        manager_enqueue_gc(m, Some(h));
    }
}

/// `None` if the worker sent no record.
fn home_parse_worker_stdout(fd: &OwnedFd) -> Result<Option<UserRecord>> {
    let st =
        nix::sys::stat::fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat stdout fd"))?;
    if st.st_size == 0 {
        return Ok(None);
    }
    nix::unistd::lseek(fd, 0, nix::unistd::Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "Failed to seek to beginning of memfd"))?;
    let text = read_full_fd(fd.as_fd(), None, None, ReadFullFileFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to read from client"))?;
    log_debug!("Got from worker: {}", String::from_utf8_lossy(&text));

    let v = json::parse(&text, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse identity at {}:{}",
            e.line,
            e.column
        )
    })?;
    UserRecord::load(&v, L::LOAD_REFUSE_SECRET | L::PERMISSIVE)
        .map(Some)
        .map_err(|e| log_error_errno!(e, "Failed to load home record identity"))
}

/// Whether the record is signed by our key alone, an error if we do not accept it.
fn home_verify_user_record(m: &Manager, hr: &UserRecord) -> Fallible<bool> {
    let name = hr.user_name.as_deref().unwrap_or("(null)");
    let refuse = |errno, what: &str| {
        log_error!("Home {name} contains user record that is not signed {what}, refusing.");
        let message = format!("User record {name} is not signed {what}, refusing.");
        Err(Failure {
            errno,
            error: Some(Error::new(BUS_ERROR_BAD_SIGNATURE, message)),
        })
    };
    match manager_verify_user_record(m, hr) {
        Ok(UserRecordSignature::SignedExclusive) => {
            log_info!("Home {name} is signed exclusively by our key, accepting.");
            Ok(true)
        }
        Ok(UserRecordSignature::Signed) => {
            log_info!("Home {name} is signed by our key (and others), accepting.");
            Ok(false)
        }
        Ok(UserRecordSignature::Foreign) => {
            log_info!("Home {name} is signed by foreign key we like, accepting.");
            Ok(false)
        }
        Ok(UserRecordSignature::Unsigned) => refuse(Errno::EPERM, "at all"),
        Err(e @ Errno::ENOKEY) => refuse(e, "by any known key"),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to verify signature on user record for {name}, refusing fixation"
        )
        .into()),
    }
}

/// Makes an error for the client of the one that the worker failed with.
fn convert_worker_errno(h: &Home, e: Errno) -> Failure {
    let n = &h.user_name;
    let (name, message) = match e {
        Errno::EMSGSIZE => (
            BUS_ERROR_BAD_HOME_SIZE,
            "File systems of this type cannot be shrunk".into(),
        ),
        Errno::ETXTBSY => (
            BUS_ERROR_BAD_HOME_SIZE,
            "File systems of this type can only be shrunk offline".into(),
        ),
        Errno::ERANGE => (BUS_ERROR_BAD_HOME_SIZE, "File system size too small".into()),
        Errno::ENOLINK => (
            SD_BUS_ERROR_NOT_SUPPORTED,
            "System does not support selected storage backend".into(),
        ),
        Errno::EPROTONOSUPPORT => (
            SD_BUS_ERROR_NOT_SUPPORTED,
            "System does not support selected file system".into(),
        ),
        Errno::ENOTTY => (
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Operation not supported on storage backend".into(),
        ),
        Errno::ESOCKTNOSUPPORT => (
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Operation not supported on file system".into(),
        ),
        Errno::ENOKEY => (
            BUS_ERROR_BAD_PASSWORD,
            format!("Password for home {n} is incorrect or not sufficient for authentication."),
        ),
        Errno::EBADSLT => (
            BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN,
            format!(
                "Password for home {n} is incorrect or not sufficient, and configured security token not found either."
            ),
        ),
        Errno::EREMOTEIO => (
            BUS_ERROR_BAD_RECOVERY_KEY,
            format!("Recovery key for home {n} is incorrect or not sufficient for authentication."),
        ),
        Errno::ENOANO => (
            BUS_ERROR_TOKEN_PIN_NEEDED,
            "PIN for security token required.".into(),
        ),
        Errno::ERFKILL => (
            BUS_ERROR_TOKEN_PROTECTED_AUTHENTICATION_PATH_NEEDED,
            "Security token requires protected authentication path.".into(),
        ),
        Errno::EMEDIUMTYPE => (
            BUS_ERROR_TOKEN_USER_PRESENCE_NEEDED,
            "Security token requires presence confirmation.".into(),
        ),
        Errno::ENOCSI => (
            BUS_ERROR_TOKEN_USER_VERIFICATION_NEEDED,
            "Security token requires user verification.".into(),
        ),
        Errno::ENOSTR => (
            BUS_ERROR_TOKEN_ACTION_TIMEOUT,
            "Token action timeout. (User was supposed to verify presence or similar, by interacting with the token, \
             and didn't do that in time.)"
                .into(),
        ),
        Errno::EOWNERDEAD => (
            BUS_ERROR_TOKEN_PIN_LOCKED,
            "PIN of security token locked.".into(),
        ),
        Errno::ENOLCK => (
            BUS_ERROR_TOKEN_BAD_PIN,
            "Bad PIN of security token.".into(),
        ),
        Errno::ETOOMANYREFS => (
            BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT,
            "Bad PIN of security token, and only a few tries left.".into(),
        ),
        Errno::EUCLEAN => (
            BUS_ERROR_TOKEN_BAD_PIN_ONE_TRY_LEFT,
            "Bad PIN of security token, and only one try left.".into(),
        ),
        Errno::EBUSY => return used_or_executing(h),
        Errno::ENOEXEC => (
            BUS_ERROR_HOME_NOT_ACTIVE,
            format!("Home {n} is currently not active"),
        ),
        Errno::ENOSPC => (
            BUS_ERROR_NO_DISK_SPACE,
            format!("Not enough disk space for home {n}"),
        ),
        Errno::EKEYREVOKED => (
            BUS_ERROR_HOME_CANT_AUTHENTICATE,
            format!("Home {n} has no password or other authentication mechanism defined."),
        ),
        Errno::EADDRINUSE => (
            BUS_ERROR_HOME_IN_USE,
            format!("Home {n} is currently being used elsewhere."),
        ),
        Errno::ENETUNREACH => (
            BUS_ERROR_HOME_ABSENT,
            format!("Backing storage for {n} currently absent."),
        ),
        _ => return e.into(),
    };
    Failure {
        errno: e,
        error: Some(Error::new(name, message)),
    }
}

fn failure(name: &str, message: String) -> Failure {
    Error::new(name, message).into()
}

fn used_or_executing(h: &Home) -> Failure {
    let n = &h.user_name;
    failure(
        BUS_ERROR_HOME_BUSY,
        format!(
            "Home {n} is currently being used, or an operation on home {n} is currently being executed."
        ),
    )
}

fn executing(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_BUSY,
        format!(
            "An operation on home {} is currently being executed.",
            h.user_name
        ),
    )
}

fn absent(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_ABSENT,
        format!(
            "Home {} is currently missing or not plugged in.",
            h.user_name
        ),
    )
}

fn locked(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_LOCKED,
        format!("Home {} is currently locked.", h.user_name),
    )
}

fn not_fixated(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_UNFIXATED,
        format!("Home {} has not been fixated yet.", h.user_name),
    )
}

fn signed_by_others(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_RECORD_SIGNED,
        format!(
            "Home {} is signed and cannot be modified locally.",
            h.user_name
        ),
    )
}

fn home_count_bad_authentication(h: &mut Home, error: Errno, save: bool) {
    // A password, a password without the token, or a recovery key is wrong.
    if !matches!(error, Errno::ENOKEY | Errno::EBADSLT | Errno::EREMOTEIO) {
        return;
    }
    if let Err(e) = user_record_bad_authentication(&mut h.record) {
        log_warning_errno!(e, "Failed to increase bad authentication counter, ignoring");
        return;
    }
    if save {
        save_or_warn(h);
    }
}

fn save_or_warn(h: &Home) {
    if let Err(e) = home_save_record(h) {
        log_warning_errno!(e, "Failed to write home record to disk, ignoring");
    }
}

fn count_good_authentication(h: &mut Home) -> Result {
    user_record_good_authentication(&mut h.record).map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to increase good authentication counter, ignoring"
        )
    })
}

/// What the worker returned.
type WorkerResult = Result<Option<UserRecord>>;

fn home_fixate_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let secret = m[h].secret.take();

    let r = (|| -> Fallible {
        let hr = ret
            .map_err(|e| {
                home_count_bad_authentication(&mut m[h], e, false);
                log_error_errno!(e, "Fixation failed");
                convert_worker_errno(&m[h], e)
            })?
            .ok_or_else(|| {
                log_error!("Did not receive user record from worker process, fixation failed.");
                Errno::EIO
            })?;
        let signed_locally = home_verify_user_record(m, &hr)?;
        home_set_record(m, h, &hr)
            .map_err(|e| log_error_errno!(e, "Failed to update home record"))?;
        m[h].signed_locally = Some(signed_locally);
        Ok(())
    })();
    if let Err(f) = r {
        // It stays unfixated then.
        operation_result_unref(&mut m[h].current_operation, Err(f));
        home_set_state(m, h, Some(S::Unfixated));
        return;
    }

    // If an activation follows, that one is what counts.
    let state = m[h].state;
    if state == Some(S::Fixating) {
        let _ = count_good_authentication(&mut m[h]);
    }
    save_or_warn(&m[h]);

    if state != Some(S::Fixating) {
        let hr = m[h].record.clone();
        match home_start_work(m, h, "activate", &hr, secret.as_deref(), None, 0) {
            Err(e) => {
                operation_result_unref(&mut m[h].current_operation, Err(e.into()));
                home_set_state(m, h, None);
            }
            Ok(()) => {
                let next = if state == Some(S::FixatingForActivation) {
                    S::Activating
                } else {
                    S::ActivatingForAcquire
                };
                home_set_state(m, h, Some(next));
            }
        }
        return;
    }

    log_debug!("Fixation of {} completed.", m[h].user_name);
    operation_result_unref(&mut m[h].current_operation, Ok(()));
    home_set_state(m, h, None);
    let _ = manager_schedule_rebalance(m, false);
}

/// People mistype passwords, and the first attempt is usually made without any, so there is no need to be loud
/// about these.
fn error_is_bad_password(e: Errno) -> bool {
    matches!(
        e,
        Errno::ENOKEY
            | Errno::EBADSLT
            | Errno::EREMOTEIO
            | Errno::ENOANO
            | Errno::ERFKILL
            | Errno::EMEDIUMTYPE
            | Errno::ENOCSI
            | Errno::ENOSTR
            | Errno::EOWNERDEAD
            | Errno::ENOLCK
            | Errno::ETOOMANYREFS
            | Errno::EUCLEAN
    )
}

fn authentication_failure(h: &Home, e: Errno, what: &str) -> Failure {
    let f = convert_worker_errno(h, e);
    let level = if error_is_bad_password(e) {
        LOG_NOTICE
    } else {
        LOG_ERR
    };
    log_full_errno_field!(level, e, "{what} failed: {}", f.message());
    f
}

fn home_activate_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let r = (|| -> Fallible {
        let hr = ret.map_err(|e| {
            home_count_bad_authentication(&mut m[h], e, true);
            authentication_failure(&m[h], e, "Activation")
        })?;
        if let Some(hr) = hr {
            let signed_locally = home_verify_user_record(m, &hr)?;
            home_set_record(m, h, &hr)
                .map_err(|e| log_error_errno!(e, "Failed to update home record, ignoring"))?;
            m[h].signed_locally = Some(signed_locally);
            let _ = count_good_authentication(&mut m[h]);
            save_or_warn(&m[h]);
        }
        log_debug!("Activation of {} completed.", m[h].user_name);
        Ok(())
    })();

    let ok = r.is_ok();
    operation_result_unref(&mut m[h].current_operation, r);
    home_set_state(m, h, None);
    if ok {
        let _ = manager_schedule_rebalance(m, true);
    }
}

fn home_deactivate_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let home = &mut m[h];
    let r = ret.map(drop).map_err(|e| {
        log_error_errno!(e, "Deactivation of {} failed", home.user_name);
        convert_worker_errno(home, e)
    });
    let ok = r.is_ok();
    if ok {
        log_debug!("Deactivation of {} completed.", home.user_name);
    }
    operation_result_unref(&mut home.current_operation, r);
    home_set_state(m, h, None);
    if ok {
        let _ = manager_schedule_rebalance(m, true);
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "all functions for the end of an operation have the same type"
)]
fn home_remove_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let r = (|| -> Fallible {
        match ret {
            Err(e) if e != Errno::EALREADY => {
                log_error_errno!(e, "Removing {} failed", m[h].user_name);
                return Err(convert_worker_errno(&m[h], e));
            }
            _ => {}
        }
        // Some storage cannot be removed, such as LUKS on a USB stick. We may discover it right again, now as an
        // unfixated home.
        manager_enqueue_rescan(m);

        home_unlink_record(&m[h])
            .map_err(|e| log_error_errno!(e, "Removing record file failed"))?;
        Ok(())
    })();
    if r.is_err() {
        operation_result_unref(&mut m[h].current_operation, r);
        home_set_state(m, h, None);
        return;
    }

    log_debug!("Removal of {} completed.", m[h].user_name);
    operation_result_unref(&mut m[h].current_operation, Ok(()));
    home_free(m, h);
    let _ = manager_schedule_rebalance(m, true);
}

fn home_create_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let hr = match ret {
        Ok(hr) => hr,
        Err(e) => {
            let home = &mut m[h];
            log_error_errno!(e, "Operation on {} failed", home.user_name);
            let f = convert_worker_errno(home, e);
            operation_result_unref(&mut home.current_operation, Err(f));
            if home.unregister_on_failure {
                let _ = home_unlink_record(home);
                home_free(m, h);
            } else {
                home_set_state(m, h, None);
            }
            return;
        }
    };
    if let Some(hr) = hr
        && let Err(e) = home_set_record(m, h, &hr)
    {
        log_warning_errno!(e, "Failed to update home record, ignoring");
    }
    if let Err(e) = home_save_record(&m[h]) {
        log_warning_errno!(e, "Failed to save record to disk, ignoring");
    }
    log_debug!("Creation of {} completed.", m[h].user_name);

    operation_result_unref(&mut m[h].current_operation, Ok(()));
    home_set_state(m, h, None);
    let _ = manager_schedule_rebalance(m, true);
}

/// Accepts the record that the worker returned after a change. With whether we alone have signed it.
fn check_changed_record(
    m: &mut Manager,
    h: HomeId,
    hr: UserRecord,
) -> Fallible<(UserRecord, bool)> {
    let allowed = m[h].record.self_changes_allowed(&hr).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether worker returned permitted changes"
        )
    })?;
    if !allowed {
        let signed_locally = home_verify_user_record(m, &hr)?;
        return Ok((hr, signed_locally));
    }
    match manager_verify_user_record(m, &hr) {
        Ok(UserRecordSignature::SignedExclusive) => Ok((hr, true)),
        Ok(UserRecordSignature::Signed | UserRecordSignature::Foreign) => Ok((hr, false)),
        Ok(UserRecordSignature::Unsigned) => {
            if m[h].signed_locally != Some(true) {
                return Err(signed_by_others(&m[h]));
            }
            Ok((manager_sign_user_record(m, &hr)?, true))
        }
        Err(Errno::ENOKEY) => home_verify_user_record(m, &hr).map(|signed| (hr, signed)),
        Err(e) => Err(log_error_errno!(e, "Failed to verify worker returned record").into()),
    }
}

fn home_change_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let offline = m[h]
        .current_operation
        .as_ref()
        .is_some_and(|o| o.call_flags.get() & SD_HOMED_UPDATE_OFFLINE != 0);

    let r = (|| -> Fallible {
        let hr = ret.map_err(|e| {
            home_count_bad_authentication(&mut m[h], e, true);
            authentication_failure(&m[h], e, "Change operation")
        })?;
        if let Some(hr) = hr {
            let (hr, signed_locally) = check_changed_record(m, h, hr)?;
            if !offline {
                let _ = count_good_authentication(&mut m[h]);
            }
            let r = home_set_record(m, h, &hr).and_then(|()| {
                m[h].signed_locally = Some(signed_locally);
                home_save_record(&m[h])
            });
            match r {
                Err(e) if offline => {
                    log_error_errno!(e, "Failed to update home record and write it to disk");
                    return Err(Failure {
                        errno: e,
                        error: Some(Error::new(
                            SD_BUS_ERROR_FAILED,
                            "Failed to cache changes to home record",
                        )),
                    });
                }
                Err(e) => drop(log_warning_errno!(
                    e,
                    "Failed to update home record, ignoring"
                )),
                Ok(()) => {}
            }
        }
        log_debug!("Change operation of {} completed.", m[h].user_name);
        let _ = manager_schedule_rebalance(m, false);
        Ok(())
    })();

    operation_result_unref(&mut m[h].current_operation, r);
    home_set_state(m, h, None);
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "all functions for the end of an operation have the same type"
)]
fn home_locking_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let home = &mut m[h];
    let Err(e) = ret else {
        log_debug!("Locking operation of {} completed.", home.user_name);
        operation_result_unref(&mut home.current_operation, Ok(()));
        home_set_state(m, h, Some(S::Locked));
        return;
    };
    log_error_errno!(e, "Locking operation failed");
    // That one home cannot be locked is fine if all that can are to be.
    let lock_all = home
        .current_operation
        .as_ref()
        .is_some_and(|o| o.kind == OperationType::LockAll);
    let r = if lock_all && e == Errno::ENOTTY {
        Ok(())
    } else {
        Err(convert_worker_errno(home, e))
    };
    operation_result_unref(&mut home.current_operation, r);
    home_set_state(m, h, None);
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "all functions for the end of an operation have the same type"
)]
fn home_unlocking_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    if let Err(e) = ret {
        home_count_bad_authentication(&mut m[h], e, true);
        let f = authentication_failure(&m[h], e, "Unlocking operation");
        home_set_state(m, h, Some(S::Locked));
        operation_result_unref(&mut m[h].current_operation, Err(f));
        return;
    }
    if count_good_authentication(&mut m[h]).is_ok() {
        save_or_warn(&m[h]);
    }
    log_debug!("Unlocking operation of {} completed.", m[h].user_name);
    operation_result_unref(&mut m[h].current_operation, Ok(()));
    home_set_state(m, h, None);
}

fn home_authenticating_finish(m: &mut Manager, h: HomeId, ret: WorkerResult) {
    let r = match ret {
        Err(e) => {
            home_count_bad_authentication(&mut m[h], e, true);
            Err(authentication_failure(&m[h], e, "Authentication"))
        }
        Ok(hr) => {
            if let Some(hr) = hr {
                // Without a valid signature the password was still right.
                let signed_locally = home_verify_user_record(m, &hr).ok();
                let r = match signed_locally {
                    Some(_) => home_set_record(m, h, &hr),
                    None => Ok(()),
                };
                match r {
                    Err(e) => drop(log_warning_errno!(
                        e,
                        "Failed to update home record, ignoring"
                    )),
                    Ok(()) => {
                        if signed_locally.is_some() {
                            m[h].signed_locally = signed_locally;
                        }
                        let _ = count_good_authentication(&mut m[h]);
                        save_or_warn(&m[h]);
                    }
                }
            }
            log_debug!("Authentication of {} completed.", m[h].user_name);
            Ok(())
        }
    };
    operation_result_unref(&mut m[h].current_operation, r);
    home_set_state(m, h, None);
}

#[expect(
    clippy::unreachable,
    reason = "upstream's assert_not_reached(): whoever starts a worker sets one of these states"
)]
fn home_on_worker_process(m: &mut Manager, h: HomeId, si: ChildStatus) {
    let home = &mut m[h];
    assert_eq!(
        home.worker_pid.pid, si.pid,
        "the event source is about another process"
    );
    home.worker_pid = PidRef::default();
    // The source is gone already, it fires only once.
    home.worker_event_source = None;
    let stdout_fd = home.worker_stdout_fd.take();

    let ret = if si.code != libc::CLD_EXITED {
        log_debug!(
            "Worker process died abnormally with signal {}.",
            signal_to_string(si.status)
        );
        Err(Errno::EPROTO)
    } else if si.status != libc::EXIT_SUCCESS {
        // The worker told us why if it could.
        if home.worker_error_code != 0 {
            let e = home.worker_error_code;
            log_debug_errno_field!(
                Errno::from_raw(e),
                "Worker reported error code {}.",
                errno_to_name(e).map_or_else(|| e.to_string(), str::to_owned)
            );
            Err(Errno::from_raw(e))
        } else {
            log_debug!("Worker exited with exit code {}.", si.status);
            Err(Errno::EPROTO)
        }
    } else {
        stdout_fd.map_or(Ok(None), |fd| home_parse_worker_stdout(&fd))
    };

    let finish = match home.state {
        Some(S::Fixating | S::FixatingForActivation | S::FixatingForAcquire) => home_fixate_finish,
        Some(S::Activating | S::ActivatingForAcquire) => home_activate_finish,
        Some(S::Deactivating) => home_deactivate_finish,
        Some(S::Locking) => home_locking_finish,
        Some(S::Unlocking | S::UnlockingForAcquire) => home_unlocking_finish,
        Some(S::Creating) => home_create_finish,
        Some(S::Removing) => home_remove_finish,
        Some(
            S::Updating
            | S::UpdatingWhileActive
            | S::Resizing
            | S::ResizingWhileActive
            | S::Passwd
            | S::PasswdWhileActive,
        ) => home_change_finish,
        Some(S::Authenticating | S::AuthenticatingWhileActive | S::AuthenticatingForAcquire) => {
            home_authenticating_finish
        }
        state => unreachable!("worker in state {state:?}"),
    };
    finish(m, h, ret);
}

/// To be used in a forked child only.
fn setenv(name: &str, value: &str) {
    // SAFETY: a forked child has only this thread, so nobody reads the environment at the same time.
    unsafe { std::env::set_var(name, value) };
}

/// In the child: turns into systemd-homework.
fn exec_homework(env: &[(&str, String)], verb: &str) -> ! {
    for (name, value) in env {
        setenv(name, value);
    }
    setenv(
        "SYSTEMD_LOG_LEVEL",
        &sd_basic::log::log_max_levels_to_string(log_get_max_level()),
    );
    if let Err(e) = setenv_systemd_exec_pid(true) {
        log_warning_errno!(e, "Failed to update $SYSTEMD_EXEC_PID, ignoring");
    }
    let e = invoke_callout_binary(
        SYSTEMD_HOMEWORK_PATH,
        &[SYSTEMD_HOMEWORK_PATH.into(), verb.into()],
    );
    log_error_errno!(e, "Failed to invoke {SYSTEMD_HOMEWORK_PATH}");
    exit_child(libc::EXIT_FAILURE)
}

fn exit_child(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(status) }
}

/// Starts systemd-homework with the record `hr` as input, and `secret` in place of its secret section.
fn home_start_work(
    m: &mut Manager,
    h: HomeId,
    verb: &str,
    hr: &UserRecord,
    secret: Option<&UserRecord>,
    blobs: Option<&BlobFds>,
    flags: u64,
) -> Result {
    if pidref_is_set(&m[h].worker_pid) {
        return Err(Errno::EBUSY);
    }

    let mut v = hr.json.clone();
    if let Some(secret) = secret {
        let sub = secret.json.get("secret").ok_or(Errno::ENOKEY)?;
        json::set_field(&mut v, "secret", sub.clone())?;
    }
    let mut blob_fds: Vec<RawFd> = Vec::new();
    if let Some(blobs) = blobs {
        // homework has to know the difference between no files and nothing known about files.
        let mut fdmap = Value::from(json::Map::new());
        for (i, (filename, fd)) in blobs.iter().enumerate() {
            blob_fds.push(fd.as_raw_fd());
            json::set_field(&mut fdmap, filename, i.into())?;
        }
        json::set_field(&mut v, HOMEWORK_BLOB_FDMAP_FIELD, fdmap)?;
    }

    let mut formatted = json::format(&v, FormatFlags::empty())?;
    let stdin_fd = memfd_new_and_seal_string(Some("request"), &formatted);
    erase_string(&mut formatted);
    let stdin_fd = stdin_fd?;
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Sending to worker: {}",
            format_record_for_log(&v, FormatFlags::empty())?
        );
    }
    if let Some(secret) = v.get_mut("secret") {
        erase_json(secret);
    }
    let stdout_fd = memfd_new(Some("homework-stdout"))?;

    let one_zero = |b: bool| if b { "1" } else { "0" }.to_owned();
    let mut env = vec![
        (
            "NOTIFY_SOCKET",
            m.notify_socket_path.clone().unwrap_or_default(),
        ),
        // Without a lock of our own the worker has to take one, and send it to us.
        ("SYSTEMD_LUKS_LOCK", one_zero(m[h].luks_lock_fd.is_none())),
    ];
    if let Some(storage) = m.config.default_storage {
        env.push(("SYSTEMD_HOME_DEFAULT_STORAGE", storage.to_string()));
    }
    if let Some(fstype) = &m.config.default_file_system_type {
        env.push(("SYSTEMD_HOME_DEFAULT_FILE_SYSTEM_TYPE", fstype.clone()));
    }
    env.push((
        "SYSTEMD_HOMEWORK_UPDATE_OFFLINE",
        one_zero(flags & SD_HOMED_UPDATE_OFFLINE != 0),
    ));

    let child = pidref_safe_fork_full(
        "(sd-homework)",
        Some([
            stdin_fd.as_raw_fd(),
            stdout_fd.as_raw_fd(),
            libc::STDERR_FILENO,
        ]),
        &mut blob_fds,
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::CLOEXEC_OFF
            | ForkFlags::PACK_FDS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::REARRANGE_STDIO
            | ForkFlags::LOG
            | ForkFlags::REOPEN_LOG,
    )?;
    let pid = match child {
        ForkResult::Child(_) => exec_homework(&env, verb),
        ForkResult::Parent(pid) => pid,
    };

    let source = add_child(
        m,
        pid.clone(),
        Rc::new(move |m: &mut Manager, _, si| home_on_worker_process(m, h, si)),
    )
    .inspect_err(|_| {
        let _ = pidref_kill(&pid, libc::SIGKILL);
        let _ = pidref_wait_for_terminate(&pid);
    })?;
    m.daemon.event.set_description(source, "worker");

    let home = &mut m[h];
    home.worker_event_source = Some(source);
    home.worker_pid = pid;
    home.worker_stdout_fd = Some(stdout_fd);
    home.worker_error_code = 0;
    Ok(())
}

fn home_ratelimit(h: &mut Home) -> Fallible {
    let ok = user_record_ratelimit(&mut h.record)?;

    if h.state != Some(S::Unfixated)
        && let Err(e) = home_save_record(h)
    {
        log_warning_errno!(e, "Failed to save updated record, ignoring");
    }
    if ok {
        return Ok(());
    }

    let n = now(libc::CLOCK_REALTIME);
    let t = h.record.ratelimit_next_try();
    Err(failure(
        BUS_ERROR_AUTHENTICATION_LIMIT_HIT,
        if t != USEC_INFINITY && t > n {
            format!(
                "Too many login attempts, please try again in {}!",
                format_timespan(t - n, USEC_PER_SEC)
            )
        } else {
            "Too many login attempts, please try again later.".into()
        },
    ))
}

/// Runs the worker on the record as it is.
fn start_work_on_record(
    m: &mut Manager,
    h: HomeId,
    verb: &str,
    secret: Option<&UserRecord>,
    state: HomeState,
) -> Fallible {
    let hr = m[h].record.clone();
    home_start_work(m, h, verb, &hr, secret, None, 0)?;
    home_set_state(m, h, Some(state));
    Ok(())
}

fn home_fixate_internal(
    m: &mut Manager,
    h: HomeId,
    secret: &UserRecord,
    for_state: HomeState,
) -> Fallible {
    let hr = m[h].record.clone();
    home_start_work(m, h, "inspect", &hr, Some(secret), None, 0)?;
    if for_state != S::Fixating {
        // It is needed for the activation again.
        m[h].secret = Some(secret.clone().into());
    }
    home_set_state(m, h, Some(for_state));
    Ok(())
}

pub fn home_fixate(m: &mut Manager, h: HomeId, secret: &UserRecord) -> Fallible {
    let home = &m[h];
    match home_get_state(home) {
        S::Absent => return Err(absent(home)),
        S::Inactive | S::Dirty | S::Active | S::Lingering | S::Locked => {
            return Err(failure(
                BUS_ERROR_HOME_ALREADY_FIXATED,
                format!("Home {} is already fixated.", home.user_name),
            ));
        }
        S::Unfixated => {}
        _ => return Err(executing(home)),
    }
    home_ratelimit(&mut m[h])?;
    home_fixate_internal(m, h, secret, S::Fixating)
}

fn home_activate_internal(
    m: &mut Manager,
    h: HomeId,
    secret: &UserRecord,
    for_state: HomeState,
) -> Fallible {
    start_work_on_record(m, h, "activate", Some(secret), for_state)
}

/// Returns true if that is done already.
pub fn home_activate(
    m: &mut Manager,
    h: HomeId,
    if_referenced: bool,
    secret: &UserRecord,
) -> Fallible<bool> {
    let home = &m[h];
    if if_referenced && !home_is_referenced(home) {
        return Err(failure(
            BUS_ERROR_HOME_NOT_REFERENCED,
            format!("Home {} is currently not referenced.", home.user_name),
        ));
    }
    match home_get_state(home) {
        S::Unfixated => {
            return home_fixate_internal(m, h, secret, S::FixatingForActivation).map(|()| false);
        }
        S::Absent => return Err(absent(home)),
        S::Active => {
            return Err(failure(
                BUS_ERROR_HOME_ALREADY_ACTIVE,
                format!("Home {} is already active.", home.user_name),
            ));
        }
        S::Lingering => {
            // It was about to be deactivated, but is not anymore. Upstream never replies in this case.
            drop_retry_deactivate(m, h);
            return Ok(true);
        }
        S::Locked => return Err(locked(home)),
        S::Inactive | S::Dirty => {}
        _ => return Err(executing(home)),
    }
    home_ratelimit(&mut m[h])?;
    home_activate_internal(m, h, secret, S::Activating).map(|()| false)
}

fn home_authenticate_internal(
    m: &mut Manager,
    h: HomeId,
    secret: &UserRecord,
    for_state: HomeState,
) -> Fallible {
    start_work_on_record(m, h, "inspect", Some(secret), for_state)
}

pub fn home_authenticate(m: &mut Manager, h: HomeId, secret: &UserRecord) -> Fallible {
    let home = &m[h];
    let state = home_get_state(home);
    match state {
        S::Absent => return Err(absent(home)),
        S::Locked => return Err(locked(home)),
        S::Unfixated | S::Inactive | S::Dirty | S::Active | S::Lingering => {}
        _ => return Err(executing(home)),
    }
    home_ratelimit(&mut m[h])?;
    let for_state = if state.is_active() {
        S::AuthenticatingWhileActive
    } else {
        S::Authenticating
    };
    home_authenticate_internal(m, h, secret, for_state)
}

fn home_deactivate_internal(m: &mut Manager, h: HomeId, force: bool) -> Fallible {
    // Or our own descriptor would keep it busy.
    home_unpin(&mut m[h]);

    let verb = if force {
        "deactivate-force"
    } else {
        "deactivate"
    };
    let hr = m[h].record.clone();
    let r = home_start_work(m, h, verb, &hr, None, None, 0);
    match r {
        Err(_) => home_update_pin_fd(&mut m[h], None),
        Ok(()) => home_set_state(m, h, Some(S::Deactivating)),
    }
    // Stopped when it is deactivated, or anything else is started.
    home_start_retry_deactivate(m, h);
    Ok(r?)
}

pub fn home_deactivate(m: &mut Manager, h: HomeId, force: bool) -> Fallible {
    let home = &m[h];
    match home_get_state(home) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => return Err(not_active(home)),
        S::Locked => return Err(locked(home)),
        S::Active | S::Lingering => {}
        _ => return Err(executing(home)),
    }
    home_deactivate_internal(m, h, force)
}

fn not_active(h: &Home) -> Failure {
    failure(
        BUS_ERROR_HOME_NOT_ACTIVE,
        format!("Home {} not active.", h.user_name),
    )
}

pub fn home_create(
    m: &mut Manager,
    h: HomeId,
    secret: &UserRecord,
    blobs: Option<&BlobFds>,
    flags: u64,
) -> Fallible {
    let home = &m[h];
    let n = &home.user_name;
    match home_get_state(home) {
        // Without a storage nobody knows what to look for.
        S::Inactive if home.record.storage.is_none() => {}
        S::Inactive => match user_record_test_image_path(&home.record) {
            // Go on if it is not clear.
            Ok(UserTest::Maybe | UserTest::Undefined) => {}
            Err(Errno::EBADF | Errno::ENOTDIR) => {
                return Err(failure(
                    BUS_ERROR_HOME_EXISTS,
                    format!(
                        "Selected home image of user {n} already exists or has wrong inode type."
                    ),
                ));
            }
            _ => {
                return Err(failure(
                    BUS_ERROR_HOME_EXISTS,
                    format!("Selected home image of user {n} already exists."),
                ));
            }
        },
        S::Unfixated | S::Dirty => {
            return Err(failure(
                BUS_ERROR_HOME_EXISTS,
                format!("Home of user {n} already exists."),
            ));
        }
        S::Absent => {}
        _ => return Err(used_or_executing(home)),
    }

    if home.record.enforce_password_policy == Some(false) {
        log_debug!("Password quality check turned off for account, skipping.");
    } else {
        user_record_check_password_quality(&home.record, secret)?;
    }

    let hr = home.record.clone();
    home_start_work(m, h, "create", &hr, Some(secret), blobs, flags)?;
    home_set_state(m, h, Some(S::Creating));
    Ok(())
}

/// Returns true if that is done already, and the home does not exist anymore.
pub fn home_remove(m: &mut Manager, h: HomeId) -> Fallible<bool> {
    let home = &m[h];
    match home_get_state(home) {
        S::Absent => return home_unregister(m, h).map(|()| true),
        S::Locked => return Err(locked(home)),
        S::Unfixated | S::Inactive | S::Dirty => {}
        _ => return Err(used_or_executing(home)),
    }
    start_work_on_record(m, h, "remove", None, S::Removing)?;
    Ok(false)
}

fn user_record_extend_with_binding(
    hr: &UserRecord,
    with_binding: &UserRecord,
    flags: L,
) -> Result<UserRecord> {
    let mut v = hr.json.clone();
    if let Some(binding) = with_binding.json.get("binding") {
        json::set_field(&mut v, "binding", binding.clone())?;
    }
    UserRecord::load(&v, flags)
}

fn home_update_internal(
    m: &mut Manager,
    h: HomeId,
    verb: &str,
    hr: &UserRecord,
    secret: Option<&UserRecord>,
    blobs: Option<&BlobFds>,
    flags: u64,
) -> Fallible {
    let home = &m[h];
    if !hr.compatible(&home.record) {
        return Err(failure(
            BUS_ERROR_HOME_RECORD_MISMATCH,
            "Updated user record is not compatible with existing one.".into(),
        ));
    }
    let c = hr.compare_last_change(&home.record);
    if c.is_lt() {
        return Err(failure(
            BUS_ERROR_HOME_RECORD_DOWNGRADE,
            "Refusing to update to older home record.".into(),
        ));
    }

    let saved_secret = if secret.is_none() && hr.mask.contains(M::SECRET) {
        Some(SecretRecord::from(
            hr.clone_with(L::EXTRACT_SECRET | L::PERMISSIVE)?,
        ))
    } else {
        None
    };
    let secret = secret.or(saved_secret.as_deref());

    let signed_hr;
    let hr = match manager_verify_user_record(m, hr)? {
        UserRecordSignature::Unsigned => {
            // Only what was signed by us before is signed again without being asked.
            if home.signed_locally != Some(true) {
                return Err(signed_by_others(home));
            }
            signed_hr = manager_sign_user_record(m, hr)?;
            &signed_hr
        }
        _ => hr,
    };

    let home = &m[h];
    let new_hr =
        user_record_extend_with_binding(hr, &home.record, L::LOAD_MASK_SECRET | L::PERMISSIVE)?;
    if c.is_eq()
        && !new_hr.masked_equal(&home.record, M::REGULAR | M::PRIVILEGED | M::PER_MACHINE)?
    {
        return Err(failure(
            BUS_ERROR_HOME_RECORD_MISMATCH,
            "Home record different but timestamp remained the same, refusing.".into(),
        ));
    }
    Ok(home_start_work(m, h, verb, &new_hr, secret, blobs, flags)?)
}

/// The state for an update, an error if none is possible now. `offline` updates do not need the home.
fn check_state_for_change(h: &Home, offline: bool) -> Fallible<HomeState> {
    let state = home_get_state(h);
    match state {
        S::Unfixated => Err(not_fixated(h)),
        S::Absent if !offline => Err(absent(h)),
        S::Locked => Err(locked(h)),
        S::Absent | S::Inactive | S::Dirty | S::Active | S::Lingering => Ok(state),
        _ => Err(executing(h)),
    }
}

pub fn home_update(
    m: &mut Manager,
    h: HomeId,
    hr: &UserRecord,
    blobs: Option<&BlobFds>,
    flags: u64,
) -> Fallible {
    let state = check_state_for_change(&m[h], flags & SD_HOMED_UPDATE_OFFLINE != 0)?;
    home_ratelimit(&mut m[h])?;
    home_update_internal(m, h, "update", hr, None, blobs, flags)?;
    let next = if state.is_active() {
        S::UpdatingWhileActive
    } else {
        S::Updating
    };
    home_set_state(m, h, Some(next));
    Ok(())
}

fn update_last_changed(h: &Home, c: &mut UserRecord, with_password: bool) -> Fallible {
    user_record_update_last_changed(c, with_password).map_err(|e| match e {
        Errno::ECHRNG => failure(
            BUS_ERROR_HOME_RECORD_MISMATCH,
            format!(
                "Record last change time of {} is newer than current time, cannot update.",
                h.user_name
            ),
        ),
        e => e.into(),
    })
}

pub fn home_resize(
    m: &mut Manager,
    h: HomeId,
    disk_size: u64,
    secret: Option<&UserRecord>,
) -> Fallible {
    let state = check_state_for_change(&m[h], false)?;
    home_ratelimit(&mut m[h])?;

    let home = &m[h];
    let n = &home.user_name;
    // Rebalancing determines the size unless the user does.
    if disk_size == u64::MAX && home.record.rebalance_weight != REBALANCE_WEIGHT_OFF {
        return Err(invalid_args(
            "Disk size is being determined by automatic disk space rebalancing.",
        )
        .into());
    }
    let c = if disk_size == u64::MAX || disk_size == home.record.disk_size {
        if home.record.disk_size == u64::MAX {
            return Err(invalid_args("No disk size to resize to specified.").into());
        }
        home.record.clone()
    } else {
        if home.signed_locally != Some(true) {
            return Err(signed_by_others(home));
        }
        let mut c = home
            .record
            .clone_with(L::LOAD_REFUSE_SECRET | L::PERMISSIVE)?;
        user_record_set_disk_size(&mut c, disk_size).map_err(|e| match e {
            Errno::ERANGE => failure(
                BUS_ERROR_BAD_HOME_SIZE,
                format!("Requested size for home {n} out of acceptable range."),
            ),
            e => e.into(),
        })?;
        // So that we do not undo what the user chose.
        user_record_set_rebalance_weight(&mut c, REBALANCE_WEIGHT_OFF)?;
        update_last_changed(home, &mut c, false)?;
        manager_sign_user_record(m, &c)?
    };

    home_update_internal(m, h, "resize", &c, secret, None, 0)?;
    let next = if state.is_active() {
        S::ResizingWhileActive
    } else {
        S::Resizing
    };
    home_set_state(m, h, Some(next));
    Ok(())
}

fn home_may_change_password(h: &Home) -> Fallible {
    match h.record.test_password_change_required() {
        // It has expired in some way, but may be changed.
        Err(Errno::EKEYREVOKED | Errno::EOWNERDEAD | Errno::EKEYEXPIRED | Errno::ESTALE) => Ok(()),
        Err(Errno::EKEYREJECTED | Errno::EROFS) => Err(failure(
            SD_BUS_ERROR_ACCESS_DENIED,
            format!(
                "Expiration settings of account {} do not allow changing of password.",
                h.user_name
            ),
        )),
        Err(e) => Err(log_error_errno!(e, "Failed to test password expiry").into()),
        Ok(()) => Ok(()),
    }
}

pub fn home_passwd(
    m: &mut Manager,
    h: HomeId,
    new_secret: &UserRecord,
    old_secret: &UserRecord,
) -> Fallible {
    if m[h].signed_locally != Some(true) {
        return Err(signed_by_others(&m[h]));
    }
    let state = check_state_for_change(&m[h], false)?;
    home_ratelimit(&mut m[h])?;
    home_may_change_password(&m[h])?;

    let mut c = m[h]
        .record
        .clone_with(L::LOAD_REFUSE_SECRET | L::PERMISSIVE)?;
    let mut merged_secret = SecretRecord::from(UserRecord::new());
    user_record_merge_secret(&mut merged_secret, old_secret)?;
    user_record_merge_secret(&mut merged_secret, new_secret)?;

    // Without a new password the old one is kept, and this only makes the storage know the current record.
    if !new_secret.password.is_empty() {
        user_record_make_hashed_password(&mut c, &new_secret.password, false)?;
        user_record_set_password_change_now(&mut c, None)?;
    }
    update_last_changed(&m[h], &mut c, true)?;
    let signed_c = manager_sign_user_record(m, &c)?;

    if c.enforce_password_policy == Some(false) {
        log_debug!("Password quality check turned off for account, skipping.");
    } else {
        user_record_check_password_quality(&c, &merged_secret)?;
    }

    home_update_internal(m, h, "passwd", &signed_c, Some(&merged_secret), None, 0)?;
    let next = if state.is_active() {
        S::PasswdWhileActive
    } else {
        S::Passwd
    };
    home_set_state(m, h, Some(next));
    Ok(())
}

/// The home does not exist anymore afterwards.
pub fn home_unregister(m: &mut Manager, h: HomeId) -> Fallible {
    let home = &m[h];
    match home_get_state(home) {
        S::Unfixated => {
            return Err(failure(
                BUS_ERROR_HOME_UNFIXATED,
                format!("Home {} is not registered.", home.user_name),
            ));
        }
        S::Locked => return Err(locked(home)),
        S::Absent | S::Inactive | S::Dirty => {}
        _ => return Err(used_or_executing(home)),
    }
    home_unlink_record(home)?;
    home_free(m, h);

    // There may be a directory in /home/ that is to be picked up now.
    manager_enqueue_rescan(m);
    Ok(())
}

pub fn home_lock(m: &mut Manager, h: HomeId) -> Fallible {
    let home = &m[h];
    match home_get_state(home) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => {
            return Err(failure(
                BUS_ERROR_HOME_NOT_ACTIVE,
                format!("Home {} is not active.", home.user_name),
            ));
        }
        S::Locked => {
            return Err(failure(
                BUS_ERROR_HOME_LOCKED,
                format!("Home {} is already locked.", home.user_name),
            ));
        }
        S::Active | S::Lingering => {}
        _ => return Err(executing(home)),
    }
    start_work_on_record(m, h, "lock", None, S::Locking)
}

fn home_unlock_internal(
    m: &mut Manager,
    h: HomeId,
    secret: &UserRecord,
    for_state: HomeState,
) -> Fallible {
    start_work_on_record(m, h, "unlock", Some(secret), for_state)
}

pub fn home_unlock(m: &mut Manager, h: HomeId, secret: &UserRecord) -> Fallible {
    home_ratelimit(&mut m[h])?;
    let home = &m[h];
    match home_get_state(home) {
        S::Unfixated | S::Absent | S::Inactive | S::Active | S::Lingering | S::Dirty => {
            return Err(failure(
                BUS_ERROR_HOME_NOT_LOCKED,
                format!("Home {} is not locked.", home.user_name),
            ));
        }
        S::Locked => {}
        _ => return Err(executing(home)),
    }
    home_unlock_internal(m, h, secret, S::Unlocking)
}

pub fn home_get_state(h: &Home) -> HomeState {
    if let Some(state) = h.state {
        return state;
    }
    // What is mounted is active, whoever did that.
    if user_record_test_home_directory(&h.record) == Ok(UserTest::Mounted) {
        return if h.retry_deactivate_event_source.is_some() {
            S::Lingering
        } else {
            S::Active
        };
    }
    match user_record_test_image_path(&h.record) {
        Ok(UserTest::Absent) => S::Absent,
        Ok(UserTest::Dirty) => S::Dirty,
        _ => S::Inactive,
    }
}

pub fn home_process_notify(h: &mut Home, l: &[String], taken_fd: Option<OwnedFd>) {
    if let Some(e) = strv_env_get(l, "SYSTEMD_LUKS_LOCK_FD") {
        match (parse_boolean(e), taken_fd) {
            (Err(e), _) => {
                log_debug_errno!(e, "Failed to parse SYSTEMD_LUKS_LOCK_FD value");
            }
            (Ok(true), None) => {
                log_debug!(
                    "Got notify message with SYSTEMD_LUKS_LOCK_FD=1 but no fd passed, ignoring."
                );
            }
            (Ok(true), fd) => {
                h.luks_lock_fd = fd;
                log_debug!("Successfully acquired LUKS lock fd from worker.");
                // Maybe there is no need for it.
                home_maybe_close_luks_lock_fd(h, None);
            }
            (Ok(false), Some(_)) => {
                log_debug!(
                    "Got notify message with SYSTEMD_LUKS_LOCK_FD=0 but fd passed, ignoring."
                );
            }
            (Ok(false), None) => h.luks_lock_fd = None,
        }
        return;
    }

    let Some(e) = strv_env_get(l, "ERRNO") else {
        log_debug!(
            "Got notify message lacking both ERRNO= and SYSTEMD_LUKS_LOCK_FD= field, ignoring."
        );
        return;
    };
    match safe_atoi(e) {
        Err(r) => {
            log_debug_errno_field!(r, "Failed to parse received error number, ignoring: {e}");
        }
        Ok(error) if error <= 0 => log_debug!("Error number is out of range: {error}"),
        Ok(error) => h.worker_error_code = error,
    }
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts this as well: the processes of root must never be killed"
)]
pub fn home_killall(m: &Manager, h: HomeId) -> Result {
    let home = &m[h];
    if !uid_is_valid(home.uid) {
        return Ok(());
    }
    assert!(home.uid > 0, "root has no home of ours");

    let child = pidref_safe_fork(
        "(sd-killer)",
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::DEATHSIG_SIGKILL
            | ForkFlags::WAIT
            | ForkFlags::LOG
            | ForkFlags::REOPEN_LOG,
    )?;
    if let ForkResult::Child(_) = child {
        let (uid, gid) = (home.uid, home.record.gid());
        if let Err(e) = fully_set_uid_gid(uid, gid, &[]) {
            log_error_errno!(e, "Failed to change UID/GID to {uid}/{gid}");
            exit_child(libc::EXIT_FAILURE);
        }
        // SAFETY: only affects what this user may signal, i.e. processes of the user.
        if let Err(e) = Errno::result(unsafe { libc::kill(-1, libc::SIGKILL) }) {
            log_error_errno!(e, "Failed to kill all processes of UID {uid}");
            exit_child(libc::EXIT_FAILURE);
        }
        exit_child(libc::EXIT_SUCCESS);
    }

    let unit = format!("user-{}.slice", home.uid);
    if let Some(bus) = &m.bus
        && let Err(e) = bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "KillUnit",
            &(unit.as_str(), "all", libc::SIGKILL),
        )
    {
        let level = if e.has_name(BUS_ERROR_NO_SUCH_UNIT) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno_field!(
            level,
            e,
            "Failed to kill login processes of user, ignoring: {}",
            e.bus_error_message()
        );
    }
    Ok(())
}

/// Numbers that are not known are `u64::MAX`.
pub struct DiskStatus {
    pub size: u64,
    pub usage: u64,
    pub free: u64,
    pub ceiling: u64,
    pub floor: u64,
    pub fstype: FsType,
    pub access_mode: mode_t,
}

impl Default for DiskStatus {
    fn default() -> Self {
        Self {
            size: u64::MAX,
            usage: u64::MAX,
            free: u64::MAX,
            ceiling: u64::MAX,
            floor: u64::MAX,
            fstype: 0,
            access_mode: MODE_INVALID,
        }
    }
}

fn statfs_or_log(path: &str) -> Option<libc::statfs> {
    xstatfsat(sd_basic::fd_util::AT_FDCWD, path)
        .inspect_err(|e| {
            log_debug_errno!(*e, "Failed to statfs() {path}, ignoring");
        })
        .ok()
}

fn stat_or_log(path: &str) -> Option<FileStat> {
    stat(path)
        .inspect_err(|e| {
            log_debug_errno!(*e, "Failed to stat() {path}, ignoring");
        })
        .ok()
}

fn available(sfs: &libc::statfs) -> u64 {
    sfs.f_bsize as u64 * sfs.f_bavail
}

fn file_type(st: &FileStat) -> mode_t {
    st.st_mode & libc::S_IFMT
}

fn home_get_disk_status_luks(h: &Home, state: HomeState) -> Result<DiskStatus> {
    let mut d = DiskStatus::default();
    let mut stat_used = u64::MAX;

    if state != S::Absent
        && let Some(ip) = h.record.image_path()
        && let Some(st) = stat_or_log(ip)
    {
        if file_type(&st) == libc::S_IFREG {
            d.size = st.st_size as u64;
            stat_used = st.st_blocks as u64 * 512;
            let parent = path_extract_directory(ip).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to extract parent directory from image path '{ip}'"
                )
            })?;
            if let Some(sfs) = statfs_or_log(&parent) {
                d.ceiling = stat_used + available(&sfs);
            }
        } else if file_type(&st) == libc::S_IFBLK {
            // Without having to open the device.
            let p = format!(
                "/sys/dev/block/{}:{}/size",
                libc::major(st.st_rdev),
                libc::minor(st.st_rdev)
            );
            match read_one_line_file(&p) {
                Err(e) => drop(log_debug_errno!(e, "Failed to read {p}, ignoring")),
                Ok(s) => match safe_atou64(&s) {
                    Err(e) => {
                        log_debug_errno_field!(e, "Failed to parse {p}, ignoring: {s}");
                    }
                    Ok(sz) => d.size = sz * 512,
                },
            }
        } else {
            log_debug!(
                "Image path is not a block device or regular file, not able to acquire size."
            );
        }
    }

    if state.is_active() {
        let hd = h.record.home_directory();
        if let Some(st) = stat_or_log(hd) {
            if file_type(&st) != libc::S_IFDIR {
                log_debug_errno!(
                    Errno::ENOTDIR,
                    "Home directory {hd} is not a directory, ignoring"
                );
            } else {
                d.access_mode = st.st_mode & 0o7777;
                if let Some(sfs) = statfs_or_log(hd) {
                    disk_status_of_mounted_image(&mut d, &sfs, stat_used);
                }
            }
        }
    }

    if d.floor == u64::MAX {
        d.floor = minimal_size_by_fs_name(h.record.file_system_type()).unwrap_or(u64::MAX);
    }
    Ok(d)
}

fn disk_status_of_mounted_image(d: &mut DiskStatus, sfs: &libc::statfs, stat_used: u64) {
    d.fstype = sfs.f_type;
    d.free = available(sfs);
    let fs_size = sfs.f_bsize as u64 * sfs.f_blocks;
    let header_size = if d.size != u64::MAX {
        d.size.saturating_sub(fs_size)
    } else {
        0
    };

    // As the user sees it, what is used is the difference between the limit and what is free, even if the image is
    // preallocated. But it is never more than what the image takes up.
    d.usage = if d.size != u64::MAX && d.size > d.free {
        (d.size - d.free).min(stat_used)
    } else {
        stat_used
    };
    if let Some(floor) = minimal_size_by_fs_magic(nix::sys::statfs::FsType(sfs.f_type)) {
        d.floor = floor + header_size;
    }
}

fn home_get_disk_status_directory(h: &Home, state: HomeState) -> DiskStatus {
    let mut d = DiskStatus::default();
    let path = if state.is_active() {
        Some(h.record.home_directory())
    } else if state == S::Absent {
        None
    } else {
        h.record.image_path()
    };
    let Some(path) = path else { return d };
    let fd = match open(path, OFlag::O_CLOEXEC | OFlag::O_RDONLY, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            log_debug_errno!(e, "Failed to open '{path}', ignoring");
            return d;
        }
    };

    if let Some(sfs) = statfs_or_log(path) {
        d.free = available(&sfs);
        d.size = sfs.f_bsize as u64 * sfs.f_blocks;
        // Not the usage, since others use this file system as well.
        d.fstype = sfs.f_type;
    }

    // What is used of `size`, of which at most `limit` may be.
    let limited = |d: &mut DiskStatus, usage: u64, limit: Option<u64>| {
        if d.free != u64::MAX {
            d.ceiling = (usage + d.free).min(d.size);
        }
        if let Some(limit) = limit {
            d.size = d.size.min(limit);
        }
        d.usage = usage;
        if d.size != u64::MAX {
            d.free = d.size.saturating_sub(usage);
        }
    };

    let storage = h.record.storage;
    if matches!(
        storage,
        Some(UserStorage::Classic | UserStorage::Directory | UserStorage::Subvolume)
    ) {
        match btrfs_is_subvol_fd(fd.as_fd()) {
            Err(e) => drop(log_debug_errno!(
                e,
                "Failed to determine whether {path} is a btrfs subvolume"
            )),
            Ok(false) => {}
            Ok(true) => {
                match btrfs_subvol_get_subtree_quota_fd(fd.as_fd(), 0) {
                    Err(e) => drop(log_debug_errno!(
                        e,
                        "Failed to query btrfs subtree quota, ignoring"
                    )),
                    Ok(qi) => {
                        let limit = Some(qi.referenced_max).filter(|l| *l != u64::MAX);
                        limited(&mut d, qi.referenced, limit);
                    }
                }
                return d;
            }
        }
    }

    if matches!(
        storage,
        Some(UserStorage::Classic | UserStorage::Directory | UserStorage::Fscrypt)
    ) {
        // SAFETY: all fields are numbers.
        let mut req: libc::dqblk = unsafe { std::mem::zeroed() };
        let cmd = qcmd(libc::Q_GETQUOTA, libc::USRQUOTA);
        match quotactl_fd_with_fallback(fd.as_fd(), cmd, h.uid, &mut req) {
            // Nothing was used by a user the file system does not know.
            Err(Errno::ESRCH) => d.usage = 0,
            Err(e) if errno_is_not_supported(e) => {
                log_debug_errno_field!(e, "No UID quota support on {path}.");
            }
            Err(e) => drop(log_debug_errno!(
                e,
                "Failed to query disk quota for UID {}",
                h.uid
            )),
            Ok(()) => {
                let limit = (req.dqb_valid & libc::QIF_BLIMITS != 0)
                    .then_some(req.dqb_bhardlimit * QIF_DQBLKSIZE);
                if req.dqb_valid & libc::QIF_SPACE != 0 {
                    limited(&mut d, req.dqb_curspace, limit);
                } else if let Some(limit) = limit {
                    d.size = d.size.min(limit);
                }
            }
        }
    }
    d
}

fn home_get_disk_status_internal(h: &Home, state: HomeState) -> Result<DiskStatus> {
    match h.record.storage {
        Some(UserStorage::Luks) => home_get_disk_status_luks(h, state),
        Some(_) => Ok(home_get_disk_status_directory(h, state)),
        None => Ok(DiskStatus::default()),
    }
}

pub fn home_get_disk_status(h: &Home) -> Result<DiskStatus> {
    home_get_disk_status_internal(h, home_get_state(h))
}

/// The record with what is known about the current state in its status section.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts this as well: only a mistake of the caller can violate it"
)]
pub fn home_augment_status(h: &Home, flags: L) -> Result<UserRecord> {
    assert!(
        !flags.contains(L::STRIP_STATUS),
        "the status is what this adds"
    );

    let id = sd_id128_get_machine()?.to_string();
    let state = home_get_state(h);
    let d = home_get_disk_status_internal(h, state)?;

    let mut floor = d.floor;
    if floor == u64::MAX || (d.usage != u64::MAX && floor < d.usage) {
        floor = d.usage;
    }
    if floor == u64::MAX || floor < USER_DISK_SIZE_MIN {
        floor = USER_DISK_SIZE_MIN;
    }
    let ceiling = d.ceiling.min(USER_DISK_SIZE_MAX);

    let mut status = Builder::new()
        .string("state", state.as_str())
        .string("service", "io.systemd.Home")
        .boolean("useFallback", !state.is_active())
        .string(
            "fallbackShell",
            const_concat!(BINDIR, "/systemd-home-fallback-shell"),
        )
        .string("fallbackHomeDirectory", "/");
    for (name, value) in [
        ("diskSize", d.size),
        ("diskUsage", d.usage),
        ("diskFree", d.free),
        ("diskCeiling", ceiling),
        ("diskFloor", floor),
    ] {
        status = status.unsigned_not_equal(name, value, u64::MAX);
    }
    let status = status
        .tristate_non_null("signedLocally", h.signed_locally)
        .string_non_empty("fileSystemType", fs_type_to_string(d.fstype))
        .unsigned_not_equal("accessMode", d.access_mode, MODE_INVALID)
        .build();

    let mut j = h.record.json.clone();
    let mut v = j.get("status").cloned().unwrap_or(Value::NULL);
    let mut m = v.get(&id).cloned().unwrap_or(Value::NULL);
    json::filter(
        &mut m,
        &[
            "diskSize",
            "diskUsage",
            "diskFree",
            "diskCeiling",
            "diskFloor",
            "signedLocally",
        ],
    )?;
    json::merge_object(&mut m, &status)?;
    json::set_field(&mut v, &id, m)?;
    json::set_field(&mut j, "status", v)?;

    let mut ur = UserRecord::load(&j, flags)?;
    ur.incomplete = h.record.mask.contains(M::PRIVILEGED) && !ur.mask.contains(M::PRIVILEGED);
    Ok(ur)
}

fn on_home_ref_eof(m: &mut Manager, h: HomeId, s: SourceId) {
    let home = &mut m[h];
    for source in [
        &mut home.ref_event_source_please_suspend,
        &mut home.ref_event_source_dont_suspend,
    ] {
        if *source == Some(s) {
            *source = None;
        }
    }
    m.daemon.event.remove(s);
    let home = &m[h];
    if home_is_referenced(home) {
        return;
    }
    log_info!(
        "Got notification that all sessions of user {} ended, deactivating automatically.",
        home.user_name
    );
    let o = operation_new(OperationType::PipeEof, None);
    let _ = home_schedule_operation(m, h, Some(Rc::new(o)));
}

/// A new reference to the home.
pub fn home_create_fifo(m: &mut Manager, h: HomeId, please_suspend: bool) -> Result<OwnedFd> {
    let home = &m[h];
    let (suffix, source) = if please_suspend {
        (".please-suspend", home.ref_event_source_please_suspend)
    } else {
        (".dont-suspend", home.ref_event_source_dont_suspend)
    };
    let path = format!("/run/systemd/home/{}{suffix}", home.user_name);

    if source.is_none() {
        let _ = mkdir("/run/systemd/home/", Mode::from_bits_truncate(0o755));
        match mkfifo(path.as_str(), Mode::from_bits_truncate(0o600)) {
            Err(Errno::EEXIST) | Ok(()) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to create FIFO {path}")),
        }
        let ref_fd = open(
            path.as_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to open FIFO {path} for reading"))?;

        let event = &mut m.daemon.event;
        let source = event
            .add_io_owned(
                ref_fd,
                0,
                Rc::new(move |m: &mut Manager, s, _| {
                    on_home_ref_eof(m, h, s);
                    Ok(())
                }),
            )
            .map_err(|e| log_error_errno!(e, "Failed to allocate reference FIFO event source"))?;
        event.set_description(source, "acquire-ref");
        // Dropped references have to be noticed before new requests are processed, which may want new ones.
        event.set_priority(source, PRIORITY_NORMAL - 10)?;
        let home = &mut m[h];
        if please_suspend {
            home.ref_event_source_please_suspend = Some(source);
        } else {
            home.ref_event_source_dont_suspend = Some(source);
        }
    }

    open(
        path.as_str(),
        OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open FIFO {path} for writing"))
}

/// Keeps track of an operation that was started, or completes one that was not.
fn dispatched(m: &mut Manager, h: HomeId, o: &Rc<Operation>, r: Fallible<bool>) {
    match r {
        Ok(true) => operation_result(o, Ok(())),
        Ok(false) => m[h].current_operation = Some(o.clone()),
        Err(f) => operation_result(o, Err(f)),
    }
}

// These return false if something is going on, so that the operation remains pending.

fn home_dispatch_acquire(m: &mut Manager, h: HomeId, o: &Rc<Operation>) -> bool {
    type Call = fn(&mut Manager, HomeId, &UserRecord, HomeState) -> Fallible;
    let (for_state, call): (_, Call) = match home_get_state(&m[h]) {
        S::Unfixated => (S::FixatingForAcquire, home_fixate_internal),
        S::Absent => {
            operation_result(o, Err(absent(&m[h])));
            return true;
        }
        S::Inactive | S::Dirty => (S::ActivatingForAcquire, home_activate_internal),
        S::Active | S::Lingering => (S::AuthenticatingForAcquire, home_authenticate_internal),
        S::Locked => (S::UnlockingForAcquire, home_unlock_internal),
        _ => return false,
    };
    assert!(
        m[h].current_operation.is_none(),
        "the state says that there is no operation"
    );

    let r = home_ratelimit(&mut m[h]).and_then(|()| {
        let secret = o.secret.as_ref().ok_or(Errno::ENOKEY)?;
        call(m, h, secret, for_state)
    });
    dispatched(m, h, o, r.map(|()| false));
    true
}

pub fn home_is_referenced(h: &Home) -> bool {
    h.ref_event_source_dont_suspend.is_some() || h.ref_event_source_please_suspend.is_some()
}

/// Whether somebody wants the home to be locked when the system is suspended, and nobody does not.
pub fn home_shall_suspend(h: &Home) -> bool {
    h.ref_event_source_please_suspend.is_some() && h.ref_event_source_dont_suspend.is_none()
}

fn home_dispatch_release(m: &mut Manager, h: HomeId, o: &Rc<Operation>) -> bool {
    let home = &m[h];
    if home_is_referenced(home) {
        let f = failure(
            BUS_ERROR_HOME_BUSY,
            format!("Home {} is currently referenced.", home.user_name),
        );
        operation_result(o, Err(f));
        return true;
    }
    let r = match home_get_state(home) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => Ok(true),
        S::Locked => Err(locked(home)),
        S::Active | S::Lingering => home_deactivate_internal(m, h, false).map(|()| false),
        _ => return false,
    };
    dispatched(m, h, o, r);
    true
}

fn home_dispatch_lock_all(m: &mut Manager, h: HomeId, o: &Rc<Operation>) -> bool {
    let name = &m[h].user_name;
    let r = match home_get_state(&m[h]) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => {
            log_info!("Home {name} is not active, no locking necessary.");
            Ok(true)
        }
        S::Locked => {
            log_info!("Home {name} is already locked.");
            Ok(true)
        }
        S::Active | S::Lingering => {
            log_info!("Locking home {name}.");
            home_lock(m, h).map(|()| false)
        }
        _ => return false,
    };
    dispatched(m, h, o, r);
    true
}

fn home_dispatch_deactivate_all(m: &mut Manager, h: HomeId, o: &Rc<Operation>) -> bool {
    let name = &m[h].user_name;
    let r = match home_get_state(&m[h]) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => {
            log_info!("Home {name} is already deactivated.");
            Ok(true)
        }
        S::Locked => {
            log_info!("Home {name} is currently locked, not deactivating.");
            Ok(true)
        }
        S::Active | S::Lingering => {
            log_info!("Deactivating home {name}.");
            home_deactivate_internal(m, h, false).map(|()| false)
        }
        _ => return false,
    };
    dispatched(m, h, o, r);
    true
}

// Nobody waits for these two.

fn home_dispatch_pipe_eof(m: &mut Manager, h: HomeId) -> bool {
    let home = &m[h];
    if home_is_referenced(home) {
        return true;
    }
    let name = &home.user_name;
    match home_get_state(home) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => {
            log_info!("Home {name} already deactivated, no automatic deactivation needed.");
        }
        S::Deactivating => {
            log_info!(
                "Home {name} is already being deactivated, automatic deactivated unnecessary."
            );
        }
        S::Active | S::Lingering => {
            if let Err(f) = home_deactivate_internal(m, h, false) {
                log_warning_errno_field!(
                    f,
                    "Failed to deactivate {}, ignoring: {}",
                    m[h].user_name,
                    f.message()
                );
            }
        }
        _ => return false,
    }
    true
}

fn home_dispatch_deactivate_force(m: &mut Manager, h: HomeId) -> bool {
    let name = &m[h].user_name;
    match home_get_state(&m[h]) {
        S::Unfixated | S::Absent | S::Inactive | S::Dirty => {
            log_debug!(
                "Home {name} already deactivated, no forced deactivation due to unplug needed."
            );
        }
        S::Deactivating => {
            log_debug!(
                "Home {name} is already being deactivated, forced deactivation due to unplug unnecessary."
            );
        }
        S::Active | S::Locked | S::Lingering => {
            if let Err(f) = home_deactivate_internal(m, h, true) {
                log_warning_errno_field!(
                    f,
                    "Failed to forcibly deactivate {}, ignoring: {}",
                    m[h].user_name,
                    f.message()
                );
            }
        }
        _ => return false,
    }
    true
}

#[expect(
    clippy::unreachable,
    reason = "immediate operations are never enqueued, which upstream asserts"
)]
fn on_pending(m: &mut Manager, h: HomeId, s: SourceId) -> Result {
    if let Some(o) = m[h].pending_operations.front().cloned() {
        let done = match o.kind {
            OperationType::Acquire => home_dispatch_acquire(m, h, &o),
            OperationType::Release => home_dispatch_release(m, h, &o),
            OperationType::LockAll => home_dispatch_lock_all(m, h, &o),
            OperationType::DeactivateAll => home_dispatch_deactivate_all(m, h, &o),
            OperationType::PipeEof => home_dispatch_pipe_eof(m, h),
            OperationType::DeactivateForce => home_dispatch_deactivate_force(m, h),
            OperationType::Immediate => unreachable!("never enqueued"),
        };
        if done {
            m[h].pending_operations.pop_front();
            return Ok(());
        }
    }

    m.daemon
        .event
        .set_enabled(s, Enabled::Off)
        .map_err(|e| log_error_errno!(e, "Failed to disable event source"))?;
    // It may be a good time to rebalance.
    let _ = manager_reschedule_rebalance(m);
    Ok(())
}

/// Adds an operation to the queue, or without one has the queue looked at.
pub fn home_schedule_operation(m: &mut Manager, h: HomeId, o: Option<Rc<Operation>>) -> Fallible {
    if let Some(o) = o {
        let home = &mut m[h];
        if home.pending_operations.len() >= PENDING_OPERATIONS_MAX {
            return Err(failure(
                BUS_ERROR_TOO_MANY_OPERATIONS,
                "Too many client operations requested".into(),
            ));
        }
        home.pending_operations.push_back(o);
    }

    let source = match m[h].pending_event_source {
        Some(source) => source,
        None => {
            let event = &mut m.daemon.event;
            let source = event
                .add_defer(Rc::new(move |m: &mut Manager, s, _| on_pending(m, h, s)))
                .map_err(|e| {
                    log_error_errno!(e, "Failed to allocate pending defer event source")
                })?;
            event.set_description(source, "pending");
            event.set_priority(source, PRIORITY_IDLE)?;
            m[h].pending_event_source = Some(source);
            source
        }
    };
    m.daemon
        .event
        .set_enabled(source, Enabled::On)
        .map_err(|e| log_error_errno!(e, "Failed to trigger pending event source"))?;
    Ok(())
}

fn home_get_image_path_seat(h: &Home) -> Result<String> {
    let ip = h
        .record
        .image_path()
        .filter(|ip| {
            h.record.storage() == UserStorage::Luks && path_startswith(ip, "/dev/").is_some()
        })
        .ok_or(Errno::ENXIO)?;
    let st = stat(ip)?;
    if file_type(&st) != libc::S_IFBLK {
        return Err(Errno::ENOTBLK);
    }
    Device::new_from_stat_rdev(&st)?.seat()
}

/// The seats on which the user is to be logged in automatically.
pub fn home_auto_login(h: &Home) -> Vec<String> {
    let seat = home_get_image_path_seat(h).ok();
    // The setting stands for "seat0" for now. A home that is absent for sure is left out.
    let seat2 = (h.record.auto_login == Some(true)
        && seat.as_deref() != Some("seat0")
        && user_record_test_image_path(&h.record) != Ok(UserTest::Absent))
    .then(|| "seat0".to_owned());
    seat.into_iter().chain(seat2).collect()
}

/// The operation that was just started is what `message` asked for.
pub fn home_set_current_message(h: &mut Home, message: &Message, flags: u64) -> Fallible {
    if h.current_operation.is_some() {
        return Err(Errno::EBUSY.into());
    }
    let o = operation_new(OperationType::Immediate, Some(message));
    o.call_flags.set(flags);
    h.current_operation = Some(Rc::new(o));
    Ok(())
}

pub fn home_wait_for_worker(h: &mut Home) {
    if !pidref_is_set(&h.worker_pid) {
        return;
    }
    let name = &h.user_name;
    log_info!(
        "Worker process for home {name} is still running while exiting. Waiting for it to finish."
    );
    match pidref_wait_for_terminate_full(&h.worker_pid, 30 * USEC_PER_SEC) {
        Err(Errno::ETIMEDOUT) => {
            log_warning_errno_field!(
                Errno::ETIMEDOUT,
                "Waiting for worker process for home {name} timed out. Ignoring."
            );
        }
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to wait for worker process for home {name}, ignoring"
        )),
        Ok(si) if si.code != libc::CLD_EXITED || si.status != 0 => {
            log_warning!(
                "Worker process for home {name} failed with non-zero exit status. Ignoring."
            );
        }
        Ok(_) => {}
    }
    h.worker_pid = PidRef::default();
}

pub fn home_shall_rebalance(h: &Home) -> bool {
    user_record_shall_rebalance(&h.record) && home_get_state(h).shall_pin()
}

pub fn home_is_busy(h: &Home) -> bool {
    h.current_operation.is_some()
        || !h.pending_operations.is_empty()
        || home_get_state(h).is_executing_operation()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        for state in HomeState::ALL {
            assert_eq!(HomeState::from_string(state.as_str()), Some(*state));
            let name = state.as_str();
            let suffixed = name.ends_with("-while-active") || *state == S::AuthenticatingForAcquire;
            assert_eq!(state.shall_pin(), suffixed || *state == S::Active, "{name}");
            // What is being done has a name that says so.
            let doing =
                name.contains("ing") && *state != S::Lingering || name.starts_with("passwd");
            assert_eq!(state.is_executing_operation(), doing, "{name}");
        }
    }

    #[test]
    fn records() {
        let check = |text: &str| {
            let v = json::parse(text, ParseFlags::empty()).unwrap();
            suitable_home_record(&UserRecord::build(v).unwrap())
        };
        assert_eq!(
            check(r#"{"userName":"foo","uid":60001,"gid":60001}"#),
            Ok(())
        );
        assert_eq!(check(r#"{"userName":"foo","uid":60001}"#), Ok(()));
        assert_eq!(check(r#"{"userName":"foo"}"#), Err(Errno::EINVAL));
        assert_eq!(
            check(r#"{"userName":"_foo","uid":60001}"#),
            Err(Errno::EINVAL)
        );
        for uid in [1, 999, 61184, 65519, 60578] {
            let text = format!(r#"{{"userName":"foo","uid":{uid}}}"#);
            assert_eq!(check(&text), Err(Errno::EADDRNOTAVAIL), "{uid}");
        }
        assert_eq!(
            check(r#"{"userName":"foo","uid":60001,"gid":60002}"#),
            Err(Errno::EBADSLT)
        );
        assert_eq!(
            check(r#"{"userName":"foo","uid":60001,"realm":"example.com."}"#),
            Err(Errno::EINVAL)
        );
    }
}
