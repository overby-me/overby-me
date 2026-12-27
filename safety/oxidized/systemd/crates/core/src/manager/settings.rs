//! Defaults for units, watchdog, log overrides, and the users of IDs and of the console.

use indexmap::IndexMap;
use sd_basic::clean_ipc::{clean_ipc_by_gid, clean_ipc_by_uid};
use sd_basic::constants::{
    DEFAULT_RESTART_USEC, DEFAULT_START_LIMIT_BURST, DEFAULT_START_LIMIT_INTERVAL,
    DEFAULT_TIMEOUT_USEC, DEFAULT_USER_TIMEOUT_USEC,
};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{
    LogTarget, log_get_max_level, log_get_target, log_level_to_string, log_set_max_level,
    log_set_target,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sysctl_util::sysctl_write;
use sd_basic::time::{RateLimit, USEC_INFINITY, USEC_PER_MINUTE, Usec};
use sd_basic::watchdog::{
    watchdog_setup, watchdog_setup_pretimeout, watchdog_setup_pretimeout_governor,
};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_info};

use super::setup::manager_journal_is_running;
use super::{IdRef, Manager, ManagerTimestamp, UnitDefaults, WatchdogType};
use crate::cgroup::{
    CGroupPressure, CGroupPressureWatch, CGroupTasksMax, PRESSURE_DEFAULT_THRESHOLD_USEC,
};
use crate::execute::ExecOutput;
use crate::unit::OomPolicy;

/// 15%
const DEFAULT_TASKS_MAX: CGroupTasksMax = CGroupTasksMax {
    value: 15,
    scale: 100,
};

pub fn manager_default_timeout(scope: RuntimeScope) -> Usec {
    if scope == RuntimeScope::System {
        DEFAULT_TIMEOUT_USEC
    } else {
        DEFAULT_USER_TIMEOUT_USEC
    }
}

/// `unit_defaults_init()`
pub fn unit_defaults_new(scope: RuntimeScope) -> UnitDefaults {
    let timeout = manager_default_timeout(scope);
    let pressure = CGroupPressure {
        watch: Some(CGroupPressureWatch::Auto),
        threshold_usec: PRESSURE_DEFAULT_THRESHOLD_USEC,
    };
    UnitDefaults {
        std_output: ExecOutput::Journal,
        std_error: ExecOutput::Inherit,
        restart_usec: DEFAULT_RESTART_USEC,
        timeout_start_usec: timeout,
        timeout_stop_usec: timeout,
        timeout_abort_usec: timeout,
        timeout_abort_set: false,
        device_timeout_usec: timeout,
        start_limit: RateLimit::new(DEFAULT_START_LIMIT_INTERVAL, DEFAULT_START_LIMIT_BURST),
        memory_accounting: true,
        io_accounting: false,
        tasks_accounting: true,
        ip_accounting: false,
        tasks_max: DEFAULT_TASKS_MAX,
        timer_accuracy_usec: USEC_PER_MINUTE,
        restrict_suid_sgid: false,
        oom_policy: OomPolicy::Stop,
        oom_score_adjust: 0,
        oom_score_adjust_set: false,
        memory_zswap_writeback: true,
        pressure: std::array::from_fn(|_| pressure),
        smack_process_label: None,
        rlimit: Default::default(),
    }
}

pub fn manager_set_unit_defaults(m: &mut Manager, defaults: &UnitDefaults) -> Result {
    m.defaults = defaults.clone();
    // The way to ask for no label at all.
    m.defaults.smack_process_label.take_if(|l| l == "/");
    Ok(())
}

/// `USEC_INFINITY` in user managers, which have no hardware watchdog.
pub fn manager_get_watchdog(m: &Manager, t: WatchdogType) -> Usec {
    if m.is_user() {
        return USEC_INFINITY;
    }
    match m.watchdog_overridden[t as usize] {
        USEC_INFINITY => m.watchdog[t as usize],
        timeout => timeout,
    }
}

fn apply_watchdog(t: WatchdogType, timeout: Usec) {
    // Failures are logged already, and there is nothing else to do about them.
    match t {
        WatchdogType::Runtime => drop(watchdog_setup(timeout)),
        WatchdogType::Pretimeout => drop(watchdog_setup_pretimeout(timeout)),
        WatchdogType::Reboot | WatchdogType::Kexec => {}
    }
}

pub fn manager_set_watchdog(m: &mut Manager, t: WatchdogType, timeout: Usec) {
    if m.is_user() {
        return;
    }
    if m.watchdog_overridden[t as usize] == USEC_INFINITY {
        apply_watchdog(t, timeout);
    }
    m.watchdog[t as usize] = timeout;
}

/// `USEC_INFINITY` drops the override.
pub fn manager_override_watchdog(m: &mut Manager, t: WatchdogType, timeout: Usec) {
    if m.is_user() {
        return;
    }
    apply_watchdog(
        t,
        if timeout == USEC_INFINITY {
            m.watchdog[t as usize]
        } else {
            timeout
        },
    );
    m.watchdog_overridden[t as usize] = timeout;
}

fn set_governor(current: Option<&str>, governor: Option<&str>) -> Result<Option<Option<String>>> {
    let governor = governor.filter(|g| !g.is_empty());
    if current == governor {
        return Ok(None);
    }
    watchdog_setup_pretimeout_governor(governor)?;
    Ok(Some(governor.map(str::to_owned)))
}

pub fn manager_set_watchdog_pretimeout_governor(m: &mut Manager, governor: Option<&str>) -> Result {
    if m.is_system()
        && let Some(new) = set_governor(m.watchdog_pretimeout_governor.as_deref(), governor)?
    {
        m.watchdog_pretimeout_governor = new;
    }
    Ok(())
}

pub fn manager_override_watchdog_pretimeout_governor(
    m: &mut Manager,
    governor: Option<&str>,
) -> Result {
    if m.is_system()
        && let Some(new) = set_governor(
            m.watchdog_pretimeout_governor_overridden.as_deref(),
            governor,
        )?
    {
        m.watchdog_pretimeout_governor_overridden = new;
    }
    Ok(())
}

fn level_name(level: i32) -> String {
    log_level_to_string(level).map_or_else(|| level.to_string(), str::to_owned)
}

pub fn manager_override_log_level(m: &mut Manager, level: i32) {
    if !m.log_level_overridden {
        m.original_log_level = log_get_max_level();
        m.log_level_overridden = true;
    }
    log_info!("Setting log level to {}.", level_name(level));
    log_set_max_level(level);
}

pub fn manager_restore_original_log_level(m: &mut Manager) {
    if !m.log_level_overridden {
        return;
    }
    log_info!(
        "Restoring log level to original ({}).",
        level_name(m.original_log_level)
    );
    log_set_max_level(m.original_log_level);
    m.log_level_overridden = false;
}

pub fn manager_override_log_target(m: &mut Manager, target: LogTarget) {
    if !m.log_target_overridden {
        m.original_log_target = log_get_target();
        m.log_target_overridden = true;
    }
    log_info!("Setting log target to {target}.");
    log_set_target(target);
}

pub fn manager_restore_original_log_target(m: &mut Manager) {
    if !m.log_target_overridden {
        return;
    }
    log_info!(
        "Restoring log target to original {}.",
        m.original_log_target
    );
    log_set_target(m.original_log_target);
    m.log_target_overridden = false;
}

/// Without journald the executor has to log to kmsg, as it may be about to
/// start journald.
pub fn manager_get_executor_log_target(m: &Manager) -> LogTarget {
    if !m.is_test_run() && !manager_journal_is_running(m) {
        LogTarget::Kmsg
    } else {
        log_get_target()
    }
}

/// Early on and during shutdown kmsg is all there is to log to. The kernel
/// gives precedence to its command line.
pub fn disable_printk_ratelimit() {
    if let Err(e) = sysctl_write("kernel/printk_devkmsg", "on") {
        log_debug_errno!(e, "Failed to set sysctl kernel.printk_devkmsg=on");
    }
}

/// In the initrd the timestamps of the early phases have fields of their own.
pub fn manager_timestamp_initrd_mangle(s: ManagerTimestamp) -> ManagerTimestamp {
    use ManagerTimestamp as T;

    if !in_initrd() {
        return s;
    }
    match s {
        T::SecurityStart => T::InitrdSecurityStart,
        T::SecurityFinish => T::InitrdSecurityFinish,
        T::GeneratorsStart => T::InitrdGeneratorsStart,
        T::GeneratorsFinish => T::InitrdGeneratorsFinish,
        T::UnitsLoadStart => T::InitrdUnitsLoadStart,
        T::UnitsLoadFinish => T::InitrdUnitsLoadFinish,
        s => s,
    }
}

type CleanIpc = fn(u32) -> Result<bool>;

/// Root is not tracked, since its IPC objects are never destroyed.
#[expect(clippy::expect_used, reason = "C asserts this as well")]
fn unref_id(
    refs: &mut IndexMap<u32, IdRef>,
    id: u32,
    destroy_now: bool,
    what: &str,
    clean_ipc: CleanIpc,
) {
    if id == 0 {
        return;
    }
    let r = refs
        .get_mut(&id)
        .filter(|r| r.n_ref > 0)
        .expect("reference to an ID that is not tracked");
    r.n_ref -= 1;
    if !destroy_now || r.n_ref > 0 {
        return;
    }
    let destroy_ipc = r.destroy_ipc;
    refs.shift_remove(&id);
    if destroy_ipc {
        log_debug!("{what} {id} is no longer referenced, cleaning up its IPC.");
        let _ = clean_ipc(id);
    }
}

fn ref_id(refs: &mut IndexMap<u32, IdRef>, id: u32, clean_ipc: bool) -> Result {
    if id == 0 {
        return Ok(());
    }
    let r = refs.entry(id).or_default();
    // Upstream keeps the flag in the highest bit of the counter.
    r.n_ref = r
        .n_ref
        .checked_add(1)
        .filter(|n| *n <= i32::MAX as u32)
        .ok_or(Errno::EOVERFLOW)?;
    r.destroy_ipc |= clean_ipc;
    Ok(())
}

pub fn manager_ref_uid(m: &mut Manager, uid: u32, clean_ipc: bool) -> Result {
    ref_id(&mut m.uid_refs, uid, clean_ipc)
}

pub fn manager_unref_uid(m: &mut Manager, uid: u32, destroy_now: bool) {
    unref_id(&mut m.uid_refs, uid, destroy_now, "UID", clean_ipc_by_uid);
}

pub fn manager_ref_gid(m: &mut Manager, gid: u32, clean_ipc: bool) -> Result {
    ref_id(&mut m.gid_refs, gid, clean_ipc)
}

pub fn manager_unref_gid(m: &mut Manager, gid: u32, destroy_now: bool) {
    unref_id(&mut m.gid_refs, gid, destroy_now, "GID", clean_ipc_by_gid);
}

fn vacuum_id_refs(refs: &mut IndexMap<u32, IdRef>, what: &str, clean_ipc: CleanIpc) {
    refs.retain(|id, r| {
        if r.n_ref == 0 && r.destroy_ipc {
            log_debug!("Found unreferenced {what} {id} after reload/reexec. Cleaning up.");
            let _ = clean_ipc(*id);
        }
        r.n_ref > 0
    });
}

pub(super) fn manager_vacuum_uid_gid_refs(m: &mut Manager) {
    vacuum_id_refs(&mut m.uid_refs, "UID", clean_ipc_by_uid);
    vacuum_id_refs(&mut m.gid_refs, "GID", clean_ipc_by_gid);
}

pub fn manager_ref_console(m: &mut Manager) {
    m.n_on_console += 1;
}

pub fn manager_unref_console(m: &mut Manager) {
    debug_assert!(m.n_on_console > 0, "released more often than taken");
    m.n_on_console -= 1;
    if m.n_on_console == 0 {
        m.no_console_output = false;
    }
}
