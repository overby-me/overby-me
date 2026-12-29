//! `src/core/varlink-manager.c`: io.systemd.Manager.

use sd_basic::architecture::uname_architecture;
use sd_basic::build::{GIT_VERSION, SYSTEMD_FEATURES};
use sd_basic::confidential_virt::detect_confidential_virtualization;
use sd_basic::errno::{errno_is_resource, strerror};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::{LogTarget, log_get_max_level, log_get_target, log_get_target_max_level};
use sd_basic::path_util::path_simplify;
use sd_basic::pidref::PidRef;
use sd_basic::process_util::proc_get_timerslack;
use sd_basic::syslog_util::log_level_to_string_alloc;
use sd_basic::unit_def::{JobMode, UnitMarker};
use sd_basic::virt::{Virtualization, detect_virtualization};
use sd_basic::watchdog::{watchdog_get_device, watchdog_get_last_ping_as_dual_timestamp};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info, log_warning};
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_get_peer_pidref};
use sd_varlink::{
    ERROR_METHOD_NOT_IMPLEMENTED, ERROR_PERMISSION_DENIED, MethodFlags, dispatch_table,
};

use crate::bus_polkit::varlink_verify_polkit_async;
use crate::cgroup::{CGroupPressureWatch, PressureResource, cgroup_tasks_max_resolve};
use crate::job::{JobType, job_type_to_access_method};
use crate::manager::{
    Manager, ManagerObjective, ManagerTimestamp, WatchdogType, manager_get_confirm_spawn,
    manager_get_effective_environment, manager_get_progress, manager_get_show_status_on,
    manager_get_watchdog, manager_log_caller, manager_state,
};
use crate::selinux_access::{
    access_check_varlink, function_name, mac_selinux_access_check_varlink,
    mac_selinux_unit_access_check_varlink,
};
use crate::taint::taint_strv;
use crate::unit::UnitIdx;
use crate::varlink::VarlinkLink;
use crate::varlink_common::{
    list_build_json, rlimit_table_build_json, varlink_error_id_from_bus_error,
};
use crate::varlink_unit::varlink_unit_queue_job_one;

const VARLINK_ERROR_MANAGER_RATE_LIMIT_REACHED: &str = "io.systemd.Manager.RateLimitReached";

const ACTION_RELOAD_DAEMON: &str = "org.freedesktop.systemd1.reload-daemon";
const ACTION_MANAGE_UNITS: &str = "org.freedesktop.systemd1.manage-units";

/// By target, for those that have a level of their own.
fn log_level_build_json() -> Result<Value> {
    let max_level = log_get_max_level();
    let mut b = Builder::new();
    for target in [
        LogTarget::Console,
        LogTarget::Kmsg,
        LogTarget::Journal,
        LogTarget::Syslog,
    ] {
        let level = log_level_to_string_alloc(max_level.min(log_get_target_max_level(target)))?;
        b = b.pair(target.as_str(), level);
    }
    Ok(b.build())
}

/// What can be configured in system.conf or user.conf, or at least could be.
fn manager_context_build_json(m: &Manager) -> Result<Value> {
    let d = &m.defaults;
    let threshold = |r: PressureResource| d.pressure[r as usize].threshold_usec;
    let watch = |r: PressureResource| {
        d.pressure[r as usize]
            .watch
            .map(CGroupPressureWatch::as_str)
    };
    Ok(Builder::new()
        .boolean("ShowStatus", manager_get_show_status_on(m))
        .non_null("LogLevel", log_level_build_json()?)
        .enumeration("LogTarget", log_get_target().as_str())
        .strv_non_empty("Environment", manager_get_effective_environment(m))
        .enumeration("DefaultStandardOutput", d.std_output.as_str())
        .enumeration("DefaultStandardError", d.std_error.as_str())
        .boolean("ServiceWatchdogs", m.service_watchdogs)
        .finite_usec("DefaultTimerAccuracyUSec", d.timer_accuracy_usec)
        .finite_usec("DefaultTimeoutStartUSec", d.timeout_start_usec)
        .finite_usec("DefaultTimeoutStopUSec", d.timeout_stop_usec)
        .finite_usec("DefaultTimeoutAbortUSec", d.default_timeout_abort_usec())
        .finite_usec("DefaultDeviceTimeoutUSec", d.device_timeout_usec)
        .finite_usec("DefaultRestartUSec", d.restart_usec)
        .pair("DefaultStartLimit", json::ratelimit(&d.start_limit))
        .boolean("DefaultIOAccounting", d.io_accounting)
        .boolean("DefaultIPAccounting", d.ip_accounting)
        .boolean("DefaultMemoryAccounting", d.memory_accounting)
        .boolean("DefaultTasksAccounting", d.tasks_accounting)
        .pair("DefaultLimits", rlimit_table_build_json(&d.rlimit))
        .unsigned("DefaultTasksMax", cgroup_tasks_max_resolve(&d.tasks_max))
        .finite_usec(
            "DefaultMemoryPressureThresholdUSec",
            threshold(PressureResource::Memory),
        )
        .enumeration(
            "DefaultMemoryPressureWatch",
            watch(PressureResource::Memory),
        )
        .finite_usec(
            "DefaultCPUPressureThresholdUSec",
            threshold(PressureResource::Cpu),
        )
        .enumeration("DefaultCPUPressureWatch", watch(PressureResource::Cpu))
        .finite_usec(
            "DefaultIOPressureThresholdUSec",
            threshold(PressureResource::Io),
        )
        .enumeration("DefaultIOPressureWatch", watch(PressureResource::Io))
        .finite_usec(
            "RuntimeWatchdogUSec",
            manager_get_watchdog(m, WatchdogType::Runtime),
        )
        .finite_usec(
            "RebootWatchdogUSec",
            manager_get_watchdog(m, WatchdogType::Reboot),
        )
        .finite_usec(
            "KExecWatchdogUSec",
            manager_get_watchdog(m, WatchdogType::Kexec),
        )
        .finite_usec(
            "RuntimeWatchdogPreUSec",
            manager_get_watchdog(m, WatchdogType::Pretimeout),
        )
        .string_non_empty(
            "RuntimeWatchdogPreGovernor",
            m.watchdog_pretimeout_governor.as_deref(),
        )
        .string_non_empty("WatchdogDevice", watchdog_get_device().as_deref())
        .finite_usec("TimerSlackNSec", proc_get_timerslack())
        .enumeration("DefaultOOMPolicy", d.oom_policy.as_str())
        .integer("DefaultOOMScoreAdjust", d.oom_score_adjust)
        .boolean("DefaultRestrictSUIDSGID", d.restrict_suid_sgid)
        .enumeration("CtrlAltDelBurstAction", m.cad_burst_action.as_str())
        .boolean("DefaultMemoryZSwapWriteback", d.memory_zswap_writeback)
        .string_non_empty("ConfirmSpawn", manager_get_confirm_spawn(m).as_deref())
        .string_non_empty("ControlGroup", m.cgroup_root.as_str())
        .build())
}

/// The state of the manager and of the system.
fn manager_runtime_build_json(m: &Manager) -> Value {
    use ManagerTimestamp as T;

    let mut b = Builder::new()
        .string("Version", GIT_VERSION)
        .string("Architecture", uname_architecture().as_str())
        .string("Features", SYSTEMD_FEATURES)
        .strv_non_empty("Taints", taint_strv())
        .strv("UnitPath", &m.lookup_paths.search_path)
        .string(
            "Virtualization",
            detect_virtualization().ok().map(Virtualization::as_str),
        )
        .string(
            "ConfidentialVirtualization",
            detect_confidential_virtualization().as_str(),
        );
    for (name, t) in [
        ("FirmwareTimestamp", T::Firmware),
        ("LoaderTimestamp", T::Loader),
        ("KernelTimestamp", T::Kernel),
        ("InitRDTimestamp", T::Initrd),
        ("UserspaceTimestamp", T::Userspace),
        ("FinishTimestamp", T::Finish),
        ("ShutdownStartTimestamp", T::ShutdownStart),
        ("ShutdownFinishTimestamp", T::ShutdownFinish),
        ("PreviousShutdownStartTimestamp", T::PreviousShutdownStart),
        ("PreviousShutdownFinishTimestamp", T::PreviousShutdownFinish),
        (
            "PreviousShutdownLateStartTimestamp",
            T::PreviousShutdownLateStart,
        ),
        (
            "PreviousShutdownLateFinishTimestamp",
            T::PreviousShutdownLateFinish,
        ),
        ("SecurityStartTimestamp", T::SecurityStart),
        ("SecurityFinishTimestamp", T::SecurityFinish),
        ("GeneratorsStartTimestamp", T::GeneratorsStart),
        ("GeneratorsFinishTimestamp", T::GeneratorsFinish),
        ("UnitsLoadStartTimestamp", T::UnitsLoadStart),
        ("UnitsLoadFinishTimestamp", T::UnitsLoadFinish),
        ("UnitsLoadTimestamp", T::UnitsLoad),
        ("InitRDSecurityStartTimestamp", T::InitrdSecurityStart),
        ("InitRDSecurityFinishTimestamp", T::InitrdSecurityFinish),
        ("InitRDGeneratorsStartTimestamp", T::InitrdGeneratorsStart),
        ("InitRDGeneratorsFinishTimestamp", T::InitrdGeneratorsFinish),
        ("InitRDUnitsLoadStartTimestamp", T::InitrdUnitsLoadStart),
        ("InitRDUnitsLoadFinishTimestamp", T::InitrdUnitsLoadFinish),
    ] {
        b = b.dual_timestamp_non_null(name, &m.timestamps[t as usize]);
    }
    b.unsigned("NNames", m.units.len() as u64)
        .unsigned("NFailedUnits", m.failed_units.len() as u64)
        .unsigned("NJobs", m.jobs.len() as u64)
        .unsigned("NInstalledJobs", m.n_installed_jobs)
        .unsigned("NFailedJobs", m.n_failed_jobs)
        .non_null(
            "TransactionsWithOrderingCycle",
            list_build_json(&m.transactions_with_cycle, |id| Value::from(*id)),
        )
        .real("Progress", manager_get_progress(m))
        .dual_timestamp_non_null(
            "WatchdogLastPingTimestamp",
            &watchdog_get_last_ping_as_dual_timestamp(),
        )
        .string("SystemState", manager_state(m).as_str())
        .unsigned("ExitCode", m.return_value)
        .unsigned("SoftRebootsCount", m.soft_reboots_count)
        .unsigned("KExecCount", m.kexec_count)
        .unsigned("ReloadCount", m.reload_count)
        .build()
}

pub fn vl_method_describe_manager(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    mac_selinux_access_check_varlink!(m, link, "status")?;

    let context = manager_context_build_json(m)
        .map_err(|e| log_error_errno!(e, "Failed to build manager JSON data"))?;
    link.reply(
        Builder::new()
            .pair("context", context)
            .pair("runtime", manager_runtime_build_json(m)),
    )
}

fn varlink_log_caller(m: &Manager, link: &VarlinkLink, method: &str) {
    let pidref = match varlink_get_peer_pidref(link) {
        Ok((pidref, _)) => pidref,
        Err(e) => {
            log_debug_errno!(e, "Failed to get peer pidref, ignoring");
            PidRef::NULL
        }
    };
    manager_log_caller(m, &pidref, method);
}

/// What reloading and reexecuting have in common. Returns false if there is nothing more to do.
fn check_may_reload(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    method: &str,
    // Which of our callers asks, for the message about a denial.
    function: &str,
) -> Result<bool> {
    link.dispatch_empty(parameters)?;
    access_check_varlink(m, None, link, "reload", function)?;
    if !varlink_verify_polkit_async(m, link, ACTION_RELOAD_DAEMON, &[])? {
        return Ok(false);
    }
    varlink_log_caller(m, link, method);
    Ok(true)
}

pub fn vl_method_reload_manager(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    if !check_may_reload(m, link, parameters, "Reload", function_name!())? {
        return Ok(());
    }
    // Clients rely on the reply coming after the reload. There can only be one to remember.
    if m.varlink.pending_reload_message.is_some() || m.bus.pending_reload_message_dbus.is_some() {
        log_warning!("Reloading request rejected, reply to previous reload still pending.");
        return link.error_errno(Errno::EBUSY);
    }
    // Only for those who are authorized, so that others cannot use up the limit.
    if !m.reload_reexec_ratelimit.below() {
        log_warning!("Reloading request rejected due to rate limit.");
        return link.error(VARLINK_ERROR_MANAGER_RATE_LIMIT_REACHED, Value::NULL);
    }
    m.varlink.pending_reload_message = Some(link.clone());
    m.objective = ManagerObjective::Reload;
    Ok(())
}

pub fn vl_method_reexecute_manager(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    if !check_may_reload(m, link, parameters, "Reexecute", function_name!())? {
        return Ok(());
    }
    if !m.reload_reexec_ratelimit.below() {
        log_warning!("Reexecution request rejected due to rate limit.");
        return link.error(VARLINK_ERROR_MANAGER_RATE_LIMIT_REACHED, Value::NULL);
    }
    // There is no reply, the client waits for the connection to be closed.
    link.defer();
    m.objective = ManagerObjective::Reexecute;
    Ok(())
}

/// The job for a unit with markers, and whether to reload if that is supported.
fn marked_job(markers: u32) -> (JobType, bool) {
    let has = |marker: UnitMarker| markers & 1 << marker as u32 != 0;
    let kind = if has(UnitMarker::NeedsStop) {
        JobType::Stop
    } else if has(UnitMarker::NeedsStart) {
        JobType::Start
    } else {
        JobType::TryRestart
    };
    (kind, !has(UnitMarker::NeedsRestart))
}

/// Returns the ID of the job. Failures come with what to tell the client.
fn enqueue_marked_job(
    m: &mut Manager,
    link: &VarlinkLink,
    u: UnitIdx,
) -> std::result::Result<u32, (Errno, Builder)> {
    let (kind, reload_if_possible) = marked_job(m[u].markers);
    if let Err(e) =
        mac_selinux_unit_access_check_varlink!(m, u, link, job_type_to_access_method(kind))
    {
        crate::log_unit_warning_errno_field!(
            m,
            u,
            e,
            "Failed to enqueue marked job: {}",
            strerror(e)
        );
        return Err((e, Builder::new().string("error", ERROR_PERMISSION_DENIED)));
    }
    match varlink_unit_queue_job_one(m, u, kind, JobMode::Fail, reload_if_possible) {
        Ok(j) => Ok(m[j].id),
        Err(e) => {
            if !errno_is_resource(e.errno()) {
                crate::log_unit_warning_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to enqueue marked job: {}",
                    e.message
                );
            }
            let error = Builder::new()
                .string_non_empty("error", varlink_error_id_from_bus_error(&e))
                .string_non_empty("errorMessage", e.message.as_str());
            Err((e.errno(), error))
        }
    }
}

pub fn vl_method_enqueue_marked_jobs_manager(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    mac_selinux_access_check_varlink!(m, link, "start")?;
    if !varlink_verify_polkit_async(m, link, ACTION_MANAGE_UNITS, &[])? {
        return Ok(());
    }
    link.set_sentinel(None)?;

    log_info!(
        "Queuing reload/restart jobs for marked units{}",
        glyph(Glyph::Ellipsis)
    );

    let mut ret = Ok(());
    for u in m.all_units() {
        if m[u].markers == 0 {
            continue;
        }
        let result = match enqueue_marked_job(m, link, u) {
            Ok(job_id) => Builder::new().integer("jobID", job_id),
            Err((e, _)) if errno_is_resource(e) => return Err(e),
            Err((e, error)) => {
                ret = ret.and(Err(e));
                error
            }
        };
        if flags.contains(MethodFlags::MORE) {
            let mut v = Builder::new().string("unitID", m[u].id.as_str()).build();
            json::merge_object(&mut v, &result.build())?;
            link.reply(v)?;
        }
    }
    ret
}

fn manager_do_set_objective(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    objective: ManagerObjective,
    selinux_permission: &str,
    can_do_root: bool,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        root: Option<String>,
    }
    static DISPATCH_TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "root", VariantType::String, json::dispatch_path, root, 0;
    };

    if !m.is_system() {
        return link.error(ERROR_METHOD_NOT_IMPLEMENTED, Value::NULL);
    }
    let mut p = Parameters::default();
    link.dispatch(
        parameters,
        if can_do_root { DISPATCH_TABLE } else { &[] },
        &mut p,
    )?;
    mac_selinux_access_check_varlink!(m, link, selinux_permission)?;
    varlink_check_privileged_peer(link)?;

    varlink_log_caller(m, link, objective.as_str());

    if can_do_root {
        m.switch_root = p.root.as_deref().map(path_simplify);
    }
    m.objective = objective;
    link.reply(Value::NULL)
}

pub fn vl_method_poweroff(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    manager_do_set_objective(
        m,
        link,
        parameters,
        ManagerObjective::Poweroff,
        "halt",
        false,
    )
}

pub fn vl_method_reboot(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    manager_do_set_objective(
        m,
        link,
        parameters,
        ManagerObjective::Reboot,
        "reboot",
        false,
    )
}

pub fn vl_method_halt(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    manager_do_set_objective(m, link, parameters, ManagerObjective::Halt, "halt", false)
}

pub fn vl_method_kexec(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    manager_do_set_objective(
        m,
        link,
        parameters,
        ManagerObjective::Kexec,
        "reboot",
        false,
    )
}

pub fn vl_method_soft_reboot(
    m: &mut Manager,
    link: &VarlinkLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    manager_do_set_objective(
        m,
        link,
        parameters,
        ManagerObjective::SoftReboot,
        "reboot",
        true,
    )
}
