//! `src/login/logind-action.c`: what keys, the lid and idling lead to.

use std::fmt;

use sd_basic::conf_parser::{ParseContext, config_parse_enum};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::pidref_get_comm;
use sd_basic::sd_messages::{
    SD_MESSAGE_FACTORY_RESET, SD_MESSAGE_SECURE_ATTENTION_KEY_PRESS, SD_MESSAGE_SHUTDOWN,
};
use sd_basic::sleep_config::{SleepOperation, sleep_supported};
use sd_basic::special::*;
use sd_basic::string_util::strna;
use sd_basic::strv::strv_split_full;
use sd_basic::user_util::{UID_INVALID, uid_to_name};
use sd_basic::{
    Errno, Result, conf_log, conf_log_errno, log_debug, log_full, log_info, log_notice, log_struct,
    log_warning, log_warning_errno, string_table,
};
use sd_bus::ObjectPath;
use sd_bus_shared::bus_unit_util::unit_load_state;

use crate::log_bus_error;
use crate::logind::Manager;
use crate::logind_dbus::bus_manager_shutdown_or_sleep_now_or_later;
use crate::logind_inhibit::{
    InhibitWhat, ManagerIsInhibitedFlags, inhibit_what_to_string, manager_is_inhibited,
};
use crate::logind_seat_dbus::seat_bus_path;
use crate::logind_session_dbus::session_send_lock_all;

string_table! {
    /// The names are part of the interface, they are in the metadata that PrepareForShutdownWithMetadata() carries.
    pub enum HandleAction {
        Ignore = "ignore",
        Poweroff = "poweroff",
        Reboot = "reboot",
        Halt = "halt",
        Kexec = "kexec",
        SoftReboot = "soft-reboot",
        Suspend = "suspend",
        Hibernate = "hibernate",
        HybridSleep = "hybrid-sleep",
        SuspendThenHibernate = "suspend-then-hibernate",
        /// Whichever of the others suits best.
        Sleep = "sleep",
        SecureAttentionKey = "secure-attention-key",
        Lock = "lock",
        FactoryReset = "factory-reset",
    }
}

impl HandleAction {
    pub fn is_shutdown(self) -> bool {
        matches!(
            self,
            Self::Poweroff | Self::Reboot | Self::Halt | Self::Kexec | Self::SoftReboot
        )
    }

    pub fn is_sleep(self) -> bool {
        matches!(
            self,
            Self::Suspend
                | Self::Hibernate
                | Self::HybridSleep
                | Self::SuspendThenHibernate
                | Self::Sleep
        )
    }

    /// `handle_action_verb_to_string()`: what the system does then, for messages.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Ignore => "do nothing",
            Self::Poweroff => "power off",
            Self::Reboot => "reboot",
            Self::Halt => "halt",
            Self::Kexec => "kexec",
            Self::SoftReboot => "soft-reboot",
            Self::Suspend => "suspend",
            Self::Hibernate => "hibernate",
            Self::HybridSleep => "hybrid sleep",
            Self::SuspendThenHibernate => "suspend and later hibernate",
            Self::Sleep => "sleep",
            Self::FactoryReset => "perform a factory reset",
            Self::Lock => "be locked",
            Self::SecureAttentionKey => "handle the secure attention key",
        }
    }
}

/// Which of the sleep operations `Sleep` may choose from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HandleActionSleepMask(u32);

impl HandleActionSleepMask {
    const EMPTY: Self = Self(0);

    fn contains(self, action: HandleAction) -> bool {
        self.0 & 1 << action as u32 != 0
    }

    fn insert(&mut self, action: HandleAction) {
        self.0 |= 1 << action as u32;
    }
}

impl Default for HandleActionSleepMask {
    fn default() -> Self {
        let mut mask = Self::EMPTY;
        for a in [
            HandleAction::SuspendThenHibernate,
            HandleAction::Suspend,
            HandleAction::Hibernate,
        ] {
            mask.insert(a);
        }
        mask
    }
}

impl fmt::Debug for HandleActionSleepMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(handle_action_get_enabled_sleep_actions(*self))
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct HandleActionData {
    pub handle: HandleAction,
    pub target: &'static str,
    pub inhibit_what: InhibitWhat,
    pub polkit_action: &'static str,
    pub polkit_action_multiple_sessions: &'static str,
    pub polkit_action_ignore_inhibit: &'static str,
    pub sleep_operation: Option<SleepOperation>,
    pub message_id: Option<&'static str>,
    pub message: Option<&'static str>,
    pub log_verb: Option<&'static str>,
}

macro_rules! handle_actions {
    ($($name:ident: $handle:ident $target:ident $what:ident $polkit:literal $sleep:expr,
       $message_id:expr, $message:expr, $verb:expr;)*) => {
        $(static $name: HandleActionData = HandleActionData {
            handle: HandleAction::$handle,
            target: $target,
            inhibit_what: InhibitWhat::$what,
            polkit_action: concat!("org.freedesktop.login1.", $polkit),
            polkit_action_multiple_sessions: concat!("org.freedesktop.login1.", $polkit, "-multiple-sessions"),
            polkit_action_ignore_inhibit: concat!("org.freedesktop.login1.", $polkit, "-ignore-inhibit"),
            sleep_operation: $sleep,
            message_id: $message_id,
            message: $message,
            log_verb: $verb,
        };)*

        /// `None` for what does not end with a unit to start.
        pub fn handle_action_lookup(action: HandleAction) -> Option<&'static HandleActionData> {
            match action {
                $(HandleAction::$handle => Some(&$name),)*
                HandleAction::FactoryReset => Some(&FACTORY_RESET),
                _ => None,
            }
        }
    };
}

handle_actions! {
    POWEROFF: Poweroff SPECIAL_POWEROFF_TARGET SHUTDOWN "power-off" None,
        Some(SD_MESSAGE_SHUTDOWN), Some("System is powering down"), Some("power-off");
    REBOOT: Reboot SPECIAL_REBOOT_TARGET SHUTDOWN "reboot" None,
        Some(SD_MESSAGE_SHUTDOWN), Some("System is rebooting"), Some("reboot");
    HALT: Halt SPECIAL_HALT_TARGET SHUTDOWN "halt" None,
        Some(SD_MESSAGE_SHUTDOWN), Some("System is halting"), Some("halt");
    KEXEC: Kexec SPECIAL_KEXEC_TARGET SHUTDOWN "reboot" None,
        Some(SD_MESSAGE_SHUTDOWN), Some("System is rebooting with kexec"), Some("kexec");
    SOFT_REBOOT: SoftReboot SPECIAL_SOFT_REBOOT_TARGET SHUTDOWN "reboot" None,
        Some(SD_MESSAGE_SHUTDOWN), Some("System userspace is rebooting"), Some("soft-reboot");
    SUSPEND: Suspend SPECIAL_SUSPEND_TARGET SLEEP "suspend" Some(SleepOperation::Suspend),
        None, None, None;
    HIBERNATE: Hibernate SPECIAL_HIBERNATE_TARGET SLEEP "hibernate" Some(SleepOperation::Hibernate),
        None, None, None;
    HYBRID_SLEEP: HybridSleep SPECIAL_HYBRID_SLEEP_TARGET SLEEP "hibernate" Some(SleepOperation::HybridSleep),
        None, None, None;
    SUSPEND_THEN_HIBERNATE: SuspendThenHibernate SPECIAL_SUSPEND_THEN_HIBERNATE_TARGET SLEEP "hibernate"
        Some(SleepOperation::SuspendThenHibernate), None, None, None;
}

/// Not to be inhibited, and never asked for by a client, so there are no names for polkit either.
static FACTORY_RESET: HandleActionData = HandleActionData {
    handle: HandleAction::FactoryReset,
    target: SPECIAL_FACTORY_RESET_TARGET,
    inhibit_what: InhibitWhat::empty(),
    polkit_action: "",
    polkit_action_multiple_sessions: "",
    polkit_action_ignore_inhibit: "",
    sleep_operation: None,
    message_id: Some(SD_MESSAGE_FACTORY_RESET),
    message: Some("System is performing factory reset"),
    log_verb: None,
};

/// First those that use no power sooner or later, and hibernation last, since that takes a while. Hybrid sleep has to be
/// chosen by the user, and would never be tried if it came after suspend, which it includes.
const SLEEP_ACTIONS: [HandleAction; 4] = [
    HandleAction::SuspendThenHibernate,
    HandleAction::HybridSleep,
    HandleAction::Suspend,
    HandleAction::Hibernate,
];

pub fn handle_action_get_enabled_sleep_actions(mask: HandleActionSleepMask) -> Vec<&'static str> {
    SLEEP_ACTIONS
        .into_iter()
        .filter(|a| mask.contains(*a))
        .map(HandleAction::as_str)
        .collect()
}

fn handle_action_sleep_supported(action: HandleAction) -> bool {
    let operation = handle_action_lookup(action).and_then(|a| a.sleep_operation);
    operation.is_some_and(|o| sleep_supported(o) == Ok(true))
}

pub fn handle_action_sleep_select(m: &Manager) -> Option<HandleAction> {
    let bus = m.bus().ok()?;
    SLEEP_ACTIONS
        .into_iter()
        .filter(|a| m.handle_action_sleep_mask.contains(*a))
        .find(|a| {
            handle_action_sleep_supported(*a)
                && handle_action_lookup(*a)
                    .is_some_and(|a| unit_load_state(&bus, a.target).is_ok_and(|s| s == "loaded"))
        })
}

fn progress_message(handle: HandleAction) -> &'static str {
    match handle {
        HandleAction::Poweroff => "Powering off...",
        HandleAction::Reboot => "Rebooting...",
        HandleAction::Halt => "Halting...",
        HandleAction::Kexec => "Rebooting via kexec...",
        HandleAction::SoftReboot => "Rebooting userspace...",
        HandleAction::Suspend => "Suspending...",
        HandleAction::Hibernate => "Hibernating...",
        HandleAction::HybridSleep => "Hibernating and suspending...",
        HandleAction::SuspendThenHibernate => "Suspending, then hibernating...",
        HandleAction::FactoryReset => "Performing factory reset...",
        _ => "",
    }
}

/// "UID 0/root, PID 1/systemd"
pub fn describe_uid_pid(uid: u32, pid: &PidRef) -> String {
    let comm = pidref_get_comm(pid).ok();
    format!(
        "UID {uid}/{}, PID {}/{}",
        uid_to_name(uid),
        pid.pid,
        strna(comm.as_deref())
    )
}

fn handle_action_execute(
    m: &mut Manager,
    handle: HandleAction,
    ignore_inhibited: bool,
    is_edge: bool,
) -> Result {
    if let Some(delayed) = m.delayed_action {
        log_debug!(
            "Action {} already in progress, ignoring requested {handle} operation.",
            delayed.handle
        );
        return Err(Errno::EALREADY);
    }
    let a = handle_action_lookup(handle).ok_or(Errno::EINVAL)?;

    if !a.inhibit_what.is_empty()
        && !ignore_inhibited
        && let Some(i) = manager_is_inhibited(
            m,
            a.inhibit_what,
            ManagerIsInhibitedFlags::empty(),
            UID_INVALID,
        )
    {
        let offending = &m[i.offending];
        // The lid is looked at again and again, saying it once is enough.
        log_full!(
            if is_edge { LOG_ERR } else { LOG_DEBUG },
            "Refusing {handle} operation, {} is inhibited by {}.",
            inhibit_what_to_string(a.inhibit_what).unwrap_or_default(),
            describe_uid_pid(offending.uid, &offending.pid)
        );
        return if is_edge { Err(Errno::EPERM) } else { Ok(()) };
    }

    log_info!("{}", progress_message(handle));
    bus_manager_shutdown_or_sleep_now_or_later(m, a)
        .map_err(|e| log_bus_error!(LOG_ERR, e, "Failed to execute {handle} operation"))
}

fn handle_action_sleep_execute(
    m: &mut Manager,
    mut handle: HandleAction,
    ignore_inhibited: bool,
    is_edge: bool,
) -> Result {
    if handle == HandleAction::Sleep {
        let Some(a) = handle_action_sleep_select(m) else {
            log_warning!("None of the configured sleep operations are supported, ignoring.");
            return Err(Errno::EOPNOTSUPP);
        };
        return handle_action_sleep_execute(m, a, ignore_inhibited, is_edge);
    }

    let mut supported = handle_action_sleep_supported(handle);
    if !supported && handle != HandleAction::Suspend {
        supported = sleep_supported(SleepOperation::Suspend) == Ok(true);
        if supported {
            log_notice!(
                "Requested {handle} operation is not supported, using regular suspend instead."
            );
            handle = HandleAction::Suspend;
        }
    }
    if !supported {
        log_warning!("Requested {handle} operation not supported, ignoring.");
        return Err(Errno::EOPNOTSUPP);
    }
    handle_action_execute(m, handle, ignore_inhibited, is_edge)
}

fn manager_handle_action_secure_attention_key(m: &Manager, is_edge: bool, seat: Option<&str>) {
    let Some(seat) = seat.filter(|_| is_edge) else {
        return;
    };
    let Some(o) = m.seats.find(seat) else { return };
    let p = seat_bus_path(&m[o]);

    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_SECURE_ATTENTION_KEY_PRESS, "SEAT_ID" => seat],
        "Secure Attention Key sequence pressed on seat {seat}"
    );
    let r = m.bus().and_then(|bus| {
        bus.emit_signal(
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "SecureAttentionKey",
            &(seat, ObjectPath::new(p.as_str())),
        )
    });
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to emit SecureAttentionKey signal, ignoring");
    }
}

/// `inhibit_key` is what caused it, nothing for being idle. `is_edge` is false if that is not new.
pub fn manager_handle_action(
    m: &mut Manager,
    inhibit_key: InhibitWhat,
    action: HandleAction,
    ignore_inhibited: bool,
    is_edge: bool,
    action_seat: Option<&str>,
) -> Result {
    let key = inhibit_what_to_string(inhibit_key);
    if action == HandleAction::Ignore {
        log_debug!(
            "Handling of {} ({}) is disabled, taking no action.",
            key.as_deref().unwrap_or("idle timeout"),
            if is_edge { "edge" } else { "level" }
        );
        return Ok(());
    }

    // Docking stations need a while after a start or resume until we know which displays there are.
    if inhibit_key == InhibitWhat::HANDLE_LID_SWITCH && m.lid_switch_ignore_event_source.is_some() {
        log_debug!("Ignoring lid switch request, system startup or resume too close.");
        return Ok(());
    }

    if let Some(key) = key
        && manager_is_inhibited(
            m,
            inhibit_key,
            ManagerIsInhibitedFlags::IGNORE_INACTIVE,
            UID_INVALID,
        )
        .is_some()
    {
        log_debug!("Refusing {action} operation, {key} is inhibited.");
        return Ok(());
    }

    match action {
        HandleAction::Lock => {
            if is_edge {
                log_info!("Locking sessions...");
                let _ = session_send_lock_all(m, true);
            }
            Ok(())
        }
        HandleAction::SecureAttentionKey => {
            manager_handle_action_secure_attention_key(m, is_edge, action_seat);
            Ok(())
        }
        _ if action.is_sleep() => handle_action_sleep_execute(m, action, ignore_inhibited, is_edge),
        _ => handle_action_execute(m, action, ignore_inhibited, is_edge),
    }
}

pub fn config_parse_handle_action(c: &ParseContext<'_>, action: &mut HandleAction) -> Result<bool> {
    config_parse_enum(c, action, HandleAction::from_string)
}

/// For a setting that by default has the value of another one.
pub fn config_parse_handle_action_optional(
    c: &ParseContext<'_>,
    action: &mut Option<HandleAction>,
) -> Result<bool> {
    config_parse_enum(c, action, |s| HandleAction::from_string(s).map(Some))
}

pub fn config_parse_handle_action_sleep(
    c: &ParseContext<'_>,
    mask: &mut HandleActionSleepMask,
) -> Result<bool> {
    *mask = HandleActionSleepMask::EMPTY;
    for action in strv_split_full(
        c.rvalue,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
    )? {
        match HandleAction::from_string(&action) {
            None => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse SleepOperation '{action}', ignoring"
                );
            }
            Some(a) if !a.is_sleep() || a == HandleAction::Sleep => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "HandleAction '{action}' is not a sleep operation, ignoring"
                );
            }
            Some(a) => mask.insert(a),
        }
    }
    if *mask == HandleActionSleepMask::EMPTY {
        *mask = HandleActionSleepMask::default();
    }
    Ok(true)
}
