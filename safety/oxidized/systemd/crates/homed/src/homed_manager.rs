//! `src/home/homed-manager.c`: the daemon's state, and how it finds homes: by the records we saved, by images in /home/ and
//! by devices.

use std::io::Write;
use std::ops::{Index, IndexMut};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use indexmap::IndexMap;
use libc::uid_t;
use nix::dir::Dir;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, fstatat, stat};
use nix::unistd::{UnlinkatFlags, unlink, unlinkat};
use sd_basic::btrfs_util::btrfs_is_subvol_fd;
use sd_basic::clean_ipc::search_ipc;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::dirent_util::read_entries;
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_of};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::filesystems::AUTOFS_SUPER_MAGIC;
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_string_equal};
use sd_basic::inotify_util::{INOTIFY_EVENT_MAX, inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mkdir::mkdir_p;
use sd_basic::notify_recv::notify_recv_with_fds_strv;
use sd_basic::path_util::{path_equal, path_extract_directory, path_extract_filename, path_join};
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_set};
use sd_basic::quota_util::{qcmd, quotactl_fd_with_fallback};
use sd_basic::random_util::random_u32;
use sd_basic::rm_rf::{RemoveFlags, rm_rf_at};
use sd_basic::siphash24::siphash24;
use sd_basic::stat_util::{is_fs_type, is_network_fs, stat_verify_regular, xstatfsat};
use sd_basic::sync_util::{fsync_full, fsync_path_at};
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary};
use sd_basic::uid_classification::SYSTEM_UID_MAX;
use sd_basic::user_util::{
    HOME_UID_MAX, HOME_UID_MIN, UID_INVALID, UID_NOBODY, get_home_root, getgrgid_malloc,
    getgrnam_malloc, getpwnam_malloc, getpwuid_malloc, uid_is_valid,
};
use sd_basic::xattr_util::xsetxattr;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno, log_full_errno_field, log_info, log_notice, log_warning, log_warning_errno,
    log_warning_errno_field,
};
use sd_bus::{Bus, Message};
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::daemon::{bus_set_exit_on_disconnect, set_signal_exit};
use sd_daemon_shared::event_source::{add_memory_pressure, add_signal, add_sigrtmin18};
use sd_daemon_shared::{AttachedServer, Daemon, application};
use sd_device::{Device, DeviceAction, DeviceEnumerator, DeviceMonitor};
use sd_dissect::resize_fs::minimal_size_by_fs_magic;
use sd_event::{Enabled, Handler, PRIORITY_IDLE, PRIORITY_NORMAL, SourceId};
use sd_home_shared::{
    UserBinding, UserRecordSignature, UserTest, home_record_dir, home_system_blob_dir,
    split_user_name_realm, suitable_user_name, user_record_add_binding, user_record_has_signature,
    user_record_sign, user_record_synthesize, user_record_test_home_directory,
    user_record_test_image_path, user_record_verify,
};
use sd_shared::crypto_util::{
    Pkey, dlopen_libcrypto, openssl_pubkey_from_pem, openssl_pubkey_to_pem,
};
use sd_shared::log_error_synthetic;
use sd_shared::notify_recv::notify_socket_prepare_full;
use sd_userdb::user_record::REBALANCE_WEIGHT_BACKING;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserStorage};
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::interfaces::varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE;
use sd_varlink::json::{self, ParseFlags};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{SERVER_MODE_MKDIR_0755, ServerFlags};

use crate::homed_conf::{Config, manager_parse_config_file};
use crate::homed_home::{
    Home, HomeState, home_free, home_get_disk_status, home_is_busy, home_killall, home_new,
    home_process_notify, home_resize, home_schedule_operation, home_set_record,
    home_shall_rebalance, home_wait_for_worker,
};
use crate::homed_manager_bus::{MANAGER_OBJECT, bus_manager_emit_auto_login_changed};
use crate::homed_operation::{OperationType, operation_new};
use crate::homed_varlink::{
    vl_method_get_group_record, vl_method_get_memberships, vl_method_get_user_record,
};

/// Where to look for the keys that records are signed with. Not the usual directories for configuration, since we
/// make a pair of our own in /var/ if we need one.
const KEY_PATHS: [&str; 5] = [
    "/etc/systemd/home/",
    "/run/systemd/home/",
    "/var/lib/systemd/home/",
    "/usr/local/lib/systemd/home/",
    "/usr/lib/systemd/home/",
];

const SD_GPT_USER_HOME: Id128 = Id128::make("773f91ef66d449b5bd83d683bf40ad16");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HomeId(u64);

/// What the objects on the bus stand for.
#[derive(Clone, Debug)]
pub enum Object {
    Manager,
    Home(HomeId),
}

pub type Link = sd_daemon_shared::VarlinkLink<Manager>;

/// How homes grow and shrink so that each has its share of the free space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RebalanceState {
    /// No home wants that.
    Off,
    /// Nothing is scheduled.
    Idle,
    /// Requested for later.
    Waiting,
    /// Requested as soon as possible.
    Pending,
    /// All homes that have to are shrinking.
    Shrinking,
    /// The others are growing.
    Growing,
}

pub struct Manager {
    pub daemon: Daemon<Manager>,
    pub bus: Option<Bus>,

    pub homes: IndexMap<HomeId, Home>,
    last_home: u64,

    scan_slash_home: bool,
    pub config: Config,

    inotify_event_source: Option<SourceId>,
    pub notify_socket_path: Option<String>,
    /// Lives as long as we do.
    notify_socket: Option<OwnedFd>,
    device_monitor: Option<DeviceMonitor>,

    deferred_rescan_event_source: Option<SourceId>,
    deferred_gc_event_source: Option<SourceId>,
    pub deferred_auto_login_event_source: Option<SourceId>,

    rebalance_event_source: Option<SourceId>,

    /// The only home to look at, if any, when the event source runs.
    pub gc_focus: Option<HomeId>,

    varlink_server: Option<AttachedServer<Manager>>,
    pub userdb_service: Option<String>,

    /// With the public one that belongs to it.
    private_key: Option<Pkey>,
    /// Of others whose records we accept, by file name.
    pub public_keys: IndexMap<String, Pkey>,

    rebalance_state: RebalanceState,
    rebalance_interval_usec: Usec,

    /// The calls that asked for the rebalancing that is going on, and those that did so since it was started.
    rebalance_pending_method_calls: Vec<Message>,
    pub rebalance_queued_method_calls: Vec<Message>,
}

application!(Manager, daemon, Object = Object);

impl Index<HomeId> for Manager {
    type Output = Home;
    fn index(&self, h: HomeId) -> &Home {
        &self.homes[&h]
    }
}

impl IndexMut<HomeId> for Manager {
    fn index_mut(&mut self, h: HomeId) -> &mut Home {
        &mut self.homes[&h]
    }
}

impl Manager {
    fn find_home(&self, f: impl Fn(&Home) -> bool) -> Option<HomeId> {
        self.homes.iter().find(|(_, h)| f(h)).map(|(id, _)| *id)
    }

    /// `hashmap_get(m->homes_by_name, name)`: also by alias.
    pub fn home_by_name(&self, name: &str) -> Option<HomeId> {
        self.find_home(|h| h.user_name == name || h.aliases.iter().any(|a| a == name))
    }

    pub fn home_by_uid(&self, uid: uid_t) -> Option<HomeId> {
        self.find_home(|h| h.uid == uid)
    }

    pub fn home_by_sysfs(&self, sysfs: &str) -> Option<HomeId> {
        self.find_home(|h| h.sysfs.as_deref().is_some_and(|s| path_equal(s, sysfs)))
    }

    fn home_by_worker_pid(&self, pidref: &PidRef) -> Option<HomeId> {
        self.find_home(|h| pidref_is_set(&h.worker_pid) && pidref_equal(&h.worker_pid, pidref))
    }

    /// For [`home_new`] only.
    pub fn insert_home(&mut self, home: Home) -> HomeId {
        self.last_home += 1;
        let h = HomeId(self.last_home);
        self.homes.insert(h, home);
        h
    }

    /// Something to do when there is nothing more important. `what` is for the error message.
    pub fn add_deferred(
        &mut self,
        description: &'static str,
        what: &str,
        priority: i64,
        handler: Handler<Self>,
    ) -> Option<SourceId> {
        let event = &mut self.daemon.event;
        let source = event
            .add_defer(handler)
            .inspect_err(|e| {
                log_error_errno!(*e, "Failed to allocate {what} event source");
            })
            .ok()?;
        if let Err(e) = event.set_priority(source, priority) {
            log_warning_errno!(e, "Failed to tweak priority of event source, ignoring");
        }
        event.set_description(source, description);
        Some(source)
    }
}

fn uid_is_home(uid: uid_t) -> bool {
    (HOME_UID_MIN..=HOME_UID_MAX).contains(&uid)
}

/// Turns a random number or a hash into a UID in the right range.
fn uid_clamp_into_home_range(rnd: uid_t) -> uid_t {
    rnd % (HOME_UID_MAX - HOME_UID_MIN + 1) + HOME_UID_MIN
}

fn manager_watch_home(m: &mut Manager) {
    m.daemon.event.drop_source(&mut m.inotify_event_source);
    m.scan_slash_home = false;

    let root = get_home_root();
    let sfs = match xstatfsat(AT_FDCWD, &root) {
        Ok(sfs) => sfs,
        Err(e) => {
            // Without the reason, as upstream.
            log_full_errno_field!(
                debug_if_absent(e, LOG_WARNING),
                e,
                "Failed to statfs() {root} directory, disabling automatic scanning."
            );
            return;
        }
    };
    if is_network_fs(&sfs) {
        log_info!("{root} is a network file system, disabling automatic scanning.");
        return;
    }
    if is_fs_type(&sfs, AUTOFS_SUPER_MAGIC) {
        log_info!("{root} is on autofs, disabling automatic scanning.");
        return;
    }
    m.scan_slash_home = true;

    let mask = libc::IN_CREATE
        | libc::IN_CLOSE_WRITE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE;
    let r = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC).and_then(|fd| {
        inotify_add_watch(fd.as_fd(), &root, mask)?;
        m.daemon.event.add_io_owned(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, s, _| on_home_inotify_readable(m, s)),
        )
    });
    match r {
        Ok(source) => {
            m.daemon.event.set_description(source, "home-inotify");
            m.inotify_event_source = Some(source);
        }
        Err(e) => {
            log_full_errno_field!(
                debug_if_absent(e, LOG_WARNING),
                e,
                "Failed to create inotify watch on {root}, ignoring."
            );
        }
    }
    log_info!("Watching {root}.");
}

fn debug_if_absent(e: Errno, level: i32) -> i32 {
    if e == Errno::ENOENT { LOG_DEBUG } else { level }
}

fn on_home_inotify_readable(m: &mut Manager, s: SourceId) -> Result {
    let Some(fd) = m.daemon.event.io_fd(s) else {
        return Ok(());
    };
    // SAFETY: the source owns the descriptor, and exists while its handler runs.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    let mut buffer = [0; INOTIFY_EVENT_MAX];
    let n = match nix::unistd::read(fd, &mut buffer) {
        Err(Errno::EAGAIN | Errno::EINTR) => return Ok(()),
        r => r?,
    };
    for e in inotify_events(&buffer[..n], LOG_DEBUG) {
        on_home_inotify(m, e.mask, e.name);
        // There may be a new watch, and then the rest is about the old one.
        if m.inotify_event_source != Some(s) {
            break;
        }
    }
    Ok(())
}

fn rescan(m: &mut Manager) {
    manager_watch_home(m);
    manager_gc_images(m);
    let _ = manager_enumerate_images(m);
    bus_manager_emit_auto_login_changed(m);
}

fn on_home_inotify(m: &mut Manager, mask: u32, name: &[u8]) {
    let root = get_home_root();
    let has = |flag: u32| mask & flag != 0;

    if has(libc::IN_Q_OVERFLOW
        | libc::IN_MOVE_SELF
        | libc::IN_DELETE_SELF
        | libc::IN_IGNORED
        | libc::IN_UNMOUNT)
    {
        if has(libc::IN_Q_OVERFLOW) {
            log_debug!("{root} inotify queue overflow, rescanning.");
        } else {
            let what = if has(libc::IN_MOVE_SELF) {
                "moved or renamed"
            } else if has(libc::IN_DELETE_SELF) {
                "deleted"
            } else if has(libc::IN_UNMOUNT) {
                "unmounted"
            } else {
                "watch invalidated"
            };
            log_info!("{root} {what}, recreating watch and rescanning.");
        }
        rescan(m);
        return;
    }

    // Only files with the names of images are of interest.
    let suffix = if has(libc::IN_ISDIR) {
        ".homedir"
    } else {
        ".home"
    };
    let Ok(name) = std::str::from_utf8(name) else {
        return;
    };
    let Some(n) = name.strip_suffix(suffix).filter(|n| suitable_user_name(n)) else {
        return;
    };
    let j = path_join(&[&root, name]);

    if has(libc::IN_CREATE | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO) {
        let what = if has(libc::IN_CREATE) {
            "created"
        } else if has(libc::IN_CLOSE_WRITE) {
            "modified"
        } else {
            "moved in"
        };
        log_debug!("{j} has been {what}, having a look.");
        let _ = manager_assess_image(m, None, &root, name);
        bus_manager_emit_auto_login_changed(m);
    }

    if has(libc::IN_DELETE | libc::IN_CLOSE_WRITE | libc::IN_MOVED_FROM) {
        let what = if has(libc::IN_DELETE) {
            "deleted"
        } else if has(libc::IN_CLOSE_WRITE) {
            "closed after writing"
        } else {
            "moved away"
        };
        log_debug!("{j} has been {what}, revalidating.");
        if let Some(h) = m.home_by_name(n).filter(|h| m[*h].user_name == n) {
            manager_revalidate_image(m, h);
            bus_manager_emit_auto_login_changed(m);
        }
    }
}

pub fn manager_new() -> Result<Manager> {
    let mut m = Manager {
        daemon: Daemon::new()?,
        bus: None,
        homes: IndexMap::new(),
        last_home: 0,
        scan_slash_home: false,
        config: Config::default(),
        inotify_event_source: None,
        notify_socket_path: None,
        notify_socket: None,
        device_monitor: None,
        deferred_rescan_event_source: None,
        deferred_gc_event_source: None,
        deferred_auto_login_event_source: None,
        rebalance_event_source: None,
        gc_focus: None,
        varlink_server: None,
        userdb_service: None,
        private_key: None,
        public_keys: IndexMap::new(),
        rebalance_state: RebalanceState::Off,
        rebalance_interval_usec: 2 * USEC_PER_MINUTE,
        rebalance_pending_method_calls: Vec::new(),
        rebalance_queued_method_calls: Vec::new(),
    };
    manager_parse_config_file(&mut m.config)?;

    set_signal_exit(&mut m)?;
    if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
        let quiet = errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
        let level = if quiet { LOG_DEBUG } else { LOG_WARNING };
        log_full_errno!(
            level,
            e,
            "Failed to allocate memory pressure watch, ignoring"
        );
    }
    add_sigrtmin18(&mut m.daemon.event)?;
    // An explicit request to look for homes, for when inotify does not notice, e.g. if /home/ is mounted over.
    add_signal(
        &mut m.daemon.event,
        libc::SIGUSR1,
        Rc::new(|m: &mut Manager, _| rescan(m)),
    )?;
    m.daemon.set_watchdog();
    Ok(m)
}

pub fn manager_free(mut m: Manager) {
    for h in m.homes.values_mut() {
        home_wait_for_worker(h);
    }
    if let Some(server) = m.varlink_server.take() {
        server.free(&mut m);
    }
    // Whoever still waits for an operation gets no reply, but the bus tells them that we are gone.
    if let Some(bus) = m.bus.take() {
        bus.flush_close();
    }
}

/// Who signed the record: us alone, us and others, or others whose key we know. `ENOKEY` if nobody we know did.
pub fn manager_verify_user_record(m: &Manager, hr: &UserRecord) -> Result<UserRecordSignature> {
    use UserRecordSignature as U;

    if m.private_key.is_none() && m.public_keys.is_empty() {
        return if user_record_has_signature(hr)? {
            Err(Errno::ENOKEY)
        } else {
            Ok(U::Unsigned)
        };
    }

    if let Some(key) = &m.private_key {
        match user_record_verify(hr, key)? {
            U::Foreign => {}
            r => return Ok(r),
        }
    }
    for key in m.public_keys.values() {
        match user_record_verify(hr, key)? {
            U::Foreign => {}
            U::Signed | U::SignedExclusive => return Ok(U::Foreign),
            U::Unsigned => return Ok(U::Unsigned),
        }
    }
    Err(Errno::ENOKEY)
}

/// Reads the record of the user `name` from `file` in the directory for records.
fn manager_add_home_by_record(m: &mut Manager, name: &str, dir: &Dir, file: &str) -> Result {
    let st = fstatat(dir, file, nix::fcntl::AtFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to stat identity record {file}"))?;
    if stat_verify_regular(&st).is_err() {
        log_debug!("Identity record file {file} is not a regular file, ignoring.");
        return Ok(());
    }
    // xfs leaves empty files behind if it was not unmounted cleanly. Nobody misses those, unlike files that are merely
    // invalid, which may have data that is still needed.
    if st.st_size == 0 {
        return unlink_empty_record(dir, file);
    }

    let mut f: std::fs::File = openat(dir, file, OFlag::O_RDONLY | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse identity record at {file}:0:0"))?
        .into();
    let v = json::parse_file(&mut f, Some(file), ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse identity record at {file}:{}:{}",
            e.line,
            e.column
        )
    })?;
    if v.as_object().is_some_and(json::Map::is_empty) {
        return unlink_empty_record(dir, file);
    }

    let hr = UserRecord::load(&v, L::LOAD_REFUSE_SECRET | L::LOG | L::PERMISSIVE)?;
    if hr.user_name.as_deref() != Some(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Identity's user name {} does not match file name {name}, refusing.",
            hr.user_name.as_deref().unwrap_or("(null)")
        ));
    }

    let is_signed = match manager_verify_user_record(m, &hr) {
        Err(e @ Errno::ENOKEY) => {
            log_warning_errno_field!(
                e,
                "User record {file} is not signed by any accepted key, ignoring."
            );
            return Err(e);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to verify signature of user record in {file}"
            ));
        }
        Ok(UserRecordSignature::Unsigned) => {
            log_warning!("User record {file} is not signed at all, ignoring.");
            return Err(Errno::EPERM);
        }
        Ok(s) => s,
    };
    let by = match is_signed {
        UserRecordSignature::Signed => "by us (and others)",
        UserRecordSignature::SignedExclusive => "only by us",
        _ => "by registered key from others",
    };
    log_info!("User record {file} is signed {by}, accepting.");

    let h = match m.home_by_name(name) {
        Some(h) => {
            home_set_record(m, h, &hr)
                .map_err(|e| log_error_errno!(e, "Failed to update home record for {name}"))?;
            // Now there is a record, so what is there of the home decides about the state.
            if m[h].state == Some(HomeState::Unfixated) {
                m[h].state = None;
            }
            h
        }
        None => {
            let h = home_new(m, &hr, None)
                .map_err(|e| log_error_errno!(e, "Failed to allocate new home object"))?;
            log_info!("Added registered home for user {name}.");
            h
        }
    };
    // Only what we alone have signed may be changed by us.
    m[h].signed_locally = Some(is_signed == UserRecordSignature::SignedExclusive);
    Ok(())
}

fn unlink_empty_record(dir: &Dir, file: &str) -> Result {
    unlinkat(dir, file, UnlinkatFlags::NoRemoveDir)
        .map_err(|e| log_error_errno!(e, "Failed to remove empty user record file {file}"))?;
    log_notice!(
        "Discovered empty user record file {}/{file}, removed automatically.",
        home_record_dir()
    );
    Ok(())
}

fn open_dir(path: &str) -> Result<Dir> {
    Dir::open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

fn manager_enumerate_records(m: &mut Manager) -> Result {
    let path = home_record_dir();
    let mut d = open_dir(&path)
        .map_err(|e| log_full_errno!(debug_if_absent(e, LOG_ERR), e, "Failed to open {path}"))?;
    let entries =
        read_entries(&mut d).map_err(|e| log_error_errno!(e, "Failed to read record directory"))?;
    for de in entries.iter().filter(|de| de.is_file()) {
        let Some(name) = de.name() else { continue };
        let Some(n) = name
            .strip_suffix(".identity")
            .filter(|n| suitable_user_name(n))
        else {
            continue;
        };
        let _ = manager_add_home_by_record(m, n, &d, name);
    }
    Ok(())
}

/// Whether the user has files where users usually have some. File systems with quota tell without having to look for them.
/// The one that `exclude_quota_path` is on is left out: a home directory may belong to its user already.
fn search_quota(uid: uid_t, exclude_quota_path: Option<&str>) -> Result<bool> {
    let exclude = match exclude_quota_path.map(|p| (p, stat(p))) {
        Some((_, Ok(st))) => Some(st.st_dev),
        None | Some((_, Err(Errno::ENOENT))) => None,
        Some((p, Err(e))) => {
            return Err(log_warning_errno!(e, "Failed to stat {p}, ignoring"));
        }
    };

    let root = get_home_root();
    let mut previous_devno = None;
    for place in [
        root.as_str(),
        "/tmp/",
        "/var/",
        "/var/mail/",
        "/var/tmp/",
        "/var/spool/",
    ] {
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        let fd = match open(place, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_full_errno!(
                    debug_if_absent(e, LOG_ERR),
                    e,
                    "Failed to open '{place}', ignoring"
                );
                continue;
            }
        };
        let st = match fstat(&fd) {
            Ok(st) => st,
            Err(e) => {
                log_error_errno!(e, "Failed to stat '{place}', ignoring");
                continue;
            }
        };
        if Some(st.st_dev) == exclude {
            log_debug!(
                "Directory {place} is where the home directory is located, not checking quota for UID use."
            );
            continue;
        }
        if Some(st.st_dev) == previous_devno {
            log_debug!(
                "Directory {place} is on same device as previous tested directory, not checking quota for UID use a second time."
            );
            continue;
        }
        previous_devno = Some(st.st_dev);

        // SAFETY: all fields are numbers.
        let mut req: libc::dqblk = unsafe { std::mem::zeroed() };
        let cmd = qcmd(libc::Q_GETQUOTA, libc::USRQUOTA);
        match quotactl_fd_with_fallback(fd.as_fd(), cmd, uid, &mut req) {
            Ok(()) => {}
            Err(e) => {
                if errno_is_not_supported(e) {
                    log_debug_errno_field!(e, "No UID quota support on {place}, ignoring.");
                } else if e == Errno::ESRCH {
                    log_debug_errno_field!(
                        Errno::ESRCH,
                        "UID quota not enabled on {place} (for user {uid}), ignoring."
                    );
                } else if errno_is_privilege(e) {
                    log_debug_errno_field!(
                        e,
                        "UID quota support for {place} prohibited, ignoring."
                    );
                } else {
                    log_warning_errno!(e, "Failed to query quota on {place}, ignoring");
                }
                continue;
            }
        }
        if (req.dqb_valid & libc::QIF_SPACE != 0 && req.dqb_curspace > 0)
            || (req.dqb_valid & libc::QIF_INODES != 0 && req.dqb_curinodes > 0)
        {
            log_debug!("Quota reports UID {uid} occupies disk space on {place}.");
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether nobody uses this UID.
fn uid_is_free(m: &Manager, candidate: uid_t, exclude_quota_path: Option<&str>) -> bool {
    if let Some(other) = m.home_by_uid(candidate) {
        log_debug!(
            "Candidate UID {candidate} already used by another home directory ({}), let's try another.",
            m[other].user_name
        );
        return false;
    }
    for (what, r) in [
        ("user", getpwuid_malloc(candidate).map(|pw| pw.name)),
        ("group", getgrgid_malloc(candidate).map(|gr| gr.name)),
    ] {
        match r {
            Ok(name) => {
                log_debug!(
                    "Candidate UID {candidate} already registered by another {what} in NSS ({name}), let's try another."
                );
                return false;
            }
            Err(Errno::ESRCH) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to check if an NSS {what} is already registered for candidate UID {candidate}, assuming there might be"
                );
                return false;
            }
        }
    }
    match search_ipc(candidate, candidate) {
        Err(_) => return false,
        Ok(true) => {
            log_debug!("Candidate UID {candidate} already owns IPC objects, let's try another.");
            return false;
        }
        Ok(false) => {}
    }
    search_quota(candidate, exclude_quota_path) == Ok(false)
}

/// A free UID: `start_uid` if possible, else one derived from the name, so that it is the same everywhere, or any.
fn manager_acquire_uid(
    m: &Manager,
    start_uid: uid_t,
    user_name: Option<&str>,
    exclude_quota_path: Option<&str>,
) -> Result<uid_t> {
    const HASH_KEY: [u8; 16] = [
        0xa3, 0xb8, 0x82, 0x69, 0x9a, 0x71, 0xf7, 0xa9, 0xe0, 0x7c, 0xf6, 0xf1, 0x21, 0x69, 0xd2,
        0x1e,
    ];
    let suggested = Some(start_uid).filter(|uid| uid_is_home(*uid));
    let hashed = user_name.map(|n| uid_clamp_into_home_range(siphash24(n, &HASH_KEY) as uid_t));
    let random = std::iter::repeat_with(|| Some(uid_clamp_into_home_range(random_u32())));

    [suggested, hashed]
        .into_iter()
        .chain(random)
        .take(99)
        .flatten()
        .find(|candidate| uid_is_free(m, *candidate, exclude_quota_path))
        .ok_or(Errno::EBUSY)
}

/// The storage types where the image is a directory, which belongs to somebody.
fn has_directory(storage: Option<UserStorage>) -> bool {
    matches!(
        storage,
        Some(UserStorage::Subvolume | UserStorage::Directory | UserStorage::Fscrypt)
    )
}

/// Makes an unfixated home of an image, unless there is a user by that name already.
fn manager_add_home_by_image(
    m: &mut Manager,
    user_name: &str,
    realm: Option<&str>,
    image_path: &str,
    sysfs: Option<&str>,
    storage: UserStorage,
    start_uid: uid_t,
) -> Result {
    let existing = m.home_by_name(user_name);
    if let Some(h) = existing {
        let home = &m[h];
        if home.user_name != user_name {
            log_debug!(
                "Found an image for user {user_name} which already is an alias for another user, skipping."
            );
            return Ok(());
        }
        if home.state != Some(HomeState::Unfixated) {
            log_debug!("Found an image for user {user_name} which already has a record, skipping.");
            return Ok(());
        }
        let same = home.record.storage() == storage
            && match (&home.sysfs, sysfs) {
                (Some(a), Some(b)) => path_equal(a, b),
                (None, None) => home
                    .record
                    .image_path()
                    .is_some_and(|p| path_equal(p, image_path)),
                _ => false,
            };
        if !same {
            log_debug!(
                "Found multiple images for user '{user_name}', ignoring image '{image_path}'."
            );
            return Ok(());
        }
    } else if getpwnam_malloc(user_name).is_ok() || getgrnam_malloc(user_name).is_ok() {
        log_debug!(
            "Found an existing user or group by name '{user_name}', ignoring image '{image_path}'."
        );
        return Ok(());
    }

    let uid = match existing.map(|h| m[h].uid).filter(|uid| uid_is_valid(*uid)) {
        Some(uid) => uid,
        None => {
            let exclude = has_directory(Some(storage)).then_some(image_path);
            manager_acquire_uid(m, start_uid, Some(user_name), exclude).map_err(|e| {
                log_warning_errno!(e, "Failed to acquire unused UID for {user_name}")
            })?
        }
    };

    let mut hr = UserRecord::new();
    user_record_synthesize(&mut hr, user_name, realm, image_path, storage, uid, uid).map_err(
        |e| {
            log_error_errno!(
                e,
                "Failed to synthesize home record for {user_name} (image {image_path})"
            )
        },
    )?;

    match existing {
        Some(h) => home_set_record(m, h, &hr)
            .map_err(|e| log_error_errno!(e, "Failed to update home record for {user_name}"))?,
        None => {
            let h = home_new(m, &hr, sysfs)
                .map_err(|e| log_error_errno!(e, "Failed to allocate new home object"))?;
            m[h].state = Some(HomeState::Unfixated);
            log_info!("Discovered new home for user {user_name} through image {image_path}.");
        }
    }
    Ok(())
}

pub fn manager_augment_record_with_uid(m: &Manager, hr: &mut UserRecord) -> Result {
    if uid_is_valid(hr.uid) {
        return Ok(());
    }

    let mut start_uid = UID_INVALID;
    let mut exclude_quota_path = None;
    if (has_directory(hr.storage) || hr.storage == Some(UserStorage::Classic))
        && let Some(ip) = hr.image_path()
    {
        match stat(ip) {
            Err(Errno::ENOENT) => {}
            Err(e) => drop(log_warning_errno!(e, "Failed to stat({ip})")),
            Ok(st) if uid_is_home(st.st_uid) => {
                start_uid = st.st_uid;
                exclude_quota_path = Some(ip);
            }
            Ok(_) => {}
        }
    }

    let user_name = hr.user_name.as_deref();
    let uid = manager_acquire_uid(m, start_uid, user_name, exclude_quota_path)?;
    log_debug!(
        "Acquired new UID {uid} for {}.",
        user_name.unwrap_or("(null)")
    );
    user_record_add_binding(
        hr,
        &UserBinding {
            uid,
            gid: uid,
            ..UserBinding::default()
        },
    )
}

/// `struct fscrypt_policy_v1`
#[repr(C)]
struct FscryptPolicy {
    version: u8,
    contents_encryption_mode: u8,
    filenames_encryption_mode: u8,
    flags: u8,
    master_key_descriptor: [u8; 8],
}

nix::ioctl_write_ptr_bad!(
    /// `FS_IOC_GET_ENCRYPTION_POLICY`, which the kernel declares with the wrong direction.
    fs_ioc_get_encryption_policy,
    nix::request_code_write!(b'f', 21, size_of::<FscryptPolicy>()),
    FscryptPolicy
);

/// The storage type of an image that is a directory.
fn directory_storage(fd: &OwnedFd, path: &str) -> Result<UserStorage> {
    if btrfs_is_subvol_fd(fd.as_fd()).map_err(|e| {
        log_warning_errno!(e, "Failed to determine whether {path} is a btrfs subvolume")
    })? {
        return Ok(UserStorage::Subvolume);
    }
    let mut policy = FscryptPolicy {
        version: 0,
        contents_encryption_mode: 0,
        filenames_encryption_mode: 0,
        flags: 0,
        master_key_descriptor: [0; 8],
    };
    // SAFETY: the kernel writes a structure of this size to it.
    match unsafe { fs_ioc_get_encryption_policy(fd.as_raw_fd(), &raw mut policy) } {
        Ok(_) => return Ok(UserStorage::Fscrypt),
        Err(Errno::ENODATA) => {
            log_debug_errno_field!(
                Errno::ENODATA,
                "Determined {path} is not fscrypt encrypted."
            );
        }
        Err(e) if errno_is_not_supported(e) => {
            log_debug_errno_field!(
                e,
                "Determined {path} is not fscrypt encrypted because kernel or file system doesn't support it."
            );
        }
        Err(e) => drop(log_debug_errno!(
            e,
            "FS_IOC_GET_ENCRYPTION_POLICY failed with unexpected error code on {path}, ignoring"
        )),
    }
    Ok(UserStorage::Directory)
}

/// Registers a file or directory as a home if it looks like one. `EMEDIUMTYPE` if its name does not, i.e. unless it is a
/// directory with the suffix .homedir or a file with .home.
fn manager_assess_image(m: &mut Manager, dir: Option<&Dir>, dir_path: &str, name: &str) -> Result {
    let (n, is_directory) = if let Some(n) = name.strip_suffix(".home") {
        (n, false)
    } else if let Some(n) = name.strip_suffix(".homedir") {
        (n, true)
    } else {
        return Err(Errno::EMEDIUMTYPE);
    };
    let path = path_join(&[dir_path, name]);

    // Symlinks are followed, so that people can link to images elsewhere.
    let st: FileStat = match dir {
        Some(d) => fstatat(d, name, nix::fcntl::AtFlags::empty()),
        None => stat(path.as_str()),
    }
    .map_err(|e| {
        log_full_errno!(
            debug_if_absent(e, LOG_WARNING),
            e,
            "Failed to stat() directory entry '{name}', ignoring"
        )
    })?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG if !is_directory => {}
        libc::S_IFDIR if is_directory => {}
        _ => return Err(Errno::EMEDIUMTYPE),
    }

    let (user_name, realm) = split_user_name_realm(n).map_err(|e| match e {
        Errno::EINVAL => Errno::EMEDIUMTYPE,
        e => log_error_errno!(e, "Failed to split image name into user name/realm"),
    })?;
    let realm = realm.as_deref();
    if !is_directory {
        return manager_add_home_by_image(
            m,
            &user_name,
            realm,
            &path,
            None,
            UserStorage::Luks,
            UID_INVALID,
        );
    }

    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let fd = match dir {
        Some(d) => openat(d, name, flags, Mode::empty()),
        None => open(path.as_str(), flags, Mode::empty()),
    }
    .map_err(|e| {
        log_full_errno!(
            debug_if_absent(e, LOG_WARNING),
            e,
            "Failed to open directory '{path}', ignoring"
        )
    })?;
    let st = fstat(&fd).map_err(|e| log_warning_errno!(e, "Failed to fstat() {path}, ignoring"))?;
    let storage = directory_storage(&fd, &path)?;
    manager_add_home_by_image(m, &user_name, realm, &path, None, storage, st.st_uid)
}

pub fn manager_adopt_home(m: &mut Manager, path: &str) -> Result {
    let name = path_extract_filename(path)?;
    let dir = path_extract_directory(path)?;
    manager_assess_image(m, None, &dir, &name)
}

fn manager_enumerate_images(m: &mut Manager) -> Result {
    if !m.scan_slash_home {
        return Ok(());
    }
    let root = get_home_root();
    let mut d = open_dir(&root)
        .map_err(|e| log_full_errno!(debug_if_absent(e, LOG_ERR), e, "Failed to open {root}"))?;
    let entries =
        read_entries(&mut d).map_err(|e| log_error_errno!(e, "Failed to read {root} directory"))?;
    for name in entries.iter().filter_map(|de| de.name()) {
        let _ = manager_assess_image(m, Some(&d), &root, name);
    }
    Ok(())
}

pub static LOG_CONTROL: BusObjectImplementation<Manager, Object> = log_control_object();

/// Lets several instances run at the same time, for working on us in a home directory that we manage.
fn debug_suffix() -> Option<String> {
    std::env::var("SYSTEMD_HOME_DEBUG_SUFFIX").ok()
}

fn manager_connect_bus(m: &mut Manager) -> Result {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    m.bus = Some(bus.clone());

    let objects = m.daemon.bus_event.objects.clone();
    bus_add_implementation(&objects, &MANAGER_OBJECT, &Object::Manager)?;
    bus_add_implementation(&objects, &LOG_CONTROL, &Object::Manager)?;

    bus_attach_event(m, &bus, PRIORITY_NORMAL)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;

    let name = match debug_suffix() {
        Some(suffix) => format!("org.freedesktop.home1.{suffix}"),
        None => "org.freedesktop.home1".to_owned(),
    };
    bus_request_name_async(m, &bus, &name, 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;
    let _ = bus_set_exit_on_disconnect(m, &bus);
    Ok(())
}

fn manager_bind_varlink(m: &mut Manager) -> Result {
    let s = varlink_server_new(
        ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA | ServerFlags::INPUT_SENSITIVE,
    );
    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_USER_DATABASE,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add UserDatabase interface to varlink server"))?;
    s.bind_method_many(&[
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
        ("io.systemd.service.Ping", varlink_method_ping),
        (
            "io.systemd.service.SetLogLevel",
            varlink_method_set_log_level,
        ),
        (
            "io.systemd.service.GetLogLevel",
            varlink_method_get_log_level,
        ),
        (
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;

    let mut service = "io.systemd.Home".to_owned();
    if let Some(suffix) = debug_suffix() {
        service = format!("{service}.{suffix}");
    }
    let socket_path = format!("/run/systemd/userdb/{service}");
    s.listen_address(&socket_path, 0o666 | SERVER_MODE_MKDIR_0755)
        .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket '{socket_path}'"))?;

    // Tells clients not to bother us with system users and with those beyond 16 bits.
    let text = format!("{}-{}", SYSTEM_UID_MAX + 1, UID_NOBODY - 1);
    for name in ["user.userdb.uid", "user.userdb.gid"] {
        let _ = xsetxattr(AT_FDCWD, &socket_path, 0, name, &text);
    }

    let mut server = AttachedServer::new(s, PRIORITY_NORMAL, None);
    server
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_server = Some(server);

    // Or we would ask ourselves about users.
    // SAFETY: there are no other threads.
    unsafe { std::env::set_var("SYSTEMD_BYPASS_USERDB", &service) };
    m.userdb_service = Some(service);
    Ok(())
}

fn on_notify_socket(m: &mut Manager) -> Result {
    let Some(fd) = &m.notify_socket else {
        return Ok(());
    };
    let mut message = match notify_recv_with_fds_strv(fd.as_fd()) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };
    if message.fds.len() > 1 {
        log_warning!("Received notify datagram with multiple fds, ignoring.");
        return Ok(());
    }
    let Some(h) = m.home_by_worker_pid(&message.pidref) else {
        log_warning!("Received notify datagram of unknown process, ignoring.");
        return Ok(());
    };
    home_process_notify(&mut m[h], &message.tags, message.fds.steal_first());
    Ok(())
}

fn manager_listen_notify(m: &mut Manager) -> Result {
    let r = notify_socket_prepare_full(true).and_then(|(fd, path)| {
        let event = &mut m.daemon.event;
        let source = event.add_io(
            fd.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, _| on_notify_socket(m)),
        )?;
        // The error of a worker has to be known before it is reaped.
        event.set_priority(source, PRIORITY_NORMAL - 5)?;
        event.set_description(source, "notify-socket");
        m.notify_socket = Some(fd);
        m.notify_socket_path = Some(path);
        Ok(())
    });
    r.map_err(|e| log_error_errno!(e, "Failed to prepare notify socket"))
}

/// Adds the home on a partition, if it is one with the type for that.
fn manager_add_device(m: &mut Manager, d: &Device) -> Result {
    let sysfs = d.syspath();
    let property = |name: &str| match d.property_value(name) {
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to acquire {name} device property, ignoring"
        )),
        Ok(v) => Ok(Some(v)),
    };
    let Some(tabletype) = property("ID_PART_TABLE_TYPE")? else {
        return Ok(());
    };
    if tabletype != "gpt" {
        log_debug!("Found partition ({sysfs}) on non-GPT table, ignoring.");
        return Ok(());
    }
    let Some(parttype) = property("ID_PART_ENTRY_TYPE")? else {
        return Ok(());
    };
    if sd_id128_string_equal(&parttype, SD_GPT_USER_HOME) != Ok(true) {
        log_debug!("Found partition ({sysfs}) we don't care about, ignoring.");
        return Ok(());
    }

    let required = |name: &str| {
        d.property_value(name).map_err(|e| {
            log_warning_errno!(e, "Failed to acquire {name} device property, ignoring")
        })
    };
    let partname = required("ID_PART_ENTRY_NAME")?;
    let (user_name, realm) = split_user_name_realm(&partname).map_err(|e| match e {
        Errno::EINVAL => {
            log_warning_errno_field!(
                e, "Found partition with correct partition type but a non-parsable partition name '{partname}', ignoring."
            );
            e
        }
        e => log_error_errno!(e, "Failed to validate partition name '{partname}'"),
    })?;
    let fsuuid = required("ID_FS_UUID")?;
    let id = sd_id128_from_string(&fsuuid).map_err(|e| {
        log_warning_errno!(e, "Failed to parse ID_FS_UUID field '{fsuuid}', ignoring")
    })?;
    let node = format!("/dev/disk/by-uuid/{}", id.to_uuid_string());
    manager_add_home_by_image(
        m,
        &user_name,
        realm.as_deref(),
        &node,
        Some(&sysfs),
        UserStorage::Luks,
        UID_INVALID,
    )
}

fn manager_on_device(m: &mut Manager) -> Result {
    let Some(monitor) = &mut m.device_monitor else {
        return Ok(());
    };
    let Some(d) = monitor.receive()? else {
        return Ok(());
    };
    if d.is_for_action(DeviceAction::Remove) {
        let sysfs = d.syspath();
        log_info!("block device {sysfs} has been removed.");
        // It may be the one we found a home on. If not, look at all of them, but later.
        match m.home_by_sysfs(&sysfs) {
            Some(h) => manager_revalidate_image(m, h),
            None => manager_enqueue_gc(m, None),
        }
    } else {
        let _ = manager_add_device(m, &d);
    }
    bus_manager_emit_auto_login_changed(m);
    Ok(())
}

fn manager_watch_devices(m: &mut Manager) -> Result {
    let mut monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate device monitor"))?;
    monitor.filter_add_match_subsystem_devtype("block", None);
    let event = &mut m.daemon.event;
    let source = event
        .add_io(
            monitor.fd().as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, _| manager_on_device(m)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to attach device monitor to event loop"))?;
    event.set_description(source, "sd-device-monitor");
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    m.device_monitor = Some(monitor);
    Ok(())
}

fn manager_enumerate_devices(m: &mut Manager) {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("block", true);
    for d in e.devices() {
        if d.is_processed() == Ok(true) {
            let _ = manager_add_device(m, &d);
        }
    }
}

/// Reads a file with a key, which must not be accessible to others as `mode` says.
fn read_key_file(f: &std::fs::File, mode: libc::mode_t) -> Result<Option<Vec<u8>>> {
    let st = fstat(f)?;
    stat_verify_regular(&st)?;
    if st.st_uid != 0 || st.st_mode & mode != 0 {
        return Ok(None);
    }
    let mut pem = Vec::new();
    std::io::Read::read_to_end(&mut &*f, &mut pem).map_err(|e| errno_of(&e))?;
    Ok(Some(pem))
}

fn manager_load_key_pair(m: &mut Manager) -> Result {
    m.private_key = None;

    let mut found = None;
    for dir in KEY_PATHS {
        match std::fs::File::open(path_join(&[dir, "local.private"])) {
            Ok(f) => {
                found = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to read private key file")),
        }
    }
    let Some(f) = found else { return Ok(()) };
    let pem = read_key_file(&f, 0o077)
        .map_err(|e| log_error_errno!(e, "Private key file is not regular"))?
        .ok_or_else(|| {
            log_error_synthetic!(
                Errno::EPERM,
                "Private key file is readable by more than the root user"
            )
        })?;
    let key = Pkey::from_pem(&pem)
        .and_then(|k| k.ok_or(Errno::EIO))
        .map_err(|e| log_error_errno!(e, "Failed to load private key pair"))?;
    m.private_key = Some(key);
    log_info!("Successfully loaded private key pair.");
    Ok(())
}

/// Writes a key next to `path`, to be renamed to that later.
fn write_temporary_key(
    path: &str,
    pem: &[u8],
    mode: libc::mode_t,
) -> Result<TmpfileCleanup<'static>> {
    let (mut f, temp) = fopen_temporary(path)
        .map_err(|e| log_error_errno!(e, "Failed to open key file for writing"))?;
    let temp = TmpfileCleanup::new(AT_FDCWD, Some(temp));
    let _ = fchmod(&f, Mode::from_bits_truncate(mode));
    f.write_all(pem)
        .map_err(|e| errno_of(&e))
        .and_then(|()| fsync_full(f.as_fd()))
        .map_err(|e| log_error_errno!(e, "Failed to write private key"))?;
    Ok(temp)
}

fn manager_generate_key_pair() -> Result<Pkey> {
    const DIR: &str = "/var/lib/systemd/home/";
    const PUBLIC: &str = "/var/lib/systemd/home/local.public";
    const PRIVATE: &str = "/var/lib/systemd/home/local.private";

    log_info!("Generating key pair for signing local user identity records.");
    let key = Pkey::generate_ed25519()
        .map_err(|e| log_error_errno!(e, "Failed to generate Ed25519 key pair"))?;
    log_info!("Successfully created Ed25519 key pair.");

    let _ = mkdir_p("/var/lib/systemd/home", 0o755);

    // The public key is only for the user's convenience, we never read it. The private one has it as well.
    let pem = openssl_pubkey_to_pem(&key)
        .map_err(|e| log_error_errno!(e, "Failed to write public key."))?;
    let mut temp_public = write_temporary_key(PUBLIC, pem.as_bytes(), 0o444)?;
    let pem = key
        .to_pem()
        .map_err(|e| log_error_errno!(e, "Failed to write private key pair."))?;
    let mut temp_private = write_temporary_key(PRIVATE, &pem, 0o400)?;

    let rename = |temp: &mut TmpfileCleanup<'_>, path: &str| -> std::io::Result<()> {
        std::fs::rename(temp.path().unwrap_or_default(), path)?;
        temp.disarm();
        Ok(())
    };
    rename(&mut temp_public, PUBLIC)
        .map_err(|e| log_error_errno!(e, "Failed to move public key file into place"))?;
    rename(&mut temp_private, PRIVATE).map_err(|e| {
        let _ = unlink(PUBLIC);
        log_error_errno!(e, "Failed to move private key file into place")
    })?;
    if let Err(e) = fsync_path_at(AT_FDCWD, DIR) {
        log_warning_errno!(e, "Failed to sync {DIR}, ignoring");
    }
    Ok(key)
}

/// Our own key, which is made if there is none.
pub fn manager_acquire_key_pair(m: &mut Manager) -> Result<&Pkey> {
    if m.private_key.is_none() {
        manager_load_key_pair(m)?;
    }
    if m.private_key.is_none() {
        m.private_key = Some(manager_generate_key_pair()?);
    }
    m.private_key.as_ref().ok_or(Errno::ENOKEY)
}

pub fn manager_sign_user_record(m: &mut Manager, u: &UserRecord) -> Result<UserRecord> {
    user_record_sign(u, manager_acquire_key_pair(m)?)
}

fn manager_load_public_key_one(m: &mut Manager, path: &str) -> Result {
    let name = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename of path '{path}'"))?;
    if name == "local.public" {
        // It belongs to the private key, which we have already.
        return Ok(());
    }
    let f = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open public key {path}"))?,
    };
    let pem = read_key_file(&f, 0o022)
        .map_err(|e| log_error_errno!(e, "Public key file {path} is not a regular file"))?
        .ok_or_else(|| {
            log_error_synthetic!(
                Errno::EPERM,
                "Public key file {path} is writable by more than the root user, refusing."
            )
        })?;
    let key = openssl_pubkey_from_pem(&pem)
        .map_err(|e| log_error_errno!(e, "Failed to parse public key file {path}."))?;
    m.public_keys.insert(name, key);
    Ok(())
}

fn manager_load_public_keys(m: &mut Manager) -> Result {
    m.public_keys.clear();
    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
    let files = conf_files_list_strv(Some(".public"), None, flags, &KEY_PATHS)
        .map_err(|e| log_error_errno!(e, "Failed to assemble list of public key directories"))?;
    for path in files {
        let _ = manager_load_public_key_one(m, &path);
    }
    Ok(())
}

pub fn manager_startup(m: &mut Manager) -> Result {
    dlopen_libcrypto(LOG_ERR)?;

    manager_listen_notify(m)?;
    manager_connect_bus(m)?;
    manager_bind_varlink(m)?;
    // One is only generated when there is something to sign.
    manager_load_key_pair(m)?;
    manager_load_public_keys(m)?;

    manager_watch_home(m);
    let _ = manager_watch_devices(m);

    let _ = manager_enumerate_records(m);
    let _ = manager_enumerate_images(m);
    manager_enumerate_devices(m);

    // Devices may have been removed while we were not running.
    manager_enqueue_gc(m, None);
    let _ = manager_gc_blob(m);
    Ok(())
}

/// Forgets a home that was only discovered if its image is gone, and unmounts one whose image vanished under it.
fn manager_revalidate_image(m: &mut Manager, h: HomeId) {
    let home = &m[h];
    if home.current_operation.is_some() || !home.pending_operations.is_empty() {
        return;
    }
    let name = &home.user_name;

    match home.state {
        Some(HomeState::Unfixated) => {
            match user_record_test_image_path(&home.record) {
                Err(e) => drop(log_warning_errno!(
                    e,
                    "Can't determine if image of {name} exists, freeing unfixated user"
                )),
                Ok(UserTest::Absent) => {
                    log_info!("Image for {name} disappeared, freeing unfixated user.");
                }
                Ok(_) => return,
            }
            home_free(m, h);
        }
        None => {
            match user_record_test_home_directory(&home.record) {
                Err(e) => {
                    log_warning_errno!(e, "Unable to determine state of home directory, ignoring");
                    return;
                }
                Ok(UserTest::Mounted) => {}
                Ok(_) => return,
            }
            match user_record_test_image_path(&home.record) {
                Err(e) => {
                    log_warning_errno!(e, "Unable to determine state of image path, ignoring");
                    return;
                }
                Ok(UserTest::Absent) => {}
                Ok(_) => return,
            }

            log_notice!(
                "Backing image disappeared while home directory {name} was mounted, unmounting it forcibly."
            );
            if let Err(e) = home_killall(m, h) {
                log_warning_errno!(e, "Failed to kill processes of user {name}, ignoring");
            }
            // Queued, since something else may be going on.
            let o = Rc::new(operation_new(OperationType::DeactivateForce, None));
            if let Err(f) = home_schedule_operation(m, h, Some(o)) {
                log_warning_errno!(
                    f.errno,
                    "Failed to enqueue forced home directory {} deactivation, ignoring",
                    m[h].user_name
                );
            }
        }
        Some(_) => {}
    }
}

fn manager_gc_images(m: &mut Manager) {
    let homes: Vec<HomeId> = match m.gc_focus.take() {
        Some(h) => vec![h],
        None => m.homes.keys().copied().collect(),
    };
    for h in homes {
        if m.homes.contains_key(&h) {
            manager_revalidate_image(m, h);
        }
    }
}

/// Removes the blob directories of homes that are gone.
fn manager_gc_blob(m: &Manager) -> Result {
    let path = home_system_blob_dir();
    let mut d = match open_dir(&path) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open {path}"))?,
    };
    let entries = read_entries(&mut d)
        .map_err(|e| log_error_errno!(e, "Failed to read system blob directory"))?;
    for name in entries.iter().filter_map(|de| de.name()) {
        if m.homes.values().any(|h| h.user_name == name) {
            continue;
        }
        let flags = RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME;
        if let Err(e) = rm_rf_at(d.as_fd(), name, flags) {
            log_warning_errno!(
                e,
                "Failed to delete blob dir for missing user '{name}', ignoring"
            );
        }
    }
    Ok(())
}

pub fn manager_enqueue_rescan(m: &mut Manager) {
    if m.deferred_rescan_event_source.is_some() {
        return;
    }
    m.deferred_rescan_event_source = m.add_deferred(
        "deferred-rescan",
        "rescan",
        PRIORITY_IDLE + 1,
        Rc::new(|m: &mut Manager, _, _| {
            m.daemon
                .event
                .drop_source(&mut m.deferred_rescan_event_source);
            manager_enumerate_devices(m);
            let _ = manager_enumerate_images(m);
            Ok(())
        }),
    );
}

/// Has dead homes removed later: only `focus` is looked at, or without that all of them.
pub fn manager_enqueue_gc(m: &mut Manager, focus: Option<HomeId>) {
    if m.deferred_gc_event_source.is_some() {
        if m.gc_focus != focus {
            m.gc_focus = None;
        }
        return;
    }
    m.gc_focus = focus;
    m.deferred_gc_event_source = m.add_deferred(
        "deferred-gc",
        "GC",
        PRIORITY_IDLE,
        Rc::new(|m: &mut Manager, _, _| {
            m.daemon.event.drop_source(&mut m.deferred_gc_event_source);
            manager_gc_images(m);
            Ok(())
        }),
    );
}

fn manager_shall_rebalance(m: &Manager) -> bool {
    use RebalanceState as R;
    matches!(m.rebalance_state, R::Pending | R::Shrinking | R::Growing)
        || m.homes.values().any(home_shall_rebalance)
}

/// Decides about the new size of each home. Returns false if there is nothing to do. `EBUSY` if something is going on with
/// one of them.
#[expect(
    clippy::cast_precision_loss,
    reason = "upstream calculates with doubles, and the sizes are rounded to 4K anyway"
)]
fn manager_rebalance_calculate(m: &mut Manager) -> Result<bool> {
    let overflow = |what: &str| log_error_synthetic!(Errno::EOVERFLOW, "Rebalance {what} overflow");

    let sfs = xstatfsat(AT_FDCWD, &get_home_root())
        .map_err(|e| log_error_errno!(e, "Failed to statfs() /home"))?;
    let mut free_sum = sfs.f_bsize as u64 * sfs.f_bavail;
    // The directory with the images has a share as well, 1/5 of what a home has by default.
    let mut weight_sum = REBALANCE_WEIGHT_BACKING;
    let mut usage_sum: u64 = 0;

    let mut array = Vec::new();
    for (id, h) in &mut m.homes {
        h.rebalance_pending = false;
        if !home_shall_rebalance(h) {
            continue;
        }
        if home_is_busy(h) {
            return Err(Errno::EBUSY);
        }
        let d = match home_get_disk_status(h) {
            Ok(v) => v,
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to get free space of home '{}', ignoring.",
                    h.user_name
                );
                continue;
            }
        };
        h.rebalance_size = d.size;
        h.rebalance_usage = d.usage;
        h.rebalance_free = d.free;
        h.rebalance_weight = h.record.rebalance_weight();
        h.rebalance_min = minimal_size_by_fs_magic(nix::sys::statfs::FsType(d.fstype));

        free_sum = free_sum
            .checked_add(d.free)
            .ok_or_else(|| overflow("free"))?;
        usage_sum = usage_sum
            .checked_add(d.usage)
            .ok_or_else(|| overflow("usage"))?;
        weight_sum = weight_sum
            .checked_add(h.rebalance_weight)
            .ok_or_else(|| overflow("weight"))?;
        array.push(*id);
    }
    if array.is_empty() {
        log_debug!("No homes to rebalance.");
        return Ok(false);
    }
    log_debug!(
        "Disk space usage by all home directories to rebalance: {} \u{2014} available disk space: {}",
        format_bytes(usage_sum),
        format_bytes(free_sum)
    );

    // A well-defined order, so that the result is always the same. Rounding favors those at the end, so these are the ones
    // with the highest weight.
    array.sort_by(|a, b| {
        let key = |h: &Home| (h.record.rebalance_weight(), h.user_name.clone());
        key(&m[*a]).cmp(&key(&m[*b]))
    });

    let state = m.rebalance_state;
    let mut min_free = u64::MAX;
    let mut relevant = false;
    for id in array {
        let h = &mut m[id];

        // In units of 4K. What is lost by rounding is left for the other homes.
        let d = free_sum as f64 / 4096.0 * h.rebalance_weight as f64 / weight_sum as f64;
        let new_free = if d >= (u64::MAX / 4096) as f64 {
            u64::MAX
        } else {
            d as u64 * 4096
        };
        free_sum = free_sum.saturating_sub(new_free);
        weight_sum = weight_sum.saturating_sub(h.rebalance_weight);
        min_free = min_free.min(new_free);

        h.rebalance_goal = match h.rebalance_usage.checked_add(new_free) {
            None => u64::MAX - 1,
            Some(goal) => goal.max(h.rebalance_min.unwrap_or(0)),
        };

        // Homes that have to go the other way wait for the other phase.
        let (size, goal) = (h.rebalance_size, h.rebalance_goal);
        h.rebalance_pending = !((state == RebalanceState::Shrinking && goal > size)
            || (state == RebalanceState::Growing && goal < size));
        if h.rebalance_pending {
            log_debug!(
                "Rebalancing home directory '{}' {} {} {}.",
                h.user_name,
                format_bytes(size),
                glyph(Glyph::ArrowRight),
                format_bytes(goal)
            );
        }
        if size.abs_diff(goal) as f64 * 100.0 / size as f64 >= 5.0 {
            relevant = true;
        }
    }

    m.rebalance_interval_usec = rebalance_interval(min_free);
    log_debug!(
        "Rebalancing interval set to {}.",
        format_timespan(m.rebalance_interval_usec, USEC_PER_MSEC)
    );

    if !relevant {
        log_debug!("Skipping rebalancing, since all calculated size changes are below ±5%.");
        return Ok(false);
    }
    Ok(true)
}

/// Between 1 and 15 minutes, by the logarithm of what the home with the least space has: about 2.3 minutes for 100M,
/// 4.6 minutes for 1G and 8.1 minutes for 100G.
fn rebalance_interval(min_free: u64) -> Usec {
    let log2 = u64::from(min_free.checked_ilog2().unwrap_or(0));
    (log2.saturating_sub(22) * 15 * USEC_PER_MINUTE / 26)
        .clamp(USEC_PER_MINUTE, 15 * USEC_PER_MINUTE)
}

/// Returns whether any home is being resized now.
fn manager_rebalance_apply(m: &mut Manager) -> bool {
    let mut any = false;
    for h in m.homes.keys().copied().collect::<Vec<_>>() {
        if !std::mem::take(&mut m[h].rebalance_pending) {
            continue;
        }
        let goal = m[h].rebalance_goal;
        match home_resize(m, h, goal, None) {
            Ok(()) => any = true,
            Err(f) => {
                log_warning_errno_field!(
                    f,
                    "Failed to resize home '{}' for rebalancing, ignoring: {}",
                    m[h].user_name,
                    f.message()
                );
            }
        }
    }
    any
}

fn manager_rebalance_reply_messages(m: &mut Manager) {
    for message in std::mem::take(&mut m.rebalance_pending_method_calls) {
        if let Err(e) = message.reply_method_return(&()) {
            log_debug_errno!(e, "Failed to reply to rebalance method call, ignoring");
        }
    }
}

/// First shrinks all homes that shall be, and then has the others take up the space.
#[expect(
    clippy::unreachable,
    reason = "upstream's assert_not_reached(): the timer is gone when this is switched off"
)]
fn manager_rebalance_now(m: &mut Manager) {
    use RebalanceState as R;
    log_debug!("Rebalancing now...");
    loop {
        // Where to go on if a home is busy.
        let busy_state = match m.rebalance_state {
            R::Idle | R::Pending | R::Waiting => {
                m.rebalance_state = R::Shrinking;
                m.rebalance_pending_method_calls =
                    std::mem::take(&mut m.rebalance_queued_method_calls);
                log_debug!("Shrinking phase..");
                R::Pending
            }
            R::Shrinking => {
                m.rebalance_state = R::Growing;
                log_debug!("Growing phase..");
                R::Shrinking
            }
            R::Growing => {
                log_info!("Rebalancing complete.");
                break;
            }
            R::Off => unreachable!("not scheduled"),
        };
        match manager_rebalance_calculate(m) {
            Err(Errno::EBUSY) => {
                log_debug!("Can't enter phase, busy.");
                m.rebalance_state = busy_state;
                return;
            }
            Err(_) => break,
            Ok(false) => {}
            Ok(true) => {
                if manager_rebalance_apply(m) {
                    // The next phase begins when that is done.
                    return;
                }
            }
        }
    }
    m.rebalance_state = R::Idle;
    manager_rebalance_reply_messages(m);
    let _ = manager_schedule_rebalance(m, false);
}

/// Sets the timer to `usec` from now.
fn set_rebalance_timer(m: &mut Manager, usec: Usec) -> Result {
    let event = &mut m.daemon.event;
    if let Some(source) = m.rebalance_event_source {
        event
            .set_time_relative(source, usec)
            .map_err(|e| log_error_errno!(e, "Failed to schedule immediate rebalancing"))?;
        return event
            .set_enabled(source, Enabled::OneShot)
            .map_err(|e| log_error_errno!(e, "Failed to enable rebalancing event source"));
    }
    let source = event
        .add_time_relative(
            libc::CLOCK_MONOTONIC,
            usec,
            USEC_PER_SEC,
            Rc::new(|m: &mut Manager, _, _| {
                manager_rebalance_now(m);
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate rebalance event source"))?;
    m.rebalance_event_source = Some(source);
    event
        .set_priority(source, PRIORITY_IDLE + 10)
        .map_err(|e| log_error_errno!(e, "Failed to set rebalance event source priority"))?;
    event.set_description(source, "rebalance");
    Ok(())
}

/// Returns false if no home needs that.
pub fn manager_schedule_rebalance(m: &mut Manager, immediately: bool) -> Result<bool> {
    use RebalanceState as R;

    let r = if !manager_shall_rebalance(m) {
        log_debug!("Not scheduling rebalancing, not needed.");
        Ok(false)
    } else if immediately {
        // Even if one is going on already.
        set_rebalance_timer(m, 0).map(|()| {
            if !matches!(m.rebalance_state, R::Pending | R::Shrinking | R::Growing) {
                m.rebalance_state = R::Pending;
            }
            log_debug!("Scheduled immediate rebalancing...");
            true
        })
    } else if !matches!(m.rebalance_state, R::Off | R::Idle) {
        return Ok(true);
    } else {
        set_rebalance_timer(m, m.rebalance_interval_usec).map(|()| {
            m.rebalance_state = R::Waiting;
            log_debug!(
                "Scheduled rebalancing in {}...",
                format_timespan(m.rebalance_interval_usec, 0)
            );
            true
        })
    };
    if r != Ok(true) {
        m.daemon.event.drop_source(&mut m.rebalance_event_source);
        m.rebalance_state = R::Off;
        manager_rebalance_reply_messages(m);
    }
    r
}

/// Goes on with a rebalancing that is pending.
pub fn manager_reschedule_rebalance(m: &mut Manager) -> Result<bool> {
    use RebalanceState as R;
    if !matches!(m.rebalance_state, R::Pending | R::Shrinking | R::Growing) {
        return Ok(false);
    }
    manager_schedule_rebalance(m, true)
}

pub fn manager_get_home_by_name(m: &Manager, user_name: &str) -> Option<HomeId> {
    m.home_by_name(user_name).or_else(|| {
        // It may come with a realm, which has to be the right one then.
        let (prefix, _) = user_name.rsplit_once('@')?;
        m.home_by_name(prefix)
            .filter(|h| m[*h].record.matches_user_name(user_name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uids() {
        for uid in [0, 1, 60000, 60001, 60513, 60514, u32::MAX] {
            assert!(uid_is_home(uid_clamp_into_home_range(uid)));
        }
        assert!(uid_is_home(60001) && uid_is_home(60513));
        assert!(!uid_is_home(60000) && !uid_is_home(60514));
    }

    #[test]
    fn rebalance_intervals() {
        const G: u64 = 1024 * 1024 * 1024;
        let minutes = |min_free| rebalance_interval(min_free) as f64 / USEC_PER_MINUTE as f64;
        for (min_free, expected) in [
            (0, 1.0),
            (100 * G / 1024, 2.3),
            (G, 4.6),
            (10 * G, 6.3),
            (100 * G, 8.1),
        ] {
            assert!(
                (minutes(min_free) - expected).abs() < 0.1,
                "{}",
                minutes(min_free)
            );
        }
        assert_eq!(rebalance_interval(u64::MAX), 15 * USEC_PER_MINUTE);
    }
}
