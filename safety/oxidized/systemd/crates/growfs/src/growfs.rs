//! systemd-growfs: `src/growfs/growfs.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libblkid.so.1", "libcryptsetup.so.12";
}

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::argv_util::get_program_name;
use sd_basic::blockdev_util::get_block_device_fd;
use sd_basic::btrfs_util::btrfs_log_dev_root;
use sd_basic::devnum_util::format_devnum;
use sd_basic::format_util::format_bytes;
use sd_basic::log::{LOG_ERR, LOG_WARNING};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::string_util::strnull;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning_errno,
};
use sd_device::{device_open_from_devnum, devname_from_devnum};
use sd_dissect::blockdev_util::{blockdev_get_device_size, get_block_device_harder_fd};
use sd_dissect::dissect_image::probe_filesystem;
use sd_dissect::resize_fs::resize_fs;
use sd_shared::cryptsetup_util::{CryptDevice, dlopen_cryptsetup};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-growfs"],
    abstract_: "Grow filesystem or encrypted payload to device size.",
    argspec: &["MOUNTPOINT"],
    man_pages: &["systemd-growfs@.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("n", "dry-run", "", "Just print what would be done"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct Args {
    target: String,
    dry_run: bool,
}

fn resize_crypt_luks_device(devno: libc::dev_t, main_devno: libc::dev_t, dry_run: bool) -> Result {
    dlopen_cryptsetup(LOG_WARNING)?;

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let (main_devfd, main_devpath) = device_open_from_devnum(libc::S_IFBLK, main_devno, flags)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open main block device {}",
                format_devnum(main_devno)
            )
        })?;
    let size = blockdev_get_device_size(main_devfd.as_fd()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to query size of \"{main_devpath}\" (before resize)"
        )
    })?;
    log_debug!("{main_devpath} is {size} bytes");

    let devpath = devname_from_devnum(libc::S_IFBLK, devno)
        .map_err(|e| log_error_errno!(e, "Failed to get devpath of {}", format_devnum(devno)))?;
    let cd = CryptDevice::init(&devpath)
        .map_err(|e| log_error_errno!(e, "crypt_init(\"{devpath}\") failed"))?;
    cd.load(None)
        .map_err(|e| log_debug_errno!(e, "Failed to load LUKS metadata for {devpath}"))?;
    if dry_run {
        return Ok(());
    }

    cd.resize(&main_devpath, 0)
        .map_err(|e| log_error_errno!(e, "crypt_resize() of {devpath} failed"))?;
    match blockdev_get_device_size(main_devfd.as_fd()) {
        Ok(size) => log_debug!("{main_devpath} is now {size} bytes"),
        Err(e) => {
            log_warning_errno!(e, "Failed to query size of \"{devpath}\" (after resize)");
        }
    }
    Ok(())
}

fn not_backed_by_block_device(target: &str) -> Errno {
    log_error_synthetic!(
        Errno::ENODEV,
        "File system \"{target}\" not backed by block device."
    )
}

/// Grows the encryption below the file system, if there is any.
fn maybe_resize_underlying_device(
    args: &Args,
    mountfd: BorrowedFd,
    main_devno: libc::dev_t,
) -> Result {
    let mountpath = &args.target;
    let devno = get_block_device_harder_fd(mountfd)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to determine underlying block device of \"{mountpath}\""
            )
        })?
        .ok_or_else(|| not_backed_by_block_device(mountpath))?;
    log_debug!(
        "Underlying device {}, main dev {}, {}",
        format_devnum(devno),
        format_devnum(main_devno),
        if devno == main_devno {
            "same"
        } else {
            "different"
        }
    );
    if devno == main_devno {
        return Ok(());
    }

    let devpath = devname_from_devnum(libc::S_IFBLK, devno).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to get devpath for block device {}",
            format_devnum(devno)
        )
    })?;
    let fstype = probe_filesystem(&devpath).map_err(|e| match e {
        Errno::EUCLEAN => log_full_errno_field!(
            LOG_WARNING,
            e,
            "Cannot reliably determine probe \"{devpath}\", refusing to proceed."
        ),
        e => log_warning_errno!(e, "Failed to probe \"{devpath}\""),
    })?;
    if fstype.as_deref() == Some("crypto_LUKS") {
        return resize_crypt_luks_device(devno, main_devno, args.dry_run);
    }
    log_debug!(
        "Don't know how to resize {devpath} of type {}, ignoring.",
        strnull(fstype.as_deref())
    );
    Ok(())
}

/// None if there is nothing left to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns what OPTIONS has"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut dry_run = false;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "dry-run" => dry_run = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => unreachable!(),
        }
    }
    match <[String; 1]>::try_from(opts.args()) {
        Ok([target]) => Ok(Some(Args { target, dry_run })),
        Err(_) => Err(log_error_synthetic!(
            Errno::EINVAL,
            "{} expects exactly one argument (the mount point).",
            get_program_name()
        )),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let target = &args.target;

    let is_mount_point = path_is_mount_point(target)
        .map_err(|e| log_error_errno!(e, "Failed to check if \"{target}\" is a mount point"))?;
    if !is_mount_point {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "\"{target}\" is not a mount point."
        ));
    }

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let mountfd = open(target.as_str(), flags | OFlag::O_DIRECTORY, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open \"{target}\""))?;
    let devno = get_block_device_fd(mountfd.as_fd())
        .map_err(|e| match e {
            Errno::EUCLEAN => btrfs_log_dev_root(LOG_ERR, e, target),
            e => log_error_errno!(e, "Failed to determine block device of \"{target}\""),
        })?
        .ok_or_else(|| not_backed_by_block_device(target))?;

    if let Err(e) = maybe_resize_underlying_device(&args, mountfd.as_fd(), devno) {
        log_warning_errno!(
            e,
            "Unable to resize underlying device of \"{target}\", proceeding anyway"
        );
    }

    let (devfd, devpath) = device_open_from_devnum(libc::S_IFBLK, devno, flags)
        .map_err(|e| log_error_errno!(e, "Failed to open block device {}", format_devnum(devno)))?;
    let size = blockdev_get_device_size(devfd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to query size of \"{devpath}\""))?;
    log_debug!("Resizing \"{target}\" to {size} bytes...");
    if args.dry_run {
        return Ok(0);
    }

    let newsize = resize_fs(mountfd.as_fd(), size)
        .map_err(|e| log_error_errno!(e, "Failed to resize \"{target}\" to {size} bytes"))?;
    if newsize == size {
        log_info!(
            "Successfully resized \"{target}\" to {} bytes.",
            format_bytes(newsize)
        );
    } else {
        log_info!(
            "Successfully resized \"{target}\" to {} bytes ({} bytes lost due to blocksize).",
            format_bytes(newsize),
            size.wrapping_sub(newsize)
        );
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
