//! `src/core/varlink-service.c`

use sd_basic::Result;
use sd_basic::exit_status::ExitStatusSet;
use sd_basic::signal_util::signal_to_string;
use sd_varlink::json::{Builder, Value};

use crate::manager::Manager;
use crate::service::{
    ServiceExecCommand, ServiceType, service_refresh_on_reload_to_strv, service_restart_usec_next,
};
use crate::unit::{OomPolicy, UnitIdx};
use crate::varlink_common::{
    exec_command_list_build_json, exec_command_status_build_json,
    exec_command_status_list_build_json, list_build_json,
};

fn exit_status_set_build_json(set: &ExitStatusSet) -> Value {
    if set.is_empty() {
        return Value::Null;
    }
    Builder::new()
        .non_null("statuses", list_build_json(set.status.iter(), Value::from))
        .non_null(
            "signals",
            list_build_json(set.signal.iter(), |n| {
                Value::from(signal_to_string(n as i32))
            }),
        )
        .build()
}

pub fn service_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    use ServiceExecCommand as C;
    let s = m[u].service();
    let mut b = Builder::new()
        .enumeration("Type", s.kind.map(ServiceType::as_str))
        .enumeration("ExitType", s.exit_type.as_str())
        .enumeration("Restart", s.restart.as_str())
        .enumeration("RestartMode", s.restart_mode.as_str())
        .string_non_empty("PIDFile", s.pid_file.as_deref())
        .finite_usec("RestartUSec", s.restart_usec)
        .unsigned_non_zero("RestartSteps", s.restart_steps)
        .finite_usec_non_zero("RestartMaxDelayUSec", s.restart_max_delay_usec)
        .finite_usec_non_zero(
            "RestartRandomizedDelayUSec",
            s.restart_randomized_delay_usec,
        )
        .finite_usec("TimeoutStartUSec", s.timeout_start_usec)
        .finite_usec("TimeoutStopUSec", s.timeout_stop_usec)
        .enumeration(
            "TimeoutStartFailureMode",
            s.timeout_start_failure_mode.as_str(),
        )
        .enumeration(
            "TimeoutStopFailureMode",
            s.timeout_stop_failure_mode.as_str(),
        )
        .finite_usec_non_zero("RuntimeMaxUSec", s.runtime_max_usec)
        .finite_usec_non_zero("RuntimeRandomizedExtraUSec", s.runtime_rand_extra_usec)
        .finite_usec_non_zero("WatchdogUSec", s.watchdog_usec)
        .boolean("RemainAfterExit", s.remain_after_exit)
        .boolean("RootDirectoryStartOnly", s.root_directory_start_only)
        .boolean("GuessMainPID", s.guess_main_pid)
        .non_null(
            "SuccessExitStatus",
            exit_status_set_build_json(&s.success_status),
        )
        .non_null(
            "RestartPreventExitStatus",
            exit_status_set_build_json(&s.restart_prevent_status),
        )
        .non_null(
            "RestartForceExitStatus",
            exit_status_set_build_json(&s.restart_force_status),
        )
        .string_non_empty("BusName", s.bus_name.as_deref())
        .enumeration("NotifyAccess", s.effective_notify_access().as_str())
        .unsigned_non_zero("FileDescriptorStoreMax", s.n_fd_store_max)
        .enumeration(
            "FileDescriptorStorePreserve",
            s.fd_store_preserve_mode.as_str(),
        )
        .string_non_empty(
            "USBFunctionDescriptors",
            s.usb_function_descriptors.as_deref(),
        )
        .string_non_empty("USBFunctionStrings", s.usb_function_strings.as_deref())
        .enumeration("OOMPolicy", s.oom_policy.map(OomPolicy::as_str))
        .non_null(
            "OpenFile",
            list_build_json(&s.open_files, |of| {
                Builder::new()
                    .string("path", of.path.as_str())
                    .string("fileDescriptorName", of.fdname.as_str())
                    .unsigned_non_zero("flags", of.flags.bits())
                    .build()
            }),
        )
        .non_null(
            "ExtraFileDescriptorNames",
            list_build_json(&s.extra_fds, |i| Value::from(i.fdname.as_str())),
        )
        .pair("ReloadSignal", signal_to_string(s.reload_signal))
        .strv_non_empty(
            "RefreshOnReload",
            service_refresh_on_reload_to_strv(s.refresh_on_reload_flags),
        );
    for c in [
        C::Condition,
        C::Start,
        C::StartPre,
        C::StartPost,
        C::Reload,
        C::ReloadPost,
        C::Stop,
        C::StopPost,
    ] {
        b = b.non_null(
            c.as_str(),
            exec_command_list_build_json(&s.exec_command[c as usize]),
        );
    }
    Ok(b.build())
}

pub fn service_runtime_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    use ServiceExecCommand as C;
    let s = m[u].service();
    let mut b = Builder::new()
        .pidref_non_null("MainPID", &s.main_pid)?
        .pidref_non_null("ControlPID", &s.control_pid)?
        .string_non_empty("StatusText", s.status_text.as_deref())
        .integer_non_negative("StatusErrno", s.status_errno)
        .string_non_empty("StatusBusError", s.status_bus_error.as_deref())
        .string_non_empty("StatusVarlinkError", s.status_varlink_error.as_deref())
        .enumeration("Result", s.result.as_str())
        .enumeration("ReloadResult", s.reload_result.as_str())
        .enumeration("CleanResult", s.clean_result.as_str())
        .enumeration("LiveMountResult", s.live_mount_result.as_str())
        .unsigned_non_zero("NFileDescriptorStore", s.fd_store.len() as u64)
        .unsigned_non_zero("NRestarts", s.n_restarts)
        .finite_usec_non_zero("RestartUSecNext", service_restart_usec_next(s))
        .finite_usec("TimeoutAbortUSec", s.timeout_abort_usec())
        .non_null(
            "ExecMain",
            exec_command_status_build_json(&s.main_exec_status)?,
        );
    for c in [
        C::Condition,
        C::StartPre,
        C::Start,
        C::StartPost,
        C::Reload,
        C::ReloadPost,
        C::Stop,
        C::StopPost,
    ] {
        let v = exec_command_status_list_build_json(&s.exec_command[c as usize])?;
        b = b.non_null(&format!("{}Status", c.as_str()), v);
    }
    Ok(b.non_null("UID", m[u].ref_uid)
        .non_null("GID", m[u].ref_gid)
        .build())
}
