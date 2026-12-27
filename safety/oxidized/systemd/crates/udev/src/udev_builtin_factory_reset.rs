//! `src/udev/udev-builtin-factory_reset.c`: lets rules treat devices differently as long as a factory reset is going on.

use sd_basic::{Errno, Result};
use sd_device::{log_device_debug_errno, log_device_warning};

use crate::factory_reset::factory_reset_mode;
use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

fn builtin_factory_reset(event: &mut UdevEvent, argv: &[String]) -> Result {
    if argv.len() != 2 || argv[1] != "status" {
        log_device_warning!(&event.dev, "{}: expected: status", argv[0]);
        return Err(Errno::EINVAL);
    }
    match factory_reset_mode() {
        Err(e) => {
            log_device_debug_errno!(
                &event.dev,
                e,
                "Unable to detect factory reset mode, ignoring"
            );
            Ok(())
        }
        Ok(mode) => udev_builtin_add_property(event, "ID_FACTORY_RESET", Some(mode.as_str())),
    }
}

pub const UDEV_BUILTIN_FACTORY_RESET: UdevBuiltin = UdevBuiltin {
    name: "factory_reset",
    cmd: builtin_factory_reset,
    help: "Factory Reset Mode",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};
