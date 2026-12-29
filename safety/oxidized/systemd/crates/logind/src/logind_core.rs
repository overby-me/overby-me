//! `src/login/logind-core.c`: configuration, and the objects of the manager.

use std::os::fd::AsRawFd;

use nix::fcntl::OFlag;
use sd_basic::battery_util::on_ac_power;
use sd_basic::cgroup_util::{cg_pid_get_slice, cg_pidref_get_unit};
use sd_basic::conf_log;
use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_bool,
    config_parse_calendar, config_parse_iec_uint64, config_parse_sec, config_parse_sec_fix_0,
    config_parse_standard_file_with_dropins, config_parse_strv, config_parse_uint64,
    config_parse_unsigned,
};
use sd_basic::config::DEFAULT_KILL_USER_PROCESSES;
use sd_basic::efi_loader::efi_loader_get_entries;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::{LOG_ERR, LOG_WARNING};
use sd_basic::parse_util::safe_atou;
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_set, pidref_verify};
use sd_basic::process_util::pid_is_valid;
use sd_basic::strv::strv_contains;
use sd_basic::terminal_util::open_terminal;
use sd_basic::time::{DualTimestamp, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_SEC};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{
    Errno, Result, conf_log_errno_field, config_items, log_debug, log_debug_errno_field,
    log_error_errno, log_warning_errno,
};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_device::{Device as SdDevice, DeviceAction, DeviceEnumerator, log_device_warning};
use sd_userdb::{UserDBFlags, UserRecord, userdb_by_name, userdb_by_uid};
use std::rc::Rc;

use crate::log_bus_error;
use crate::logind::{ButtonId, DeviceId, InhibitorId, Manager, SeatId, SessionId, UserId};
use crate::logind_action::{
    HandleAction, HandleActionSleepMask, config_parse_handle_action,
    config_parse_handle_action_optional, config_parse_handle_action_sleep,
};
use crate::logind_button::{button_free, button_new, button_open, button_set_seat};
use crate::logind_device::{device_attach, device_free, device_new};
use crate::logind_inhibit::{
    InhibitWhat, ManagerIsInhibitedFlags, inhibitor_new, manager_is_inhibited,
};
use crate::logind_seat::{seat_add_to_gc_queue, seat_name_is_valid, seat_new, seat_start};
use crate::logind_session::{session_get_idle_hint, session_new};
use crate::logind_user::{config_parse_compat_user_tasks_max, config_parse_tmpfs_size, user_new};

pub fn manager_reset_config(m: &mut Manager) {
    m.n_autovts = 6;
    m.reserve_vt = 6;
    m.remove_ipc = true;
    m.inhibit_delay_max = 5 * USEC_PER_SEC;
    m.user_stop_delay = 10 * USEC_PER_SEC;
    m.wall_messages = true;

    m.handle_action_sleep_mask = HandleActionSleepMask::default();

    m.handle_power_key = HandleAction::Poweroff;
    m.handle_power_key_long_press = HandleAction::Ignore;
    m.handle_reboot_key = HandleAction::Reboot;
    m.handle_reboot_key_long_press = HandleAction::Poweroff;
    m.handle_suspend_key = HandleAction::Suspend;
    m.handle_suspend_key_long_press = HandleAction::Hibernate;
    m.handle_hibernate_key = HandleAction::Hibernate;
    m.handle_hibernate_key_long_press = HandleAction::Ignore;
    m.handle_secure_attention_key = HandleAction::SecureAttentionKey;

    m.handle_lid_switch = HandleAction::Suspend;
    m.handle_lid_switch_ep = None;
    m.handle_lid_switch_docked = HandleAction::Ignore;

    m.power_key_ignore_inhibited = false;
    m.suspend_key_ignore_inhibited = false;
    m.hibernate_key_ignore_inhibited = false;
    m.lid_switch_ignore_inhibited = true;
    m.reboot_key_ignore_inhibited = false;

    m.holdoff_timeout_usec = 30 * USEC_PER_SEC;

    m.idle_action_usec = 30 * USEC_PER_MINUTE;
    m.idle_action = HandleAction::Ignore;

    m.runtime_dir_size = physical_memory_scale(10, 100);
    m.runtime_dir_inodes = m.runtime_dir_size.div_ceil(4096);
    m.sessions_max = 8192;
    m.inhibitors_max = 8192;

    m.kill_user_processes = DEFAULT_KILL_USER_PROCESSES;

    m.kill_only_users.clear();
    m.kill_exclude_users = None;

    m.stop_idle_session_usec = USEC_INFINITY;

    m.maintenance_time = None;
}

config_items! {
    fn logind_gperf_lookup(m: &mut Manager) {
        "Login.NAutoVTs": config_parse_n_autovts => m.n_autovts;
        "Login.ReserveVT": config_parse_unsigned => m.reserve_vt;
        "Login.KillUserProcesses": config_parse_bool => m.kill_user_processes;
        "Login.KillOnlyUsers": config_parse_strv => m.kill_only_users;
        "Login.KillExcludeUsers": config_parse_kill_exclude_users => m.kill_exclude_users;
        "Login.InhibitDelayMaxSec": config_parse_sec => m.inhibit_delay_max;
        "Login.UserStopDelaySec": config_parse_sec => m.user_stop_delay;
        "Login.SleepOperation": config_parse_handle_action_sleep => m.handle_action_sleep_mask;
        "Login.HandlePowerKey": config_parse_handle_action => m.handle_power_key;
        "Login.HandlePowerKeyLongPress": config_parse_handle_action => m.handle_power_key_long_press;
        "Login.HandleRebootKey": config_parse_handle_action => m.handle_reboot_key;
        "Login.HandleRebootKeyLongPress": config_parse_handle_action => m.handle_reboot_key_long_press;
        "Login.HandleSuspendKey": config_parse_handle_action => m.handle_suspend_key;
        "Login.HandleSuspendKeyLongPress": config_parse_handle_action => m.handle_suspend_key_long_press;
        "Login.HandleHibernateKey": config_parse_handle_action => m.handle_hibernate_key;
        "Login.HandleHibernateKeyLongPress": config_parse_handle_action => m.handle_hibernate_key_long_press;
        "Login.HandleLidSwitch": config_parse_handle_action => m.handle_lid_switch;
        "Login.HandleLidSwitchExternalPower": config_parse_handle_action_optional => m.handle_lid_switch_ep;
        "Login.HandleLidSwitchDocked": config_parse_handle_action => m.handle_lid_switch_docked;
        "Login.HandleSecureAttentionKey": config_parse_handle_action => m.handle_secure_attention_key;
        "Login.PowerKeyIgnoreInhibited": config_parse_bool => m.power_key_ignore_inhibited;
        "Login.SuspendKeyIgnoreInhibited": config_parse_bool => m.suspend_key_ignore_inhibited;
        "Login.HibernateKeyIgnoreInhibited": config_parse_bool => m.hibernate_key_ignore_inhibited;
        "Login.LidSwitchIgnoreInhibited": config_parse_bool => m.lid_switch_ignore_inhibited;
        "Login.RebootKeyIgnoreInhibited": config_parse_bool => m.reboot_key_ignore_inhibited;
        "Login.HoldoffTimeoutSec": config_parse_sec => m.holdoff_timeout_usec;
        "Login.IdleAction": config_parse_handle_action => m.idle_action;
        "Login.IdleActionSec": config_parse_sec => m.idle_action_usec;
        "Login.RuntimeDirectorySize": config_parse_tmpfs_size => m.runtime_dir_size;
        "Login.RuntimeDirectoryInodesMax": config_parse_iec_uint64 => m.runtime_dir_inodes;
        "Login.RemoveIPC": config_parse_bool => m.remove_ipc;
        "Login.InhibitorsMax": config_parse_uint64 => m.inhibitors_max;
        "Login.SessionsMax": config_parse_uint64 => m.sessions_max;
        "Login.DesignatedMaintenanceTime": config_parse_calendar => m.maintenance_time;
        "Login.UserTasksMax": config_parse_compat_user_tasks_max;
        "Login.StopIdleSessionSec": config_parse_sec_fix_0 => m.stop_idle_session_usec;
        "Login.WallMessages": config_parse_bool => m.wall_messages;
    }
}

pub fn manager_parse_config_file(m: &mut Manager) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/logind.conf",
        Some(&["Login"]),
        &config_item_perf_lookup(logind_gperf_lookup),
        ConfigParseFlags::WARN,
        m,
    )
    .map(drop)
}

pub fn manager_add_device(m: &mut Manager, sysfs: &str, master: bool) -> Result<DeviceId> {
    let Some(d) = m.devices.find(sysfs) else {
        return device_new(m, sysfs, master);
    };
    // The flag can be gained, but not lost.
    m[d].master |= master;
    Ok(d)
}

pub fn manager_add_seat(m: &mut Manager, id: &str) -> Result<SeatId> {
    match m.seats.find(id) {
        Some(s) => Ok(s),
        None => seat_new(m, id),
    }
}

pub fn manager_add_session(m: &mut Manager, id: &str) -> Result<SessionId> {
    match m.sessions.find(id) {
        Some(s) => Ok(s),
        None => session_new(m, id),
    }
}

pub fn manager_add_user(m: &mut Manager, ur: Rc<UserRecord>) -> Result<UserId> {
    match m.users.find(&ur.uid) {
        Some(u) => Ok(u),
        None => user_new(m, ur),
    }
}

pub fn manager_add_user_by_name(m: &mut Manager, name: &str) -> Result<UserId> {
    let ur = userdb_by_name(name, None, UserDBFlags::SUPPRESS_SHADOW)?;
    if !uid_is_valid(ur.uid) {
        return Err(Errno::ESRCH);
    }
    manager_add_user(m, Rc::new(ur))
}

pub fn manager_add_user_by_uid(m: &mut Manager, uid: u32) -> Result<UserId> {
    let ur = userdb_by_uid(uid, None, UserDBFlags::SUPPRESS_SHADOW)?;
    manager_add_user(m, Rc::new(ur))
}

pub fn manager_add_inhibitor(m: &mut Manager, id: &str) -> Result<InhibitorId> {
    match m.inhibitors.find(id) {
        Some(i) => Ok(i),
        None => inhibitor_new(m, id),
    }
}

/// Also returns whether the button is new.
pub fn manager_add_button(m: &mut Manager, name: &str) -> Result<(ButtonId, bool)> {
    match m.buttons.find(name) {
        Some(b) => Ok((b, false)),
        None => Ok((button_new(m, name)?, true)),
    }
}

pub fn manager_process_seat_device(m: &mut Manager, d: &SdDevice) -> Result {
    let syspath = d.syspath();

    if d.is_for_action(DeviceAction::Remove) || !d.has_current_tag("seat") {
        let Some(device) = m.devices.find(&syspath) else {
            return Ok(());
        };
        if let Some(seat) = m[device].seat {
            seat_add_to_gc_queue(m, seat);
        }
        device_free(m, device);
        return Ok(());
    }

    let sn = d.seat()?;
    if !seat_name_is_valid(&sn) {
        log_device_warning!(d, "Device with invalid seat name {sn} found, ignoring.");
        return Ok(());
    }

    let seat = m.seats.find(&sn);
    let master = d.has_current_tag("master-of-seat");

    // Devices of unknown seats that are not masters are of no interest.
    if !master && seat.is_none() {
        return Ok(());
    }

    let device = manager_add_device(m, &syspath, master)?;
    let seat = match seat {
        Some(seat) => seat,
        None => manager_add_seat(m, &sn).inspect_err(|_| {
            if m[device].seat.is_none() {
                device_free(m, device);
            }
        })?,
    };

    device_attach(m, device, seat);
    let _ = seat_start(m, seat);
    Ok(())
}

/// Returns the button if it is there afterwards, and whether it is new.
pub fn manager_process_button_device(
    m: &mut Manager,
    d: &SdDevice,
) -> Result<Option<(ButtonId, bool)>> {
    let sysname = d.sysname()?;

    if d.is_for_action(DeviceAction::Remove) || !d.has_current_tag("power-switch") {
        if let Some(b) = m.buttons.find(&sysname) {
            button_free(m, b);
        }
        return Ok(None);
    }

    let (b, is_new) = manager_add_button(m, &sysname)?;
    let sn = d.seat()?;
    button_set_seat(m, b, &sn);

    if button_open(m, b).is_err() {
        // Most likely it has no keys or switches relevant to us.
        button_free(m, b);
        return Ok(None);
    }
    Ok(Some((b, is_new)))
}

pub fn manager_get_session_by_pidref(m: &Manager, pid: &PidRef) -> Result<Option<SessionId>> {
    if !pidref_is_set(pid) {
        return Err(Errno::EINVAL);
    }
    if let Some(s) = manager_get_session_by_leader(m, pid)? {
        return Ok(Some(s));
    }
    Ok(cg_pidref_get_unit(pid)
        .ok()
        .and_then(|unit| m.session_units.get(&unit).copied()))
}

pub fn manager_get_session_by_leader(m: &Manager, pid: &PidRef) -> Result<Option<SessionId>> {
    if !pidref_is_set(pid) {
        return Err(Errno::EINVAL);
    }
    let sessions = m.sessions_by_leader.get(&pid.pid).map_or(&[][..], |l| l);
    let s = sessions
        .iter()
        .copied()
        .find(|s| pidref_equal(&m[*s].leader, pid));
    if s.is_some() {
        pidref_verify(pid)?;
    }
    Ok(s)
}

pub fn manager_get_user_by_pid(m: &Manager, pid: libc::pid_t) -> Result<Option<UserId>> {
    if !pid_is_valid(pid) {
        return Err(Errno::EINVAL);
    }
    Ok(cg_pid_get_slice(pid)
        .ok()
        .and_then(|unit| m.user_units.get(&unit).copied()))
}

/// What a group of sessions has as its idle hint, and since when.
pub struct IdleHint {
    idle: bool,
    ts: DualTimestamp,
    /// Whether a busy group is so since the first of its sessions is, or the last one.
    since_first: bool,
}

impl IdleHint {
    pub fn new(idle: bool, ts: DualTimestamp, since_first: bool) -> Self {
        Self {
            idle,
            ts,
            since_first,
        }
    }

    pub fn add(&mut self, (idle, ts): (bool, DualTimestamp)) {
        let later = ts.monotonic > self.ts.monotonic;
        let earlier = ts.monotonic < self.ts.monotonic;
        let replace = match (idle, self.idle) {
            (true, true) => later,
            (true, false) => false,
            (false, true) => true,
            (false, false) => {
                if self.since_first {
                    earlier
                } else {
                    later
                }
            }
        };
        if replace {
            self.ts = ts;
        }
        self.idle &= idle;
    }

    pub fn get(self) -> (bool, DualTimestamp) {
        (self.idle, self.ts)
    }
}

pub fn manager_get_idle_hint(m: &Manager) -> (bool, DualTimestamp) {
    let inhibited = manager_is_inhibited(
        m,
        InhibitWhat::IDLE,
        ManagerIsInhibitedFlags::empty(),
        UID_INVALID,
    )
    .is_some();
    // Not since the epoch, which would look like a very long time.
    let mut hint = IdleHint::new(!inhibited, m.init_ts, true);
    for (s, session) in m.sessions.iter() {
        if session.class.can_idle() {
            hint.add(session_get_idle_hint(m, s));
        }
    }
    hint.get()
}

pub fn manager_shall_kill(m: &Manager, user: &str) -> bool {
    match &m.kill_exclude_users {
        None if user == "root" => return false,
        Some(l) if strv_contains(l, user) => return false,
        _ => (),
    }
    if !m.kill_only_users.is_empty() {
        return strv_contains(&m.kill_only_users, user);
    }
    m.kill_user_processes
}

fn config_parse_n_autovts(c: &ParseContext<'_>, n: &mut u32) -> Result<bool> {
    let o = match safe_atou(c.rvalue) {
        Ok(o) => o,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse number of autovts, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if o > 15 {
        conf_log!(
            c,
            LOG_WARNING,
            "A maximum of 15 autovts are supported, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *n = o;
    Ok(false)
}

#[repr(C)]
#[derive(Default)]
struct VtStat {
    v_active: u16,
    v_signal: u16,
    v_state: u16,
}

nix::ioctl_read_bad!(vt_getstate, 0x5603, VtStat);

/// `vtnr` is at most 15, the kernel does not tell about others.
fn vt_is_busy(vtnr: u32) -> Result<bool> {
    // Not /dev/tty0, which is the foreground terminal, and busy as soon as it is open.
    let fd = open_terminal(
        "/dev/tty1",
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    )?;
    let mut vt_stat = VtStat::default();
    // SAFETY: the kernel fills in the structure.
    unsafe { vt_getstate(fd.as_raw_fd(), &raw mut vt_stat)? };
    Ok(vt_stat.v_state & 1 << vtnr != 0)
}

pub fn manager_spawn_autovt(m: &Manager, vtnr: u32) -> Result {
    if vtnr > m.n_autovts && vtnr != m.reserve_vt {
        return Ok(());
    }
    // The reserved terminal gets its getty in any case.
    if vtnr != m.reserve_vt && vt_is_busy(vtnr)? {
        return Err(Errno::EBUSY);
    }

    let name = format!("autovt@tty{vtnr}.service");
    bus_call_method(
        &m.bus()?,
        &BUS_SYSTEMD_MGR,
        "StartUnit",
        &(name.as_str(), "fail"),
    )
    .map_err(|e| log_bus_error!(LOG_ERR, e, "Failed to start {name}"))?;
    Ok(())
}

pub fn manager_is_lid_closed(m: &Manager) -> bool {
    m.buttons.iter().any(|(_, b)| b.lid_closed)
}

fn manager_is_docked(m: &Manager) -> bool {
    m.buttons.iter().any(|(_, b)| b.docked)
}

const EXTERNAL_DISPLAYS: &[&str] = &[
    "VGA-",
    "DVI-I-",
    "DVI-D-",
    // Upstream lacks a comma after the first of these two, so neither name is ever found.
    "DVI-A-Composite-",
    "SVIDEO-",
    "Component-",
    "DIN-",
    "DP-",
    "HDMI-A-",
    "HDMI-B-",
    "TV-",
];

fn manager_count_external_displays() -> Result<usize> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("drm", true);

    let mut n = 0;
    for d in e.devices() {
        // A connector has the graphics card as its parent, which is in the same subsystem.
        let Ok(p) = d.parent() else { continue };
        if !p.in_subsystem(&["drm"])? {
            continue;
        }

        // The type follows after the name of the card. Better to miss an external display than to never suspend.
        let nn = d.sysname()?;
        let Some((_, kind)) = nn.split_once('-') else {
            continue;
        };
        if !EXTERNAL_DISPLAYS.iter().any(|t| kind.starts_with(t)) {
            continue;
        }

        match d.sysattr_streq("enabled", "enabled") {
            Ok(false) | Err(Errno::ENOENT) => continue,
            Ok(true) => (),
            Err(e) => return Err(e),
        }

        // Anything but "disconnected" counts as connected.
        match d.sysattr_streq("status", "disconnected") {
            Ok(false) | Err(Errno::ENOENT) => n += 1,
            Ok(true) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

pub fn manager_is_docked_or_external_displays(m: &Manager) -> bool {
    if manager_is_docked(m) {
        log_debug!("System is docked.");
        return true;
    }
    match manager_count_external_displays() {
        Err(e) => {
            log_warning_errno!(e, "Display counting failed");
            false
        }
        Ok(0) => false,
        Ok(n) => {
            log_debug!("External ({n}) displays connected.");
            true
        }
    }
}

pub fn manager_is_on_external_power() -> bool {
    on_ac_power().unwrap_or_else(|e| {
        log_warning_errno!(e, "Failed to read AC power status");
        true
    })
}

pub fn manager_all_buttons_ignored(m: &Manager) -> bool {
    [
        m.handle_power_key,
        m.handle_power_key_long_press,
        m.handle_suspend_key,
        m.handle_suspend_key_long_press,
        m.handle_hibernate_key,
        m.handle_hibernate_key_long_press,
        m.handle_reboot_key,
        m.handle_reboot_key_long_press,
        m.handle_lid_switch,
        m.handle_lid_switch_ep.unwrap_or(HandleAction::Ignore),
        m.handle_lid_switch_docked,
        m.handle_secure_attention_key,
    ]
    .iter()
    .all(|a| *a == HandleAction::Ignore)
}

pub fn manager_read_efi_boot_loader_entries(m: &mut Manager) -> Result {
    if m.efi_boot_loader_entries_set {
        return Ok(());
    }
    match efi_loader_get_entries() {
        Ok(entries) => m.efi_boot_loader_entries = entries,
        Err(e) if e == Errno::ENOENT || errno_is_not_supported(e) => {
            log_debug_errno_field!(e, "Boot loader reported no entries.");
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine entries reported by boot loader"
            ));
        }
    }
    m.efi_boot_loader_entries_set = true;
    Ok(())
}

fn config_parse_kill_exclude_users(
    c: &ParseContext<'_>,
    users: &mut Option<Vec<String>>,
) -> Result<bool> {
    let mut l = users.clone().unwrap_or_default();
    if config_parse_strv(c, &mut l)? {
        *users = Some(l);
    }
    Ok(true)
}
