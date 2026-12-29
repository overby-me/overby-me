//! `src/systemctl/systemctl-logind.c`: asks logind to shut down or sleep, which can grant that to
//! unprivileged users through polkit.

use nix::unistd::{geteuid, getuid};
use sd_basic::ansi_color::on_tty;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::process_util::{pid_get_comm, pid_is_valid};
use sd_basic::sd_login::*;
use sd_basic::string_util::strna;
use sd_basic::time::{USEC_INFINITY, format_timestamp_style};
use sd_basic::user_util::uid_to_name;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno_field, log_info, log_warning, log_warning_errno_field,
};
use sd_bus::names::*;
use sd_bus::{Bus, Encode, RuntimeScope, Variant};
use sd_bus_shared::bus_locator::{
    BUS_LOGIN_MGR, bus_call_method, bus_get_property, bus_get_property_value,
};
use sd_bus_shared::bus_util::{BusTransport, bus_log_parse_error};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::start_unit::action_metadata;
use crate::systemctl::{Action, Context};
use crate::util::BusFocus;

// The flags of the methods of logind, see src/basic/login-util.h.
const SD_LOGIND_ROOT_CHECK_INHIBITORS: u64 = 1 << 0;
const SD_LOGIND_REBOOT_VIA_KEXEC: u64 = 1 << 1;
const SD_LOGIND_SOFT_REBOOT: u64 = 1 << 2;
const SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP: u64 = 1 << 3;
const SD_LOGIND_SKIP_INHIBITORS: u64 = 1 << 4;

fn action_verb(a: Action) -> &'static str {
    action_metadata(a).map_or("", |m| m.verb)
}

/// A failure is logged, but does not matter.
fn logind_set_wall_message(c: &Context, bus: &Bus) {
    let m = c.wall.join(" ");
    log_debug!(
        "{} wall message \"{m}\".",
        if c.dry_run { "Would set" } else { "Setting" }
    );
    if !c.dry_run
        && let Err(e) = bus_call_method(bus, &BUS_LOGIN_MGR, "SetWallMessage", &(m, !c.no_wall))
    {
        log_warning_errno_field!(e, "Failed to set wall message, ignoring: {e}");
    }
}

pub fn logind_reboot(c: &mut Context, a: Action) -> Result {
    let method = match a {
        Action::Poweroff => "PowerOff",
        Action::Reboot | Action::Kexec | Action::SoftReboot => "Reboot",
        Action::Halt => "Halt",
        Action::Suspend => "Suspend",
        Action::Hibernate => "Hibernate",
        Action::HybridSleep => "HybridSleep",
        Action::SuspendThenHibernate => "SuspendThenHibernate",
        Action::Sleep => "Sleep",
        _ => return Err(Errno::EINVAL),
    };

    let bus = c.acquire_bus_full(BusFocus::Full, true)?;
    c.polkit_agent_open_maybe();
    logind_set_wall_message(c, &bus);

    let method_with_flags = if a == Action::Sleep {
        method.to_owned()
    } else {
        format!("{method}WithFlags")
    };
    log_debug!(
        "{} org.freedesktop.login1.Manager {method_with_flags} dbus call.",
        if c.dry_run {
            "Would execute"
        } else {
            "Executing"
        }
    );
    if c.dry_run {
        return Ok(());
    }

    let unless = |variable: &str| getenv_bool(variable) != Ok(true);
    // An OS tree in /run/nextroot/ only counts if it is a mount point. If it was in the tmpfs of /run/
    // itself, it could never go away and every reboot would be a soft one.
    let nextroot = a == Action::Reboot
        && unless("SYSTEMCTL_SKIP_AUTO_SOFT_REBOOT")
        && path_is_mount_point("/run/nextroot").unwrap_or(false);
    let mut flags = 0;
    for (flag, set) in [
        (
            SD_LOGIND_ROOT_CHECK_INHIBITORS,
            c.check_inhibitors == Some(true),
        ),
        (SD_LOGIND_SKIP_INHIBITORS, c.check_inhibitors == Some(false)),
        (
            SD_LOGIND_REBOOT_VIA_KEXEC,
            a == Action::Kexec || (a == Action::Reboot && unless("SYSTEMCTL_SKIP_AUTO_KEXEC")),
        ),
        (SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP, nextroot),
        (SD_LOGIND_SOFT_REBOOT, a == Action::SoftReboot),
    ] {
        if set {
            flags |= flag;
        }
    }

    let mut r = bus_call_method(&bus, &BUS_LOGIN_MGR, &method_with_flags, &(flags,));
    // An older logind refuses flags that it does not know.
    for flag in [
        SD_LOGIND_SKIP_INHIBITORS,
        SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP,
    ] {
        if r.as_ref()
            .is_err_and(|e| e.has_name(SD_BUS_ERROR_INVALID_ARGS))
            && flags & flag != 0
        {
            flags &= !flag;
            r = bus_call_method(&bus, &BUS_LOGIN_MGR, &method_with_flags, &(flags,));
        }
    }
    let Err(e) = r else { return Ok(()) };

    if geteuid().is_root() && e.has_name(SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED) {
        return Err(log_error_errno_field!(
            e.errno(),
            "The current polkit policy does not allow root to ignore inhibitors without authentication in order to {}.\n\
             To allow this action, a new polkit rule is needed.\n\
             See /usr/share/polkit-1/rules.d/10-systemd-logind-root-ignore-inhibitors.rules.example.",
            action_verb(a)
        ));
    }
    let failed =
        |e: sd_bus::Error| log_error_errno_field!(e.errno(), "Call to {method} failed: {e}");
    if !e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) || a == Action::Sleep {
        return Err(failed(e));
    }

    // An even older one has methods without flags only.
    log_debug!("Method {method_with_flags} not available: {e}. Falling back to {method}");
    bus_call_method(&bus, &BUS_LOGIN_MGR, method, &(c.ask_password,))
        .map(drop)
        .map_err(failed)
}

/// Warns about users that are logged in, and returns how many there are.
fn check_sessions() -> usize {
    let mut n = 0;
    for s in sd_get_sessions().unwrap_or_default() {
        let s = Some(s.as_str());
        let Ok(uid) = sd_session_get_uid(s) else {
            continue;
        };
        if uid == getuid().as_raw()
            || sd_session_get_class(s).as_deref() != Ok("user")
            || !matches!(
                sd_session_get_type(s).as_deref(),
                Ok("x11" | "wayland" | "tty" | "mir")
            )
        {
            continue;
        }
        let on = sd_session_get_tty(s)
            .or_else(|_| sd_session_get_seat(s))
            .or_else(|_| sd_session_get_service(s))
            .ok();
        log_warning!(
            "User {} is logged in on {}.",
            uid_to_name(uid),
            strna(on.as_deref())
        );
        n += 1;
    }
    n
}

/// EPERM if somebody does not want the system to go down.
pub fn logind_check_inhibitors(c: &mut Context, a: Action) -> Result {
    if c.check_inhibitors == Some(false)
        || c.force > 0
        || c.when > 0
        || (c.check_inhibitors.is_none() && !on_tty())
        || c.transport != BusTransport::Local
    {
        return Ok(());
    }

    let root = geteuid().is_root();
    let bus = match c.acquire_bus_full(BusFocus::Full, true) {
        // Without a bus, e.g. on the emergency console, root is not kept from anything.
        Err(e) if root && (errno_is_disconnect(e) || e == Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    // No logind, no inhibitors.
    let Ok(reply) = bus_call_method(&bus, &BUS_LOGIN_MGR, "ListInhibitors", &()) else {
        return Ok(());
    };

    let lock = match a {
        Action::Halt | Action::Poweroff | Action::Reboot | Action::Kexec => "shutdown",
        _ => "sleep",
    };
    let mut n = 0;
    let inhibitors = reply
        .read::<Vec<(&str, &str, &str, &str, u32, u32)>>()
        .map_err(bus_log_parse_error)?;
    for (what, who, why, mode, uid, pid) in inhibitors {
        match mode {
            "block" => {}
            // Weak ones are only for other unprivileged users.
            "block-weak" if !root && geteuid().as_raw() != uid && on_tty() => {}
            _ => continue,
        }
        if !pid_is_valid(pid as libc::pid_t) {
            return Err(log_error_synthetic!(
                Errno::ERANGE,
                "Invalid PID {}.",
                pid as libc::pid_t
            ));
        }
        if !what.split(':').any(|w| w == lock) {
            continue;
        }
        let comm = pid_get_comm(pid as libc::pid_t).ok();
        log_warning!(
            "Operation inhibited by \"{who}\" (PID {pid} \"{}\", user {}), reason is \"{why}\".",
            strna(comm.as_deref()),
            uid_to_name(uid)
        );
        n += 1;
    }

    // Root respects inhibitors, but not sessions unless asked to.
    if c.check_inhibitors.is_none() && n == 0 && root {
        return Ok(());
    }
    n += check_sessions();
    if n == 0 {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "Please retry operation after closing inhibitors and logging out other users.\n\
         'systemd-inhibit' can be used to list active inhibitors.\n\
         Alternatively, ignore inhibitors and users with 'systemctl {} -i'.",
        action_verb(a)
    ))
}

fn set_reboot_to<T: Encode>(c: &mut Context, method: &str, value: T, message: &str) -> Result {
    let bus = c.acquire_bus(BusFocus::Full)?;
    bus_call_method(&bus, &BUS_LOGIN_MGR, method, &(value,))
        .map(drop)
        .map_err(|e| log_error_errno_field!(e.errno(), "{message}: {e}"))
}

pub fn prepare_firmware_setup(c: &mut Context) -> Result {
    if !c.firmware_setup {
        return Ok(());
    }
    set_reboot_to(
        c,
        "SetRebootToFirmwareSetup",
        true,
        "Cannot indicate to EFI to boot into setup mode",
    )
}

pub fn prepare_boot_loader_menu(c: &mut Context) -> Result {
    let menu = c.boot_loader_menu;
    if menu == USEC_INFINITY {
        return Ok(());
    }
    let message = "Cannot indicate to boot loader to enter boot loader entry menu";
    set_reboot_to(c, "SetRebootToBootLoaderMenu", menu, message)
}

pub fn prepare_boot_loader_entry(c: &mut Context) -> Result {
    let Some(entry) = c.boot_loader_entry.clone() else {
        return Ok(());
    };
    let message = format!("Cannot set boot into loader entry '{entry}'");
    set_reboot_to(c, "SetRebootToBootLoaderEntry", entry, &message)
}

pub fn logind_schedule_shutdown(c: &mut Context, a: Action) -> Result {
    let bus = c.acquire_bus(BusFocus::Full)?;
    let action = action_verb(a);
    if action.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Scheduling not supported for this action."
        ));
    }
    let action = format!("{}{action}", if c.dry_run { "dry-" } else { "" });

    logind_set_wall_message(c, &bus);
    bus_call_method(&bus, &BUS_LOGIN_MGR, "ScheduleShutdown", &(action, c.when)).map_err(|e| {
        log_warning_errno_field!(e, "Failed to schedule shutdown: {e}");
        e.errno()
    })?;
    if !c.quiet {
        let _ = logind_show_shutdown(c);
    }
    Ok(())
}

pub fn logind_cancel_shutdown(c: &mut Context) -> Result {
    let bus = c.acquire_bus(BusFocus::Full)?;
    logind_set_wall_message(c, &bus);
    bus_call_method(&bus, &BUS_LOGIN_MGR, "CancelScheduledShutdown", &())
        .map(drop)
        .map_err(|e| {
            log_warning_errno_field!(
                e,
                "Failed to talk to logind, shutdown hasn't been cancelled: {e}"
            );
            e.errno()
        })
}

pub fn logind_show_shutdown(c: &mut Context) -> Result {
    let bus = c.acquire_bus(BusFocus::Full)?;
    let reply = bus_get_property(&bus, &BUS_LOGIN_MGR, "ScheduledShutdown").map_err(|e| {
        log_error_errno_field!(e.errno(), "Failed to query scheduled shutdown: {e}")
    })?;
    let Variant((action, elapse)) = reply.read::<Variant<(&str, u64)>>()?;
    if action.is_empty() {
        let level = if c.quiet { LOG_DEBUG } else { LOG_ERR };
        return Err(log_full_synthetic!(
            level,
            Errno::ENODATA,
            "No scheduled shutdown."
        ));
    }

    let pretty_action = match action {
        "halt" | "poweroff" | "exit" => "Shutdown",
        "kexec" => "Reboot via kexec",
        "reboot" => "Reboot",
        _ => action,
    };
    let when = format_timestamp_style(elapse, c.timestamp_style).unwrap_or_default();
    if matches!(c.action, Action::Systemctl | Action::SystemctlShowShutdown) {
        log_info!(
            "{pretty_action} scheduled for {when}, use 'systemctl {action} --when=cancel' to cancel."
        );
    } else {
        log_info!("{pretty_action} scheduled for {when}, use 'shutdown -c' to cancel.");
    }
    Ok(())
}

pub fn help_boot_loader_entry(c: &mut Context) -> Result {
    // This comes before the options are checked. Boot entries are something of the system only.
    c.runtime_scope = RuntimeScope::System;
    if c.transport == BusTransport::Capsule {
        c.host = None;
        c.transport = BusTransport::Local;
    }

    let bus = c.acquire_bus(BusFocus::Full)?;
    let l: Vec<String> = bus_get_property_value(&bus, &BUS_LOGIN_MGR, "BootLoaderEntries")
        .map_err(|e| {
            log_error_errno_field!(e.errno(), "Failed to enumerate boot loader entries: {e}")
        })?;
    if l.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENODATA,
            "No boot loader entries discovered."
        ));
    }
    l.iter().for_each(|i| println!("{i}"));
    Ok(())
}
