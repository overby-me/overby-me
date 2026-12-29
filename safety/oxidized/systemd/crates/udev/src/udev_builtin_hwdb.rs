// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-hwdb.c`

use std::cell::RefCell;

use sd_basic::glob_util::fnmatch;
use sd_basic::{Errno, Result, log_debug};
use sd_device::{Device, log_device_debug, log_device_debug_errno};
use sd_hwdb::Hwdb;
use sd_hwdb::hwdb_util::hwdb_should_reload;
use sd_shared::options::{Opt, OptionParser, option};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

thread_local! {
    static HWDB: RefCell<Option<Hwdb>> = const { RefCell::new(None) };
}

/// Returns how many properties were added, `ENOENT` without a database.
pub fn udev_builtin_hwdb_lookup(
    event: &UdevEvent,
    prefix: Option<&str>,
    modalias: &str,
    filter: Option<&str>,
) -> Result<u32> {
    let modalias = format!("{}{modalias}", prefix.unwrap_or_default());
    let properties = HWDB
        .with_borrow_mut(|hwdb| hwdb.as_mut().map(|hwdb| hwdb.properties(&modalias)))
        .ok_or(Errno::ENOENT)?;

    let mut n = 0;
    for (key, value) in properties {
        if filter.is_none_or(|f| fnmatch(f, &key, libc::FNM_NOESCAPE))
            && udev_builtin_add_property(event, &key, Some(&value)).is_ok()
        {
            n += 1;
        }
    }
    Ok(n)
}

fn modalias_usb(dev: &Device) -> Option<String> {
    let v = dev.sysattr_u16("idVendor", 16).ok()?;
    let p = dev.sysattr_u16("idProduct", 16).ok()?;
    let n = dev.sysattr_safe_string("product").unwrap_or_default();
    Some(format!("usb:v{v:04X}p{p:04X}:{n}"))
}

/// Goes from `srcdev` up to the first device that has an entry.
fn udev_builtin_hwdb_search(
    event: &UdevEvent,
    srcdev: &Device,
    subsystem: Option<&str>,
    prefix: Option<&str>,
    filter: Option<&str>,
) -> Result<u32> {
    let mut next = Some(srcdev.clone());
    let mut last = false;
    while let Some(d) = next {
        next = d.parent().ok();
        if let Some(subsystem) = subsystem
            && !d.in_subsystem(&[subsystem])?
        {
            continue;
        }

        let mut modalias = d.property_value("MODALIAS").ok();
        if d.is_subsystem_devtype(Some("usb"), Some("usb_device"))? {
            modalias = modalias.or_else(|| modalias_usb(&d));
            // Its parents are usually just hubs.
            last = true;
        }
        let Some(modalias) = modalias else { continue };

        log_device_debug!(&event.dev, "hwdb modalias key: \"{modalias}\"");
        let n = udev_builtin_hwdb_lookup(event, prefix, &modalias, filter)?;
        if n > 0 || last {
            return Ok(n);
        }
    }
    Ok(0)
}

const OPTIONS: &[Opt] = &[
    option("f", "filter", "FILTER", ""),
    option("d", "device", "DEVICE", ""),
    option("s", "subsystem", "SUBSYSTEM", ""),
    option("p", "lookup-prefix", "PREFIX", ""),
];

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those of OPTIONS"
)]
fn builtin_hwdb(event: &mut UdevEvent, argv: &[String]) -> Result {
    if HWDB.with_borrow(Option::is_none) {
        return Err(Errno::EINVAL);
    }

    let (mut filter, mut device, mut subsystem, mut prefix) = (None, None, None, None);
    let mut opts = OptionParser::new(OPTIONS, argv.iter().map(Into::into).collect());
    while let Some(c) = opts.option_parse()? {
        let arg = Some(opts.arg().to_string());
        match c {
            "filter" => filter = arg,
            "device" => device = arg,
            "subsystem" => subsystem = arg,
            "lookup-prefix" => prefix = arg,
            _ => unreachable!(),
        }
    }
    let (filter, prefix) = (filter.as_deref(), prefix.as_deref());

    // Either a specific key, or what the modalias of a device says, by default of the one that gets the properties.
    let dev = &event.dev;
    let r = if let Some(modalias) = opts.args().first() {
        udev_builtin_hwdb_lookup(event, prefix, modalias, filter)
    } else {
        let srcdev = match device {
            Some(id) => &Device::new_from_device_id(&id).map_err(|e| {
                log_device_debug_errno!(dev, e, "Failed to create sd_device object '{id}'")
            })?,
            None => dev,
        };
        udev_builtin_hwdb_search(event, srcdev, subsystem.as_deref(), prefix, filter)
    };
    match r {
        Ok(0) => {
            log_device_debug!(dev, "No entry found from hwdb.");
            Err(Errno::ENODATA)
        }
        Ok(_) => Ok(()),
        Err(e) => Err(log_device_debug_errno!(dev, e, "Failed to look up hwdb")),
    }
}

fn builtin_hwdb_init() {
    HWDB.with_borrow_mut(|hwdb| {
        if hwdb.is_none()
            && let Ok(new) = Hwdb::new()
        {
            *hwdb = Some(new);
            log_debug!("Loaded hardware database.");
        }
    });
}

fn builtin_hwdb_exit() {
    HWDB.set(None);
    log_debug!("Unloaded hardware database.");
}

fn builtin_hwdb_should_reload() -> bool {
    let reload = HWDB.with_borrow(|hwdb| hwdb_should_reload(hwdb.as_ref()));
    if reload {
        log_debug!("hwdb needs reloading.");
    }
    reload
}

pub const UDEV_BUILTIN_HWDB: UdevBuiltin = UdevBuiltin {
    name: "hwdb",
    cmd: builtin_hwdb,
    help: "Hardware database",
    init: Some(builtin_hwdb_init),
    exit: Some(builtin_hwdb_exit),
    should_reload: Some(builtin_hwdb_should_reload),
    run_once: false,
};
