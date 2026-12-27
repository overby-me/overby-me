//! `src/core/emergency-action.c`: what happens to the whole system if a unit
//! fails or a job times out.

use bitflags::bitflags;
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL};
use sd_basic::exit_status::EXIT_EXCEPTION;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::reboot_util::{raw_reboot, update_reboot_parameter_and_warn};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::special::{
    SPECIAL_EXIT_TARGET, SPECIAL_HALT_TARGET, SPECIAL_KEXEC_TARGET, SPECIAL_POWEROFF_TARGET,
    SPECIAL_REBOOT_TARGET, SPECIAL_SHUTDOWN_TARGET, SPECIAL_SOFT_REBOOT_TARGET,
};
use sd_basic::unit_def::JobMode;
use sd_basic::virt::in_container;
use sd_basic::{
    Errno, Result, log_full, log_info, log_notice, log_warning, log_warning_errno, string_table,
};

use crate::job::JobType;
use crate::manager::{
    Manager, ManagerObjective, manager_add_job_by_name_or_warn, manager_status_printf,
};
use crate::unit::{StatusType, unit_active_or_pending};

string_table! {
    pub enum EmergencyAction {
        None = "none",
        Exit = "exit",
        ExitForce = "exit-force",
        Reboot = "reboot",
        RebootForce = "reboot-force",
        RebootImmediate = "reboot-immediate",
        Poweroff = "poweroff",
        PoweroffForce = "poweroff-force",
        PoweroffImmediate = "poweroff-immediate",
        SoftReboot = "soft-reboot",
        SoftRebootForce = "soft-reboot-force",
        Kexec = "kexec",
        KexecForce = "kexec-force",
        Halt = "halt",
        HaltForce = "halt-force",
        HaltImmediate = "halt-immediate",
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct EmergencyActionFlags: u32 {
        const IS_WATCHDOG = 1 << 0;
        const WARN = 1 << 1;
        const SLEEP_5S = 1 << 2;
        const IS_FAILURE = 1 << 3;
    }
}

/// The last one that a user manager knows.
const LAST_USER_ACTION: EmergencyAction = EmergencyAction::ExitForce;

fn log_and_status(
    m: &mut Manager,
    action: EmergencyAction,
    flags: EmergencyActionFlags,
    message: &str,
    reason: &str,
) {
    use EmergencyAction as A;

    let warn = flags.contains(EmergencyActionFlags::WARN);
    log_full!(
        if warn { LOG_WARNING } else { LOG_DEBUG },
        "{message}: {reason}"
    );

    // So that the message can be read. Only if this ends the event loop: a
    // regular shutdown has to go on meanwhile.
    let do_sleep = flags.contains(EmergencyActionFlags::WARN | EmergencyActionFlags::SLEEP_5S)
        && matches!(
            action,
            A::ExitForce
                | A::RebootForce
                | A::RebootImmediate
                | A::PoweroffForce
                | A::PoweroffImmediate
                | A::SoftRebootForce
                | A::KexecForce
        );
    if warn {
        manager_status_printf(
            m,
            StatusType::Emergency,
            Some(&format!("{ANSI_HIGHLIGHT_RED}  !!  {ANSI_NORMAL}")),
            &format!(
                "{message}: {reason}{}",
                if do_sleep { ", proceeding in 5s" } else { "" }
            ),
        );
    }
    if do_sleep {
        // Unlike std::thread::sleep(), a signal cuts this short.
        nix::unistd::sleep(5);
    }
}

fn start_target(m: &mut Manager, name: &str) {
    let _ = manager_add_job_by_name_or_warn(m, JobType::Start, name, JobMode::ReplaceIrreversibly);
}

fn reboot_now(cmd: i32) {
    let _ = raw_reboot(cmd, None);
}

fn set_return_value(m: &mut Manager, flags: EmergencyActionFlags, exit_status: Option<u8>) {
    if let Some(exit_status) = exit_status {
        m.return_value = exit_status;
    } else if flags.contains(EmergencyActionFlags::IS_FAILURE) && m.return_value == 0 {
        // There is nothing to pass on, but it must not look like a success.
        // What SetExitCode() set explicitly stays.
        m.return_value = EXIT_EXCEPTION as u8;
    }
}

/// Without `exit_status` there is none to pass on for the `Exit` actions.
pub fn emergency_action(
    m: &mut Manager,
    action: EmergencyAction,
    flags: EmergencyActionFlags,
    reboot_arg: Option<&str>,
    exit_status: Option<u8>,
    reason: &str,
) {
    use EmergencyAction as A;

    if action == A::None {
        return;
    }

    if matches!(
        action,
        A::Reboot | A::SoftReboot | A::Poweroff | A::Exit | A::Kexec | A::Halt
    ) && m
        .unit(SPECIAL_SHUTDOWN_TARGET)
        .is_some_and(|u| unit_active_or_pending(m, u))
    {
        log_notice!("Shutdown is already active. Skipping emergency action request {action}.");
        return;
    }

    if flags.contains(EmergencyActionFlags::IS_WATCHDOG) && !m.service_watchdogs {
        log_warning!("Watchdog disabled! Not acting on: {reason}");
        return;
    }

    // Exiting is not possible for the init process of a real system.
    let can_exit = |m: &Manager| m.is_user() || in_container();
    let action = match action {
        A::Exit | A::ExitForce => {
            set_return_value(m, flags, exit_status);
            if can_exit(m) {
                action
            } else if action == A::Exit {
                log_notice!("Doing \"poweroff\" action instead of an \"exit\" emergency action.");
                A::Poweroff
            } else {
                log_notice!(
                    "Doing \"poweroff-force\" action instead of an \"exit-force\" emergency action."
                );
                A::PoweroffForce
            }
        }
        action => action,
    };

    let message = match action {
        A::None => return,
        A::Exit => "Exiting",
        A::ExitForce => "Exiting immediately",
        A::Reboot => "Rebooting",
        A::RebootForce => "Forcibly rebooting",
        A::RebootImmediate => "Rebooting immediately",
        A::Poweroff => "Powering off",
        A::PoweroffForce => "Forcibly powering off",
        A::PoweroffImmediate => "Powering off immediately",
        A::SoftReboot => "Soft-rebooting",
        A::SoftRebootForce => "Forcibly soft-rebooting",
        A::Kexec => "Executing kexec",
        A::KexecForce => "Forcibly executing kexec",
        A::Halt => "Halting",
        A::HaltForce => "Forcibly halting",
        A::HaltImmediate => "Halting immediately",
    };
    log_and_status(m, action, flags, message, reason);

    match action {
        A::None => {}
        A::Exit => start_target(m, SPECIAL_EXIT_TARGET),
        A::ExitForce => m.objective = ManagerObjective::Exit,
        A::Reboot => {
            let _ = update_reboot_parameter_and_warn(reboot_arg, true);
            start_target(m, SPECIAL_REBOOT_TARGET);
        }
        A::RebootForce => {
            let _ = update_reboot_parameter_and_warn(reboot_arg, true);
            m.objective = ManagerObjective::Reboot;
        }
        A::RebootImmediate => {
            nix::unistd::sync();
            if let Some(arg) = reboot_arg.filter(|a| !a.is_empty()) {
                log_info!("Rebooting with argument '{arg}'.");
                if let Err(e) = raw_reboot(libc::LINUX_REBOOT_CMD_RESTART2, Some(arg)) {
                    log_warning_errno!(e, "Failed to reboot with parameter, retrying without");
                }
            }
            log_info!("Rebooting.");
            reboot_now(libc::RB_AUTOBOOT);
        }
        A::Poweroff => start_target(m, SPECIAL_POWEROFF_TARGET),
        A::PoweroffForce => m.objective = ManagerObjective::Poweroff,
        A::PoweroffImmediate => {
            nix::unistd::sync();
            log_info!("Powering off.");
            reboot_now(libc::RB_POWER_OFF);
        }
        A::SoftReboot => start_target(m, SPECIAL_SOFT_REBOOT_TARGET),
        A::SoftRebootForce => m.objective = ManagerObjective::SoftReboot,
        A::Kexec => start_target(m, SPECIAL_KEXEC_TARGET),
        A::KexecForce => m.objective = ManagerObjective::Kexec,
        A::Halt => start_target(m, SPECIAL_HALT_TARGET),
        A::HaltForce => m.objective = ManagerObjective::Halt,
        A::HaltImmediate => {
            nix::unistd::sync();
            log_info!("Halting.");
            reboot_now(libc::RB_HALT_SYSTEM);
        }
    }
}

/// `EOPNOTSUPP` for an action that a user manager does not know.
pub fn parse_emergency_action(value: &str, scope: RuntimeScope) -> Result<EmergencyAction> {
    let action = EmergencyAction::from_string(value).ok_or(Errno::EINVAL)?;
    if scope != RuntimeScope::System && action > LAST_USER_ACTION {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(action)
}

// As upstream's test-emergency-action.c.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_manager_can_only_exit() {
        use EmergencyAction as A;

        let parse = |value| parse_emergency_action(value, RuntimeScope::User);
        for (value, action) in [
            ("none", A::None),
            ("exit", A::Exit),
            ("exit-force", A::ExitForce),
        ] {
            assert_eq!(parse(value), Ok(action));
        }
        for value in [
            "reboot",
            "reboot-force",
            "reboot-immediate",
            "poweroff",
            "poweroff-force",
            "poweroff-immediate",
        ] {
            assert_eq!(parse(value), Err(Errno::EOPNOTSUPP), "{value}");
        }
        assert_eq!(parse("exit-forcee"), Err(Errno::EINVAL));
    }

    #[test]
    fn a_system_manager_knows_all_actions() {
        let parse = |value| parse_emergency_action(value, RuntimeScope::System);
        for action in EmergencyAction::ALL {
            assert_eq!(parse(action.as_str()), Ok(*action));
        }
        for value in ["exit-forcee", "kexec-forcee", "halt-forcee"] {
            assert_eq!(parse(value), Err(Errno::EINVAL), "{value}");
        }
    }
}
