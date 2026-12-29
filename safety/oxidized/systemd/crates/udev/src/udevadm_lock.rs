//! `src/udev/udevadm-lock.c`

use std::ffi::CString;
use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::blockdev_util::{block_get_whole_disk, btrfs_get_block_device_at};
use sd_basic::devnum_util::format_devnum;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::lock_util::{LockType, lock_generic, lock_generic_with_timeout};
use sd_basic::log::log_open;
use sd_basic::path_util::{path_make_absolute_cwd, path_simplify};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::signal_util::ignore_signals;
use sd_basic::time::{
    USEC_INFINITY, Usec, format_timespan, now, parse_sec, timestamp_is_set, usec_add,
    usec_sub_unsigned,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info};
use sd_device::devname_from_devnum;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, OptionParserMode, VERSION_WITH_V, option, option_namespace,
};

use crate::{common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-lock"),
    HELP,
    VERSION_WITH_V,
    option("d", "device", "DEVICE", "Block device to lock"),
    option(
        "b",
        "backing",
        "FILE",
        "File whose backing block device to lock",
    ),
    option(
        "t",
        "timeout",
        "SECS",
        "Block at most the specified time waiting for lock",
    ),
    option(
        "p",
        "print",
        "",
        "Only show which device would be locked, without running the command",
    ),
    INTROSPECT_CLI,
];

struct Args {
    timeout_usec: Usec,
    devices: Vec<String>,
    backing: Vec<String>,
    cmdline: Vec<String>,
    print: bool,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        timeout_usec: USEC_INFINITY,
        devices: Vec::new(),
        backing: Vec::new(),
        cmdline: Vec::new(),
        print: false,
    };
    let mut opts =
        verb_option_parser(argv, "udevadm-lock").mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        match c {
            "device" | "backing" => {
                let arg = opts.arg();
                let s = path_make_absolute_cwd(arg)
                    .map_err(|e| log_error_errno!(e, "Failed to make path '{arg}' absolute"))?;
                let s = path_simplify(&s);
                let l = if c == "device" {
                    &mut args.devices
                } else {
                    &mut args.backing
                };
                if !l.contains(&s) {
                    l.push(s);
                }
            }
            "timeout" => {
                let arg = opts.arg();
                args.timeout_usec = parse_sec(arg).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --timeout= parameter: {arg}");
                })?;
            }
            "print" => args.print = true,
            _ => return common_option(c, "lock"),
        }
    }

    args.cmdline = opts.args();
    if args.print && !args.cmdline.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No arguments expected."
        ));
    }
    if !args.print && args.cmdline.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Too few arguments, command to execute."
        ));
    }
    if args.devices.is_empty() && args.backing.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No devices to lock specified, refusing."
        ));
    }
    Ok(Some(args))
}

/// With `backing` the path may also be a file or directory, for the device its file system is on.
fn path_get_whole_disk(path: &str, backing: bool) -> Result<libc::dev_t> {
    let fd = open(path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty())?;
    let st = fstat(&fd)?;
    let devnum = match st.st_mode & libc::S_IFMT {
        libc::S_IFBLK => st.st_rdev,
        libc::S_IFREG | libc::S_IFDIR if !backing => return Err(Errno::ENOTBLK),
        libc::S_IFREG | libc::S_IFDIR if libc::major(st.st_dev) != 0 => st.st_dev,
        libc::S_IFREG | libc::S_IFDIR => match btrfs_get_block_device_at(fd.as_fd(), "") {
            Err(Errno::ENOTTY) => return Err(Errno::ENOTBLK),
            r => r?.unwrap_or(0),
        },
        _ => return Err(Errno::ENOTBLK),
    };
    block_get_whole_disk(devnum)
}

fn lock_device(path: &str, devno: libc::dev_t, deadline: Usec) -> Result<OwnedFd> {
    // Closing a descriptor that is open for writing makes udevd look at the device again.
    let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = open(path, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{path}'"))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFBLK || st.st_rdev != devno {
        return Err(log_error_synthetic!(
            Errno::ENXIO,
            "Path '{path}' no longer refers to specified block device {}.",
            format_devnum(devno)
        ));
    }

    let ellipsis = glyph(Glyph::Ellipsis);
    let mut r = lock_generic(fd.as_fd(), LockType::Bsd, libc::LOCK_EX | libc::LOCK_NB);
    if r == Err(Errno::EAGAIN) {
        r = match deadline {
            0 => {
                return Err(log_error_synthetic!(
                    Errno::EBUSY,
                    "Device '{path}' is currently locked."
                ));
            }
            USEC_INFINITY => {
                log_info!("Device '{path}' is currently locked, waiting{ellipsis}");
                lock_generic(fd.as_fd(), LockType::Bsd, libc::LOCK_EX)
            }
            _ => {
                let left = usec_sub_unsigned(deadline, now(libc::CLOCK_MONOTONIC));
                log_info!(
                    "Device '{path}' is currently locked, waiting {}{ellipsis}",
                    format_timespan(left, 0)
                );
                lock_generic_with_timeout(fd.as_fd(), LockType::Bsd, libc::LOCK_EX, left)
            }
        };
        if r == Err(Errno::ETIMEDOUT) {
            return Err(log_error_errno_field!(Errno::ETIMEDOUT, "Timeout reached."));
        }
    }
    r.map_err(|e| log_error_errno!(e, "Failed to lock device '{path}'"))?;

    log_debug!(
        "Successfully locked {path} ({}){ellipsis}",
        format_devnum(devno)
    );
    Ok(fd)
}

/// Runs in the child.
fn exec_command(cmdline: &[String]) -> ! {
    let args: Vec<CString> = cmdline
        .iter()
        .filter_map(|a| CString::new(a.as_str()).ok())
        .collect();
    let Err(e) = nix::unistd::execvp(&args[0], &args);
    let _ = log_open();
    log_error_errno!(e, "Failed to execute {}", cmdline[0]);
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

pub fn verb_lock_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mut devnos = Vec::new();
    for (paths, backing) in [(&args.devices, false), (&args.backing, true)] {
        for path in paths {
            let devno = path_get_whole_disk(path, backing).map_err(|e| {
                log_error_errno!(e, "Failed to find whole block device for '{path}'")
            })?;
            if devnos.contains(&devno) {
                log_debug!(
                    "Device {} already listed for locking, ignoring.",
                    format_devnum(devno)
                );
            } else {
                devnos.push(devno);
            }
        }
    }
    // Everybody has to lock them in the same order.
    devnos.sort_by_key(|d| (libc::major(*d), libc::minor(*d)));

    let deadline = if timestamp_is_set(args.timeout_usec) {
        usec_add(now(libc::CLOCK_MONOTONIC), args.timeout_usec)
    } else {
        args.timeout_usec
    };

    let mut fds = Vec::new();
    for devno in devnos {
        let node = devname_from_devnum(libc::S_IFBLK, devno)
            .map_err(|e| log_error_errno!(e, "Failed to format block device path"))?;
        if args.print {
            println!("{node}");
        } else {
            fds.push(lock_device(&node, devno, deadline)?);
        }
    }
    if args.print {
        return Ok(0);
    }

    // Interrupting is for the child.
    let _ = ignore_signals(&[libc::SIGINT]);

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    let pidref = match pidref_safe_fork("(lock)", flags)? {
        ForkResult::Child(_) => exec_command(&args.cmdline),
        ForkResult::Parent(pidref) => pidref,
    };
    pidref_wait_for_terminate_and_check(Some(&args.cmdline[0]), &pidref, WaitFlags::empty())
}
