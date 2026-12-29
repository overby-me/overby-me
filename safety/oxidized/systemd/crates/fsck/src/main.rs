//! systemd-fsck: `src/fsck/fsck.c`

sd_basic::link_shared_library!();

mod scan;

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::process::ExitCode;

use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{FileStat, Mode, major, stat, umask, utimensat};
use nix::sys::time::TimeSpec;
use nix::unistd::{AccessFlags, access, execvp, pipe};
use sd_basic::creds_util::read_credential_string;
use sd_basic::fs_util::touch;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::path_util::{fsck_exists, fsck_exists_for_fstype};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::socket_util::{connect_unix_path, socket};
use sd_basic::special::{SPECIAL_BASIC_TARGET, SPECIAL_REBOOT_TARGET};
use sd_basic::stat_util::stat_verify_block;
use sd_basic::time::{USEC_PER_MSEC, Usec, now};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_full_errno, log_full_errno_field, log_info, log_warning, log_warning_errno, string_table,
};
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus::names::BUS_ERROR_NO_SUCH_JOB;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_device::{Device, log_device_error_errno, log_device_info, log_device_warning_errno};
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use scan::Scanner;

// The exit status of fsck
const FSCK_SUCCESS: i32 = 0;
const FSCK_ERROR_CORRECTED: i32 = 1 << 0;
const FSCK_SYSTEM_SHOULD_REBOOT: i32 = 1 << 1;
const FSCK_ERRORS_LEFT_UNCORRECTED: i32 = 1 << 2;
const FSCK_OPERATIONAL_ERROR: i32 = 1 << 3;

string_table! {
    enum FsckMode {
        Auto = "auto",
        Force = "force",
        Skip = "skip",
    }
}

string_table! {
    enum FsckRepair {
        No = "no",
        Yes = "yes",
        Preen = "preen",
    }
}

impl FsckRepair {
    fn parse(s: &str) -> Option<Self> {
        Self::from_string_with_boolean(s, Self::Yes)
    }

    fn option(self) -> &'static str {
        match self {
            Self::No => "-n",
            Self::Yes => "-y",
            Self::Preen => "-a",
        }
    }
}

struct Config {
    mode: FsckMode,
    repair: FsckRepair,
}

/// Sets `target`, unless the value makes no sense.
fn set<T>(target: &mut T, parsed: Option<T>, what: &str, value: &str) {
    match parsed {
        Some(v) => *target = v,
        None => {
            log_full_errno_field!(
                LOG_WARNING,
                Errno::EINVAL,
                "Invalid {what}, ignoring: {value}"
            );
        }
    }
}

impl Config {
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) {
        match (key, value) {
            ("fsck.mode" | "fsck.repair", None) => {
                proc_cmdline_value_missing(key, value);
            }
            ("fsck.mode", Some(value)) => {
                let mode = FsckMode::from_string(value);
                set(&mut self.mode, mode, "fsck.mode= parameter", value);
            }
            ("fsck.repair", Some(value)) => {
                let repair = FsckRepair::parse(value);
                set(&mut self.repair, repair, "fsck.repair= parameter", value);
            }
            ("fastboot", None) => self.mode = FsckMode::Skip,
            ("forcefsck", None) => self.mode = FsckMode::Force,
            _ => {}
        }
    }

    fn parse_credentials(&mut self) {
        match read_credential_string("fsck.mode") {
            Err(e) => {
                log_debug_errno!(e, "Failed to read credential 'fsck.mode', ignoring");
            }
            Ok(value) => {
                let mode = FsckMode::from_string(&value);
                set(&mut self.mode, mode, "'fsck.mode' credential", &value);
            }
        }
        match read_credential_string("fsck.repair") {
            Err(e) => {
                log_debug_errno!(e, "Failed to read credential 'fsck.repair', ignoring");
            }
            Ok(value) => {
                let repair = FsckRepair::parse(&value);
                set(&mut self.repair, repair, "'fsck.repair' credential", &value);
            }
        }
    }
}

fn start_target(target: &str, mode: &str) {
    let bus = match bus_connect_system_systemd() {
        Ok(bus) => bus,
        Err(e) => {
            log_error_errno!(e, "Failed to get D-Bus connection");
            return;
        }
    };
    log_info!("Requesting {target}/start/{mode}");

    // Only if it can replace basic.target. That there is no such job means that this is not the start of the system, which
    // is fine.
    let r = bus_call_method(
        &bus,
        &BUS_SYSTEMD_MGR,
        "StartUnitReplace",
        &(SPECIAL_BASIC_TARGET, target, mode),
    );
    if let Err(e) = r
        && !e.has_name(BUS_ERROR_NO_SUCH_JOB)
    {
        log_error_errno_field!(e, "Failed to start unit: {}", e.bus_error_message());
    }
    bus.flush_close();
}

/// Each pass takes a part of the time, with the values of e2fsck.
#[expect(
    clippy::cast_precision_loss,
    reason = "C does it as well, for one decimal place"
)]
fn percent(pass: i32, cur: u64, max: u64) -> f64 {
    const PASS_TABLE: [f64; 6] = [0.0, 70.0, 90.0, 92.0, 95.0, 100.0];

    if pass <= 0 {
        return 0.0;
    }
    let pass = pass as usize;
    if pass >= PASS_TABLE.len() || max == 0 {
        return 100.0;
    }
    let (from, to) = (PASS_TABLE[pass - 1], PASS_TABLE[pass]);
    from + (to - from) * cur as f64 / max as f64
}

fn progress_line(device: &[u8], p: f64) -> Vec<u8> {
    [
        b"\r",
        device,
        format!(": fsck {p:3.1}% complete...\r").as_bytes(),
    ]
    .concat()
}

/// Shows what fsck reports, and wipes it away in the end.
fn process_progress(f: File, console: File) -> Result {
    let console_fd = console.as_raw_fd();
    // As with stdio: an error of the terminal is noticed once the buffer is full, and then there is no point in going on.
    let capacity = console.metadata().map_or(4096, |m| m.blksize() as usize);
    let mut console = BufWriter::with_capacity(capacity, console);
    let mut scanner = Scanner::new(f);
    let mut last: Usec = 0;
    let mut locked = false;
    let mut clear = 0;

    let r = loop {
        let (pass, cur, max, device) = match scanner.next_report() {
            Ok(Some(report)) => report,
            Ok(None) => break Ok(()),
            Err(scan::Error::Read(e)) => {
                break Err(log_warning_errno!(e, "Failed to read from progress pipe"));
            }
            Err(scan::Error::Parse) => {
                break Err(log_full_synthetic!(
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse progress pipe data."
                ));
            }
        };

        // Only one of us shows its progress.
        if !locked {
            // SAFETY: the descriptor belongs to `console`, which lives longer than this call.
            if unsafe { libc::flock(console_fd, libc::LOCK_EX | libc::LOCK_NB) } < 0 {
                continue;
            }
            locked = true;
        }

        let t = now(libc::CLOCK_MONOTONIC);
        if last + 50 * USEC_PER_MSEC > t {
            continue;
        }
        last = t;

        let line = progress_line(&device, percent(pass, cur, max));
        console.write_all(&line).map_err(|_e| Errno::EIO)?;
        let _ = console.flush();
        clear = clear.max(line.len());
    };

    if clear > 0 {
        let _ = write!(console, "\r{:clear$}\r", "");
        let _ = console.flush();
    }
    r
}

/// Returns a descriptor that fsck inherits.
fn fsck_progress_socket() -> Result<OwnedFd> {
    let fd = socket(libc::AF_UNIX, libc::SOCK_STREAM, 0)
        .map_err(|e| log_warning_errno!(e, "socket()"))?;
    connect_unix_path(fd.as_fd(), AT_FDCWD, "/run/systemd/fsck.progress").map_err(|e| {
        let level = if matches!(e, Errno::ECONNREFUSED | Errno::ENOENT) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to connect to progress socket, ignoring")
    })?;
    Ok(fd)
}

/// What to check
struct Target {
    dev: Device,
    device: OsString,
    root_directory: bool,
}

fn target_from_argument(device: &OsStr) -> Result<Target> {
    let name = device.to_string_lossy();
    let st: FileStat = stat(device).map_err(|e| log_error_errno!(e, "Failed to stat {name}"))?;
    stat_verify_block(&st)
        .map_err(|e| log_full_errno_field!(LOG_ERR, e, "'{name}' is not a block device."))?;
    let dev = Device::new_from_stat_rdev(&st)
        .map_err(|e| log_error_errno!(e, "Failed to detect device {name}"))?;
    Ok(Target {
        dev,
        device: device.to_owned(),
        root_directory: false,
    })
}

/// None if there is nothing to do.
fn target_from_root_directory() -> Result<Option<Target>> {
    let st = stat("/").map_err(|e| log_error_errno!(e, "Failed to stat() the root directory"))?;
    if major(st.st_dev) == 0 {
        log_debug!("Root directory is virtual or btrfs, skipping check.");
        return Ok(None);
    }

    // Changes nothing, but works only if the file system is writable already.
    let atime = TimeSpec::new(st.st_atime, st.st_atime_nsec);
    let mtime = TimeSpec::new(st.st_mtime, st.st_mtime_nsec);
    let follow = nix::sys::stat::UtimensatFlags::FollowSymlink;
    if utimensat(AT_FDCWD, "/", &atime, &mtime, follow).is_ok() {
        log_info!("Root directory is writable, skipping check.");
        return Ok(None);
    }

    let dev = Device::new_from_devnum('b', st.st_dev)
        .map_err(|e| log_error_errno!(e, "Failed to detect root device"))?;
    let device = dev.devname().map_err(|e| {
        log_device_error_errno!(&dev, e, "Failed to detect device node of root directory")
    })?;
    Ok(Some(Target {
        dev,
        device: device.into(),
        root_directory: true,
    }))
}

/// Whether there is a program for this file system. If we cannot tell, then maybe.
fn can_be_checked(dev: &Device) -> bool {
    if let Ok(fstype) = dev.property_value("ID_FS_TYPE") {
        match fsck_exists_for_fstype(&fstype) {
            Ok(true) => {}
            Ok(false) => {
                log_device_info!(
                    dev,
                    "fsck.{fstype} doesn't exist, not checking file system."
                );
                return false;
            }
            Err(e) => {
                log_device_warning_errno!(
                    dev,
                    e,
                    "Couldn't detect if fsck.{fstype} may be used, proceeding"
                );
            }
        }
    } else {
        match fsck_exists() {
            Ok(true) => {}
            Ok(false) => {
                log_device_info!(
                    dev,
                    "The fsck command does not exist, not checking file system."
                );
                return false;
            }
            Err(e) => {
                log_device_warning_errno!(
                    dev,
                    e,
                    "Couldn't detect if the fsck command may be used, proceeding"
                );
            }
        }
    }
    true
}

/// Runs in the child, and only returns if it fails.
fn exec_fsck(config: &Config, target: &Target, progress_pipe: Option<OwnedFd>) {
    // A daemon that shows the progress, if there is one, or else our own parent.
    let progress_fd: Option<RawFd> = match fsck_progress_socket() {
        Ok(socket) => {
            drop(progress_pipe);
            Some(socket.into_raw_fd())
        }
        Err(_) => progress_pipe.map(IntoRawFd::into_raw_fd),
    };
    let dash_c = progress_fd.map(|fd| format!("-C{fd}"));

    // -l is for the lock below /run/fsck/, without which fsck may start on the same disk several times.
    let mut cmdline = vec!["fsck", config.repair.option(), "-T", "-l"];
    if !target.root_directory {
        cmdline.push("-M");
    }
    if config.mode == FsckMode::Force {
        cmdline.push("-f");
    }
    cmdline.extend(dash_c.as_deref());
    let argv: std::result::Result<Vec<CString>, _> = cmdline
        .into_iter()
        .map(OsStr::new)
        .chain([target.device.as_os_str()])
        .map(|a| CString::new(a.as_bytes()))
        .collect();
    if let Ok(argv) = argv {
        let Err(_) = execvp(&argv[0], &argv);
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    if argv.len() > 2 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program expects one or no arguments."
        ));
    }

    umask(Mode::from_bits_truncate(0o022));

    let mut config = Config {
        mode: FsckMode::Auto,
        repair: FsckRepair::Preen,
    };
    let parsed = proc_cmdline_parse(
        |key, value| {
            config.parse_proc_cmdline_item(key, value);
            Ok(())
        },
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    config.parse_credentials();

    let show_progress = access("/run/systemd/show-status", AccessFlags::F_OK).is_ok();

    if config.mode == FsckMode::Skip {
        return Ok(0);
    }

    let target = match argv.get(1) {
        Some(device) => target_from_argument(device)?,
        None => match target_from_root_directory()? {
            Some(target) => target,
            None => return Ok(0),
        },
    };
    if !can_be_checked(&target.dev) {
        return Ok(0);
    }

    let console = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open("/dev/console")
        .ok();
    // fsck inherits its end, so these are without O_CLOEXEC.
    let (read_end, write_end) = if console.is_some() && show_progress {
        let (r, w) = pipe().map_err(|e| log_error_errno!(e, "pipe()"))?;
        (Some(r), Some(w))
    } else {
        (None, None)
    };

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE;
    let pidref = match pidref_safe_fork("(fsck)", flags)? {
        ForkResult::Child(_) => {
            drop(read_end);
            exec_fsck(&config, &target, write_end);
            // SAFETY: the exit handlers are the parent's.
            unsafe { libc::_exit(FSCK_OPERATIONAL_ERROR) }
        }
        ForkResult::Parent(pidref) => pidref,
    };

    if let Some(console) = console {
        drop(write_end);
        if let Some(read_end) = read_end {
            let _ = process_progress(read_end.into(), console);
        }
    }

    let exit_status =
        pidref_wait_for_terminate_and_check(Some("fsck"), &pidref, WaitFlags::LOG_ABNORMAL)?;
    if exit_status & !FSCK_ERROR_CORRECTED != FSCK_SUCCESS {
        log_error!("fsck failed with exit status {exit_status}.");

        if exit_status & FSCK_SYSTEM_SHOULD_REBOOT != 0 && target.root_directory {
            start_target(SPECIAL_REBOOT_TARGET, "replace-irreversibly");
            return Err(Errno::EINVAL);
        }
        if exit_status & (FSCK_SYSTEM_SHOULD_REBOOT | FSCK_ERRORS_LEFT_UNCORRECTED) == 0 {
            log_warning!("Ignoring error.");
        }
    }

    if exit_status & FSCK_ERROR_CORRECTED != 0 {
        let _ = touch("/run/systemd/quotacheck");
    }

    let failed = exit_status & (FSCK_SYSTEM_SHOULD_REBOOT | FSCK_ERRORS_LEFT_UNCORRECTED) != 0;
    Ok(i32::from(failed))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_are_those_of_e2fsck() {
        assert_eq!(percent(0, 1, 2), 0.0);
        assert_eq!(percent(-1, 1, 2), 0.0);
        assert_eq!(percent(1, 0, 10), 0.0);
        assert_eq!(percent(1, 5, 10), 35.0);
        assert_eq!(percent(2, 5, 10), 80.0);
        assert_eq!(percent(5, 10, 10), 100.0);
        assert_eq!(percent(6, 0, 10), 100.0);
        assert_eq!(percent(3, 7, 0), 100.0);
    }

    #[test]
    fn a_line_has_one_decimal_place() {
        assert_eq!(
            progress_line(b"/dev/sda1", 7.0),
            b"\r/dev/sda1: fsck 7.0% complete...\r"
        );
        assert_eq!(
            progress_line(b"/dev/sda1", 70.25),
            b"\r/dev/sda1: fsck 70.2% complete...\r"
        );
    }

    #[test]
    fn booleans_stand_for_repairs() {
        assert_eq!(FsckRepair::parse("1").map(FsckRepair::option), Some("-y"));
        assert_eq!(FsckRepair::parse("off").map(FsckRepair::option), Some("-n"));
        assert_eq!(
            FsckRepair::parse("preen").map(FsckRepair::option),
            Some("-a")
        );
        assert_eq!(FsckRepair::parse("maybe"), None);
    }
}
