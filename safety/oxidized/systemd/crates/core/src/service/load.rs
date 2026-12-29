//! Loading and dumping.

use std::fmt::Write;
use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::OFlag;
use sd_basic::errno::errno_to_string;
use sd_basic::fd_util::{accmode_to_string, fd_get_path};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::open_file::open_file_to_string;
use sd_basic::signal_util::signal_to_string;
use sd_basic::special::{
    SPECIAL_BASIC_TARGET, SPECIAL_DBUS_SOCKET, SPECIAL_SHUTDOWN_TARGET, SPECIAL_SYSINIT_TARGET,
};
use sd_basic::stat_util::inode_type_to_string;
use sd_basic::string_util::{strna, yes_no};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::unit_def::{NotifyAccess, UnitDependency, UnitLoadState};
use sd_basic::{Errno, Result, log_debug_errno};

use super::*;
use crate::cgroup::cgroup_context_dump;
use crate::emergency_action::EmergencyAction;
use crate::exec_credential::exec_context_has_credentials;
use crate::execute::{
    ExecInput, ExecOutput, exec_command_dump_list, exec_context_dump,
    exec_context_has_vpicked_extensions, exec_needs_pid_namespace,
};
use crate::manager::Manager;
use crate::unit::{
    OomPolicy, UnitDependencyMask, UnitIdx, unit_add_dependency_by_name,
    unit_add_exec_dependencies, unit_add_two_dependencies_by_name, unit_load_fragment_and_dropin,
    unit_patch_contexts, unit_set_default_slice, unit_watch_bus_name,
};

fn service_verify(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Loaded,
        "verification of a service that is not loaded"
    );

    let s = m[u].service();
    let has_success_action = m[u].success_action != EmergencyAction::None;
    let has_start = s.has_command(ServiceExecCommand::Start);
    let is_oneshot = s.kind == Some(ServiceType::Oneshot);

    // SuccessAction= is executed if there are no commands at all, but for FailureAction= something has
    // to be able to fail.
    let refusal = if !has_start && !s.has_command(ServiceExecCommand::Stop) && !has_success_action {
        "Service has no ExecStart=, ExecStop=, or SuccessAction=. Refusing."
    } else if !is_oneshot && !has_start {
        "Service has no ExecStart= setting, which is only allowed for Type=oneshot services. Refusing."
    } else if !s.remain_after_exit && !has_start && !has_success_action {
        "Service has no ExecStart= and no SuccessAction= settings and does not have RemainAfterExit=yes set. Refusing."
    } else if !is_oneshot && s.exec_command[ServiceExecCommand::Start as usize].len() > 1 {
        "Service has more than one ExecStart= setting, which is only allowed for Type=oneshot services. Refusing."
    } else if is_oneshot
        && matches!(
            s.restart,
            ServiceRestart::Always | ServiceRestart::OnSuccess
        )
    {
        "Service has Restart= set to either always or on-success, which isn't allowed for Type=oneshot services. Refusing."
    } else if is_oneshot && s.exit_type == ServiceExitType::Cgroup {
        "Service has ExitType=cgroup set, which isn't allowed for Type=oneshot services. Refusing."
    } else if s.kind == Some(ServiceType::Dbus) && s.bus_name.is_none() {
        "Service is of type D-Bus but no D-Bus service name has been specified. Refusing."
    } else if s.kind == Some(ServiceType::Forking) && exec_needs_pid_namespace(m[u].exec(), None) {
        "Service of Type=forking does not support PrivatePIDs=yes. Refusing."
    } else {
        ""
    };
    if !refusal.is_empty() {
        log_unit_error!(m, u, "{refusal}");
        return Err(Errno::ENOEXEC);
    }

    if s.usb_function_descriptors.is_some() && s.usb_function_strings.is_none() {
        log_unit_warning!(
            m,
            u,
            "Service has USBFunctionDescriptors= setting, but no USBFunctionStrings=. Ignoring."
        );
    }
    if s.usb_function_descriptors.is_none() && s.usb_function_strings.is_some() {
        log_unit_warning!(
            m,
            u,
            "Service has USBFunctionStrings= setting, but no USBFunctionDescriptors=. Ignoring."
        );
    }
    if s.runtime_max_usec != USEC_INFINITY && is_oneshot {
        log_unit_warning!(
            m,
            u,
            "RuntimeMaxSec= has no effect in combination with Type=oneshot. Ignoring."
        );
    }
    if s.runtime_max_usec == USEC_INFINITY && s.runtime_rand_extra_usec != 0 {
        log_unit_warning!(
            m,
            u,
            "Service has RuntimeRandomizedExtraSec= setting, but no RuntimeMaxSec=. Ignoring."
        );
    }
    if s.kind == Some(ServiceType::Simple)
        && s.has_command(ServiceExecCommand::StartPost)
        && exec_context_has_credentials(m[u].exec())
    {
        log_unit_warning!(
            m,
            u,
            "Service uses a combination of Type=simple, ExecStartPost=, and credentials. This could lead to race conditions. Continuing."
        );
    }
    if s.restart_max_delay_usec == USEC_INFINITY && s.restart_steps > 0 {
        log_unit_warning!(
            m,
            u,
            "Service has RestartSteps= but no RestartMaxDelaySec= setting. Ignoring."
        );
    }
    if s.restart_max_delay_usec != USEC_INFINITY && s.restart_steps == 0 {
        log_unit_warning!(
            m,
            u,
            "Service has RestartMaxDelaySec= but no RestartSteps= setting. Ignoring."
        );
    }
    if s.restart_max_delay_usec < s.restart_usec {
        log_unit_warning!(
            m,
            u,
            "RestartMaxDelaySec= has a value smaller than RestartSec=, resetting RestartSec= to RestartMaxDelaySec=."
        );
        let s = m[u].service_mut();
        s.restart_usec = s.restart_max_delay_usec;
    }
    if m[u].service().restart_randomized_delay_usec == USEC_INFINITY {
        log_unit_warning!(
            m,
            u,
            "RestartRandomizedDelaySec= cannot be infinity, ignoring."
        );
        m[u].service_mut().restart_randomized_delay_usec = 0;
    }

    let s = m[u].service();
    if s.refresh_on_reload_set && s.refresh_on_reload_flags != ServiceRefreshOnReload::all() {
        if s.refresh_on_reload_flags
            .contains(ServiceRefreshOnReload::EXTENSIONS)
        {
            service_can_reload_extensions(m, u, true);
        }
        if s.refresh_on_reload_flags
            .contains(ServiceRefreshOnReload::CREDENTIALS)
            && !exec_context_has_credentials(m[u].exec())
        {
            log_unit_warning!(
                m,
                u,
                "Service has RefreshOnReload=credentials, but no credentials are in use. The credentials tree will be masked which blocks further refreshing. Continuing."
            );
        }
    }
    Ok(())
}

fn service_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    use UnitDependency::{After, Before, Conflicts, Requires};
    const MASK: UnitDependencyMask = UnitDependencyMask::DEFAULT;

    if !m[u].default_dependencies {
        return Ok(());
    }

    // Fail if we cannot have what is needed for everything else. There is no sysinit.target for users.
    if m.is_system() {
        unit_add_two_dependencies_by_name(
            m,
            u,
            After,
            Requires,
            SPECIAL_SYSINIT_TARGET,
            true,
            MASK,
        )?;
    } else {
        unit_add_dependency_by_name(m, u, Requires, SPECIAL_BASIC_TARGET, true, MASK)?;
    }

    // Wait for the rest of the base system, but only if it is being started anyway.
    unit_add_dependency_by_name(m, u, After, SPECIAL_BASIC_TARGET, true, MASK)?;

    unit_add_two_dependencies_by_name(m, u, Before, Conflicts, SPECIAL_SHUTDOWN_TARGET, true, MASK)
        .map(drop)
}

fn service_fix_stdio(m: &mut Manager, u: UnitIdx) {
    let (default_output, default_error) = (m.defaults.std_output, m.defaults.std_error);
    let c = m[u].exec_mut();

    // `Null` and `Inherit` can be the default, or what the user has asked for. We do not know which, and
    // take it for the default.
    if c.std_input == ExecInput::Null && !c.stdin_data.is_empty() {
        c.std_input = ExecInput::Data;
    }
    if c.std_input.is_inheritable() {
        return;
    }
    if c.std_error == ExecOutput::Inherit && c.std_output == ExecOutput::Inherit {
        c.std_error = default_error;
    }
    if c.std_output == ExecOutput::Inherit {
        c.std_output = default_output;
    }
}

fn service_setup_bus_name(m: &mut Manager, u: UnitIdx) -> Result {
    // If it is missing, service_verify() refuses the unit.
    let Some(bus_name) = m[u].service().bus_name.clone() else {
        return Ok(());
    };

    if m[u].service().kind == Some(ServiceType::Dbus) {
        for d in [UnitDependency::Requires, UnitDependency::After] {
            unit_add_dependency_by_name(
                m,
                u,
                d,
                SPECIAL_DBUS_SOCKET,
                true,
                UnitDependencyMask::FILE,
            )
            .map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to add dependency on {SPECIAL_DBUS_SOCKET}")
            })?;
        }
    }

    unit_watch_bus_name(m, u, &bus_name).map_err(|e| {
        if e == Errno::EEXIST {
            log_unit_error_errno_field!(
                m,
                u,
                Errno::EEXIST,
                "Two services allocated for the same bus name {bus_name}, refusing operation."
            );
            e
        } else {
            log_unit_error_errno!(m, u, e, "Cannot watch bus name {bus_name}")
        }
    })
}

fn service_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].service();
    if s.kind.is_none() {
        let kind = if s.bus_name.is_some() {
            ServiceType::Dbus
        } else if exec_context_has_credentials(m[u].exec()) {
            ServiceType::Exec
        } else if s.has_command(ServiceExecCommand::Start) {
            ServiceType::Simple
        } else {
            ServiceType::Oneshot
        };
        m[u].service_mut().kind = Some(kind);
    }

    let s = m[u].service_mut();
    if s.kind == Some(ServiceType::Oneshot) && !s.start_timeout_defined {
        s.timeout_start_usec = USEC_INFINITY;
    }

    service_fix_stdio(m, u);
    unit_patch_contexts(m, u)?;
    unit_add_exec_dependencies(m, u)?;
    unit_set_default_slice(m, u)?;

    // Sessions are handed out through the store, in addition to what the service puts there.
    let s = m[u].service_mut();
    s.n_fd_store_max = s.n_fd_store_max.saturating_add(s.luo_sessions.len() as u32);

    if s.notify_access == NotifyAccess::None
        && (matches!(
            s.kind,
            Some(ServiceType::Notify | ServiceType::NotifyReload)
        ) || s.watchdog_usec > 0
            || s.n_fd_store_max > 0)
    {
        s.notify_access = NotifyAccess::Main;
    }

    if !m[u].service().refresh_on_reload_set {
        m[u].service_mut().refresh_on_reload_flags = if service_can_reload_extensions(m, u, false) {
            SERVICE_REFRESH_ON_RELOAD_DEFAULT
        } else {
            ServiceRefreshOnReload::empty()
        };
    }

    // With delegation the payload is assumed to know better what to do.
    let oom_policy = match m[u].service().oom_policy {
        Some(policy) => policy,
        None if m[u].cgroup().delegate => OomPolicy::Continue,
        None => m.defaults.oom_policy,
    };
    m[u].service_mut().oom_policy = Some(oom_policy);
    m[u].cgroup_mut().memory_oom_group = oom_policy == OomPolicy::Kill;

    service_add_default_dependencies(m, u)?;
    service_setup_bus_name(m, u)
}

pub(super) fn service_load(m: &mut Manager, u: UnitIdx) -> Result {
    unit_load_fragment_and_dropin(m, u, true)?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }

    // If there was no unit file before, everything handed to us was accepted.
    service_truncate_fd_store(m, u);

    service_add_extras(m, u)?;
    service_verify(m, u)
}

pub(super) fn service_can_reload_extensions(m: &Manager, u: UnitIdx, warn: bool) -> bool {
    let reason = if exec_context_has_vpicked_extensions(m[u].exec()) != Ok(true) {
        "but has no extensions using vpick"
    } else if !m[u].service().has_command(ServiceExecCommand::Start) {
        "but has no main process (ExecStart=)"
    } else if !m.is_system() {
        "which is not supported in user mode"
    } else {
        return true;
    };
    if warn {
        log_unit_warning!(
            m,
            u,
            "Service uses RefreshOnReload=extensions, {reason}. Ignoring."
        );
    }
    false
}

fn service_dump_fd(
    fd: BorrowedFd<'_>,
    fdname: &str,
    header: &str,
    f: &mut String,
    prefix: &str,
) -> Result {
    let st =
        nix::sys::stat::fstat(fd).map_err(|e| log_debug_errno!(e, "Failed to stat service fd"))?;
    let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFL)
        .map_err(|e| log_debug_errno!(e, "Failed to get service fd flags"))?;
    let path = fd_get_path(fd).ok();
    let devnum = |d| format!("{}:{}", libc::major(d), libc::minor(d));
    let _ = writeln!(
        f,
        "{prefix}{header} '{fdname}' (type={}; dev={}; inode={}; rdev={}; path={}; access={})",
        strna(inode_type_to_string(st.st_mode)),
        devnum(st.st_dev),
        st.st_ino,
        devnum(st.st_rdev),
        strna(path.as_deref()),
        strna(accmode_to_string(OFlag::from_bits_retain(flags))),
    );
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors service_dump(), a line per property"
)]
pub(super) fn service_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let m = &*m;
    let s = m[u].service();
    let span = |t: Usec| format_timespan(t, USEC_PER_SEC);
    // What printf() makes of NULL.
    let null = "(null)";

    let _ = write!(
        f,
        "{prefix}Service State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Reload Result: {}\n\
         {prefix}Clean Result: {}\n\
         {prefix}LiveMount Result: {}\n\
         {prefix}PermissionsStartOnly: {}\n\
         {prefix}RootDirectoryStartOnly: {}\n\
         {prefix}RemainAfterExit: {}\n\
         {prefix}GuessMainPID: {}\n\
         {prefix}Type: {}\n\
         {prefix}Restart: {}\n\
         {prefix}NotifyAccess: {}\n\
         {prefix}NotifyState: {}\n\
         {prefix}OOMPolicy: {}\n\
         {prefix}ReloadSignal: {}\n",
        s.state,
        s.result,
        s.reload_result,
        // Upstream has these two the wrong way around.
        s.live_mount_result,
        s.clean_result,
        yes_no(s.permissions_start_only),
        yes_no(s.root_directory_start_only),
        yes_no(s.remain_after_exit),
        yes_no(s.guess_main_pid),
        s.kind.map_or(null, ServiceType::as_str),
        s.restart,
        s.effective_notify_access(),
        s.notify_state.map_or(null, NotifyState::as_str),
        s.oom_policy.map_or(null, OomPolicy::as_str),
        signal_to_string(s.reload_signal),
    );

    if pidref_is_set(&s.control_pid) {
        let _ = writeln!(f, "{prefix}Control PID: {}", s.control_pid.pid);
    }
    if pidref_is_set(&s.main_pid) {
        let _ = write!(
            f,
            "{prefix}Main PID: {}\n\
             {prefix}Main PID Known: {}\n\
             {prefix}Main PID Alien: {}\n",
            s.main_pid.pid,
            yes_no(s.main_pid_known),
            yes_no(s.main_pid_alien),
        );
    }
    if let Some(pid_file) = &s.pid_file {
        let _ = writeln!(f, "{prefix}PIDFile: {pid_file}");
    }
    if let Some(bus_name) = &s.bus_name {
        let _ = writeln!(
            f,
            "{prefix}BusName: {bus_name}\n{prefix}Bus Name Good: {}",
            yes_no(s.bus_name_good)
        );
    }
    if let Some(socket) = s.accept_socket {
        let _ = writeln!(f, "{prefix}Accept Socket: {}", m[socket].id);
    }

    let _ = write!(
        f,
        "{prefix}RestartSec: {}\n\
         {prefix}RestartSteps: {}\n\
         {prefix}RestartMaxDelaySec: {}\n\
         {prefix}RestartRandomizedDelaySec: {}\n\
         {prefix}TimeoutStartSec: {}\n\
         {prefix}TimeoutStopSec: {}\n\
         {prefix}TimeoutStartFailureMode: {}\n\
         {prefix}TimeoutStopFailureMode: {}\n",
        span(s.restart_usec),
        s.restart_steps,
        span(s.restart_max_delay_usec),
        span(s.restart_randomized_delay_usec),
        span(s.timeout_start_usec),
        span(s.timeout_stop_usec),
        s.timeout_start_failure_mode,
        s.timeout_stop_failure_mode,
    );
    if s.timeout_abort_set {
        let _ = writeln!(f, "{prefix}TimeoutAbortSec: {}", span(s.timeout_abort_usec));
    }
    let _ = write!(
        f,
        "{prefix}RuntimeMaxSec: {}\n\
         {prefix}RuntimeRandomizedExtraSec: {}\n\
         {prefix}WatchdogSec: {}\n",
        span(s.runtime_max_usec),
        span(s.runtime_rand_extra_usec),
        span(s.watchdog_usec),
    );

    m[u].kill().dump(f, prefix);
    exec_context_dump(m[u].exec(), f, prefix);

    let prefix2 = format!("{prefix}\t");
    for c in ServiceExecCommand::ALL {
        if s.has_command(*c) {
            let _ = writeln!(f, "{prefix}{} {c}:", glyph(Glyph::ArrowRight));
            exec_command_dump_list(&s.exec_command[*c as usize], f, &prefix2);
        }
    }

    if let Some(status_text) = &s.status_text {
        let _ = writeln!(f, "{prefix}Status Text: {status_text}");
    }
    if s.status_errno > 0 {
        let _ = writeln!(
            f,
            "{prefix}Status Errno: {}",
            errno_to_string(s.status_errno)
        );
    }
    if let Some(error) = &s.status_bus_error {
        let _ = writeln!(f, "{prefix}Status Bus Error: {error}");
    }
    if let Some(error) = &s.status_varlink_error {
        let _ = writeln!(f, "{prefix}Status Varlink Error: {error}");
    }

    let continuation = "                            ";
    if s.n_fd_store_max > 0 {
        let _ = write!(
            f,
            "{prefix}File Descriptor Store Max: {}\n\
             {prefix}File Descriptor Store Pin: {}\n\
             {prefix}File Descriptor Store Current: {}\n",
            s.n_fd_store_max,
            s.fd_store_preserve_mode,
            s.fd_store.len(),
        );
        for (i, fs) in s.fd_store.iter().enumerate() {
            let header = if i == 0 {
                "File Descriptor Store Entry:"
            } else {
                continuation
            };
            let _ = service_dump_fd(fs.fd.as_fd(), &fs.fdname, header, f, prefix);
        }
    }
    for (i, extra) in s.extra_fds.iter().enumerate() {
        let header = if i == 0 {
            "Extra File Descriptor Entry:"
        } else {
            continuation
        };
        let _ = service_dump_fd(extra.fd.as_fd(), &extra.fdname, header, f, prefix);
    }
    if let Some(fd) = &s.root_directory_fd {
        let _ = service_dump_fd(fd.as_fd(), "Root Directory File Descriptor", "", f, prefix);
    }

    for of in &s.open_files {
        match open_file_to_string(of) {
            Ok(of) => {
                let _ = writeln!(f, "{prefix}Open File: {of}");
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to convert OpenFile= setting to string, ignoring");
            }
        }
    }

    cgroup_context_dump(m, u, f, prefix);
}
