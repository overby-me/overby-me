mod device_monitor;
mod device_util;
mod fuzz;
mod sd_device;

/// Whether an operation that needs privileges, or a device that is not in use
/// by somebody else, was refused for that reason.
fn is_refused(e: sd_basic::Errno) -> bool {
    e == sd_basic::Errno::ENODEV || sd_basic::errno::errno_is_privilege(e)
}
