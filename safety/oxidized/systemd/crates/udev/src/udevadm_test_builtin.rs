//! `src/udev/udevadm-test-builtin.c`

use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_device::{DeviceAction, log_device_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::log_setup;
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION_WITH_V, option, option_namespace};
use sd_shared::pager::PagerFlags;
use sd_shared::verbs::help_section;
use systemd_udev::udev_builtin::{
    UdevBuiltinDestructor, udev_builtin_init, udev_builtin_list, udev_builtin_lookup,
    udev_builtin_run,
};
use systemd_udev::udev_def::EventMode;
use systemd_udev::udev_event::UdevEvent;

use crate::udevadm_util::{find_device_with_action, parse_device_action};
use crate::{CLI, common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-test-builtin"),
    HELP,
    VERSION_WITH_V,
    option("a", "action", "ACTION|help", "Set action string"),
    INTROSPECT_CLI,
];

struct Args {
    action: DeviceAction,
    command: String,
    syspath: String,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut action = DeviceAction::Add;
    let mut opts = verb_option_parser(argv, "udevadm-test-builtin");
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => {
                CLI.command_print_verb_help("test-builtin", Some(PagerFlags::empty()))?;
                help_section("Commands");
                udev_builtin_list();
                return Ok(None);
            }
            "action" => match parse_device_action(opts.arg())? {
                Some(a) => action = a,
                None => return Ok(None),
            },
            _ => return common_option(c, "test-builtin"),
        }
    }
    let [command, syspath] = <[String; 2]>::try_from(opts.args()).ok().ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Expected two arguments: command string and device path."
        )
    })?;
    Ok(Some(Args {
        action,
        command,
        syspath,
    }))
}

pub fn verb_builtin_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    log_set_max_level(LOG_DEBUG);
    log_setup();

    let Some(Args {
        action,
        command,
        syspath,
    }) = parse_argv(argv)?
    else {
        return Ok(0);
    };

    udev_builtin_init();
    let _builtins = UdevBuiltinDestructor::default();

    let cmd = udev_builtin_lookup(&command)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Unknown command '{command}'"))?;
    let dev = find_device_with_action(&syspath, action)
        .map_err(|e| log_error_errno!(e, "Failed to open device '{syspath}'"))?;

    let mut event = UdevEvent::new(&dev, None, EventMode::UdevadmTestBuiltin);
    if action != DeviceAction::Remove {
        // For net_setup_link.
        let clone = dev
            .clone_with_db()
            .map_err(|e| log_device_error_errno!(&dev, e, "Failed to clone device"))?;
        event.dev_db_clone = Some(clone);
    }

    udev_builtin_run(&mut event, cmd, &command)
        .map_err(|e| log_debug_errno!(e, "Builtin command '{command}' fails"))?;
    Ok(0)
}
