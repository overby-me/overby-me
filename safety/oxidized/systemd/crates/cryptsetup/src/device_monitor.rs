//! Waiting for a security token or TPM2 to show up: `make_security_device_monitor()`, `make_tpm2_device_monitor()` and
//! `run_security_device_monitor()` of `src/cryptsetup/cryptsetup.c`. There is nothing else to wait for, so it takes no event
//! loop.

use sd_basic::io_util::fd_wait_for_event;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, now, usec_add};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_notice};
use sd_device::DeviceMonitor;

pub struct TokenDeviceMonitor {
    monitor: DeviceMonitor,
    /// In `CLOCK_MONOTONIC`. All waiting together ends here.
    deadline: Usec,
}

fn make(
    timeout: Usec,
    description: &str,
    filter: impl FnOnce(&mut DeviceMonitor) -> Result,
) -> Result<TokenDeviceMonitor> {
    let mut monitor = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate device monitor"))?;
    monitor.set_description(Some(description));
    filter(&mut monitor).map_err(|e| log_error_errno!(e, "Failed to configure device monitor"))?;
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    Ok(TokenDeviceMonitor {
        monitor,
        deadline: usec_add(now(libc::CLOCK_MONOTONIC), timeout),
    })
}

pub fn make_security_device_monitor(timeout: Usec) -> Result<TokenDeviceMonitor> {
    log_debug!(
        "Creating device monitor for tag 'security-device' with timeout {}",
        format_timespan(timeout, USEC_PER_SEC)
    );
    make(timeout, "security-device", |m| {
        m.filter_add_match_tag("security-device");
        Ok(())
    })
}

pub fn make_tpm2_device_monitor(timeout: Usec) -> Result<TokenDeviceMonitor> {
    make(timeout, "tpmrm", |m| {
        m.filter_add_match_subsystem_devtype("tpmrm", None);
        Ok(())
    })
}

impl TokenDeviceMonitor {
    /// Waits for one event, and then takes all others that are there. `EAGAIN` after the timeout.
    pub fn run(&mut self) -> Result {
        let mut processed = false;
        loop {
            let left = if self.deadline == USEC_INFINITY {
                USEC_INFINITY
            } else {
                self.deadline.saturating_sub(now(libc::CLOCK_MONOTONIC))
            };
            let events = if left == 0 {
                0
            } else {
                let timeout = if processed { 0 } else { left };
                match fd_wait_for_event(self.monitor.fd(), libc::POLLIN, timeout) {
                    Err(Errno::EINTR) => continue,
                    r => r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?,
                }
            };
            if events == 0 && processed && left > 0 {
                return Ok(());
            }
            if events == 0 {
                log_notice!(
                    "Timed out waiting for security device, aborting security device based authentication attempt."
                );
                return Err(Errno::EAGAIN);
            }
            // A message that is damaged is no reason to stop waiting.
            let _ = self.monitor.receive();
            processed = true;
        }
    }
}
