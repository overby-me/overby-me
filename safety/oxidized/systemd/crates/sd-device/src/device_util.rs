//! `src/libsystemd/sd-device/device-util.c`

use std::os::fd::OwnedFd;

use nix::fcntl::OFlag;
use nix::sys::stat::FileStat;
use sd_basic::devnum_util::device_path_make_inaccessible;
use sd_basic::devnum_util::{devnum_is_zero, format_devnum};
use sd_basic::string_util::startswith_set;
use sd_basic::{Errno, Result};

use crate::Device;

/// The name of a device node. For the number 0 that is one of the
/// inaccessible nodes in /run/systemd/.
pub fn devname_from_devnum(mode: libc::mode_t, devnum: libc::dev_t) -> Result<String> {
    if devnum_is_zero(devnum) {
        return device_path_make_inaccessible(mode);
    }
    Device::new_from_mode_and_devnum(mode, devnum)?.devname()
}

pub fn devname_from_stat_rdev(st: &FileStat) -> Result<String> {
    devname_from_devnum(st.st_mode, st.st_rdev)
}

/// Returns the name of the node as well.
pub fn device_open_from_devnum(
    mode: libc::mode_t,
    devnum: libc::dev_t,
    flags: OFlag,
) -> Result<(OwnedFd, String)> {
    let dev = Device::new_from_mode_and_devnum(mode, devnum)?;
    Ok((dev.open(flags)?, dev.devname()?))
}

impl Device {
    /// `device_make_log_fields()`, for [`sd_basic::log::LogContext`].
    pub fn make_log_fields(&self) -> Vec<Vec<u8>> {
        let fields: [(&str, Result<String>); 13] = [
            ("SYSPATH", Ok(self.syspath())),
            ("SUBSYSTEM", self.subsystem()),
            ("DEVTYPE", self.devtype()),
            ("DRIVER", self.driver()),
            ("DEVPATH", Ok(self.devpath())),
            ("DEVNAME", self.devname()),
            ("SYSNAME", self.sysname()),
            ("SYSNUM", self.sysnum()),
            ("DEVNUM", self.devnum().map(format_devnum)),
            ("IFINDEX", self.ifindex().map(|i| i.to_string())),
            ("ACTION", self.action().map(|a| a.to_string())),
            ("SEQNUM", self.seqnum().map(|n| n.to_string())),
            ("DISKSEQ", self.diskseq().map(|n| n.to_string())),
        ];
        let mut strv = Vec::new();
        for (field, value) in fields {
            match value {
                Ok(value) => strv.push(format!("{field}={value}").into_bytes()),
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_device_debug_errno!(
                        self,
                        e,
                        "Failed to get device \"{field}\" property, ignoring"
                    );
                }
            }
        }
        strv
    }

    /// Whether the subsystem is one of these. Without any, whether the device
    /// has none.
    pub fn in_subsystem(&self, subsystems: &[&str]) -> Result<bool> {
        match self.subsystem() {
            Err(Errno::ENOENT) => Ok(subsystems.is_empty()),
            r => Ok(subsystems.contains(&r?.as_str())),
        }
    }

    pub fn is_devtype(&self, devtype: Option<&str>) -> Result<bool> {
        match self.devtype() {
            Err(Errno::ENOENT) => Ok(devtype.is_none()),
            r => Ok(devtype == Some(r?.as_str())),
        }
    }

    /// Any type will do if none is given.
    pub fn is_subsystem_devtype(
        &self,
        subsystem: Option<&str>,
        devtype: Option<&str>,
    ) -> Result<bool> {
        Ok(self.in_subsystem(subsystem.as_slice())?
            && (devtype.is_none() || self.is_devtype(devtype)?))
    }

    /// Returns what comes after the first of the prefixes that matches.
    pub fn sysname_startswith(&self, prefixes: &[&str]) -> Result<Option<String>> {
        Ok(startswith_set(&self.sysname()?, prefixes).map(str::to_owned))
    }

    pub fn seat(&self) -> Result<String> {
        match self.property_value("ID_SEAT") {
            Err(Errno::ENOENT) => Ok("seat0".to_owned()),
            r => r,
        }
    }
}

/// Whether rules may set the property, as opposed to those that the kernel or
/// udevd itself sets.
pub fn device_property_can_set(property: &str) -> bool {
    !matches!(
        property,
        // From the kernel, in messages only.
        "ACTION" | "SEQNUM" | "SYNTH_UUID"
            // From the kernel, also in the uevent file.
            | "DEVPATH" | "DEVPATH_OLD" | "SUBSYSTEM" | "DEVTYPE" | "DRIVER" | "MODALIAS"
            | "DEVNAME" | "DEVMODE" | "DEVUID" | "DEVGID" | "MAJOR" | "MINOR"
            | "DISKSEQ" | "PARTN"
            | "IFINDEX" | "INTERFACE" | "INTERFACE_OLD"
            // From udevd.
            | "DEVLINKS" | "TAGS" | "CURRENT_TAGS" | "USEC_INITIALIZED" | "UDEV_DATABASE_VERSION"
    ) && !property.starts_with("SYNTH_ARG_")
}
