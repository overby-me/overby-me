// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-net_setup_link.c`

use std::cell::RefCell;

use sd_basic::{Errno, Result, log_debug};
use sd_device::{
    DeviceAction, log_device_debug, log_device_debug_errno_field, log_device_error,
    log_device_error_errno, log_device_warning_errno,
};
use sd_net_shared::netif_naming_scheme::{NamingSchemeFlags, naming_scheme_has};

use crate::link_config::{
    LinkConfigContext, link_apply_config, link_config_load, link_config_should_reload,
    link_get_config, link_new,
};
use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property, udev_builtin_import_property};
use crate::udev_event::UdevEvent;

thread_local! {
    static CONTEXT: RefCell<Option<LinkConfigContext>> = const { RefCell::new(None) };
}

fn builtin_net_setup_link(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = event.dev.clone();
    if argv.len() > 1 {
        log_device_error!(&dev, "This program takes no arguments.");
        return Err(Errno::EINVAL);
    }

    let action = dev
        .action()
        .map_err(|e| log_device_error_errno!(&dev, e, "Failed to get action"))?;
    if !matches!(
        action,
        DeviceAction::Add | DeviceAction::Bind | DeviceAction::Move
    ) {
        log_device_debug!(&dev, "Not applying .link settings on '{action}' uevent.");

        // What was applied to it before is in the database.
        let _ = udev_builtin_import_property(event, "ID_NET_LINK_FILE");
        let _ = udev_builtin_import_property(event, "ID_NET_LINK_FILE_DROPINS");

        let use_interface = naming_scheme_has(NamingSchemeFlags::USE_INTERFACE_PROPERTY);
        if let Ok(name) = if use_interface {
            dev.ifname()
        } else {
            dev.sysname()
        } {
            let _ = udev_builtin_add_property(event, "ID_NET_NAME", Some(&name));
        }
        return Ok(());
    }

    CONTEXT.with_borrow_mut(|ctx| {
        let ctx = ctx.as_mut().ok_or(Errno::ENXIO)?;
        let mut link = match link_new(ctx, event) {
            Err(Errno::ENODEV) => {
                log_device_debug_errno_field!(
                    &dev,
                    Errno::ENODEV,
                    "Link vanished while getting information, ignoring."
                );
                return Ok(());
            }
            r => {
                r.map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get link information"))?
            }
        };
        let Some(config) = link_get_config(ctx, &link) else {
            log_device_debug_errno_field!(
                &dev,
                Errno::ENOENT,
                "No matching link configuration found, ignoring device."
            );
            return Ok(());
        };
        match link_apply_config(ctx, &config, &mut link, event) {
            Err(Errno::ENODEV) => {
                log_device_debug_errno_field!(
                    &dev,
                    Errno::ENODEV,
                    "Link vanished while applying configuration, ignoring."
                );
            }
            Err(e) => {
                log_device_warning_errno!(&dev, e, "Could not apply link configuration, ignoring");
            }
            Ok(()) => {}
        }
        Ok(())
    })
}

fn builtin_net_setup_link_init() {
    CONTEXT.with_borrow_mut(|ctx| {
        if ctx.is_none() && link_config_load(ctx.insert(LinkConfigContext::default())).is_ok() {
            log_debug!("Loaded link configuration context.");
        }
    });
}

fn builtin_net_setup_link_exit() {
    CONTEXT.set(None);
    log_debug!("Unloaded link configuration context.");
}

fn builtin_net_setup_link_should_reload() -> bool {
    CONTEXT.with_borrow(|ctx| {
        let reload = ctx.as_ref().is_some_and(link_config_should_reload);
        if reload {
            log_debug!("Link configuration context needs reloading.");
        }
        reload
    })
}

pub const UDEV_BUILTIN_NET_SETUP_LINK: UdevBuiltin = UdevBuiltin {
    name: "net_setup_link",
    cmd: builtin_net_setup_link,
    help: "Configure network link",
    init: Some(builtin_net_setup_link_init),
    exit: Some(builtin_net_setup_link_exit),
    should_reload: Some(builtin_net_setup_link_should_reload),
    run_once: false,
};
