//! systemd-timesyncd: `src/timesync/timesyncd.c`

sd_basic::link_shared_library!();

mod timesyncd_bus;
mod timesyncd_conf;
mod timesyncd_manager;
mod timesyncd_ntp_message;
mod timesyncd_server;

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::clock_util::{TIME_EPOCH, TIMESYNCD_CLOCK_FILE, clock_is_localtime};
use sd_basic::daemon_util::{NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::fs_util::{touch, touch_file};
use sd_basic::log::{LOG_INFO, log_set_facility};
use sd_basic::sd_messages::SD_MESSAGE_TIME_BUMP;
use sd_basic::stat_util::{FileStat, MODE_INVALID};
use sd_basic::time::{USEC_PER_SEC, Usec, format_timestamp, now, timespec_store};
use sd_basic::user_util::{GID_INVALID, UID_INVALID};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_struct,
    log_warning_errno,
};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::network_util::network_is_online;
use sd_shared::verbs::{Cli, Item};

use timesyncd_bus::{BUS_OBJECTS, manager_connect_bus};
use timesyncd_conf::{manager_parse_config_file, manager_parse_fallback_string};
use timesyncd_manager::{manager_connect, manager_new, manager_setup_save_time_event};

/// Upstream's default. Distributions are asked to set up their own.
const NTP_SERVERS: &str = "time1.google.com time2.google.com time3.google.com time4.google.com";

const LOG_CRON: i32 = 9 << 3;

fn mtime(st: &FileStat) -> Usec {
    st.st_mtime as Usec * USEC_PER_SEC + st.st_mtime_nsec as Usec / 1000
}

/// Makes sure that the time stamp of the file is later than any before, for which some file systems need a larger step.
fn advance_tstamp(fd: BorrowedFd<'_>, epoch: Usec) -> Result {
    let target = epoch.max(now(libc::CLOCK_REALTIME));
    let mut a = 1;
    while a <= 10 * USEC_PER_SEC {
        let ts = [timespec_store(target + a); 2];
        // SAFETY: two time stamps, as the call wants them.
        if let Err(e) = Errno::result(unsafe { libc::futimens(fd.as_raw_fd(), ts.as_ptr()) }) {
            log_warning_errno!(e, "Unable to update mtime of timestamp file, ignoring");
            return Ok(());
        }
        let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat timestamp file"))?;
        if mtime(&st) > target {
            log_debug!("Successfully touched timestamp file.");
            return Ok(());
        }
        log_debug!(
            "Tried to advance timestamp mtime by {a}, but this didn't work, file system timestamp granularity too \
             coarse?"
        );
        a *= 10;
    }
    log_debug!("Gave up trying to advance timestamp file.");
    Ok(())
}

/// Begins where the clock was the last time, for machines without a hardware clock, but not before the build of systemd.
fn load_clock_timestamp() -> Result {
    let mut epoch = TIME_EPOCH * USEC_PER_SEC;
    let path = TIMESYNCD_CLOCK_FILE;
    match open(
        path,
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o644),
    ) {
        Ok(fd) => {
            let st = fstat(&fd)
                .map_err(|e| log_error_errno!(e, "Unable to stat timestamp file {path}"))?;
            epoch = epoch.max(mtime(&st));
            let _ = advance_tstamp(fd.as_fd(), epoch);
        }
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Unable to open timestamp file {path}, ignoring");
            }
            if let Err(e) = touch_file(path, false, epoch, UID_INVALID, GID_INVALID, MODE_INVALID) {
                log_debug_errno!(e, "Failed to create {path}, ignoring");
            }
        }
    }

    if now(libc::CLOCK_REALTIME) > epoch {
        return Ok(());
    }
    let ts = timespec_store(epoch + 1);
    // SAFETY: the kernel only reads the structure.
    let r = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &raw const ts) };
    if let Err(e) = Errno::result(r) {
        log_warning_errno!(e, "Failed to advance system clock, ignoring");
        return Ok(());
    }
    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_TIME_BUMP, "REALTIME_USEC" => epoch + 1, "DIRECTION" => "forwards"],
        "System clock time advanced to {}: {}",
        if epoch > TIME_EPOCH * USEC_PER_SEC { "recorded timestamp" } else { "built-in epoch" },
        format_timestamp(epoch + 1).as_deref().unwrap_or("(null)")
    );
    Ok(())
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-timesyncd"],
    "Synchronize the system clock across the network.",
    &["systemd-timesyncd.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_set_facility(LOG_CRON);
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };
    load_clock_timestamp()?;

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Failed to allocate manager"))?;
    manager_connect_bus(&mut m).map_err(|e| log_error_errno!(e, "Could not connect to bus"))?;

    if clock_is_localtime(None).unwrap_or(false) {
        log_info!(
            "The system is configured to read the RTC time in the local time zone. This mode cannot be fully \
             supported. All system time to RTC updates are disabled."
        );
        m.rtc_local_time = true;
    }
    if let Err(e) = manager_parse_config_file(&mut m) {
        log_warning_errno!(e, "Failed to parse configuration file");
    }
    manager_parse_fallback_string(&mut m, NTP_SERVERS)
        .map_err(|e| log_error_errno!(e, "Failed to parse fallback server strings"))?;

    log_debug!("systemd-timesyncd running as pid {}", std::process::id());
    let _notify = notify_start("READY=1\nSTATUS=Daemon is running", NOTIFY_STOPPING_MESSAGE);
    manager_setup_save_time_event(&mut m)?;
    if network_is_online() {
        manager_connect(&mut m)?;
    }

    event_loop(&mut m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;

    // The time the next boot begins with.
    if let Err(e) = touch(TIMESYNCD_CLOCK_FILE) {
        log_debug_errno!(e, "Failed to touch {TIMESYNCD_CLOCK_FILE}, ignoring");
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
