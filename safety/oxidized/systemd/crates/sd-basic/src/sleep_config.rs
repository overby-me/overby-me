//! `src/shared/sleep-config.c`: how the system may sleep, and whether it can.

use crate::conf_parser::{
    ConfigParseFlags, Disabled, ParseContext, config_item_perf_lookup, config_parse_bool,
    config_parse_sec, config_parse_standard_file_with_dropins, config_parse_strv,
    config_parse_tristate, config_parse_warn_compat,
};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::AT_FDCWD;
use crate::fileio::read_one_line_file;
use crate::hibernate_util::hibernation_is_safe;
use crate::string_util::string_contains_word_strv;
use crate::strv::{strv_contains, strv_new, strv_remove, strv_split_full};
use crate::time::{USEC_INFINITY, USEC_PER_HOUR, Usec, clock_supported};
use crate::{Errno, Result, config_items};
use nix::fcntl::AtFlags;
use nix::unistd::{AccessFlags, faccessat};

const DEFAULT_SUSPEND_ESTIMATION_USEC: Usec = USEC_PER_HOUR;

crate::string_table! {
    pub enum SleepOperation {
        Suspend = "suspend",
        Hibernate = "hibernate",
        HybridSleep = "hybrid-sleep",
        /// Made of others, so it has no configuration of its own.
        SuspendThenHibernate = "suspend-then-hibernate",
    }
}

/// `_SLEEP_OPERATION_CONFIG_MAX`
const CONFIG_MAX: usize = SleepOperation::SuspendThenHibernate as usize;

impl SleepOperation {
    pub fn is_hibernation(self) -> bool {
        matches!(self, Self::Hibernate | Self::HybridSleep)
    }

    fn default_states(self) -> &'static [&'static str] {
        match self {
            Self::Suspend => &["mem", "standby", "freeze"],
            _ => &["disk"],
        }
    }

    fn default_modes(self) -> &'static [&'static str] {
        match self {
            Self::Hibernate => &["platform", "shutdown"],
            Self::HybridSleep => &["suspend"],
            _ => &[],
        }
    }
}

#[derive(Debug)]
pub struct SleepConfig {
    pub allow: [bool; SleepOperation::COUNT],

    pub states: [Vec<String>; CONFIG_MAX],
    /// What to do after the image was written, for `/sys/power/disk`.
    pub modes: [Vec<String>; CONFIG_MAX],
    /// For `/sys/power/mem_sleep`.
    pub mem_modes: Vec<String>,

    pub hibernate_delay_usec: Usec,
    pub hibernate_on_ac_power: bool,
    pub suspend_estimation_usec: Usec,
}

#[derive(Default)]
struct Settings {
    allow: [Option<bool>; SleepOperation::COUNT],
    suspend_state: Vec<String>,
    /// The empty setting is not the default, but leaves the choice to the kernel.
    hibernate_mode: Option<Vec<String>>,
    mem_modes: Option<Vec<String>>,
    hibernate_delay_usec: Usec,
    hibernate_on_ac_power: bool,
    suspend_estimation_usec: Usec,
}

fn config_parse_sleep_mode(c: &ParseContext<'_>, modes: &mut Option<Vec<String>>) -> Result<bool> {
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
    *modes = Some(strv_split_full(c.rvalue, None, flags)?);
    Ok(true)
}

config_items! {
    fn sleep_items(s: &mut Settings) {
        "Sleep.AllowSuspend": config_parse_tristate => s.allow[SleepOperation::Suspend as usize];
        "Sleep.AllowHibernation": config_parse_tristate => s.allow[SleepOperation::Hibernate as usize];
        "Sleep.AllowSuspendThenHibernate":
            config_parse_tristate => s.allow[SleepOperation::SuspendThenHibernate as usize];
        "Sleep.AllowHybridSleep": config_parse_tristate => s.allow[SleepOperation::HybridSleep as usize];
        "Sleep.SuspendState": config_parse_strv => s.suspend_state;
        "Sleep.SuspendMode": config_parse_warn_compat, Disabled::Legacy as i32;
        "Sleep.HibernateState": config_parse_warn_compat, Disabled::Legacy as i32;
        "Sleep.HibernateMode": config_parse_sleep_mode => s.hibernate_mode;
        "Sleep.HybridSleepState": config_parse_warn_compat, Disabled::Legacy as i32;
        "Sleep.HybridSleepMode": config_parse_warn_compat, Disabled::Legacy as i32;
        "Sleep.MemorySleepMode": config_parse_sleep_mode => s.mem_modes;
        "Sleep.HibernateDelaySec": config_parse_sec => s.hibernate_delay_usec;
        "Sleep.HibernateOnACPower": config_parse_bool => s.hibernate_on_ac_power;
        "Sleep.SuspendEstimationSec": config_parse_sec => s.suspend_estimation_usec;
    }
}

fn sleep_config_validate_state_and_mode(sc: &mut SleepConfig) {
    let suspend_states = &mut sc.states[SleepOperation::Suspend as usize];
    // That would be hibernation without the checks whether resuming is possible.
    if strv_contains(suspend_states, "disk") {
        strv_remove(suspend_states, "disk");
        log_warning!(
            "Sleep state 'disk' is not supported by operation {}, ignoring.",
            SleepOperation::Suspend
        );
    }
    if strv_contains(&sc.modes[SleepOperation::Hibernate as usize], "suspend") {
        log_warning!(
            "Sleep mode 'suspend' should not be used by operation {}. Please use {} instead.",
            SleepOperation::Hibernate,
            SleepOperation::HybridSleep
        );
    }
}

pub fn parse_sleep_config() -> SleepConfig {
    let mut s = Settings {
        hibernate_delay_usec: USEC_INFINITY,
        hibernate_on_ac_power: true,
        ..Settings::default()
    };
    let _ = config_parse_standard_file_with_dropins(
        "systemd/sleep.conf",
        Some(&["Sleep"]),
        &config_item_perf_lookup(sleep_items),
        ConfigParseFlags::WARN,
        &mut s,
    );

    let [suspend, hibernate, hybrid_sleep, s2h] = s.allow;
    let (suspend, hibernate) = (suspend.unwrap_or(true), hibernate.unwrap_or(true));
    let both = suspend && hibernate;
    let states = |set: Vec<String>, operation: SleepOperation| {
        if set.is_empty() {
            strv_new(operation.default_states().iter().copied())
        } else {
            set
        }
    };
    let modes = |set: Option<Vec<String>>, operation: SleepOperation| {
        set.unwrap_or_else(|| strv_new(operation.default_modes().iter().copied()))
    };

    let mut sc = SleepConfig {
        allow: [
            suspend,
            hibernate,
            hybrid_sleep.unwrap_or(both),
            s2h.unwrap_or(both),
        ],
        states: [
            states(s.suspend_state, SleepOperation::Suspend),
            states(Vec::new(), SleepOperation::Hibernate),
            states(Vec::new(), SleepOperation::HybridSleep),
        ],
        modes: [
            Vec::new(),
            modes(s.hibernate_mode, SleepOperation::Hibernate),
            modes(None, SleepOperation::HybridSleep),
        ],
        mem_modes: s.mem_modes.unwrap_or_default(),
        hibernate_delay_usec: s.hibernate_delay_usec,
        hibernate_on_ac_power: s.hibernate_on_ac_power,
        suspend_estimation_usec: match s.suspend_estimation_usec {
            0 => DEFAULT_SUSPEND_ESTIMATION_USEC,
            usec => usec,
        },
    };
    sleep_config_validate_state_and_mode(&mut sc);
    sc
}

/// Whether the kernel looks at `/sys/power/mem_sleep` for this operation.
pub fn sleep_needs_mem_sleep(sc: &SleepConfig, operation: SleepOperation) -> bool {
    strv_contains(&sc.states[operation as usize], "mem")
        || strv_contains(&sc.modes[operation as usize], "suspend")
}

fn read_writable(path: &str) -> Result<String> {
    faccessat(AT_FDCWD, path, AccessFlags::W_OK, AtFlags::empty())
        .map_err(|e| log_debug_errno!(e, "{path} is not writable"))?;
    read_one_line_file(path).map_err(|e| log_debug_errno!(e, "Failed to read {path}"))
}

/// ENOMSG if there are no states.
pub fn sleep_state_supported<T: AsRef<str>>(states: &[T]) -> Result<bool> {
    if states.is_empty() {
        log_debug!("No sleep state configured.");
        return Err(Errno::ENOMSG);
    }
    let supported = read_writable("/sys/power/state")?;

    let states: Vec<&str> = states.iter().map(AsRef::as_ref).collect();
    let found = string_contains_word_strv(&supported, None, &states)
        .map_err(|e| log_debug_errno!(e, "Failed to parse /sys/power/state"))?;
    match found {
        Some(found) => log_debug!("Sleep state '{found}' is supported by kernel."),
        None => {
            log_debug!(
                "None of the configured sleep states are supported by kernel: {}",
                states.join(" ")
            );
        }
    }
    Ok(found.is_some())
}

pub fn sleep_mode_supported<T: AsRef<str>>(path: &str, modes: &[T]) -> Result<bool> {
    if modes.is_empty() {
        log_debug!("No sleep mode configured, using kernel default for {path}.");
        return Ok(true);
    }
    let supported = read_writable(path)?;

    let mut p = Some(supported.as_str());
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to parse {path}"))?
    {
        // The one that is set is in brackets.
        let mode = word
            .strip_prefix('[')
            .and_then(|w| w.strip_suffix(']'))
            .unwrap_or(&word);
        if strv_contains(modes, mode) {
            log_debug!("Sleep mode '{mode}' is supported by kernel ({path}).");
            return Ok(true);
        }
    }
    let joined: Vec<&str> = modes.iter().map(AsRef::as_ref).collect();
    log_debug!(
        "None of the configured modes are supported by kernel ({path}): {}",
        joined.join(" ")
    );
    Ok(false)
}

/// Why not, if it is not [`Supported`](Self::Supported).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepSupport {
    Supported,
    /// By `AllowSuspend=` and the like.
    Disabled,
    NotConfigured,
    StateOrModeNotSupported,
    ResumeNotSupported,
    /// `resume=` names a device that is no swap space.
    ResumeDeviceMissing,
    /// `resume_offset=` without `resume=`
    ResumeMisconfigured,
    NotEnoughSwapSpace,
    /// The kernel lacks CLOCK_BOOTTIME_ALARM.
    AlarmNotSupported,
}

fn s2h_supported(sc: &SleepConfig) -> Result<SleepSupport> {
    let s2h = SleepOperation::SuspendThenHibernate;
    if !clock_supported(libc::CLOCK_BOOTTIME_ALARM) {
        log_debug!("CLOCK_BOOTTIME_ALARM is not supported, can't perform {s2h}.");
        return Ok(SleepSupport::AlarmNotSupported);
    }
    for i in [SleepOperation::Suspend, SleepOperation::Hibernate] {
        let support = sleep_supported_internal(sc, i, false)?;
        if support != SleepSupport::Supported {
            log_debug!("Sleep operation {i} is not supported, can't perform {s2h}.");
            return Ok(support);
        }
    }
    Ok(SleepSupport::Supported)
}

fn sleep_supported_internal(
    sc: &SleepConfig,
    operation: SleepOperation,
    check_allowed: bool,
) -> Result<SleepSupport> {
    if check_allowed && !sc.allow[operation as usize] {
        log_debug!("Sleep operation {operation} is disabled by configuration.");
        return Ok(SleepSupport::Disabled);
    }
    if operation == SleepOperation::SuspendThenHibernate {
        return s2h_supported(sc);
    }

    match sleep_state_supported(&sc.states[operation as usize]) {
        Err(Errno::ENOMSG) => return Ok(SleepSupport::NotConfigured),
        Err(e) => return Err(e),
        Ok(false) => return Ok(SleepSupport::StateOrModeNotSupported),
        Ok(true) => (),
    }
    if sleep_needs_mem_sleep(sc, operation)
        && !sleep_mode_supported("/sys/power/mem_sleep", &sc.mem_modes)?
    {
        return Ok(SleepSupport::StateOrModeNotSupported);
    }
    if operation.is_hibernation() {
        if !sleep_mode_supported("/sys/power/disk", &sc.modes[operation as usize])? {
            return Ok(SleepSupport::StateOrModeNotSupported);
        }
        match hibernation_is_safe() {
            Ok(_) => (),
            Err(Errno::ENOTRECOVERABLE) => return Ok(SleepSupport::ResumeNotSupported),
            Err(Errno::ESTALE) => return Ok(SleepSupport::ResumeDeviceMissing),
            Err(Errno::ENOMEDIUM) => return Ok(SleepSupport::ResumeMisconfigured),
            Err(Errno::ENOSPC) => return Ok(SleepSupport::NotEnoughSwapSpace),
            Err(e) => return Err(e),
        }
    }
    Ok(SleepSupport::Supported)
}

pub fn sleep_supported_full(operation: SleepOperation) -> Result<SleepSupport> {
    sleep_supported_internal(&parse_sleep_config(), operation, true)
}

pub fn sleep_supported(operation: SleepOperation) -> Result<bool> {
    Ok(sleep_supported_full(operation)? == SleepSupport::Supported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_no_kernel_knows_is_not_supported() {
        assert_eq!(sleep_state_supported::<&str>(&[]), Err(Errno::ENOMSG));
        assert!(sleep_mode_supported::<&str>("/sys/power/disk", &[]).unwrap());
        // Without the permission to write there is only an error.
        assert_ne!(sleep_state_supported(&["no-such-state"]), Ok(true));
        assert_ne!(
            sleep_mode_supported("/sys/power/disk", &["no-such-mode"]),
            Ok(true)
        );
    }

    #[test]
    fn combined_operations_need_both_of_their_parts() {
        let sc = parse_sleep_config();
        assert_eq!(sc.modes[SleepOperation::Suspend as usize], [""; 0]);
        assert!(sleep_needs_mem_sleep(&sc, SleepOperation::HybridSleep));
        assert!(!sleep_needs_mem_sleep(&sc, SleepOperation::Hibernate));
        assert!(
            SleepOperation::HybridSleep.is_hibernation()
                && !SleepOperation::Suspend.is_hibernation()
        );
    }
}
