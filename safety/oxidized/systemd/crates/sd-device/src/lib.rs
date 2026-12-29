//! `src/libsystemd/sd-device`: what the kernel and udev know about devices.
//!
//! A [`Device`] is a handle that is cheap to clone. It reads sysfs and the
//! udev database when it is asked for something, and remembers the answer.
//! Nothing in here depends on an event loop: a [`DeviceMonitor`] has a
//! descriptor to watch and is then asked for the event.

#[macro_use]
mod log_device;

mod device_enumerator;
mod device_filter;
mod device_monitor;
mod device_private;
mod device_util;
mod sd_device;
mod udev_util;

pub use device_enumerator::{DeviceEnumerator, EnumerationType, MatchInitializedType};
pub use device_monitor::{
    DeviceMonitor, MONITOR_NETLINK_HEADER_SIZE, MonitorNetlinkGroup, NetlinkAddress,
    UDEV_MONITOR_MAGIC,
};
pub use device_util::{
    device_open_from_devnum, device_property_can_set, devname_from_devnum, devname_from_stat_rdev,
};
pub use log_device::{log_device_fields_internal, log_device_internal};
pub use sd_device::{Device, DeviceAction, LATEST_UDEV_DATABASE_VERSION};
pub use udev_util::{
    log_device_uevent, reset_cached_udev_availability, udev_available, udev_queue_is_empty,
    udev_replace_chars, udev_replace_whitespace,
};

#[cfg(test)]
mod tests;
