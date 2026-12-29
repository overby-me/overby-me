// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-net_driver.c`

use sd_basic::errno::errno_is_not_supported;
use sd_basic::{Errno, Result};
use sd_device::{log_device_debug_errno, log_device_debug_errno_field, log_device_warning_errno};
use sd_net_shared::ethtool_util::ethtool_get_driver;

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

fn builtin_net_driver_set_driver(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let dev = event.dev.clone();
    let ifname = dev
        .ifname()
        .map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get network interface name"))?;

    let driver = match ethtool_get_driver(&mut None, &ifname) {
        Err(e) if errno_is_not_supported(e) => {
            log_device_debug_errno!(
                &dev,
                e,
                "Querying driver name via ethtool API is not supported by device '{ifname}', ignoring"
            );
            return Ok(());
        }
        Err(Errno::ENODEV) => {
            log_device_debug_errno_field!(
                &dev,
                Errno::ENODEV,
                "Device already vanished, ignoring."
            );
            return Ok(());
        }
        r => r.map_err(|e| {
            log_device_warning_errno!(&dev, e, "Failed to get driver for '{ifname}'")
        })?,
    };
    udev_builtin_add_property(event, "ID_NET_DRIVER", Some(&driver))
}

pub const UDEV_BUILTIN_NET_DRIVER: UdevBuiltin = UdevBuiltin {
    name: "net_driver",
    cmd: builtin_net_driver_set_driver,
    help: "Set driver for network device",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};
