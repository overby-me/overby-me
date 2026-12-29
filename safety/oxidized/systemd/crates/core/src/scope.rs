//! `src/core/scope.c`: units for processes that somebody else has started.

use std::fmt::Write;
use std::rc::Rc;

use sd_basic::cgroup_util::cg_set_access;
use sd_basic::exit_status::{EXIT_CGROUP, EXIT_GROUP, EXIT_USER, ExitClean, is_clean_exit};
use sd_basic::fdset::FdSet;
use sd_basic::parse_util::parse_boolean;
use sd_basic::random_util::random_u64_range;
use sd_basic::serialize::{deserialize_pidref, serialize_bool, serialize_item, serialize_pidref};
use sd_basic::special::{SPECIAL_INIT_SCOPE, SPECIAL_SHUTDOWN_TARGET};
use sd_basic::string_table;
use sd_basic::string_util::strnull;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, usec_add};
use sd_basic::unit_def::{ScopeState, UnitActiveState, UnitDependency, UnitLoadState};
use sd_basic::user_util::{
    UID_INVALID, UserCredsFlags, get_group_creds, get_user_creds_ids, strerror_group, strerror_user,
};
use sd_basic::{Errno, Result, log_error_errno};
use sd_event::SourceId;

use crate::cgroup::{
    cgroup_context_dump, unit_add_to_cgroup_realize_queue, unit_attach_pids_to_cgroup,
    unit_cgroup_delegate, unit_cgroup_freezer_action, unit_realize_cgroup, unit_reset_accounting,
};
use crate::dbus_scope::{
    bus_scope_commit_properties, bus_scope_send_request_stop, bus_scope_set_property,
    bus_scope_track_controller,
};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::manager::Manager;
use crate::unit::{
    KillOperation, OomPolicy, UnitDependencyMask, UnitIdx, UnitKind, UnitVTable,
    unit_acquire_invocation_id, unit_add_to_dbus_queue, unit_add_to_load_queue,
    unit_add_two_dependencies_by_name, unit_arm_timer, unit_export_state_files,
    unit_fork_helper_process, unit_kill_context, unit_load_fragment_and_dropin, unit_log_result,
    unit_new_for_name, unit_notify, unit_patch_contexts, unit_set_default_slice,
    unit_unwatch_all_pids, unit_watch_pidref,
};

string_table! {
    pub enum ScopeResult {
        Success = "success",
        FailureResources = "resources",
        FailureTimeout = "timeout",
        FailureOomKill = "oom-kill",
    }
}

pub struct Scope {
    pub state: ScopeState,
    pub deserialized_state: ScopeState,
    pub result: ScopeResult,

    pub runtime_max_usec: Usec,
    pub runtime_rand_extra_usec: Usec,
    pub timeout_stop_usec: Usec,

    /// The bus name of the client that has to agree to stopping the scope.
    pub controller: Option<String>,
    pub controller_track: Option<crate::dbus::BusTrack>,

    pub was_abandoned: bool,

    pub timer_event_source: Option<SourceId>,

    pub user: Option<String>,
    pub group: Option<String>,

    pub oom_policy: Option<OomPolicy>,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            state: ScopeState::Dead,
            deserialized_state: ScopeState::Dead,
            result: ScopeResult::Success,
            runtime_max_usec: USEC_INFINITY,
            runtime_rand_extra_usec: 0,
            timeout_stop_usec: 0,
            controller: None,
            controller_track: None,
            was_abandoned: false,
            timer_event_source: None,
            user: None,
            group: None,
            oom_policy: None,
        }
    }
}

fn state_translation(state: ScopeState) -> UnitActiveState {
    match state {
        ScopeState::Dead => UnitActiveState::Inactive,
        ScopeState::StartChown => UnitActiveState::Activating,
        ScopeState::Running | ScopeState::Abandoned => UnitActiveState::Active,
        ScopeState::StopSigterm | ScopeState::StopSigkill => UnitActiveState::Deactivating,
        ScopeState::Failed => UnitActiveState::Failed,
    }
}

fn scope_init(m: &mut Manager, u: UnitIdx) {
    let timeout = m.defaults.timeout_stop_usec;
    m[u].scope_mut().timeout_stop_usec = timeout;
    m[u].ignore_on_isolate = true;
}

fn scope_done(m: &mut Manager, u: UnitIdx) {
    m[u].scope_mut().controller_track = None;
    scope_drop_timer(m, u);
}

/// When RuntimeMaxSec= is over, plus a random part of RuntimeRandomizedExtraSec=.
fn scope_running_timeout(m: &Manager, u: UnitIdx) -> Usec {
    let s = m[u].scope();
    let mut delta = 0;
    if s.runtime_rand_extra_usec != 0 {
        delta = random_u64_range(s.runtime_rand_extra_usec);
        log_unit_debug!(
            m,
            u,
            "Adding delta of {} sec to timeout",
            format_timespan(delta, USEC_PER_SEC)
        );
    }
    usec_add(
        usec_add(m[u].active_enter_timestamp.monotonic, s.runtime_max_usec),
        delta,
    )
}

fn scope_arm_timer(m: &mut Manager, u: UnitIdx, relative: bool, usec: Usec) -> Result {
    let source = m[u].scope().timer_event_source;
    let source = unit_arm_timer(
        m,
        source,
        relative,
        usec,
        Rc::new(move |m, _, _| scope_dispatch_timer(m, u)),
    )?;
    m[u].scope_mut().timer_event_source = source;
    Ok(())
}

fn scope_drop_timer(m: &mut Manager, u: UnitIdx) {
    let mut source = m[u].scope_mut().timer_event_source.take();
    m.event.drop_source(&mut source);
}

fn scope_set_state(m: &mut Manager, u: UnitIdx, state: ScopeState) {
    let old_state = m[u].scope().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].scope_mut().state = state;

    if matches!(
        state,
        ScopeState::Dead | ScopeState::Abandoned | ScopeState::Failed
    ) {
        scope_drop_timer(m, u);
    }
    let is_down = |state| matches!(state, ScopeState::Dead | ScopeState::Failed);
    if !is_down(old_state) && is_down(state) {
        unit_unwatch_all_pids(m, u);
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

fn scope_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].default_dependencies {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::Before,
            UnitDependency::Conflicts,
            SPECIAL_SHUTDOWN_TARGET,
            true,
            UnitDependencyMask::DEFAULT,
        )?;
    }
    Ok(())
}

fn scope_verify(m: &Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Loaded,
        "verification of a scope that is not loaded"
    );
    if m[u].pids.is_empty() && !m.is_reloading() && !m[u].has_name(SPECIAL_INIT_SCOPE) {
        log_unit_error!(m, u, "Scope has no PIDs. Refusing.");
        return Err(Errno::ENOENT);
    }
    Ok(())
}

/// The scope for PID 1 itself does not depend on a unit file, and never ends.
fn scope_load_init_scope(m: &mut Manager, u: UnitIdx) {
    let unit = &mut m[u];
    if !unit.has_name(SPECIAL_INIT_SCOPE) {
        return;
    }
    unit.transient = true;
    unit.perpetual = true;
    unit.default_dependencies = false;
    unit.description
        .get_or_insert_with(|| "System and Service Manager".to_owned());
    if unit.documentation.is_empty() {
        unit.documentation.push("man:systemd(1)".to_owned());
    }
}

fn scope_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    unit_patch_contexts(m, u)?;
    unit_set_default_slice(m, u)?;

    let default = if m[u].cgroup().delegate {
        OomPolicy::Continue
    } else {
        m.defaults.oom_policy
    };
    let policy = *m[u].scope_mut().oom_policy.get_or_insert(default);
    m[u].cgroup_mut().memory_oom_group = policy == OomPolicy::Kill;

    scope_add_default_dependencies(m, u)
}

fn scope_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the scope is loaded already"
    );
    // There are no scopes from unit files, but the ones we have come back in a reload.
    if !m[u].transient && !m.is_reloading() {
        return Err(Errno::ENOENT);
    }
    scope_load_init_scope(m, u);
    unit_load_fragment_and_dropin(m, u, false)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    scope_add_extras(m, u)?;
    scope_verify(m, u)
}

fn scope_coldplug_timeout(m: &Manager, u: UnitIdx) -> Usec {
    let s = m[u].scope();
    match s.deserialized_state {
        ScopeState::Running => scope_running_timeout(m, u),
        ScopeState::StopSigterm | ScopeState::StopSigkill => {
            usec_add(m[u].state_change_timestamp.monotonic, s.timeout_stop_usec)
        }
        _ => USEC_INFINITY,
    }
}

fn scope_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].scope();
    debug_assert_eq!(
        s.state,
        ScopeState::Dead,
        "coldplug of a scope that has a state already"
    );
    let state = s.deserialized_state;
    if state == s.state {
        return Ok(());
    }
    let timeout = scope_coldplug_timeout(m, u);
    scope_arm_timer(m, u, false, timeout)?;
    let _ = bus_scope_track_controller(m, u);
    scope_set_state(m, u, state);
    Ok(())
}

fn scope_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let s = m[u].scope();
    let _ = write!(
        f,
        "{prefix}Scope State: {}\n\
         {prefix}Result: {}\n\
         {prefix}RuntimeMaxSec: {}\n\
         {prefix}RuntimeRandomizedExtraSec: {}\n\
         {prefix}OOMPolicy: {}\n",
        s.state,
        s.result,
        format_timespan(s.runtime_max_usec, USEC_PER_SEC),
        format_timespan(s.runtime_rand_extra_usec, USEC_PER_SEC),
        strnull(s.oom_policy.map(OomPolicy::as_str)),
    );
    cgroup_context_dump(m, u, f, prefix);
    m[u].kill().dump(f, prefix);
}

fn scope_enter_dead(m: &mut Manager, u: UnitIdx, f: ScopeResult) {
    let s = m[u].scope_mut();
    if s.result == ScopeResult::Success {
        s.result = f;
    }
    let result = s.result;
    unit_log_result(m, u, result == ScopeResult::Success, result.as_str());
    scope_set_state(
        m,
        u,
        if result == ScopeResult::Success {
            ScopeState::Dead
        } else {
            ScopeState::Failed
        },
    );
}

fn scope_enter_signal(m: &mut Manager, u: UnitIdx, state: ScopeState, f: ScopeResult) {
    let s = m[u].scope_mut();
    if s.result == ScopeResult::Success {
        s.result = f;
    }
    let operation = match state {
        ScopeState::StopSigterm if s.was_abandoned => KillOperation::TerminateAndLog,
        ScopeState::StopSigterm => KillOperation::Terminate,
        _ => KillOperation::Kill,
    };

    let mut try_kill = || {
        // If there is a controller it is asked to end the scope, instead of us sending SIGTERM.
        let asked =
            state == ScopeState::StopSigterm && bus_scope_send_request_stop(m, u) == Ok(true);
        let is_waiting = asked
            || unit_kill_context(m, u, operation)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to kill processes"))?;
        if is_waiting {
            let timeout = m[u].scope().timeout_stop_usec;
            scope_arm_timer(m, u, true, timeout)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))?;
        }
        Ok::<_, Errno>(is_waiting)
    };
    match try_kill() {
        Err(_) => scope_enter_dead(m, u, ScopeResult::FailureResources),
        Ok(true) => scope_set_state(m, u, state),
        Ok(false) if state == ScopeState::StopSigterm => {
            scope_enter_signal(m, u, ScopeState::StopSigkill, ScopeResult::Success);
        }
        Ok(false) => scope_enter_dead(m, u, ScopeResult::Success),
    }
}

/// In a child: gives the cgroup to the user. Names are not resolved in PID 1,
/// since that may need a service.
fn chown_cgroup_and_exit(m: &Manager, u: UnitIdx) -> ! {
    let s = m[u].scope();
    // SAFETY: there is nothing to clean up in the child.
    let exit = |code| unsafe { libc::_exit(code) };

    let (mut uid, mut gid) = (UID_INVALID, UID_INVALID);
    if let Some(user) = s.user.as_deref().filter(|user| !user.is_empty()) {
        match get_user_creds_ids(user, UserCredsFlags::empty()) {
            Ok((_, user_uid, user_gid)) => (uid, gid) = (user_uid, user_gid),
            Err(e) => {
                log_unit_error_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to resolve user '{user}': {}",
                    strerror_user(e)
                );
                exit(EXIT_USER);
            }
        }
    }
    if let Some(group) = s.group.as_deref().filter(|group| !group.is_empty()) {
        match get_group_creds(group, UserCredsFlags::empty()) {
            Ok((_, group_gid)) => gid = group_gid,
            Err(e) => {
                log_unit_error_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to resolve group '{group}': {}",
                    strerror_group(e)
                );
                exit(EXIT_GROUP);
            }
        }
    }
    let path = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|c| c.cgroup_path.as_deref());
    if let Err(e) = path
        .ok_or(Errno::EINVAL)
        .and_then(|path| cg_set_access(path, uid, gid))
    {
        log_unit_error_errno!(m, u, e, "Failed to adjust control group access");
        exit(EXIT_CGROUP);
    }
    exit(libc::EXIT_SUCCESS)
}

fn scope_enter_start_chown(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_runtime.is_none() {
        return Err(Errno::EINVAL);
    }
    let timeout = m.defaults.timeout_start_usec;
    scope_arm_timer(m, u, true, timeout)?;

    let r = unit_fork_helper_process(m, u, "(sd-chown-cgroup)", true).and_then(|pid| match pid {
        None => chown_cgroup_and_exit(m, u),
        Some(pid) => unit_watch_pidref(m, u, &pid, true),
    });
    if let Err(e) = r {
        scope_drop_timer(m, u);
        return Err(e);
    }
    scope_set_state(m, u, ScopeState::StartChown);
    Ok(())
}

fn scope_enter_running(m: &mut Manager, u: UnitIdx) -> Result {
    let _ = bus_scope_track_controller(m, u);
    unit_acquire_invocation_id(m, u)?;
    unit_export_state_files(m, u);

    let pids = std::mem::take(&mut m[u].pids);
    let r = unit_attach_pids_to_cgroup(m, u, &pids, None);
    m[u].pids = pids;
    let r = match r {
        Err(e) => Err(log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to add PIDs to scope's control group"
        )),
        Ok(0) => {
            log_unit_warning!(
                m,
                u,
                "No PIDs left to attach to the scope's control group, refusing."
            );
            Err(Errno::ECHILD)
        }
        Ok(n) => {
            let processes = if n == 1 { "process" } else { "processes" };
            log_unit_debug!(m, u, "{n} {processes} added to scope's control group.");
            Ok(())
        }
    };
    if r.is_err() {
        scope_enter_dead(m, u, ScopeResult::FailureResources);
        return r;
    }

    m[u].scope_mut().result = ScopeResult::Success;
    scope_set_state(m, u, ScopeState::Running);
    let timeout = scope_running_timeout(m, u);
    let _ = scope_arm_timer(m, u, false, timeout);

    // From here on we hear from the cgroup when it gets empty.
    unit_unwatch_all_pids(m, u);
    Ok(())
}

fn scope_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if m[u].has_name(SPECIAL_INIT_SCOPE) {
        return Err(Errno::EPERM);
    }
    match m[u].scope().state {
        ScopeState::Failed => return Err(Errno::EPERM),
        // Not possible right now.
        ScopeState::StopSigterm | ScopeState::StopSigkill => return Err(Errno::EAGAIN),
        ScopeState::StartChown => return Ok(false),
        state => debug_assert_eq!(
            state,
            ScopeState::Dead,
            "start of a scope that has a state already"
        ),
    }
    if !m[u].transient && !m.is_reloading() {
        return Err(Errno::ENOENT);
    }

    let _ = unit_realize_cgroup(m, u);
    let _ = unit_reset_accounting(m, u);

    // Group= alone has no effect, as for services.
    if m[u].scope().user.is_some() && unit_cgroup_delegate(m, u) {
        scope_enter_start_chown(m, u)?;
    } else {
        scope_enter_running(m, u)?;
    }
    Ok(true)
}

#[expect(clippy::panic_in_result_fn, reason = "C asserts the state as well")]
fn scope_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let state = m[u].scope().state;
    if matches!(state, ScopeState::StopSigterm | ScopeState::StopSigkill) {
        return Ok(false);
    }
    // Upstream aborts in StartChown, which a stop job gets to while the helper looks up the user.
    assert!(
        matches!(
            state,
            ScopeState::StartChown | ScopeState::Running | ScopeState::Abandoned
        ),
        "stop of a scope that is {state}"
    );
    scope_enter_signal(m, u, ScopeState::StopSigterm, ScopeResult::Success);
    Ok(true)
}

fn scope_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].scope().state == ScopeState::Failed {
        scope_set_state(m, u, ScopeState::Dead);
    }
    m[u].scope_mut().result = ScopeResult::Success;
}

fn scope_get_timeout(m: &Manager, u: UnitIdx) -> Result<Usec> {
    m[u].scope()
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |source| m.event.time(source))
}

fn scope_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, fds: &mut FdSet) -> Result {
    let s = m[u].scope();
    let _ = serialize_item(f, "state", s.state.as_str());
    let _ = serialize_bool(f, "was-abandoned", s.was_abandoned);
    let _ = serialize_item(f, "controller", s.controller.as_deref());
    for pid in &m[u].pids {
        let _ = serialize_pidref(f, fds, "pids", pid);
    }
    Ok(())
}

fn scope_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match ScopeState::from_string(value) {
            Some(state) => m[u].scope_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "was-abandoned" => match parse_boolean(value) {
            Ok(b) => m[u].scope_mut().was_abandoned = b,
            Err(_) => log_unit_debug!(m, u, "Failed to parse boolean value: {value}"),
        },
        "controller" => m[u].scope_mut().controller = Some(value.to_owned()),
        "pids" => {
            if let Ok(pid) = deserialize_pidref(fds, value)
                && unit_watch_pidref(m, u, &pid, false).is_err()
            {
                log_unit_debug!(m, u, "Failed to watch PID, ignoring: {value}");
            }
        }
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn scope_notify_cgroup_empty_event(m: &mut Manager, u: UnitIdx) {
    log_unit_debug!(m, u, "cgroup is empty");
    if matches!(
        m[u].scope().state,
        ScopeState::Running
            | ScopeState::Abandoned
            | ScopeState::StopSigterm
            | ScopeState::StopSigkill
    ) {
        scope_enter_dead(m, u, ScopeResult::Success);
    }
}

fn scope_notify_cgroup_oom_event(m: &mut Manager, u: UnitIdx, managed_oom: bool) {
    if managed_oom {
        log_unit_debug!(
            m,
            u,
            "Process(es) of control group were killed by systemd-oomd."
        );
    } else {
        log_unit_debug!(
            m,
            u,
            "Process of control group was killed by the OOM killer."
        );
    }
    let s = m[u].scope_mut();
    if s.oom_policy == Some(OomPolicy::Continue) {
        return;
    }
    match s.state {
        ScopeState::StartChown | ScopeState::Running => {
            scope_enter_signal(m, u, ScopeState::StopSigterm, ScopeResult::FailureOomKill);
        }
        ScopeState::StopSigterm => {
            scope_enter_signal(m, u, ScopeState::StopSigkill, ScopeResult::FailureOomKill);
        }
        ScopeState::StopSigkill if s.result == ScopeResult::Success => {
            s.result = ScopeResult::FailureOomKill
        }
        _ => {}
    }
}

fn scope_sigchld_event(m: &mut Manager, u: UnitIdx, _pid: i32, code: i32, status: i32) {
    if m[u].scope().state != ScopeState::StartChown {
        return;
    }
    if is_clean_exit(code, status, ExitClean::Command, None) {
        let _ = scope_enter_running(m, u);
    } else {
        scope_enter_dead(m, u, ScopeResult::FailureResources);
    }
}

fn scope_dispatch_timer(m: &mut Manager, u: UnitIdx) -> Result {
    match m[u].scope().state {
        ScopeState::Running => {
            log_unit_warning!(m, u, "Scope reached runtime time limit. Stopping.");
            scope_enter_signal(m, u, ScopeState::StopSigterm, ScopeResult::FailureTimeout);
        }
        ScopeState::StopSigterm if m[u].kill().send_sigkill => {
            log_unit_warning!(m, u, "Stopping timed out. Killing.");
            scope_enter_signal(m, u, ScopeState::StopSigkill, ScopeResult::FailureTimeout);
        }
        ScopeState::StopSigterm => {
            log_unit_warning!(m, u, "Stopping timed out. Skipping SIGKILL.");
            scope_enter_dead(m, u, ScopeResult::FailureTimeout);
        }
        ScopeState::StopSigkill => {
            log_unit_warning!(m, u, "Still around after SIGKILL. Ignoring.");
            scope_enter_dead(m, u, ScopeResult::FailureTimeout);
        }
        ScopeState::StartChown => {
            log_unit_warning!(m, u, "User lookup timed out. Entering failed state.");
            scope_enter_dead(m, u, ScopeResult::FailureTimeout);
        }
        #[expect(
            clippy::unreachable,
            reason = "the timer is off in these states, C has assert_not_reached() here"
        )]
        state @ (ScopeState::Dead | ScopeState::Abandoned | ScopeState::Failed) => {
            unreachable!("timeout of a scope that is {state}")
        }
    }
    Ok(())
}

/// The controller does not care anymore, from here on the scope is ours alone.
pub fn scope_abandon(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].has_name(SPECIAL_INIT_SCOPE) {
        return Err(Errno::EPERM);
    }
    let s = m[u].scope_mut();
    if !matches!(s.state, ScopeState::Running | ScopeState::Abandoned) {
        return Err(Errno::ESTALE);
    }
    s.was_abandoned = true;
    s.controller = None;
    s.controller_track = None;
    scope_set_state(m, u, ScopeState::Abandoned);
    Ok(())
}

fn scope_enumerate_perpetual(m: &mut Manager) {
    let u = match m.unit(SPECIAL_INIT_SCOPE) {
        Some(u) => u,
        None => match unit_new_for_name(m, SPECIAL_INIT_SCOPE) {
            Ok(u) => u,
            Err(e) => {
                log_error_errno!(
                    e,
                    "Failed to allocate the special {SPECIAL_INIT_SCOPE} unit"
                );
                return;
            }
        },
    };
    m[u].transient = true;
    m[u].perpetual = true;
    m[u].scope_mut().deserialized_state = ScopeState::Running;

    unit_add_to_load_queue(m, u);
    unit_add_to_dbus_queue(m, u);
    // Other cgroups get their settings before there is anybody in them. We
    // are in this one already.
    unit_add_to_cgroup_realize_queue(m, u);
}

pub static SCOPE_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Scope"),
    can_transient: true,
    can_delegate: true,
    can_fail: true,
    once_only: true,
    can_set_managed_oom: true,
    track_orphaned: true,
    init: Some(scope_init),
    done: Some(scope_done),
    coldplug: Some(scope_coldplug),
    dump: Some(scope_dump),
    start: Some(scope_start),
    stop: Some(scope_stop),
    freezer_action: Some(unit_cgroup_freezer_action),
    get_timeout: Some(scope_get_timeout),
    serialize: Some(scope_serialize),
    deserialize_item: Some(scope_deserialize_item),
    sigchld_event: Some(scope_sigchld_event),
    reset_failed: Some(scope_reset_failed),
    notify_cgroup_empty: Some(scope_notify_cgroup_empty_event),
    notify_cgroup_oom: Some(scope_notify_cgroup_oom_event),
    bus_set_property: Some(bus_scope_set_property),
    bus_commit_properties: Some(bus_scope_commit_properties),
    enumerate_perpetual: Some(scope_enumerate_perpetual),
    ..UnitVTable::base(
        &["Unit", "Scope", "Install"],
        || UnitKind::Scope(Box::default()),
        scope_load,
        |m, u| state_translation(m[u].scope().state),
        |m, u| m[u].scope().state.as_str(),
    )
};
