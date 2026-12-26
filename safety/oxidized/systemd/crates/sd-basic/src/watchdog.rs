//! `src/shared/watchdog.c`: the hardware watchdog.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};

use crate::errno::{Errno, Result, errno_is_not_supported};
use crate::fileio::{WriteStringFileFlags, read_virtual_file, write_string_file};
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use crate::path_util::path_in_set;
use crate::sd_messages::{
    SD_MESSAGE_WATCHDOG_OPEN_FAILED, SD_MESSAGE_WATCHDOG_OPENED, SD_MESSAGE_WATCHDOG_PING_FAILED,
};
use crate::stat_util::stat_verify_char;
use crate::string_util::{WHITESPACE, delete_trailing_chars, free_and_strdup};
use crate::time::{
    DualTimestamp, RateLimit, USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, map_clock_usec,
    now, timestamp_is_set, usec_sub_unsigned,
};

/// The kernel calculates in milliseconds with 32 bits since version 4.5.
const WATCHDOG_TIMEOUT_MAX_SEC: u64 = u32::MAX as u64 / 1000;
/// How many times to ping the watchdog in total before giving up on it.
const WATCHDOG_MAX_FAILED_PINGS: u32 = 15;
/// From the kernel's driver.
const WATCHDOG_GOV_NAME_MAXLEN: usize = 20;

#[repr(C)]
struct WatchdogInfo {
    options: u32,
    firmware_version: u32,
    identity: [u8; 32],
}

const WDIOS_DISABLECARD: i32 = 0x0001;
const WDIOS_ENABLECARD: i32 = 0x0002;

nix::ioctl_read!(wdioc_getsupport, b'W', 0, WatchdogInfo);
// Despite its name the kernel reads the flags.
nix::ioctl_read!(wdioc_setoptions, b'W', 4, i32);
nix::ioctl_read!(wdioc_keepalive, b'W', 5, i32);
nix::ioctl_readwrite!(wdioc_settimeout, b'W', 6, i32);
nix::ioctl_read!(wdioc_gettimeout, b'W', 7, i32);
nix::ioctl_readwrite!(wdioc_setpretimeout, b'W', 8, i32);
nix::ioctl_read!(wdioc_getpretimeout, b'W', 9, i32);

struct Watchdog {
    /// Why it is not open, `EBADF` if nobody tried yet.
    fd: Result<OwnedFd>,
    device: Option<String>,
    /// 0 closes the device and `USEC_INFINITY` does not change its timeout.
    timeout: Usec,
    /// 0 disables it and `USEC_INFINITY` does not change it.
    pretimeout: Usec,
    last_good_ping: Usec,
    last_bad_ping: Usec,
    bad_pings: u32,
    /// Depends on kernel modules, which might be loaded at runtime.
    supports_pretimeout: bool,
    pretimeout_governor: Option<String>,
    open_ratelimit: RateLimit,
}

static WATCHDOG: Mutex<Watchdog> = Mutex::new(Watchdog {
    fd: Err(Errno::EBADF),
    device: None,
    timeout: 0,
    pretimeout: 0,
    last_good_ping: USEC_INFINITY,
    last_bad_ping: USEC_INFINITY,
    bad_pings: 0,
    supports_pretimeout: false,
    pretimeout_governor: None,
    open_ratelimit: RateLimit::new(0, 1),
});

fn watchdog() -> MutexGuard<'static, Watchdog> {
    WATCHDOG.lock().unwrap_or_else(PoisonError::into_inner)
}

fn saturated_usec_to_sec(val: Usec) -> i32 {
    val.div_ceil(USEC_PER_SEC).min(WATCHDOG_TIMEOUT_MAX_SEC) as i32
}

impl Watchdog {
    fn raw_fd(&self) -> Result<i32> {
        self.fd
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .map_err(|_e| Errno::EBADF)
    }

    fn get_sysfs_path(&self, filename: &str) -> Result<String> {
        let st = fstat(self.fd.as_ref().map_err(|_e| Errno::EBADF)?)?;
        stat_verify_char(&st)?;
        Ok(format!(
            "/sys/dev/char/{}:{}/{filename}",
            libc::major(st.st_rdev),
            libc::minor(st.st_rdev)
        ))
    }

    fn get_pretimeout_governor(&self) -> Result<String> {
        let sys_fn = self.get_sysfs_path("pretimeout_governor")?;
        crate::log_info!("Watchdog: reading from {sys_fn}");
        let (gov, _) = read_virtual_file(&sys_fn, Some(WATCHDOG_GOV_NAME_MAXLEN - 1))?;
        Ok(delete_trailing_chars(&String::from_utf8_lossy(&gov), WHITESPACE).into())
    }

    fn set_pretimeout_governor(&self) -> Result {
        let Some(governor) = self
            .pretimeout_governor
            .as_deref()
            .filter(|g| !g.is_empty())
        else {
            return Ok(());
        };
        let sys_fn = self.get_sysfs_path("pretimeout_governor")?;
        crate::log_info!("Watchdog: setting pretimeout_governor to '{governor}' via '{sys_fn}'");
        write_string_file(
            &sys_fn,
            governor,
            WriteStringFileFlags::DISABLE_BUFFER
                | WriteStringFileFlags::VERIFY_ON_FAILURE
                | WriteStringFileFlags::VERIFY_IGNORE_NEWLINE,
        )
        .map_err(|e| {
            crate::log_error_errno!(
                e,
                "Failed to set watchdog pretimeout_governor to '{governor}'"
            )
        })
    }

    fn set_enable(&self, enable: bool) -> Result {
        let fd = self.raw_fd()?;
        let mut flags = if enable {
            WDIOS_ENABLECARD
        } else {
            WDIOS_DISABLECARD
        };
        // SAFETY: the argument is an int, which the kernel reads.
        let Err(e) = (unsafe { wdioc_setoptions(fd, &mut flags) }) else {
            return Ok(());
        };
        if !enable {
            return Err(crate::log_warning_errno!(
                e,
                "Failed to disable hardware watchdog, ignoring"
            ));
        }
        // ENOTTY means the watchdog is always enabled so we're fine.
        let unsupported = errno_is_not_supported(e);
        let level = if unsupported { LOG_DEBUG } else { LOG_WARNING };
        crate::log_full_errno!(level, e, "Failed to enable hardware watchdog, ignoring");
        if unsupported { Ok(()) } else { Err(e) }
    }

    #[expect(clippy::panic_in_result_fn, reason = "the assertion is C's")]
    fn read_timeout(&mut self) -> Result {
        let mut sec = 0;
        // SAFETY: the kernel writes an int.
        unsafe { wdioc_gettimeout(self.raw_fd()?, &mut sec) }?;
        assert!(sec > 0, "the driver has a timeout of {sec}s");
        self.timeout = sec as Usec * USEC_PER_SEC;
        Ok(())
    }

    /// What the driver made of it is stored.
    #[expect(clippy::panic_in_result_fn, reason = "the assertion is C's")]
    fn set_timeout(&mut self) -> Result {
        let mut sec = saturated_usec_to_sec(self.timeout);
        // SAFETY: the kernel reads and writes an int.
        unsafe { wdioc_settimeout(self.raw_fd()?, &mut sec) }?;
        assert!(sec > 0, "the driver has a timeout of {sec}s");
        self.timeout = sec as Usec * USEC_PER_SEC;
        Ok(())
    }

    fn read_pretimeout(&mut self) -> Result {
        let mut sec = 0;
        // SAFETY: the kernel writes an int.
        if let Err(e) = unsafe { wdioc_getpretimeout(self.raw_fd()?, &mut sec) } {
            self.pretimeout = 0;
            let level = if errno_is_not_supported(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            return Err(crate::log_full_errno!(
                level,
                e,
                "Failed to get watchdog pretimeout value, ignoring"
            ));
        }
        self.pretimeout = sec as Usec * USEC_PER_SEC;
        Ok(())
    }

    fn set_pretimeout(&mut self) -> Result {
        let wanted = saturated_usec_to_sec(self.pretimeout);
        let mut sec = wanted;
        // SAFETY: the kernel reads and writes an int.
        if let Err(e) = unsafe { wdioc_setpretimeout(self.raw_fd()?, &mut sec) } {
            self.pretimeout = 0;
            if errno_is_not_supported(e) {
                crate::log_info!("Watchdog does not support pretimeouts.");
                return Ok(());
            }
            let t = format_timespan(wanted as Usec * USEC_PER_SEC, USEC_PER_SEC);
            return Err(crate::log_error_errno!(
                e,
                "Failed to set watchdog pretimeout to {t}"
            ));
        }
        // The ioctl does not return the actual value.
        let _ = self.read_pretimeout();
        Ok(())
    }

    fn ping_now(&mut self) -> Result {
        let mut unused = 0;
        // SAFETY: the kernel ignores the argument.
        let r = unsafe { wdioc_keepalive(self.raw_fd()?, &mut unused) };
        let device = self.device.clone().unwrap_or_default();
        match r {
            Err(e) => {
                self.last_bad_ping = now(libc::CLOCK_BOOTTIME);
                self.bad_pings += 1;
                let bad_pings = self.bad_pings;
                if bad_pings >= WATCHDOG_MAX_FAILED_PINGS {
                    crate::log_struct_errno!(
                        LOG_ERR,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_PING_FAILED, "WATCHDOG_DEVICE" => device],
                        "Failed to ping hardware watchdog {device}, closing watchdog after {bad_pings} attempts"
                    );
                    self.close(true);
                } else {
                    crate::log_struct_errno!(
                        LOG_WARNING,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_PING_FAILED, "WATCHDOG_DEVICE" => device],
                        "Failed to ping hardware watchdog {device}"
                    );
                }
                Err(e)
            }
            Ok(_) => {
                self.last_good_ping = now(libc::CLOCK_BOOTTIME);
                if self.bad_pings > 0 {
                    crate::log_struct!(
                        LOG_INFO,
                        ["WATCHDOG_DEVICE" => device],
                        "Successfully pinged hardware watchdog {device} after {} attempts: Success",
                        self.bad_pings + 1
                    );
                    self.bad_pings = 0;
                    self.last_bad_ping = USEC_INFINITY;
                }
                Ok(())
            }
        }
    }

    fn update_pretimeout(&mut self) -> Result {
        if self.fd.is_err() || self.timeout == USEC_INFINITY || self.pretimeout == USEC_INFINITY {
            return Ok(());
        }
        if !self.supports_pretimeout && self.pretimeout == 0 {
            return Ok(());
        }

        // The configuration changed, do not assume it can still work, as modules might have been
        // unloaded.
        self.supports_pretimeout = false;
        let _ = self.set_pretimeout_governor();

        let governor = self.get_pretimeout_governor().map_err(|e| {
            crate::log_warning_errno!(e, "Watchdog: failed to read pretimeout governor")
        })?;
        if governor.is_empty() {
            crate::log_warning!(
                "Watchdog: no pretimeout governor detected - is the required kernel module loaded?"
            );
            return Err(Errno::EINVAL);
        }
        self.supports_pretimeout = true;

        let (t_sec, pt_sec) = (
            saturated_usec_to_sec(self.timeout),
            saturated_usec_to_sec(self.pretimeout),
        );
        let r = if pt_sec >= t_sec {
            crate::log_error!(
                "Cannot set watchdog pretimeout to {pt_sec}s ({} watchdog timeout of {t_sec}s)",
                if pt_sec == t_sec {
                    "same as"
                } else {
                    "longer than"
                }
            );
            let _ = self.read_pretimeout();
            Err(Errno::EINVAL)
        } else {
            self.set_pretimeout()
        };

        if self.pretimeout == 0 {
            crate::log_info!("Watchdog pretimeout is disabled.");
        } else {
            let t = format_timespan(self.pretimeout, 0);
            crate::log_info!(
                "Watchdog running with a pretimeout of {t} with governor '{governor}'."
            );
        }
        r
    }

    #[expect(clippy::panic_in_result_fn, reason = "the assertion is C's")]
    fn update_timeout(&mut self) -> Result {
        assert!(self.timeout > 0, "0 means that the watchdog is closed");
        if self.fd.is_err() {
            return Ok(());
        }

        let previous_timeout = self.timeout;
        if self.timeout != USEC_INFINITY
            && let Err(e) = self.set_timeout()
        {
            if !errno_is_not_supported(e) {
                let t = format_timespan(self.timeout, 0);
                return Err(crate::log_error_errno!(
                    e,
                    "Failed to set watchdog hardware timeout to {t}"
                ));
            }
            crate::log_info!(
                "Modifying watchdog hardware timeout is not supported, reusing the programmed timeout."
            );
            self.timeout = USEC_INFINITY;
        }
        if self.timeout == USEC_INFINITY
            && let Err(e) = self.read_timeout()
        {
            if !errno_is_not_supported(e) {
                return Err(crate::log_error_errno!(
                    e,
                    "Failed to query watchdog hardware timeout"
                ));
            }
            crate::log_info!(
                "Reading watchdog hardware timeout is not supported, reusing the configured timeout."
            );
            self.timeout = previous_timeout;
        }

        // The driver may have changed it together with the timeout, and it has to be configured
        // before the watchdog is enabled.
        let _ = self.update_pretimeout();

        self.set_enable(true)?;
        crate::log_info!(
            "Watchdog running with a hardware timeout of {}.",
            format_timespan(self.timeout, 0)
        );
        self.ping_now()
    }

    #[expect(clippy::panic_in_result_fn, reason = "the assertions are C's")]
    fn open(&mut self, ignore_ratelimit: bool) -> Result {
        assert!(self.fd.is_err(), "the watchdog is open already");
        assert!(self.timeout > 0, "0 means that the watchdog is closed");

        self.open_ratelimit.interval = (self.timeout / 2).min(5 * USEC_PER_SEC);
        if !self.open_ratelimit.below() && !ignore_ratelimit {
            return Err(Errno::EWOULDBLOCK);
        }

        // Its directory in sysfs can only be found by the number of the new-style device.
        let try_order = match &self.device {
            Some(device) if !path_in_set(device, &["/dev/watchdog", "/dev/watchdog0"]) => {
                vec![device.clone()]
            }
            _ => vec!["/dev/watchdog0".into(), "/dev/watchdog".into()],
        };
        for wd in try_order {
            self.fd = nix::fcntl::open(
                wd.as_str(),
                OFlag::O_WRONLY | OFlag::O_CLOEXEC,
                Mode::empty(),
            );
            match &self.fd {
                Ok(_) => {
                    self.device = Some(wd);
                    break;
                }
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(crate::log_struct_errno!(
                        LOG_WARNING,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_OPEN_FAILED, "WATCHDOG_DEVICE" => wd],
                        "Failed to open watchdog device {wd}"
                    ));
                }
            }
        }
        let fd = match &self.fd {
            Ok(fd) => fd.as_raw_fd(),
            Err(e) => {
                return Err(match &self.device {
                    Some(device) => crate::log_full_errno_field!(
                        LOG_DEBUG,
                        *e,
                        "Failed to open watchdog device {device}."
                    ),
                    None => crate::log_full_errno_field!(
                        LOG_DEBUG,
                        *e,
                        "Failed to open any watchdog device."
                    ),
                });
            }
        };

        (self.last_good_ping, self.last_bad_ping) = (USEC_INFINITY, USEC_INFINITY);
        self.bad_pings = 0;

        let device = self.device.clone().unwrap_or_default();
        let mut ident = WatchdogInfo {
            options: 0,
            firmware_version: 0,
            identity: [0; 32],
        };
        // SAFETY: the kernel fills in the structure.
        match unsafe { wdioc_getsupport(fd, &mut ident) } {
            Err(e) => {
                crate::log_struct_errno!(
                    LOG_INFO,
                    e,
                    ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_OPENED, "WATCHDOG_DEVICE" => device],
                    "Using hardware watchdog {device}, no support for WDIOC_GETSUPPORT ioctl"
                );
            }
            Ok(_) => {
                let len = ident
                    .identity
                    .iter()
                    .position(|b| *b == 0)
                    .unwrap_or(ident.identity.len());
                crate::log_struct!(
                    LOG_INFO,
                    ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_OPENED, "WATCHDOG_DEVICE" => device],
                    "Using hardware watchdog {device}: '{}', version {:x}.",
                    String::from_utf8_lossy(&ident.identity[..len]),
                    ident.firmware_version
                );
            }
        }

        self.update_timeout().inspect_err(|_| self.close(true))
    }

    /// The effective timeout, in consideration of the pretimeout.
    fn calc_timeout(&self) -> Usec {
        if self.bad_pings >= WATCHDOG_MAX_FAILED_PINGS {
            return 0;
        }
        if self.supports_pretimeout
            && timestamp_is_set(self.pretimeout)
            && self.timeout >= self.pretimeout
        {
            self.timeout - self.pretimeout
        } else {
            self.timeout
        }
    }

    fn runtime_wait(&self, mut divisor: u64) -> Usec {
        let timeout = self.calc_timeout();
        if !timestamp_is_set(timeout) {
            return USEC_INFINITY;
        }

        let or_zero = |t| if timestamp_is_set(t) { t } else { 0 };
        let ts = or_zero(self.last_good_ping).max(or_zero(self.last_bad_ping));
        if ts == 0 {
            return timeout / divisor;
        }
        if ts == self.last_bad_ping {
            divisor *= 5;
        }
        usec_sub_unsigned(ts + timeout / divisor, now(libc::CLOCK_BOOTTIME))
    }

    fn close(&mut self, disarm: bool) {
        // Pinging is a NOP from now on, until watchdog_setup() is called.
        self.timeout = 0;

        // The error has to survive for watchdog_report_if_missing().
        let Ok(fd) = &self.fd else { return };
        if disarm {
            let _ = self.set_enable(false);

            // To be sure, use magic close logic, too.
            loop {
                match nix::unistd::write(fd, b"V") {
                    Err(Errno::EINTR) | Ok(0) => {}
                    Ok(_) => break,
                    Err(e) => {
                        crate::log_warning_errno!(e, "Failed to disarm watchdog timer, ignoring");
                        break;
                    }
                }
            }
        }
        self.fd = Err(Errno::EBADF);
    }
}

pub fn watchdog_get_last_ping(clock: libc::clockid_t) -> Usec {
    map_clock_usec(watchdog().last_good_ping, libc::CLOCK_BOOTTIME, clock)
}

pub fn watchdog_get_last_ping_as_dual_timestamp() -> DualTimestamp {
    DualTimestamp {
        monotonic: watchdog_get_last_ping(libc::CLOCK_MONOTONIC),
        realtime: watchdog_get_last_ping(libc::CLOCK_REALTIME),
    }
}

pub fn watchdog_get_device() -> Option<String> {
    watchdog().device.clone()
}

pub fn watchdog_set_device(path: Option<&str>) {
    let mut w = watchdog();
    if free_and_strdup(&mut w.device, path) {
        w.close(true);
    }
}

/// Opens and arms the watchdog. 0 closes it, `USEC_INFINITY` keeps the timeout it is programmed to.
pub fn watchdog_setup(timeout: Usec) -> Result {
    let mut w = watchdog();
    if timeout == 0 {
        w.close(true);
        return Ok(());
    }
    if w.fd.is_ok() && (timeout == w.timeout || timeout == USEC_INFINITY) {
        return Ok(());
    }

    // Updated by update_timeout() to the closest value the driver supports.
    let previous_timeout = std::mem::replace(&mut w.timeout, timeout);
    if w.fd.is_err() {
        return w.open(false);
    }
    w.update_timeout()
        .inspect_err(|_| w.timeout = previous_timeout)
}

/// 0 disables the pretimeout, `USEC_INFINITY` does nothing.
pub fn watchdog_setup_pretimeout(timeout: Usec) -> Result {
    let mut w = watchdog();
    if (w.fd.is_ok() && timeout == w.pretimeout) || timeout == USEC_INFINITY {
        return Ok(());
    }
    w.pretimeout = timeout;
    w.update_pretimeout()
}

pub fn watchdog_setup_pretimeout_governor(governor: Option<&str>) -> Result {
    let mut w = watchdog();
    w.pretimeout_governor = governor.map(str::to_owned);
    w.set_pretimeout_governor()
}

/// How long to sleep before the next ping: the timeout divided by `divisor` since the last
/// successful one, and a fifth of that after a failure.
pub fn watchdog_runtime_wait(divisor: u32) -> Usec {
    watchdog().runtime_wait(divisor.into())
}

pub fn watchdog_ping() -> Result {
    let mut w = watchdog();
    if w.timeout == 0 {
        return Ok(());
    }
    if w.fd.is_err() {
        // This pings the device if necessary.
        return w.open(false);
    }
    if w.runtime_wait(4) > 0 {
        return Ok(());
    }
    w.ping_now()
}

/// Reports that there is no device, to be called once things have settled down: before that the
/// module may just not have been loaded yet. All other failures were logged when they happened.
pub fn watchdog_report_if_missing() {
    let mut w = watchdog();
    if !matches!(w.fd, Err(Errno::ENOENT)) || w.open(true).is_ok() {
        return;
    }
    let e = w.fd.as_ref().err().copied().unwrap_or(Errno::ENOENT);
    match &w.device {
        Some(device) => crate::log_struct_errno!(
            LOG_WARNING,
            e,
            ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_OPEN_FAILED, "WATCHDOG_DEVICE" => device],
            "Failed to open watchdog device {device} before the initial transaction completed"
        ),
        None => crate::log_struct_errno!(
            LOG_WARNING,
            e,
            ["MESSAGE_ID" => SD_MESSAGE_WATCHDOG_OPEN_FAILED],
            "Failed to open any watchdog device before the initial transaction completed"
        ),
    };
}

pub fn watchdog_close(disarm: bool) {
    watchdog().close(disarm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_are_rounded_up_and_saturate() {
        assert_eq!(saturated_usec_to_sec(1), 1);
        assert_eq!(saturated_usec_to_sec(USEC_PER_SEC), 1);
        assert_eq!(saturated_usec_to_sec(USEC_INFINITY), 4_294_967);
    }

    #[test]
    fn wait_depends_on_the_last_ping() {
        let mut w = watchdog();
        assert_eq!(w.runtime_wait(2), USEC_INFINITY);
        w.timeout = 60 * USEC_PER_SEC;
        assert_eq!(w.runtime_wait(2), 30 * USEC_PER_SEC);
        w.last_good_ping = now(libc::CLOCK_BOOTTIME);
        assert!((29 * USEC_PER_SEC..=30 * USEC_PER_SEC).contains(&w.runtime_wait(2)));
        w.last_bad_ping = w.last_good_ping + 1;
        assert!((5 * USEC_PER_SEC..=6 * USEC_PER_SEC + 1).contains(&w.runtime_wait(2)));
        w.bad_pings = WATCHDOG_MAX_FAILED_PINGS;
        assert_eq!(w.runtime_wait(2), USEC_INFINITY);
        *w = Watchdog {
            fd: Err(Errno::EBADF),
            device: None,
            timeout: 0,
            pretimeout: 0,
            last_good_ping: USEC_INFINITY,
            last_bad_ping: USEC_INFINITY,
            bad_pings: 0,
            supports_pretimeout: false,
            pretimeout_governor: None,
            open_ratelimit: RateLimit::new(0, 1),
        };
    }
}
