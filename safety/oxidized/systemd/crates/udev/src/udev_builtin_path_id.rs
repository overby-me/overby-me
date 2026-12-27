//! `src/udev/udev-builtin-path_id.c`, whose logic is based on Hannes Reinecke's shell script.

use nix::dir::{Dir, Type};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::parse_util::safe_atou_full;
use sd_basic::path_util::path_startswith;
use sd_basic::string_util::strnull;
use sd_basic::{Errno, Result};
use sd_device::{Device, log_device_debug_errno};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_builtin_usb_id::scsi_address;
use crate::udev_def::UDEV_NAME_SIZE;
use crate::udev_event::UdevEvent;

/// What was found on the way up, the topmost device first.
#[derive(Default)]
struct PathId(Option<String>);

impl PathId {
    fn prepend(&mut self, pre: String) {
        self.0 = Some(match self.0.take() {
            Some(path) => format!("{pre}-{path}"),
            None => pre,
        });
    }
}

/// Linux only supports 32 bit luns. See drivers/scsi/scsi_scan.c::scsilun_to_int() for more details.
fn format_lun_number(dev: &Device) -> String {
    let lun = dev.sysnum_unsigned().ok().map(|lun| match lun {
        // Address method 0, peripheral device addressing with bus id of zero
        0..256 => format!("lun-{lun}"),
        // All other methods, with a variant of the original format
        _ => format!("lun-0x{:04x}{:04x}00000000", lun & 0xffff, lun >> 16),
    });
    strnull(lun.as_deref()).to_string()
}

/// Goes up to the last device of the subsystem, whose parent is what comes next. E.g.
/// `/sys/devices/pci0000:00/0000:00:14.0/usb1/1-1/1-1:1.0` becomes `/sys/devices/pci0000:00/0000:00:14.0/usb1`.
fn skip_subsystem(dev: Device, subsys: &str) -> Device {
    let mut last = dev;
    while let Ok(parent) = last.parent()
        && parent.in_subsystem(&[subsys]) == Ok(true)
    {
        last = parent;
    }
    last
}

// Handlers return the device to go on with, or none to stop.

fn handle_scsi_fibre_channel(parent: Device, path: &mut PathId) -> Option<Device> {
    let targetdev = parent
        .parent_with_subsystem_devtype("scsi", Some("scsi_target"))
        .ok()?;
    let fcdev =
        Device::new_from_subsystem_sysname("fc_transport", &targetdev.sysname().ok()?).ok()?;
    let port = fcdev.sysattr_safe_string("port_name").ok()?;
    path.prepend(format!("fc-{port}-{}", format_lun_number(&parent)));
    Some(parent)
}

fn handle_scsi_sas_wide_port(
    parent: Device,
    target_sasdev: &Device,
    path: &mut PathId,
) -> Option<Device> {
    let sas_address = target_sasdev.sysattr_safe_string("sas_address").ok()?;
    path.prepend(format!("sas-{sas_address}-{}", format_lun_number(&parent)));
    Some(parent)
}

fn handle_scsi_sas(parent: Device, path: &mut PathId) -> Option<Device> {
    let sas_device = |subsystem: &str, dev: &Device| {
        Device::new_from_subsystem_sysname(subsystem, &dev.sysname().ok()?).ok()
    };
    let targetdev = parent
        .parent_with_subsystem_devtype("scsi", Some("scsi_target"))
        .ok()?;
    let target_parent = targetdev.parent().ok()?;
    let target_sasdev = sas_device("sas_device", &target_parent)?;
    let port = target_parent.parent().ok()?;
    let port_sasdev = sas_device("sas_port", &port)?;

    // A wide port has two or more phys.
    if port_sasdev.sysattr_unsigned("num_phys").ok()? > 1 {
        return handle_scsi_sas_wide_port(parent, &target_sasdev, path);
    }

    let phy_id = target_sasdev.sysattr_safe_string("phy_identifier").ok()?;
    let lun = || format_lun_number(&parent);
    // The port's parent is either hba or expander.
    let expander = port.parent().ok()?;
    expander.sysname().ok()?;
    match sas_device("sas_device", &expander) {
        Some(expander_sasdev) => {
            let sas_address = expander_sasdev.sysattr_safe_string("sas_address").ok()?;
            path.prepend(format!("sas-exp{sas_address}-phy{phy_id}-{}", lun()));
        }
        None => path.prepend(format!("sas-phy{phy_id}-{}", lun())),
    }
    Some(parent)
}

fn handle_scsi_iscsi(parent: Device, path: &mut PathId) -> Option<Device> {
    let mut transportdev = parent.parent().ok()?;
    while !transportdev.sysname().ok()?.starts_with("session") {
        transportdev = transportdev.parent().ok()?;
    }

    let sessiondev =
        Device::new_from_subsystem_sysname("iscsi_session", &transportdev.sysname().ok()?).ok()?;
    let target = sessiondev.sysattr_safe_string("targetname").ok()?;

    let connname = format!("connection{}:0", transportdev.sysnum().ok()?);
    let conndev = Device::new_from_subsystem_sysname("iscsi_connection", &connname).ok()?;
    let addr = conndev.sysattr_safe_string("persistent_address").ok()?;
    let port = conndev.sysattr_safe_string("persistent_port").ok()?;

    path.prepend(format!(
        "ip-{addr}:{port}-iscsi-{target}-{}",
        format_lun_number(&parent)
    ));
    Some(parent)
}

fn handle_scsi_ata(parent: Device, path: &mut PathId, compat_path: &mut PathId) -> Option<Device> {
    let [_, bus, target, _] = scsi_address(&parent.sysname().ok()?)?;
    let targetdev = parent
        .parent_with_subsystem_devtype("scsi", Some("scsi_host"))
        .ok()?;
    let target_parent = targetdev.parent().ok()?;
    let atadev =
        Device::new_from_subsystem_sysname("ata_port", &target_parent.sysname().ok()?).ok()?;
    let port_no = atadev.sysattr_safe_string("port_no").ok()?;

    path.prepend(match bus {
        // Master/slave are distinguished by target id.
        0 => format!("ata-{port_no}.{target}"),
        // Only devices behind a port multiplier have another bus.
        _ => format!("ata-{port_no}.{bus}.0"),
    });
    compat_path.prepend(format!("ata-{port_no}"));
    Some(parent)
}

/// The smallest number of a host in the directory.
fn first_host(dir: &str) -> Option<u32> {
    let dir = Dir::open(dir, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty()).ok()?;
    dir.into_iter()
        .map_while(Result::ok)
        .filter(|de| matches!(de.file_type(), Some(Type::Directory | Type::Symlink)))
        .filter_map(|de| {
            de.file_name()
                .to_str()
                .ok()?
                .strip_prefix("host")
                .and_then(|n| safe_atou_full(n, 10).ok())
        })
        .min()
}

fn handle_scsi_default(parent: &Device, path: &mut PathId) -> Option<Device> {
    let hostdev = parent
        .parent_with_subsystem_devtype("scsi", Some("scsi_host"))
        .ok()?;
    let [host, bus, target, lun] = scsi_address(&parent.sysname().ok()?)?;

    // Rebase the number of the host to get the local relative number. This is by definition racy, unreliable and too
    // simple, as it only works as long as a global counter in the kernel goes up in strict order. Manual driver
    // unbind/bind and parallel hotplug/unplug get into the way. Please do not copy this anywhere, it is a left-over from
    // the time before anybody knew how things should look like. The kernel would have to export the instance number of
    // a host per parent device.
    let syspath = hostdev.syspath();
    let (base, _) = syspath.rsplit_once('/')?;
    if let Some(first) = first_host(base) {
        let host = i64::from(host) - i64::from(first);
        path.prepend(format!("scsi-{host}:{bus}:{target}:{lun}"));
    }
    Some(hostdev)
}

fn handle_scsi_hyperv(parent: Device, path: &mut PathId, guid_str_len: usize) -> Option<Device> {
    let hostdev = parent
        .parent_with_subsystem_devtype("scsi", Some("scsi_host"))
        .ok()?;
    let guid_str = hostdev
        .parent()
        .ok()?
        .sysattr_safe_string("device_id")
        .ok()?;
    let guid = guid_str
        .get(..guid_str_len)?
        .strip_prefix('{')?
        .strip_suffix('}')?
        .replace('-', "");
    path.prepend(format!("vmbus-{guid}-{}", format_lun_number(&parent)));
    Some(parent)
}

fn handle_scsi(
    parent: Device,
    path: &mut PathId,
    compat_path: &mut PathId,
    supported_parent: &mut bool,
) -> Option<Device> {
    if parent.is_devtype(Some("scsi_device")) != Ok(true) {
        return Some(parent);
    }

    // Firewire
    if let Ok(id) = parent.sysattr_safe_string("ieee1394_id") {
        path.prepend(format!("ieee1394-0x{id}"));
        *supported_parent = true;
        return Some(skip_subsystem(parent, "scsi"));
    }

    // The transport does not have a subsystem of its own.
    let name = parent.syspath();
    if name.contains("/rport-") {
        *supported_parent = true;
        handle_scsi_fibre_channel(parent, path)
    } else if name.contains("/end_device-") {
        *supported_parent = true;
        handle_scsi_sas(parent, path)
    } else if name.contains("/session") {
        *supported_parent = true;
        handle_scsi_iscsi(parent, path)
    } else if name.contains("/ata") {
        handle_scsi_ata(parent, path, compat_path)
    } else if name.contains("/vmbus_") {
        handle_scsi_hyperv(parent, path, 37)
    } else if name.contains("/VMBUS") {
        handle_scsi_hyperv(parent, path, 38)
    } else {
        handle_scsi_default(&parent, path)
    }
}

/// The number that the text starts with, and what comes after it.
fn leading_number(s: &str) -> Option<(u32, &str)> {
    let (number, rest) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    Some((number.parse().ok()?, rest))
}

fn handle_cciss(parent: Device, path: &mut PathId) -> Option<Device> {
    // c<controller>d<disk>, and maybe a partition
    let sysname = parent.sysname().ok()?;
    let (_controller, rest) = leading_number(sysname.strip_prefix('c')?)?;
    let (disk, _) = leading_number(rest.strip_prefix('d')?)?;
    path.prepend(format!("cciss-disk{disk}"));
    Some(skip_subsystem(parent, "cciss"))
}

fn handle_scsi_tape(name: &str, path: &mut PathId) {
    // Must be the last device in the syspath.
    if path.0.is_some() {
        return;
    }
    let prefix = if name.starts_with("nst") { "nst" } else { "st" };
    match name.strip_prefix(prefix).map(|n| n.chars().next()) {
        Some(None) => path.prepend(prefix.to_string()),
        Some(Some(mode @ ('l' | 'm' | 'a'))) => path.prepend(format!("{prefix}{mode}")),
        _ => {}
    }
}

/// The major version of USB that a hub is for.
fn get_usb_revision(dev: &Device) -> Result<u8> {
    match dev.sysattr_u8("bDeviceProtocol", 16)? {
        // Full speed hub (USB1) or Hi-speed hub without TT (USB2). See speed_show() in drivers/usb/core/sysfs.c of the
        // kernel.
        0 => Ok(if dev.sysattr_streq("speed", "480")? {
            2
        } else {
            1
        }),
        // Hi-speed hub with single TT, or with multiple TT
        1 | 2 => Ok(2),
        // Super speed hub
        3 => Ok(3),
        _ => Err(Errno::EPROTONOSUPPORT),
    }
}

fn handle_usb(parent: Device, sysname: &str, path: &mut PathId) -> Device {
    let is_devtype = |devtype| parent.is_devtype(Some(devtype)) == Ok(true);
    if !is_devtype("usb_interface") && !is_devtype("usb_device") {
        return parent;
    }
    let Some((_host, port)) = sysname.split_once('-') else {
        return parent;
    };
    let parent = skip_subsystem(parent, "usb");

    // The number of the host may change across reboots (and probably even without reboot). What comes after it is
    // determined by device topology and so does not change. Hence, use '0' as host always.
    //
    // xHCI host controllers may register two (or more?) root hubs for USB 2.0 and USB 3.0, and the names of devices
    // under them would conflict then. To avoid that, include the USB revision of the root hub.
    // See issue https://github.com/systemd/systemd/issues/19406 for more details.
    match get_usb_revision(&parent) {
        Ok(revision) => path.prepend(format!("usbv{revision}-0:{port}")),
        Err(e) => {
            log_device_debug_errno!(
                &parent,
                e,
                "Failed to get the USB revision number, ignoring"
            );
            path.prepend(format!("usb-0:{port}"));
        }
    }
    parent
}

fn handle_bcma(parent: Device, sysname: &str, path: &mut PathId) -> Option<Device> {
    let (_bus, rest) = leading_number(sysname.strip_prefix("bcma")?)?;
    let (core, _) = leading_number(rest.strip_prefix(':')?)?;
    path.prepend(format!("bcma-{core}"));
    Some(parent)
}

/// Handle devices of AP bus in System z platform.
fn handle_ap(parent: Device, sysname: &str, path: &mut PathId) -> Device {
    match (
        parent.sysattr_safe_string("type"),
        parent.sysattr_safe_string("ap_functions"),
    ) {
        (Ok(type_), Ok(func)) => path.prepend(format!("ap-{type_}-{func}")),
        _ => path.prepend(format!("ap-{sysname}")),
    }
    skip_subsystem(parent, "ap")
}

/// If NVMe multipathing is enabled in the kernel (/sys/module/nvme_core/parameters/multipath is Y), a disk belongs to
/// "nvme-subsystem" (not to be confused with "nvme"), and the syspath is something like
/// `/sys/devices/virtual/nvme-subsystem/nvme-subsys0/nvme0n1`. Finds the 'real parent' in "nvme" subsystem, e.g.
/// `/sys/devices/pci0000:00/0000:00:1c.4/0000:3c:00.0/nvme/nvme0`.
fn find_real_nvme_parent(dev: &Device) -> Result<Device> {
    // The name of a block device is nvme%d[c%d]n%d[p%d], e.g. nvme0n1p2 or nvme0c1n2, where those with 'c' are hidden.
    // The name in the subsystem is nvme%d. See nvme_alloc_ns() and nvme_init_ctrl() in drivers/nvme/host/core.c.
    let sysname = dev.sysname()?;
    let rest = sysname.strip_prefix("nvme").ok_or(Errno::ENXIO)?;
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let nvme = Device::new_from_subsystem_sysname("nvme", &sysname[..sysname.len() - rest.len()])?;

    // If the 'real parent' is (still) virtual, e.g. for nvmf disks, refuse to set ID_PATH.
    if path_startswith(&nvme.devpath(), "/devices/virtual/").is_some() {
        return Err(Errno::ENXIO);
    }
    Ok(nvme)
}

/// Splits a path that contains the USB revision into what is before and after the revision.
fn split_usb_revision(path: &str) -> Option<(&str, &str)> {
    let p = path.find("-usbv")? + "-usb".len();
    let mut rest = path[p + 1..].chars();
    (rest.next()?.is_ascii_digit() && rest.next()? == '-').then(|| (&path[..p], &path[p + 2..]))
}

/// A valid tag: no '_' at the start, none at the end, and never more than one.
fn path_tag(path: &str) -> String {
    let mut tag = String::new();
    for c in path.chars() {
        if tag.len() >= UDEV_NAME_SIZE - 1 {
            break;
        }
        if c.is_ascii_alphanumeric() || c == '-' {
            tag.push(c);
        } else if !tag.is_empty() && !tag.ends_with('_') {
            tag.push('_');
        }
    }
    tag.truncate(tag.trim_end_matches('_').len());
    tag
}

fn handle_pnp(parent: &Device, path: &mut PathId) -> Result {
    let firmware_node = parent.new_child("firmware_node")?;
    if firmware_node.in_subsystem(&["acpi"]) != Ok(true) {
        return Err(Errno::ENODEV);
    }
    path.prepend(format!("acpi-{}", firmware_node.sysname()?));
    Ok(())
}

/// Walks up the chain of devices. Returns the path, and for ATA devices the one that older versions had.
fn compose_path(dev: &Device) -> Result<(String, Option<String>)> {
    let (mut path, mut compat_path) = (PathId::default(), PathId::default());
    let (mut supported_transport, mut supported_parent) = (false, false);

    let mut next = Some(dev.clone());
    while let Some(parent) = next {
        let mut prepend_both = |pre: String| {
            if compat_path.0.is_some() {
                compat_path.prepend(pre.clone());
            }
            path.prepend(pre);
        };
        let subsystem = parent.subsystem().unwrap_or_default();
        let last = match (parent.sysname(), subsystem.as_str()) {
            (Err(_), _) => Some(parent),
            (Ok(sysname), "scsi_tape") => {
                handle_scsi_tape(&sysname, &mut path);
                Some(parent)
            }
            (Ok(_), "scsi") => {
                supported_transport = true;
                handle_scsi(parent, &mut path, &mut compat_path, &mut supported_parent)
            }
            (Ok(_), "cciss") => {
                supported_transport = true;
                handle_cciss(parent, &mut path)
            }
            (Ok(sysname), "usb") => {
                supported_transport = true;
                Some(handle_usb(parent, &sysname, &mut path))
            }
            (Ok(sysname), "bcma") => {
                supported_transport = true;
                handle_bcma(parent, &sysname, &mut path)
            }
            (Ok(_), "serio" | "spi") => {
                let prefix = if subsystem == "spi" { "cs" } else { "serio" };
                Some(match parent.sysnum() {
                    Ok(sysnum) => {
                        path.prepend(format!("{prefix}-{sysnum}"));
                        skip_subsystem(parent, &subsystem)
                    }
                    Err(_) => parent,
                })
            }
            (Ok(_), "auxiliary") => {
                // A sub-function has a number that is defined by the user (devlink port add ... sfnum N), which
                // distinguishes it from its parent. Others get nothing, as before.
                if let Ok(sfnum) = parent.sysattr_unsigned("sfnum") {
                    prepend_both(format!("sf-{sfnum}"));
                }
                Some(parent)
            }
            (Ok(sysname), "pci" | "acpi" | "xen") => {
                prepend_both(format!("{subsystem}-{sysname}"));
                supported_parent = true;
                Some(skip_subsystem(parent, &subsystem))
            }
            (Ok(sysname), "platform" | "amba" | "scm" | "ccw" | "ccwgroup" | "iucv") => {
                prepend_both(format!("{subsystem}-{sysname}"));
                supported_transport = true;
                supported_parent = true;
                Some(skip_subsystem(parent, &subsystem))
            }
            (Ok(_), "pnp") => {
                supported_parent |= handle_pnp(&parent, &mut path).is_ok();
                Some(skip_subsystem(parent, "pnp"))
            }
            (Ok(_), "virtio") => {
                supported_transport = true;
                Some(skip_subsystem(parent, "virtio"))
            }
            (Ok(sysname), "ap") => {
                supported_transport = true;
                supported_parent = true;
                Some(handle_ap(parent, &sysname, &mut path))
            }
            (Ok(_), "nvme" | "nvme-subsystem") => match dev.sysattr_safe_string("nsid") {
                Ok(nsid) => {
                    prepend_both(format!("nvme-{nsid}"));
                    supported_transport = true;
                    supported_parent = true;
                    let parent = if subsystem == "nvme-subsystem" {
                        find_real_nvme_parent(dev)?
                    } else {
                        parent
                    };
                    Some(skip_subsystem(parent, "nvme"))
                }
                Err(_) => Some(parent),
            },
            _ => Some(parent),
        };
        next = last.and_then(|last| last.parent().ok());
    }

    // Do not return devices with an unknown parent device type. They might produce conflicting IDs if the parent does
    // not provide a unique and predictable name. The same goes for block devices without a well-known transport, as
    // some do not expose their buses.
    let path = path.0.filter(|_| supported_parent).ok_or(Errno::ENOENT)?;
    if dev.in_subsystem(&["block"]) == Ok(true) && !supported_transport {
        return Err(Errno::ENOENT);
    }
    Ok((path, compat_path.0))
}

fn builtin_path_id(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let (mut path, compat_path) = compose_path(&event.dev)?;
    let add = |key: &str, value: &str| {
        let _ = udev_builtin_add_property(event, key, Some(value));
    };

    if let Some((head, tail)) = split_usb_revision(&path) {
        add("ID_PATH_WITH_USB_REVISION", &path);
        // Drop the USB revision specifier for backward compatibility.
        path = format!("{head}{tail}");
    }
    add("ID_PATH", &path);
    add("ID_PATH_TAG", &path_tag(&path));

    if let Some(compat_path) = compat_path {
        add("ID_PATH_ATA_COMPAT", &compat_path);
    }
    Ok(())
}

pub const UDEV_BUILTIN_PATH_ID: UdevBuiltin = UdevBuiltin {
    name: "path_id",
    cmd: builtin_path_id,
    help: "Compose persistent device path",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(
            path_tag("pci-0000:00:14.0-usb-0:3:1.0"),
            "pci-0000_00_14_0-usb-0_3_1_0"
        );
        assert_eq!(path_tag("..a::b_"), "a_b");
        assert_eq!(path_tag(&"x".repeat(1000)).len(), 511);
    }

    #[test]
    fn usb_revision() {
        let split = |path| split_usb_revision(path).map(|(head, tail)| format!("{head}{tail}"));
        assert_eq!(
            split("pci-0000:00:14.0-usbv2-0:3:1.0").as_deref(),
            Some("pci-0000:00:14.0-usb-0:3:1.0")
        );
        assert_eq!(split("pci-0000:00:14.0-usb-0:3:1.0"), None);
        assert_eq!(split("pci-0-usbvx-0"), None);
        assert_eq!(split("pci-0-usbv2"), None);
    }

    #[test]
    fn tapes() {
        for (name, expected) in [
            ("nstl", Some("nstl")),
            ("sta", Some("sta")),
            ("nst", Some("nst")),
            ("nst0l", None),
            ("st0", None),
            ("sg0", None),
        ] {
            let mut path = PathId::default();
            handle_scsi_tape(name, &mut path);
            assert_eq!(path.0.as_deref(), expected, "{name}");
        }
    }
}
