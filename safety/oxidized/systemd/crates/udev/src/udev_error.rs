//! `src/udev/udev-error.c`: tells listeners in the properties of the device that something went wrong.

use sd_basic::errno::errno_to_name;
use sd_basic::signal_util::signal_to_string;
use sd_basic::{Errno, Result};
use sd_device::{Device, DeviceMonitor, log_device_warning_errno};

/// Adds all properties, whatever happens, and returns the first error.
fn add_properties(dev: &Device, properties: &[(&str, &str)]) -> Result {
    [("UDEV_WORKER_FAILED", "1")]
        .iter()
        .chain(properties)
        .map(|(key, value)| dev.add_property(key, Some(value)))
        .fold(Ok(()), Result::and)
}

pub fn device_add_errno(dev: &Device, error: Errno) -> Result {
    let number = (error as i32).to_string();
    let mut properties = vec![("UDEV_WORKER_ERRNO", number.as_str())];
    if let Some(name) = errno_to_name(error as i32) {
        properties.push(("UDEV_WORKER_ERRNO_NAME", name));
    }
    add_properties(dev, &properties)
}

pub fn device_add_exit_status(dev: &Device, status: i32) -> Result {
    if status == 0 {
        return Ok(());
    }
    add_properties(dev, &[("UDEV_WORKER_EXIT_STATUS", &status.to_string())])
}

pub fn device_add_signal(dev: &Device, signo: i32) -> Result {
    add_properties(
        dev,
        &[
            ("UDEV_WORKER_SIGNAL", &signo.to_string()),
            ("UDEV_WORKER_SIGNAL_NAME", &signal_to_string(signo)),
        ],
    )
}

/// Forgets what is known about the device, and sends its event as it is.
pub fn device_broadcast_on_error(dev: &Device, monitor: &DeviceMonitor) -> Result {
    let _ = dev.delete_db();
    let _ = dev.tag_index(false);
    monitor.send(None, dev).map(drop).map_err(|e| {
        let seqnum = dev.seqnum().unwrap_or(0);
        log_device_warning_errno!(
            dev,
            e,
            "Failed to broadcast event (SEQNUM={seqnum}) to libudev listeners"
        )
    })
}
