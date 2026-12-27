//! `src/core/path.c`

use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use nix::unistd::{AccessFlags, access};
use sd_basic::async_util::asynchronous_close;
use sd_basic::errno::errno_is_transient;
use sd_basic::escape::{UnescapeFlags, cescape, cunescape};
use sd_basic::fdset::FdSet;
use sd_basic::glob_util::glob_first;
use sd_basic::inotify_util::{
    INOTIFY_EVENT_MAX, inotify_add_watch, inotify_add_watch_and_warn, inotify_events, inotify_init1,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::mkdir::mkdir_p_label;
use sd_basic::path_util::path_equal;
use sd_basic::serialize::{
    deserialize_ratelimit, serialize_item, serialize_item_format, serialize_ratelimit,
};
use sd_basic::special::{SPECIAL_PATHS_TARGET, SPECIAL_SHUTDOWN_TARGET, SPECIAL_SYSINIT_TARGET};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::string_util::yes_no;
use sd_basic::time::{RateLimit, USEC_INFINITY, USEC_PER_SEC, format_timespan};
use sd_basic::unit_def::{JobMode, PathState, UnitActiveState, UnitDependency, UnitLoadState};
use sd_basic::{Errno, Result, log_error, log_error_errno, log_warning_errno, string_table};
use sd_event::{Enabled, Fired, SourceId};

use crate::dbus_path::bus_path_set_property;
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::job::{JobType, job_set_activation_details};
use crate::manager::{Manager, manager_add_job};
use crate::unit::{
    ActivationDetailsKind, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitVTable, activation_details_new, unit_acquire_invocation_id, unit_active_state,
    unit_add_dependency_by_name, unit_add_mounts_for, unit_add_two_dependencies,
    unit_add_two_dependencies_by_name, unit_load_fragment_and_dropin, unit_load_related_unit,
    unit_log_result, unit_notify, unit_stop_pending, unit_test_start_limit,
    unit_test_trigger_loaded,
};

string_table! {
    pub enum PathType {
        Exists = "PathExists",
        ExistsGlob = "PathExistsGlob",
        DirectoryNotEmpty = "DirectoryNotEmpty",
        Changed = "PathChanged",
        Modified = "PathModified",
    }
}

string_table! {
    pub enum PathResult {
        Success = "success",
        FailureResources = "resources",
        FailureStartLimitHit = "start-limit-hit",
        FailureUnitStartLimitHit = "unit-start-limit-hit",
        FailureTriggerLimitHit = "trigger-limit-hit",
    }
}

/// One watched path, also used by services for their PID file.
#[derive(Debug)]
pub struct PathSpec {
    /// Has gone through `path_simplify()`.
    pub path: String,
    pub event_source: Option<SourceId>,
    pub kind: PathType,
    pub inotify_fd: Option<OwnedFd>,
    pub primary_wd: i32,
    pub previous_exists: bool,
}

impl PathSpec {
    pub fn new(kind: PathType, path: String) -> Self {
        Self {
            path,
            event_source: None,
            kind,
            inotify_fd: None,
            primary_wd: -1,
            previous_exists: false,
        }
    }

    /// `path_spec_owns_inotify_fd()`
    pub fn owns_inotify_fd(&self, fd: RawFd) -> bool {
        self.inotify_fd
            .as_ref()
            .is_some_and(|own| own.as_raw_fd() == fd)
    }
}

pub struct Path {
    /// The one configured last comes first, as in upstream's list.
    pub specs: Vec<PathSpec>,

    pub state: PathState,
    pub deserialized_state: PathState,

    pub make_directory: bool,
    pub directory_mode: u32,

    pub result: PathResult,

    pub trigger_limit: RateLimit,

    pub trigger_notify_event_source: Option<SourceId>,
}

impl Default for Path {
    fn default() -> Self {
        Self {
            specs: Vec::new(),
            state: PathState::Dead,
            deserialized_state: PathState::Dead,
            make_directory: false,
            directory_mode: 0o755,
            result: PathResult::Success,
            trigger_limit: RateLimit::OFF,
            trigger_notify_event_source: None,
        }
    }
}

fn state_translation(state: PathState) -> UnitActiveState {
    match state {
        PathState::Dead => UnitActiveState::Inactive,
        PathState::Waiting | PathState::Running => UnitActiveState::Active,
        PathState::Failed => UnitActiveState::Failed,
    }
}

fn inotify_flags(kind: PathType) -> u32 {
    use libc::{
        IN_ATTRIB, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF, IN_MODIFY, IN_MOVE_SELF,
        IN_MOVED_FROM, IN_MOVED_TO,
    };
    let inode = IN_DELETE_SELF | IN_MOVE_SELF | IN_ATTRIB;
    let changed = inode | IN_CLOSE_WRITE | IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO;
    match kind {
        PathType::Exists | PathType::ExistsGlob => inode,
        PathType::Changed => changed,
        PathType::Modified => changed | IN_MODIFY,
        PathType::DirectoryNotEmpty => inode | IN_CREATE | IN_MOVED_TO,
    }
}

/// `path` up to each of its components: `/`, `/a`, `/a/b`.
fn path_ancestry(path: &str) -> Vec<&str> {
    path.match_indices('/')
        .map(|(i, _)| &path[..i.max(1)])
        .chain([path])
        .collect()
}

/// Starts watching. `handler` is called with what the descriptor reports.
pub fn path_spec_watch(
    m: &mut Manager,
    s: &mut PathSpec,
    handler: sd_event::Handler<Manager>,
) -> Result {
    path_spec_unwatch(m, s);
    try_watch(m, s, handler).inspect_err(|_| path_spec_unwatch(m, s))
}

fn try_watch(m: &mut Manager, s: &mut PathSpec, handler: sd_event::Handler<Manager>) -> Result {
    let inotify_fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to allocate inotify fd"))?;
    let fd: &OwnedFd = s.inotify_fd.insert(inotify_fd);
    let fd = fd.as_fd();
    let source = m
        .event
        .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add inotify fd to event loop"))?;
    s.event_source = Some(source);
    m.event.set_description(source, "path");

    // The path itself is watched, and all directories it is in, up to the
    // first one that does not exist (yet).
    let ancestry = path_ancestry(&s.path);
    for (i, path) in ancestry.iter().enumerate() {
        let is_whole = i + 1 == ancestry.len();
        let flags = if is_whole {
            inotify_flags(s.kind)
        } else {
            libc::IN_MOVE_SELF | libc::IN_DELETE_SELF | libc::IN_CREATE | libc::IN_MOVED_TO
        };

        // For a symlink both it and the inode it points to are watched. For
        // everything else that is the same watch twice.
        let mut wd = -1;
        for f in [flags | libc::IN_DONT_FOLLOW, flags] {
            wd = match inotify_add_watch(fd, path, f) {
                Ok(wd) => wd,
                Err(Errno::EACCES | Errno::ENOENT) if i > 0 => return Ok(()),
                Err(e @ (Errno::EACCES | Errno::ENOENT)) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to add watch on any of the components of {}",
                        s.path
                    ));
                }
                // Once more, for the message.
                Err(_) => inotify_add_watch_and_warn(fd, path, f)?,
            };
        }

        // Now that this exists, all that matters about the directory it is in
        // is where that goes. The worst that can happen without this is
        // spurious events.
        if i > 0 {
            let _ = inotify_add_watch(fd, ancestry[i - 1], libc::IN_MOVE_SELF);
        }
        if is_whole {
            s.primary_wd = wd;
        }
    }
    Ok(())
}

pub fn path_spec_unwatch(m: &mut Manager, s: &mut PathSpec) {
    m.event.drop_source(&mut s.event_source);
    if let Some(fd) = s.inotify_fd.take() {
        asynchronous_close(fd);
    }
}

/// Returns true if the watched inode itself changed. Whether the path exists
/// has to be checked in any case.
pub fn path_spec_fd_event(s: &mut PathSpec, revents: u32) -> Result<bool> {
    if revents != libc::EPOLLIN as u32 {
        log_error!("Got invalid poll event on inotify.");
        return Err(Errno::EINVAL);
    }

    let mut buffer = [0; INOTIFY_EVENT_MAX];
    let l = match nix::unistd::read(s.inotify_fd.as_ref().ok_or(Errno::EBADF)?, &mut buffer) {
        Ok(l) => l,
        Err(e) if errno_is_transient(e) => return Ok(false),
        Err(e) => return Err(log_error_errno!(e, "Failed to read inotify event")),
    };

    Ok(matches!(s.kind, PathType::Changed | PathType::Modified)
        && inotify_events(&buffer[..l], LOG_WARNING).any(|e| e.wd == s.primary_wd))
}

/// Returns the path that fulfills the condition.
fn path_spec_check_good(
    s: &mut PathSpec,
    initial: bool,
    from_trigger_notify: bool,
) -> Option<String> {
    let exists = |path: &str| access(path, AccessFlags::F_OK).is_ok();
    let good = match s.kind {
        PathType::Exists => exists(&s.path),
        PathType::ExistsGlob => return glob_first(&s.path).ok().flatten(),
        PathType::DirectoryNotEmpty => !matches!(
            dir_is_empty(&s.path, true),
            Err(Errno::ENOENT | Errno::ENOTDIR) | Ok(true)
        ),
        PathType::Changed | PathType::Modified => {
            let b = exists(&s.path);
            let previous = std::mem::replace(&mut s.previous_exists, b);
            !initial && !from_trigger_notify && b != previous
        }
    };
    good.then(|| s.path.clone())
}

fn path_spec_mkdir(s: &PathSpec, mode: libc::mode_t) {
    if matches!(s.kind, PathType::Exists | PathType::ExistsGlob) {
        return;
    }
    if let Err(e) = mkdir_p_label(&s.path, mode) {
        log_warning_errno!(e, "mkdir({}) failed", s.path);
    }
}

pub fn path_free_specs(m: &mut Manager, u: UnitIdx) {
    for mut s in std::mem::take(&mut m[u].path_mut().specs) {
        path_spec_unwatch(m, &mut s);
    }
}

fn path_done(m: &mut Manager, u: UnitIdx) {
    let mut source = m[u].path_mut().trigger_notify_event_source.take();
    m.event.drop_source(&mut source);
    path_free_specs(m, u);
}

fn path_add_mount_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    for i in 0..m[u].path().specs.len() {
        let path = m[u].path().specs[i].path.clone();
        unit_add_mounts_for(
            m,
            u,
            &path,
            UnitDependencyMask::FILE,
            UnitMountDependencyType::Requires,
        )?;
    }
    Ok(())
}

fn path_verify(m: &Manager, u: UnitIdx) -> Result {
    if m[u].path().specs.is_empty() {
        log_unit_error!(m, u, "Path unit lacks path setting. Refusing.");
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

fn path_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies {
        return Ok(());
    }

    let mask = UnitDependencyMask::DEFAULT;
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::Before,
        SPECIAL_PATHS_TARGET,
        true,
        mask,
    )?;
    if m.is_system() {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Requires,
            SPECIAL_SYSINIT_TARGET,
            true,
            mask,
        )?;
    }
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_SHUTDOWN_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn path_add_trigger_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].trigger().is_some() {
        return Ok(());
    }
    let service = unit_load_related_unit(m, u, ".service")?;
    unit_add_two_dependencies(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Triggers,
        service,
        true,
        UnitDependencyMask::IMPLICIT,
    )?;
    Ok(())
}

fn path_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    // Without a limit we could end up in a busy loop, e.g. if a condition of
    // the service is not met.
    let limit = &mut m[u].path_mut().trigger_limit;
    if limit.interval == USEC_INFINITY {
        limit.interval = 2 * USEC_PER_SEC;
    }
    if limit.burst == u32::MAX {
        limit.burst = 200;
    }

    path_add_trigger_dependencies(m, u)?;
    path_add_mount_dependencies(m, u)?;
    path_add_default_dependencies(m, u)
}

fn path_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the path is loaded already"
    );

    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    path_add_extras(m, u)?;
    path_verify(m, u)
}

fn path_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let p = m[u].path();
    let _ = write!(
        f,
        "{prefix}Path State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Unit: {}\n\
         {prefix}MakeDirectory: {}\n\
         {prefix}DirectoryMode: {:04o}\n\
         {prefix}TriggerLimitIntervalSec: {}\n\
         {prefix}TriggerLimitBurst: {}\n",
        p.state,
        p.result,
        m[u].trigger()
            .map_or("n/a", |trigger| m[trigger].id.as_str()),
        yes_no(p.make_directory),
        p.directory_mode,
        format_timespan(p.trigger_limit.interval, USEC_PER_SEC),
        p.trigger_limit.burst,
    );
    for s in &p.specs {
        let _ = writeln!(f, "{prefix}{}: {}", s.kind, s.path);
    }
}

fn path_unwatch(m: &mut Manager, u: UnitIdx) {
    let mut specs = std::mem::take(&mut m[u].path_mut().specs);
    for s in &mut specs {
        path_spec_unwatch(m, s);
    }
    m[u].path_mut().specs = specs;
}

fn path_watch(m: &mut Manager, u: UnitIdx) -> Result {
    let handler: sd_event::Handler<Manager> = Rc::new(move |m: &mut Manager, _, fired| {
        if let Fired::Io { fd, revents } = fired {
            path_dispatch_io(m, u, fd, revents);
        }
        Ok(())
    });
    let mut specs = std::mem::take(&mut m[u].path_mut().specs);
    let r = specs
        .iter_mut()
        .try_for_each(|s| path_spec_watch(m, s, handler.clone()));
    m[u].path_mut().specs = specs;
    r
}

fn path_set_state(m: &mut Manager, u: UnitIdx, state: PathState) {
    let old_state = m[u].path().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].path_mut().state = state;

    if !matches!(state, PathState::Waiting | PathState::Running) {
        path_unwatch(m, u);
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

fn path_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let p = m[u].path();
    debug_assert_eq!(
        p.state,
        PathState::Dead,
        "coldplug of a path that has a state already"
    );
    match p.deserialized_state {
        state if state == p.state => {}
        PathState::Waiting | PathState::Running => path_enter_waiting(m, u, true, false),
        state => path_set_state(m, u, state),
    }
    Ok(())
}

fn path_enter_dead(m: &mut Manager, u: UnitIdx, f: PathResult) {
    let p = m[u].path_mut();
    if p.result == PathResult::Success
        || matches!(
            f,
            PathResult::FailureStartLimitHit | PathResult::FailureUnitStartLimitHit
        )
    {
        p.result = f;
    }
    let result = p.result;
    let success = result == PathResult::Success;
    unit_log_result(m, u, success, result.as_str());
    path_set_state(
        m,
        u,
        if success {
            PathState::Dead
        } else {
            PathState::Failed
        },
    );
}

fn path_enter_running(m: &mut Manager, u: UnitIdx, trigger_path: String) {
    if unit_stop_pending(m, u) {
        return;
    }

    if !m[u].path_mut().trigger_limit.below() {
        log_unit_warning!(m, u, "Trigger limit hit, refusing further activation.");
        return path_enter_dead(m, u, PathResult::FailureTriggerLimitHit);
    }

    let Some(trigger) = m[u].trigger() else {
        log_unit_error!(m, u, "Unit to trigger vanished.");
        return path_enter_dead(m, u, PathResult::FailureResources);
    };

    let mut details = activation_details_new(m, u);
    if let Some(details) = &mut details {
        details.kind = ActivationDetailsKind::Path {
            trigger_path_filename: Some(trigger_path),
        };
    }

    match manager_add_job(m, JobType::Start, trigger, JobMode::Replace) {
        Ok(job) => job_set_activation_details(m, job, details.as_ref()),
        Err(e) => {
            log_unit_warning!(
                m,
                u,
                "Failed to queue unit startup job: {}",
                e.bus_error_message()
            );
            return path_enter_dead(m, u, PathResult::FailureResources);
        }
    }

    path_set_state(m, u, PathState::Running);
    path_unwatch(m, u);
}

fn path_check_good(
    m: &mut Manager,
    u: UnitIdx,
    initial: bool,
    from_trigger_notify: bool,
) -> Option<String> {
    m[u].path_mut()
        .specs
        .iter_mut()
        .find_map(|s| path_spec_check_good(s, initial, from_trigger_notify))
}

fn path_enter_waiting(m: &mut Manager, u: UnitIdx, initial: bool, from_trigger_notify: bool) {
    if let Some(source) = m[u].path().trigger_notify_event_source {
        let _ = m.event.set_enabled(source, Enabled::Off);
    }

    if let Some(trigger) = m[u].trigger()
        && !unit_active_state(m, trigger).is_inactive_or_deactivating()
    {
        path_set_state(m, u, PathState::Running);
        path_unwatch(m, u);
        return;
    }

    if let Some(trigger_path) = path_check_good(m, u, initial, from_trigger_notify) {
        log_unit_debug!(m, u, "Got triggered by '{trigger_path}'.");
        return path_enter_running(m, u, trigger_path);
    }

    if let Err(e) = path_watch(m, u) {
        log_unit_warning_errno!(m, u, e, "Failed to enter waiting state");
        return path_enter_dead(m, u, PathResult::FailureResources);
    }

    // The file may have appeared before the watches were in place.
    if let Some(trigger_path) = path_check_good(m, u, false, from_trigger_notify) {
        log_unit_debug!(m, u, "Got triggered by '{trigger_path}'.");
        return path_enter_running(m, u, trigger_path);
    }

    path_set_state(m, u, PathState::Waiting);
}

fn path_mkdir(m: &Manager, u: UnitIdx) {
    let p = m[u].path();
    if p.make_directory {
        for s in &p.specs {
            path_spec_mkdir(s, p.directory_mode);
        }
    }
}

fn path_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].path().state, PathState::Dead | PathState::Failed),
        "start of a path that is {}",
        m[u].path().state
    );

    unit_acquire_invocation_id(m, u)?;
    path_mkdir(m, u);
    m[u].path_mut().result = PathResult::Success;
    path_enter_waiting(m, u, true, false);
    Ok(true)
}

fn path_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].path().state, PathState::Waiting | PathState::Running),
        "stop of a path that is {}",
        m[u].path().state
    );
    path_enter_dead(m, u, PathResult::Success);
    Ok(true)
}

fn path_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, _fds: &mut FdSet) -> Result {
    let p = m[u].path();
    let _ = serialize_item(f, "state", p.state.as_str());
    let _ = serialize_item(f, "result", p.result.as_str());
    for s in &p.specs {
        let _ = serialize_item_format(
            f,
            "path-spec",
            format_args!(
                "{} {} {}",
                s.kind,
                i32::from(s.previous_exists),
                cescape(&s.path)
            ),
        );
    }
    let _ = serialize_ratelimit(f, "trigger-ratelimit", &p.trigger_limit);
    Ok(())
}

/// Type, whether the path existed, and the path, still escaped.
fn parse_path_spec(value: &str) -> Option<(&str, bool, &str)> {
    let (kind, rest) = value.trim_start().split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let previous_exists: i32 = rest[..end].parse().ok()?;
    Some((kind, previous_exists != 0, rest[end..].trim_start()))
}

fn path_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    _fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match PathState::from_string(value) {
            Some(state) => m[u].path_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "result" => match PathResult::from_string(value) {
            None => log_unit_debug!(m, u, "Failed to parse result value: {value}"),
            Some(PathResult::Success) => {}
            Some(f) => m[u].path_mut().result = f,
        },
        "path-spec" => {
            let Some((kind_str, previous_exists, escaped)) = parse_path_spec(value) else {
                log_unit_debug!(m, u, "Failed to parse path-spec value: {value}");
                return Ok(());
            };
            let Some(kind) = PathType::from_string(kind_str) else {
                log_unit_warning!(m, u, "Unknown path type \"{kind_str}\", ignoring.");
                return Ok(());
            };
            let path = match cunescape(escaped, UnescapeFlags::empty()) {
                Ok(path) => path,
                Err(e) => {
                    log_unit_warning_errno!(m, u, e, "Failed to unescape serialize path");
                    return Ok(());
                }
            };
            let specs = &mut m[u].path_mut().specs;
            if let Some(s) = specs
                .iter_mut()
                .find(|s| s.kind == kind && path_equal(&s.path, &path))
            {
                s.previous_exists = previous_exists;
            }
        }
        "trigger-ratelimit" => {
            deserialize_ratelimit(&mut m[u].path_mut().trigger_limit, key, value)
        }
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn path_dispatch_io(m: &mut Manager, u: UnitIdx, fd: RawFd, revents: u32) {
    let p = m[u].path_mut();
    if !matches!(p.state, PathState::Waiting | PathState::Running) {
        return;
    }

    let Some(s) = p.specs.iter_mut().find(|s| s.owns_inotify_fd(fd)) else {
        log_error!("Got event on unknown fd.");
        return path_enter_dead(m, u, PathResult::FailureResources);
    };
    match path_spec_fd_event(s, revents) {
        Err(_) => path_enter_dead(m, u, PathResult::FailureResources),
        Ok(true) => {
            let path = s.path.clone();
            path_enter_running(m, u, path);
        }
        Ok(false) => path_enter_waiting(m, u, false, false),
    }
}

fn path_trigger_notify_on_defer(m: &mut Manager, u: UnitIdx) {
    match m[u].trigger() {
        Some(trigger) => path_trigger_notify_impl(m, u, trigger, true),
        None => {
            log_unit_error!(m, u, "Unit to trigger vanished.");
            path_enter_dead(m, u, PathResult::FailureResources);
        }
    }
}

/// The unit we trigger changed its state, or gained or lost a job.
fn path_trigger_notify_impl(m: &mut Manager, u: UnitIdx, other: UnitIdx, on_defer: bool) {
    debug_assert!(
        m[other].load_state.is_complete(),
        "notified by a unit that is not loaded"
    );

    let state = m[u].path().state;
    if !matches!(state, PathState::Waiting | PathState::Running) {
        return;
    }
    if m[other].start_limit_hit {
        return path_enter_dead(m, u, PathResult::FailureUnitStartLimitHit);
    }
    if m[other].job.is_some() {
        return;
    }

    match (
        state,
        unit_active_state(m, other).is_inactive_or_deactivating(),
    ) {
        (PathState::Running, true) if !on_defer => {
            log_unit_debug!(m, u, "Got notified about unit deactivation.")
        }
        (PathState::Waiting, false) if !on_defer => {
            log_unit_debug!(m, u, "Got notified about unit activation.")
        }
        (PathState::Running, true) | (PathState::Waiting, false) => {}
        _ => return,
    }

    if on_defer {
        return path_enter_waiting(m, u, false, true);
    }

    // We may be called from within job_install(), and entering the waiting state
    // can install another job, so that has to wait.
    // https://github.com/systemd/systemd/issues/24577#issuecomment-1522628906
    if let Some(source) = m[u].path().trigger_notify_event_source {
        if let Err(e) = m.event.set_enabled(source, Enabled::OneShot) {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to enable event source for triggering notify"
            );
            path_enter_dead(m, u, PathResult::FailureResources);
        }
        return;
    }
    match m.event.add_defer(Rc::new(move |m: &mut Manager, _, _| {
        path_trigger_notify_on_defer(m, u);
        Ok(())
    })) {
        Ok(source) => {
            m.event.set_description(source, "path-trigger-notify");
            m[u].path_mut().trigger_notify_event_source = Some(source);
        }
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to allocate event source for triggering notify"
            );
            path_enter_dead(m, u, PathResult::FailureResources);
        }
    }
}

fn path_trigger_notify(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    path_trigger_notify_impl(m, u, other, false);
}

fn path_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].path().state == PathState::Failed {
        path_set_state(m, u, PathState::Dead);
    }
    m[u].path_mut().result = PathResult::Success;
}

fn path_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    unit_test_trigger_loaded(m, u)?;
    unit_test_start_limit(m, u)
        .inspect_err(|_| path_enter_dead(m, u, PathResult::FailureStartLimitHit))?;
    Ok(true)
}

pub fn activation_details_path_serialize(trigger_path_filename: &Option<String>, f: &mut String) {
    let _ = serialize_item(
        f,
        "activation-details-path-filename",
        trigger_path_filename.as_deref(),
    );
}

pub fn activation_details_path_deserialize(
    key: &str,
    value: &str,
    trigger_path_filename: &mut Option<String>,
) -> Result {
    if key != "activation-details-path-filename" {
        return Err(Errno::EINVAL);
    }
    *trigger_path_filename = Some(value.to_owned());
    Ok(())
}

/// As `NAME=value`.
pub fn activation_details_path_append_env(trigger_path_filename: &Option<String>) -> Vec<String> {
    let path = trigger_path_filename.iter().filter(|p| !p.is_empty());
    path.map(|p| format!("TRIGGER_PATH={p}")).collect()
}

pub fn activation_details_path_append_pair(
    trigger_path_filename: &Option<String>,
) -> Vec<(String, String)> {
    let path = trigger_path_filename.iter().filter(|p| !p.is_empty());
    path.map(|p| ("trigger_path".to_owned(), p.clone()))
        .collect()
}

pub static PATH_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Path"),
    can_transient: true,
    can_fail: true,
    can_trigger: true,
    done: Some(path_done),
    coldplug: Some(path_coldplug),
    dump: Some(path_dump),
    start: Some(path_start),
    stop: Some(path_stop),
    serialize: Some(path_serialize),
    deserialize_item: Some(path_deserialize_item),
    trigger_notify: Some(path_trigger_notify),
    reset_failed: Some(path_reset_failed),
    bus_set_property: Some(bus_path_set_property),
    test_startable: Some(path_test_startable),
    ..UnitVTable::base(
        &["Unit", "Path", "Install"],
        || UnitKind::Path(Box::default()),
        path_load,
        |m, u| state_translation(m[u].path().state),
        |m, u| m[u].path().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestry_starts_at_the_root() {
        assert_eq!(
            path_ancestry("/run/a/b"),
            ["/", "/run", "/run/a", "/run/a/b"]
        );
        assert_eq!(path_ancestry("/"), ["/", "/"]);
    }

    #[test]
    fn serialized_path_specs() {
        assert_eq!(
            parse_path_spec("PathChanged 1 /a\\x20b"),
            Some(("PathChanged", true, "/a\\x20b"))
        );
        assert_eq!(
            parse_path_spec("PathExists 0 /tmp/x y"),
            Some(("PathExists", false, "/tmp/x y"))
        );
        assert_eq!(parse_path_spec("PathExists"), None);
        assert_eq!(parse_path_spec("PathExists yes /a"), None);
    }

    #[test]
    fn existence_only_triggers_when_it_changes() {
        let mut s = PathSpec::new(PathType::Changed, "/dev/null".to_owned());
        assert_eq!(path_spec_check_good(&mut s, true, false), None);
        assert_eq!(path_spec_check_good(&mut s, false, false), None);
        s.previous_exists = false;
        assert_eq!(
            path_spec_check_good(&mut s, false, false).as_deref(),
            Some("/dev/null")
        );

        let mut s = PathSpec::new(PathType::ExistsGlob, "/dev/nul?".to_owned());
        assert_eq!(
            path_spec_check_good(&mut s, true, false).as_deref(),
            Some("/dev/null")
        );
    }
}
